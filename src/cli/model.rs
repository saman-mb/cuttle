//! Model command family: `cuttle model list/add/remove/get/search`, tier
//! assignment, load/unload ops, and the measured-tps rendering helpers.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use crate::apply::apply_rendered_cluster;
use crate::cluster_edit::{add_model, apply_yaml_value, remove_model, set_tier};
use crate::daemon::{cluster_ports, default_cluster_path, port_in_use, resolve_cluster_path};
use crate::fit::{
    day1_tps_priors, host_spec_from_site, rank_engines, recommend_placement,
    suggest_initial_tier, EngineSelectionRequest, MeasuredSample, ModelTpsPrior, TpsPriorStatus,
    DEFAULT_MIN_MEASURED_SAMPLES,
};
use crate::model_get::{
    build_install_plan, check_missing_engine_guidance, download_plan_weights,
    ensure_engine_installed, format_bytes, format_install_plan, hub_http_client,
    init_minimal_cluster_for_plan, load_and_verify, place_and_apply, remote_model_get_argv,
    resolve_model, run_remote_model_get, search_models, ApplyOptions, DownloadProgress,
    DownloadStatus, EngineEnsureOutcome, HubConfig, PlanOptions, TargetEngine,
};
use crate::router::telemetry::{load_persisted_stats, PersistedStats};
use crate::schema::load_and_validate;

use super::node::sync_enrolled_nodes_via_controller_or_local;
use super::{site_or_default, Apply, print_change};

#[derive(Clone, Copy)]
pub(crate) enum Op {
    Ensure,
    Unload,
    ForceUnload,
}
/// Best-effort `host=count` pairs from the router's live-stream telemetry so
/// `cuttle model unload` can hand the controller the in-flight guard signal.
/// Returns None when the router is unreachable or reports nothing live; the
/// unload then proceeds without the guard, exactly as before.
async fn router_inflight_query(router_port: u16) -> Option<String> {
    let client = reqwest::Client::builder().no_proxy().build().ok()?;
    let resp = client
        .get(format!("http://127.0.0.1:{router_port}/telemetry"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    let v: Value = resp.json().await.ok()?;
    let streams = v.get("active_streams")?.as_array()?;
    let mut counts: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
    for s in streams {
        let Some(node) = s.get("node").and_then(|n| n.as_str()) else {
            continue;
        };
        if node.is_empty() || node == "unknown" {
            continue;
        }
        *counts.entry(node).or_insert(0) += 1;
    }
    if counts.is_empty() {
        return None;
    }
    Some(
        counts
            .iter()
            .map(|(host, n)| format!("{host}={n}"))
            .collect::<Vec<_>>()
            .join(","),
    )
}
/// Raw controller passthrough for `--json` output (issue #86: `--json` must
/// keep the pre-summary behaviour byte-for-byte). `None` only for an empty
/// body, matching the old "print nothing" case.
fn raw_controller_body(body: &str) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(body) {
        Ok(v) => serde_json::to_string_pretty(&v).ok(),
        Err(_) => Some(body.to_string()),
    }
}
/// `on <host> (<backend>)` suffix for a placement, from whichever fields the
/// controller payload happens to carry.
fn placement_suffix(payload: &Value) -> String {
    let host = payload.get("host").and_then(Value::as_str);
    let backend = payload.get("backend").and_then(Value::as_str);
    match (host, backend) {
        (Some(h), Some(b)) => format!(" on {h} ({b})"),
        (Some(h), None) => format!(" on {h}"),
        (None, Some(b)) => format!(" ({b})"),
        (None, None) => String::new(),
    }
}
fn payload_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}
/// Human summary of the controller `/ensure` and `/unload` payloads
/// (issue #86: `model load`/`unload` printed raw JSON). A 202 `loading`
/// answer names the loading state, the wait budget (Retry-After header when
/// the controller sends one, else the `--wait-ms` the CLI asked for), and
/// points at `cuttle status` instead of dumping the body.
fn render_model_op_human(
    op: Op,
    http_status: u16,
    payload: &Value,
    wait_ms: Option<u64>,
    retry_after_ms: Option<u64>,
) -> String {
    let name = payload_str(payload, "model").unwrap_or("model");
    let state = payload_str(payload, "status");
    let error = payload_str(payload, "error");
    let mut lines: Vec<String> = Vec::new();
    match op {
        Op::Ensure => {
            let where_ = placement_suffix(payload);
            // 202 arrives with status "loading"; treat a missing status plus
            // HTTP 202 the same way.
            let loading = state == Some("loading") || (state.is_none() && http_status == 202);
            match state {
                Some("loaded") => {
                    lines.push(format!("loaded {name}{where_}"));
                    if let Some(pid) = payload.get("pid").and_then(Value::as_u64) {
                        lines.push(format!("  pid {pid}"));
                    }
                    if payload.get("evicted").and_then(Value::as_bool) == Some(true) {
                        lines.push("  evicted an idle model to free memory".to_string());
                    }
                    if payload.get("solo").and_then(Value::as_bool) == Some(true) {
                        lines.push("  running solo: over 60% of the host memory budget".to_string());
                    }
                }
                Some("cloud_or_unmanaged") => lines.push(format!(
                    "{name} is cloud-managed or has no local placement — nothing to load"
                )),
                Some("failed") => lines.push(format!(
                    "failed to load {name}{where_}: {}",
                    error.unwrap_or("engine failed during startup")
                )),
                Some("busy") => lines.push(format!(
                    "busy: {name}{where_} — {}",
                    error.unwrap_or("live requests are in flight")
                )),
                _ if loading => {
                    match retry_after_ms.or(wait_ms) {
                        Some(ms) => lines.push(format!(
                            "still loading {name}{where_} — the controller accepted the request but did not finish loading within the {ms} ms wait budget; check again with `cuttle status`"
                        )),
                        None => lines.push(format!(
                            "still loading {name}{where_} — the controller accepted the request and is loading in the background; check again with `cuttle status`"
                        )),
                    }
                }
                _ => match error {
                    Some(e) => lines.push(format!("cannot load {name}{where_}: {e}")),
                    None => lines.push(format!(
                        "load of {name}{where_} returned HTTP {http_status}"
                    )),
                },
            }
        }
        Op::Unload | Op::ForceUnload => {
            if state == Some("busy") || http_status == 409 {
                lines.push(format!(
                    "busy: cannot unload {name} — {}",
                    error.unwrap_or("live requests are in flight")
                ));
                lines.push("  retry with --force to drop live requests".to_string());
            } else if state == Some("unloaded") {
                lines.push(format!("unloaded {name}"));
                for p in payload.get("placements").and_then(Value::as_array).into_iter().flatten() {
                    let host = payload_str(p, "host").unwrap_or("?");
                    let backend = payload_str(p, "backend").unwrap_or("?");
                    lines.push(format!("  {host} ({backend})"));
                }
                for s in payload.get("skipped").and_then(Value::as_array).into_iter().flatten() {
                    let host = payload_str(s, "host").unwrap_or("?");
                    let backend = payload_str(s, "backend").unwrap_or("?");
                    let reason = payload_str(s, "reason").unwrap_or("not unloaded");
                    lines.push(format!("  skipped {host} ({backend}): {reason}"));
                }
                for e in payload.get("errors").and_then(Value::as_array).into_iter().flatten() {
                    let host = payload_str(e, "host").unwrap_or("?");
                    let backend = payload_str(e, "backend").unwrap_or("?");
                    let err = payload_str(e, "error").unwrap_or("unknown error");
                    lines.push(format!("  error on {host} ({backend}): {err}"));
                }
            } else if let Some(e) = error {
                lines.push(format!("cannot unload {name}: {e}"));
            } else {
                lines.push(format!("unload of {name} returned HTTP {http_status}"));
            }
        }
    }
    lines.join("\n")
}
pub(crate) async fn cmd_model_op(
    op: Op,
    name: &str,
    wait_ms: Option<u64>,
    json: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let (router_port, controller_port, _) = cluster_ports(Some(&cluster));
    let path = match op {
        Op::Ensure => {
            let mut q = format!(
                "/ensure?model={}",
                urlencoding::encode(name)
            );
            if let Some(w) = wait_ms {
                q.push_str(&format!("&wait_ms={w}"));
            }
            q
        }
        Op::Unload => {
            let mut q = format!("/unload?model={}", urlencoding::encode(name));
            if let Some(inflight) = router_inflight_query(router_port).await {
                q.push_str("&inflight=");
                q.push_str(&urlencoding::encode(&inflight));
            }
            q
        }
        Op::ForceUnload => format!("/unload?model={}&force=true", urlencoding::encode(name)),
    };
    let url = format!("http://127.0.0.1:{controller_port}{path}");
    let client = match reqwest::Client::builder().no_proxy().build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match client.post(&url).timeout(Duration::from_secs(180)).send().await {
        Ok(resp) => {
            let status = resp.status();
            // Retry-After is delta-seconds per HTTP; the CLI reports budgets in ms.
            let retry_after_ms = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|secs| secs.saturating_mul(1000));
            let body = resp.text().await.unwrap_or_default();
            if json {
                if let Some(out) = raw_controller_body(&body) {
                    println!("{out}");
                }
            } else if let Ok(v) = serde_json::from_str::<Value>(&body) {
                println!(
                    "{}",
                    render_model_op_human(op, status.as_u16(), &v, wait_ms, retry_after_ms)
                );
            } else if !body.is_empty() {
                println!("{body}");
            }
            if status.is_success() {
                0
            } else {
                eprintln!("controller returned HTTP {}", status.as_u16());
                1
            }
        }
        Err(e) => {
            eprintln!("error: controller unreachable ({e}) — is the stack up? run `cuttle up`");
            1
        }
    }
}
fn telemetry_samples_for_fit(stats: Option<&PersistedStats>) -> Vec<MeasuredSample> {
    let Some(stats) = stats else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (model, nodes) in &stats.models {
        for (node, ns) in nodes {
            if let Some(tps) = ns.avg_tps() {
                if let Some((host, engine)) = node.split_once('/') {
                    out.push(MeasuredSample {
                        host: host.to_string(),
                        engine: engine.to_string(),
                        model: model.clone(),
                        tok_s: tps,
                        samples: ns.requests as u32,
                    });
                }
            }
        }
    }
    out
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_model_add(
    name: &str,
    host: Option<&str>,
    backend: Option<&str>,
    engine: Option<&str>,
    model_id: &str,
    memory_gb: Option<f64>,
    context: Option<u64>,
    model_file: Option<&str>,
    quant: Option<&str>,
    tier: Option<&str>,
    embedding: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let site = match load_and_validate(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let stats = load_persisted_stats();
    let measured_samples = telemetry_samples_for_fit(stats.as_ref());
    let engine_override = engine.or(backend).map(ToString::to_string);
    let req = EngineSelectionRequest {
        model_query: model_id.to_string(),
        explicit_model: None,
        gguf_path: match model_file {
            Some(_) if host.is_some_and(|h| !crate::model_get::host_is_local_in_site(&site, h)) => {
                None
            }
            Some(raw) => {
                let p = PathBuf::from(raw);
                if !p.exists() {
                    eprintln!(
                        "error: --model-file {} does not exist on this machine",
                        p.display()
                    );
                    return 1;
                }
                Some(p)
            }
            None => None,
        },
        model_override: None,
        available_engines: Vec::new(),
        engine_override: engine_override.clone(),
        context: context.and_then(|c| u32::try_from(c).ok()),
        quant_override: quant.map(ToString::to_string),
        measured_samples,
        min_measured_samples: Some(DEFAULT_MIN_MEASURED_SAMPLES),
    };

    let (chosen_host, chosen_backend, inferred_mem, suggested_cluster_tier) = match host {
        Some(h) => {
            let Some(host_spec) = host_spec_from_site(&site, h) else {
                eprintln!("error: unknown host '{h}' in {}", path.display());
                return 1;
            };
            if let Some(ref ov) = engine_override {
                // Explicit `--engine` or `--backend`: honor override and print source/estimate if available.
                match rank_engines(&host_spec, &req) {
                    Ok(ranking) => {
                        println!("{}", ranking.summary_line);
                        if let Some(warn) = &ranking.fallback_warning {
                            eprintln!("warning: {warn}");
                        }
                        let (stier, _) = suggest_initial_tier(
                            7.0,
                            memory_gb.unwrap_or(ranking.chosen.memory_required_gb),
                            ranking.chosen.effective_tps.unwrap_or(40.0),
                            host_spec.effective_ceiling_gb(),
                        );
                        (
                            h.to_string(),
                            ov.clone(),
                            Some(ranking.chosen.memory_required_gb),
                            Some(stier.cluster_tier_name().to_string()),
                        )
                    }
                    Err(e) => {
                        // Still allow explicit `--backend` with explicit `--memory-gb` for remote hosts.
                        if memory_gb.is_some() {
                            (h.to_string(), ov.clone(), memory_gb, None)
                        } else {
                            eprintln!("error: {e}");
                            return 1;
                        }
                    }
                }
            } else {
                match rank_engines(&host_spec, &req) {
                    Ok(ranking) => {
                        println!("{}", ranking.summary_line);
                        let (stier, sreason) = suggest_initial_tier(
                            7.0,
                            ranking.chosen.memory_required_gb,
                            ranking.chosen.effective_tps.unwrap_or(40.0),
                            host_spec.effective_ceiling_gb(),
                        );
                        if !embedding {
                            println!("suggested tier: {sreason}");
                        }
                        (
                            h.to_string(),
                            ranking.chosen.engine,
                            Some(ranking.chosen.memory_required_gb),
                            Some(stier.cluster_tier_name().to_string()),
                        )
                    }
                    Err(refusal) => {
                        eprintln!("error: {refusal}");
                        return 1;
                    }
                }
            }
        }
        None => match recommend_placement(&site, &req) {
            Ok(rec) => match rec.recommended {
                Some(pick) => {
                    println!("engine {}: ~{:.0} tok/s ({})", pick.engine, pick.effective_tps, match &pick.tps_source {
                        crate::fit::TpsSource::Measured { samples, .. } => format!("measured, n={samples}"),
                        crate::fit::TpsSource::LlmfitEstimate { .. } => "llmfit estimate".to_string(),
                        crate::fit::TpsSource::ManualOverride { reason } => reason.clone(),
                    });
                    println!("placement: {}", pick.reasoning);
                    (
                        pick.host,
                        pick.engine,
                        Some(pick.estimated_memory_gb),
                        Some(pick.cluster_tier),
                    )
                }
                None => {
                    let skipped: Vec<String> = rec
                        .skipped_hosts
                        .iter()
                        .map(|s| format!("{}: {}", s.host, s.reason))
                        .collect();
                    eprintln!("error: no host fits '{model_id}' ({})", skipped.join("; "));
                    return 1;
                }
            },
            Err(refusal) => {
                eprintln!("error: {refusal}");
                return 1;
            }
        },
    };

    let resolved_mem = memory_gb.or(inferred_mem);
    match add_model(
        &path,
        name,
        &chosen_host,
        &chosen_backend,
        model_id,
        resolved_mem,
        context,
        model_file,
        embedding,
    ) {
        Ok(change) => {
            if let Some(note) = &change.model_file_note {
                println!("note: {note}");
            }
            print_change(change, Apply::Restart);
            let target_tier = tier.map(ToString::to_string).or_else(|| {
                if host.is_none() && !embedding {
                    suggested_cluster_tier
                } else {
                    None
                }
            });
            if let Some(t) = target_tier {
                if !embedding {
                    if let Err(e) = set_tier(&path, &t, name, true) {
                        eprintln!("warning: could not assign tier '{t}': {e}");
                    } else {
                        println!("assigned tier '{t}' -> {name}");
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
/// Build a `models.<name>` entry for a cloud model (issue #54): `cloud: true`
/// plus `cloud_params`. The schema requires `model` and `api_base` in
/// `cloud_params`; `api_key_env` is optional and stores only the env var name,
/// never key material.
fn build_cloud_model_entry(
    model_id: &str,
    api_base: &str,
    api_key_env: Option<&str>,
) -> serde_yaml_ng::Value {
    let mut params = serde_yaml_ng::Mapping::new();
    params.insert(
        serde_yaml_ng::Value::from("model"),
        serde_yaml_ng::Value::from(model_id),
    );
    params.insert(
        serde_yaml_ng::Value::from("api_base"),
        serde_yaml_ng::Value::from(api_base),
    );
    if let Some(env) = api_key_env {
        params.insert(
            serde_yaml_ng::Value::from("api_key_env"),
            serde_yaml_ng::Value::from(env),
        );
    }
    let mut model = serde_yaml_ng::Mapping::new();
    model.insert(
        serde_yaml_ng::Value::from("cloud"),
        serde_yaml_ng::Value::Bool(true),
    );
    model.insert(
        serde_yaml_ng::Value::from("cloud_params"),
        serde_yaml_ng::Value::Mapping(params),
    );
    serde_yaml_ng::Value::Mapping(model)
}
/// `cuttle model add --cloud`: write a cloud model entry through the
/// cluster_edit validate → back up → atomic write path (issue #54).
pub(crate) fn cmd_model_add_cloud(
    name: &str,
    model_id: &str,
    api_base: &str,
    api_key_env: Option<&str>,
    tier: Option<&str>,
    explicit: Option<PathBuf>,
) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: cannot read {}: {e}", path.display());
            return 1;
        }
    };
    let mut raw: serde_yaml_ng::Value = match serde_yaml_ng::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: invalid {}: {e}", path.display());
            return 1;
        }
    };
    let Some(root) = raw.as_mapping_mut() else {
        eprintln!("error: {} must be a YAML mapping", path.display());
        return 1;
    };
    if root
        .get(serde_yaml_ng::Value::from("models"))
        .is_none()
    {
        root.insert(
            serde_yaml_ng::Value::from("models"),
            serde_yaml_ng::Value::Mapping(serde_yaml_ng::Mapping::new()),
        );
    }
    let Some(models) = root
        .get_mut(serde_yaml_ng::Value::from("models"))
        .and_then(|m| m.as_mapping_mut())
    else {
        eprintln!("error: models in {} must be a mapping", path.display());
        return 1;
    };
    models.insert(
        serde_yaml_ng::Value::from(name),
        build_cloud_model_entry(model_id, api_base, api_key_env),
    );
    match apply_yaml_value(&path, raw, format!("model {name} added (cloud)")) {
        Ok(change) => {
            print_change(change, Apply::Restart);
            println!("cloud model '{name}' -> {model_id} @ {api_base}");
            if let Some(t) = tier {
                if let Err(e) = set_tier(&path, t, name, true) {
                    eprintln!("warning: could not assign tier '{t}': {e}");
                } else {
                    println!("assigned tier '{t}' -> {name}");
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
pub(crate) fn cmd_model_remove(name: &str, explicit: Option<PathBuf>) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match remove_model(&path, name) {
        Ok(change) => {
            print_change(change, Apply::Restart);
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
pub(crate) fn cmd_tier(tier: &str, model: &str, present: bool, explicit: Option<PathBuf>) -> i32 {
    let path = match site_or_default(explicit) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match set_tier(&path, tier, model, present) {
        Ok(change) => {
            print_change(change, Apply::Reload);
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
/// Issue #19: measured tok/s window for one (model, host, backend) placement
/// from the persisted stats store. Node keys mirror fit.rs's placement
/// candidates (`host/backend` first, then bare `host`). Returns
/// `(tps_mean, samples, last_ts)`; None when the placement has no samples so
/// callers never surface a zero as a measurement.
fn measured_tps_window(
    stats: Option<&PersistedStats>,
    model: &str,
    host: &str,
    backend: Option<&str>,
) -> Option<(f64, usize, f64)> {
    let stats = stats?;
    let candidates: [Option<String>; 2] = [
        backend.map(|b| format!("{host}/{b}")),
        Some(host.to_string()),
    ];
    stats
        .measured
        .iter()
        .filter(|r| r.model == model && !r.samples.is_empty())
        .filter(|r| candidates.iter().flatten().any(|c| *c == r.node))
        .max_by(|a, b| a.last_ts.total_cmp(&b.last_ts))
        .map(|r| (r.tps_mean, r.samples.len(), r.last_ts))
}
/// Issue #19: human label for a measured window, matching the prior-line
/// style used elsewhere (`~N t/s (measured, n=X)`).
fn measured_tps_label(tps_mean: f64, samples: usize) -> String {
    format!("~{tps_mean:.0} t/s (measured, n={samples})")
}
/// Issue #19: merge the measured tok/s window into a model-list placement
/// object. Adds measured_tps_mean / measured_samples / measured_last_ts only
/// when samples exist; unmeasured placements keep the keys absent.
fn merge_measured_tps(
    placement: &mut serde_json::Map<String, Value>,
    stats: Option<&PersistedStats>,
    model: &str,
    host: Option<&str>,
    backend: Option<&str>,
) {
    let Some(host) = host else { return };
    let Some((mean, samples, last_ts)) = measured_tps_window(stats, model, host, backend) else {
        return;
    };
    placement.insert("measured_tps_mean".into(), json!(mean));
    placement.insert("measured_samples".into(), json!(samples));
    placement.insert("measured_last_ts".into(), json!(last_ts));
}
pub(crate) async fn cmd_model_list(json_out: bool, explicit: Option<PathBuf>) -> i32 {
    let Some(cluster) = explicit.or_else(resolve_cluster_path) else {
        eprintln!("error: no cluster.yaml found — run `cuttle up --init`");
        return 1;
    };
    let (_, controller_port, _) = cluster_ports(Some(&cluster));

    // Re-probe enrolled node agents so engines started after join are written
    // into cluster.yaml and immediately visible in `cuttle model list`.
    let probe_sync =
        sync_enrolled_nodes_via_controller_or_local(&cluster, controller_port, None).await;

    let site = match load_and_validate(&cluster) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let stats = load_persisted_stats();
    let priors = day1_tps_priors(&site, stats.as_ref(), DEFAULT_MIN_MEASURED_SAMPLES);
    let prior_map: std::collections::HashMap<(String, String, String), &ModelTpsPrior> = priors
        .iter()
        .map(|p| ((p.model.clone(), p.host.clone(), p.backend.clone()), p))
        .collect();

    let mut out = Vec::new();
    let mut configured_placements: std::collections::HashSet<(String, String, String)> =
        std::collections::HashSet::new();
    let mut configured_backends: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();

    if let Some(models) = site.models_map() {
        for (key, value) in models {
            let Some(name) = key.as_str() else { continue };
            let Some(model) = value.as_mapping() else {
                continue;
            };
            let cloud = model
                .get(serde_yaml_ng::Value::from("cloud"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let memory = model
                .get(serde_yaml_ng::Value::from("memory_gb"))
                .and_then(|v| v.as_f64());
            let mut placements = Vec::new();
            for p in site.placements(name) {
                let host = p.get(serde_yaml_ng::Value::from("host")).and_then(|v| v.as_str());
                let backend = p
                    .get(serde_yaml_ng::Value::from("backend"))
                    .and_then(|v| v.as_str());
                let model_id = p
                    .get(serde_yaml_ng::Value::from("model_id"))
                    .and_then(|v| v.as_str());
                if let (Some(h), Some(b)) = (host, backend) {
                    configured_backends.insert((h.to_string(), b.to_string()));
                    if let Some(mid) = model_id {
                        configured_placements.insert((
                            h.to_string(),
                            b.to_string(),
                            mid.to_string(),
                        ));
                    }
                }
                let prior = host.zip(backend).and_then(|(hn, bn)| {
                    prior_map
                        .get(&(name.to_string(), hn.to_string(), bn.to_string()))
                        .copied()
                });
                let (estimated_tps, tps_source, tps_summary) = match prior.map(|pr| &pr.status) {
                    Some(TpsPriorStatus::Measured { tps, samples, .. }) => (
                        Some(*tps),
                        Some(format!("measured, n={samples}")),
                        prior.map(|p| p.summary.clone()),
                    ),
                    Some(TpsPriorStatus::Estimated { tps, .. }) => (
                        Some(*tps),
                        Some("llmfit".to_string()),
                        prior.map(|p| p.summary.clone()),
                    ),
                    Some(TpsPriorStatus::SkippedFallback { reason }) => (
                        None,
                        Some(format!("skipped_fallback: {reason}")),
                        prior.map(|p| p.summary.clone()),
                    ),
                    Some(TpsPriorStatus::Unavailable { reason }) => (
                        None,
                        Some(format!("unavailable: {reason}")),
                        prior.map(|p| p.summary.clone()),
                    ),
                    None => (None, None, None),
                };
                let mut placement_obj = serde_json::Map::new();
                placement_obj.insert("host".into(), json!(host));
                placement_obj.insert("backend".into(), json!(backend));
                placement_obj.insert("model_id".into(), json!(model_id));
                placement_obj.insert(
                    "context".into(),
                    json!(p.get(serde_yaml_ng::Value::from("context")).and_then(|v| v.as_u64())),
                );
                placement_obj.insert("estimated_tps".into(), json!(estimated_tps));
                placement_obj.insert("tps_source".into(), json!(tps_source));
                placement_obj.insert("tps_summary".into(), json!(tps_summary));
                merge_measured_tps(
                    &mut placement_obj,
                    stats.as_ref(),
                    name,
                    host,
                    backend,
                );
                placements.push(Value::Object(placement_obj));
            }
            // Cloud models surface their api_base (never the key) so `model list`
            // can show where the model routes.
            let cloud_api_base = if cloud {
                model
                    .get(serde_yaml_ng::Value::from("cloud_params"))
                    .and_then(|cp| cp.get(serde_yaml_ng::Value::from("api_base")))
                    .and_then(|v| v.as_str())
            } else {
                None
            };
            out.push(serde_json::json!({
                "name": name,
                "cloud": cloud,
                "api_base": cloud_api_base,
                "memory_gb": memory,
                "placements": placements,
            }));
        }
    }

    // Surface live models & newly discovered backends found on enrolled agents.
    let mut empty_discovered_backends: Vec<(String, String, String)> = Vec::new();
    if let Some(ref sync) = probe_sync {
        for db in &sync.discovered_backends {
            if db.models.is_empty() {
                if !configured_backends.contains(&(db.host.clone(), db.backend.clone())) {
                    empty_discovered_backends.push((
                        db.host.clone(),
                        db.backend.clone(),
                        db.control_url.clone(),
                    ));
                    out.push(serde_json::json!({
                        "name": format!("{}/{}", db.host, db.backend),
                        "cloud": false,
                        "memory_gb": Value::Null,
                        "discovered": true,
                        "backend_only": true,
                        "placements": [{
                            "host": db.host,
                            "backend": db.backend,
                            "model_id": Value::Null,
                            "control_url": db.control_url,
                        }],
                    }));
                }
                continue;
            }
            for m in &db.models {
                if configured_placements.contains(&(
                    db.host.clone(),
                    db.backend.clone(),
                    m.id.clone(),
                )) {
                    continue;
                }
                out.push(serde_json::json!({
                    "name": m.id,
                    "cloud": false,
                    "memory_gb": m.size_gb,
                    "discovered": true,
                    "placements": [{
                        "host": db.host,
                        "backend": db.backend,
                        "model_id": m.id,
                        "control_url": db.control_url,
                    }],
                }));
            }
        }
    }

    // Free memory per host: live soft-limit headroom from the controller,
    // so placement decisions can be sanity-checked from the CLI.
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .ok();
    let state: Option<Value> = match client {
        Some(c) => {
            let resp = c
                .get(format!("http://127.0.0.1:{controller_port}/state"))
                .send()
                .await
                .ok()
                .and_then(|r| r.error_for_status().ok());
            match resp {
                Some(r) => r.json::<Value>().await.ok(),
                None => None,
            }
        }
        None => None,
    };
    let hosts: Vec<(String, f64, Option<f64>)> = state
        .and_then(|state| {
            state["backends"].as_object().map(|backends| {
                let mut rows: Vec<(String, f64, Option<f64>)> = backends
                    .iter()
                    .filter_map(|(key, b)| {
                        let used = b["used_gb"].as_f64()?;
                        let free = match b["soft_gb"].as_f64() {
                            Some(soft) => soft - used,
                            None => b["max_gb"].as_f64()? - used,
                        };
                        Some((key.clone(), used, Some(free)))
                    })
                    .collect();
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                rows
            })
        })
        .unwrap_or_default();

    if json_out {
        if let Ok(text) = serde_json::to_string_pretty(&Value::Array(out)) {
            println!("{text}");
        }
        if !hosts.is_empty() {
            let hosts_json: Vec<Value> = hosts
                .iter()
                .map(|(key, used, free)| {
                    json!({
                        "host": key,
                        "used_gb": used,
                        "free_gb": free.unwrap_or(f64::NAN),
                    })
                })
                .collect();
            if let Ok(text) = serde_json::to_string_pretty(&Value::Array(hosts_json)) {
                println!("{text}");
            }
        }
        return 0;
    }
    for (key, used, free) in &hosts {
        match free {
            Some(free) => println!("{key:<24} {used:>6.1} GB used, {free:.1} GB free"),
            None => println!("{key:<24} {used:>6.1} GB used"),
        }
    }
    if !hosts.is_empty() {
        println!();
    }
    for m in out {
        if m["backend_only"].as_bool() == Some(true) {
            continue;
        }
        let name = m["name"].as_str().unwrap_or("?");
        let mem = m["memory_gb"]
            .as_f64()
            .map(|v| format!("{v} GB"))
            .unwrap_or_else(|| "-".to_string());
        if m["cloud"].as_bool() == Some(true) {
            let api_base = m["api_base"].as_str().unwrap_or("-");
            println!("{name:<24} cloud {api_base}");
            continue;
        }
        let discovered = m["discovered"].as_bool() == Some(true);
        let placements: Vec<String> = m["placements"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        let base = format!(
                            "{}/{}:{}",
                            p["host"].as_str()?,
                            p["backend"].as_str()?,
                            p["model_id"].as_str().unwrap_or("?")
                        );
                        let mut label = base.clone();
                        if discovered {
                            label = if let Some(url) = p["control_url"].as_str() {
                                format!("{base} ({url}) [discovered]")
                            } else {
                                format!("{base} [discovered]")
                            };
                        }
                        // Issue #19: the measured store wins over priors —
                        // an llmfit estimate must not shadow a measurement.
                        if let (Some(samples), Some(mean)) = (
                            p["measured_samples"].as_u64(),
                            p["measured_tps_mean"].as_f64(),
                        ) {
                            label = format!("{label} [{}]", measured_tps_label(mean, samples as usize));
                        } else if let Some(summary) = p["tps_summary"].as_str() {
                            label = format!("{label} [{summary}]");
                        }
                        Some(label)
                    })
                    .collect()
            })
            .unwrap_or_default();
        println!("{name:<24} {mem:<10} {}", placements.join(", "));
    }
    for (host, backend, url) in empty_discovered_backends {
        let label = format!("{host}/{backend}");
        println!("{label:<24} {:<10} {url} [discovered backend]", "-");
    }
    0
}
pub(crate) async fn cmd_model_search(query: &str, limit: usize, json_out: bool, offline: bool) -> i32 {
    let cfg = HubConfig {
        offline,
        ..Default::default()
    };
    let client = match hub_http_client(&cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let results = match search_models(&client, &cfg, query, limit).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if json_out {
        if let Ok(text) = serde_json::to_string_pretty(&results) {
            println!("{text}");
        }
        return 0;
    }
    if results.is_empty() {
        println!("no models found matching '{query}'");
        return 0;
    }
    for m in results {
        let params = m.parameter_count.as_deref().unwrap_or("-");
        let quants = if m.quant_variants.is_empty() {
            m.total_bytes.map(format_bytes).unwrap_or_else(|| "-".into())
        } else {
            let names: Vec<&str> = m
                .quant_variants
                .iter()
                .take(4)
                .map(|q| q.quant.as_str())
                .collect();
            names.join(", ")
        };
        let src = if m.from_cache { " [cached]" } else { "" };
        println!(
            "{:<44} {:<7} {:<11} {:>7} dl  {}{src}",
            m.id, params, m.format, m.downloads, quants
        );
    }
    0
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn cmd_model_get(
    id: &str,
    host: Option<&str>,
    engine: Option<&str>,
    quant: Option<&str>,
    name: Option<&str>,
    context: Option<u64>,
    tier: Option<&str>,
    yes: bool,
    dry_run: bool,
    no_verify: bool,
    offline: bool,
    explicit: Option<PathBuf>,
) -> i32 {
    use std::io::{IsTerminal, Write};

    let parsed_engine = match engine.map(str::parse::<TargetEngine>).transpose() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let cluster_path = explicit
        .or_else(resolve_cluster_path)
        .unwrap_or_else(default_cluster_path);
    let mut site = if matches!(cluster_path.try_exists(), Ok(false)) {
        None
    } else {
        match load_and_validate(&cluster_path) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        }
    };

    let mut cfg = HubConfig {
        offline,
        ..Default::default()
    };
    let client = match hub_http_client(&cfg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let resolved = match resolve_model(&client, &cfg, id, quant, parsed_engine).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    // Exclude workers without a supported transfer path from automatic selection.
    // Only the planner sees this view. Placement reopens the full cluster.
    if host.is_none() && resolved.format != crate::model_get::ModelFormat::Ollama {
        if let Some(hosts) = site
            .as_mut()
            .and_then(|s| s.raw.get_mut("hosts")?.as_mapping_mut())
        {
            hosts.retain(|_, h| h.get("agent_url").is_none());
            if hosts.is_empty() {
                eprintln!("error: enrolled workers can pull Ollama tags only. Choose an Ollama model or install the weights on a worker and use `cuttle model add`.");
                return 1;
            }
        }
    }

    let plan_opts = PlanOptions {
        target_host: host.map(ToString::to_string),
        engine: parsed_engine,
        model_name: name.map(ToString::to_string),
        context,
        tier: tier.map(ToString::to_string),
    };
    let inline_quant = id.rsplit('/').next().is_some_and(|tail| tail.contains(':'));
    let planned = if quant.is_none() && !inline_quant {
        crate::model_get::build_auto_install_plan(&cfg, &resolved, site.as_ref(), &plan_opts)
    } else {
        build_install_plan(&cfg, &resolved, site.as_ref(), &plan_opts)
    };
    let mut plan = match planned {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let host = plan.target_host.as_str();
    let agent = if plan.target_host_is_local {
        None
    } else {
        let enrolled = crate::nodes::load_enrolled_agents().remove(host);
        let configured = site
            .as_ref()
            .and_then(|s| s.get("hosts")?.get(host)?.get("agent_url")?.as_str());
        if configured.is_some_and(|url| {
            enrolled
                .as_ref()
                .is_none_or(|a| a.agent_url.trim_end_matches('/') != url.trim_end_matches('/'))
        }) {
            eprintln!("error: no matching enrollment for {host}. Rejoin the worker and retry.");
            return 1;
        }
        if enrolled.is_some() && plan.engine != TargetEngine::Ollama {
            eprintln!(
                "error: worker pulls currently require Ollama. Install {} on {host} using {} and register the result with `cuttle model add --host {host}`.",
                plan.model_id, plan.engine
            );
            return 1;
        }
        enrolled
    };

    if plan.target_host_is_local && plan.engine == TargetEngine::Ollama {
        if let Some(ctrl) = site.as_ref()
            .and_then(|s| s.host_backend(host, &plan.backend_key))
            .and_then(|b| b.get("control_url")?.as_str())
        {
            cfg.ollama_api_base = ctrl.to_string();
        }
    }

    println!("{}", format_install_plan(&plan));
    let ssh = if !plan.target_host_is_local && agent.is_none() {
        let mut args = remote_model_get_argv(
            &plan.model_id,
            Some(plan.engine.backend_name()),
            plan.quant.as_deref(),
            Some(&plan.model_name),
            Some(plan.context),
            tier,
        );
        if offline {
            args.push("--offline".into());
        }
        if no_verify {
            args.push("--no-verify".into());
        }
        println!("  worker-only install: ssh {host} {}", args.join(" "));
        Some(args)
    } else {
        None
    };
    if agent.is_some() {
        println!("  delivery: enrolled agent on {host}");
    }
    if site.is_none() {
        println!(
            "  cluster:  will create starter cluster at {}",
            cluster_path.display()
        );
    }

    if dry_run {
        return 0;
    }

    // Check non-auto-installable engine guidance before prompting or downloading anything.
    if let Some(missing) = check_missing_engine_guidance(&client, &cfg, &plan, site.as_ref()).await {
        eprintln!("\nerror: {}", missing.guidance);
        return 1;
    }

    if !yes {
        print!("\nProceed with download and placement? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => {
                eprintln!("error: confirmation required — pass --yes to proceed");
                return 1;
            }
            Ok(_) => {
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("cancelled.");
                    return 1;
                }
            }
            Err(e) => {
                eprintln!("error reading confirmation: {e}");
                return 1;
            }
        }
    }

    if let Some(args) = ssh {
        if let Err(e) = run_remote_model_get(host, &args) {
            eprintln!("error: {e}");
        } else {
            eprintln!("installed {} on {host} only. Coordinator unchanged. Enroll the worker or register the model with `cuttle model add --host {host}`.", plan.model_id);
        }
        return 1;
    }

    let engine_outcome = match ensure_engine_installed(&client, &cfg, &plan, site.as_ref()).await {
        Ok(EngineEnsureOutcome::GuidanceRequired { info }) => {
            eprintln!("\nerror: {}", info.guidance);
            return 1;
        }
        Ok(other) => other,
        Err(e) => {
            eprintln!("\nerror: {e}");
            return 1;
        }
    };

    match &engine_outcome {
        EngineEnsureOutcome::AlreadyPresent { .. } if agent.is_some() => {
            println!("requesting {} on {host}", plan.model_id);
        }
        EngineEnsureOutcome::AlreadyPresent {
            engine,
            location,
            path,
        } => {
            if let Some(p) = path {
                println!("engine:   {engine} ready at {} ({location})", p.display());
            } else {
                println!("engine:   {engine} ready ({location})");
            }
        }
        EngineEnsureOutcome::Installed { engine, path } => {
            println!("engine:   installed {engine} -> {}", path.display());
        }
        EngineEnsureOutcome::GuidanceRequired { info } => {
            eprintln!("error: {}", info.guidance);
            return 1;
        }
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DownloadProgress>();
    let is_tty = std::io::stdout().is_terminal();
    let printer = tokio::spawn(async move {
        let mut last_pct: Option<u64> = None;
        while let Some(p) = rx.recv().await {
            let pct = p
                .downloaded_bytes
                .saturating_mul(100)
                .checked_div(p.total_bytes)
                .unwrap_or(0)
                .min(100);
            let rate = if p.bytes_per_sec > 0.0 {
                format!(" ({}/s)", format_bytes(p.bytes_per_sec as u64))
            } else {
                String::new()
            };
            let line = format!(
                "[{:>3}%] {} {} / {}{rate} [{}]",
                pct,
                p.file,
                format_bytes(p.downloaded_bytes),
                format_bytes(p.total_bytes),
                p.status
            );
            if is_tty {
                print!("\r{line:<78}");
                let _ = std::io::stdout().flush();
            } else if last_pct != Some(pct) || matches!(p.status, DownloadStatus::Completed | DownloadStatus::Verifying) {
                println!("{line}");
                last_pct = Some(pct);
            }
        }
        if is_tty {
            println!();
        }
    });

    let result = if let Some(agent) = &agent {
        drop(tx);
        crate::agent::pull_worker_model(agent, &plan, !no_verify).await
    } else {
        download_plan_weights(&client, &cfg, &plan, Some(tx)).await
    };
    let _ = printer.await;
    let download = match result {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error downloading on {host}: {e:#}");
            return 1;
        }
    };

    println!(
        "downloaded {} -> {}",
        format_bytes(download.total_bytes),
        download.dest_path.display()
    );

    let (router_port, controller_port, _) = cluster_ports(Some(&cluster_path));
    let engine_binary = match engine_outcome {
        EngineEnsureOutcome::Installed { path, .. } => Some(path),
        EngineEnsureOutcome::AlreadyPresent { path, .. } => path,
        EngineEnsureOutcome::GuidanceRequired { .. } => None,
    };
    let apply_opts = ApplyOptions {
        // Render once, after the cluster write, so apply can see whether
        // litellm.yaml actually changed.
        render: false,
        rendered_dir: None,
        controller_url: port_in_use(controller_port)
            .then(|| format!("http://127.0.0.1:{controller_port}")),
        router_url: port_in_use(router_port)
            .then(|| format!("http://127.0.0.1:{router_port}")),
        supervised_port: None,
        engine_binary,
        start_supervised_if_no_controller: true,
        load_wait_ms: 90_000,
    };

    if site.is_none() && !cluster_path.exists() {
        plan.estimated_memory_gb = download.actual_memory_gb;
        plan.context = download.actual_context;
        if let Err(e) = init_minimal_cluster_for_plan(&cfg, &plan, &cluster_path, &apply_opts) {
            eprintln!("error initializing cluster: {e}");
            return 1;
        }
    }

    let placement = match place_and_apply(&cfg, &plan, &download, &cluster_path, &apply_opts).await
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error placing model: {e}");
            return 1;
        }
    };
    println!("{}", placement.change.summary);
    println!("wrote {}", placement.change.path.display());
    match &placement.change.backup {
        Some(backup) => println!("backup {}", backup.display()),
        None => println!("backup none — this file did not exist yet"),
    }
    if placement.controller_reloaded {
        println!("reloaded controller");
    }
    if placement.router_reloaded {
        println!("reloaded router");
    }
    let report = match apply_rendered_cluster(&cluster_path).await {
        Ok(report) => report,
        Err(e) => {
            eprintln!("error applying cluster: {e}");
            println!("note: run `cuttle apply` so litellm picks up the new model route");
            return 1;
        }
    };
    if report.controller_reloaded && !placement.controller_reloaded {
        println!("reloaded controller");
    }
    if report.router_reloaded && !placement.router_reloaded {
        println!("reloaded router");
    }
    if report.litellm_restarted {
        println!("restarted litellm");
    } else if report.litellm_restart_failed {
        eprintln!(
            "error: litellm was stopped and failed to restart — proxy may be down; run `cuttle apply`"
        );
    } else if report.litellm_changed && crate::proc::owned("cuttle-litellm") {
        println!("note: run `cuttle apply` so litellm picks up the new model route");
    } else if report.litellm_changed {
        println!("take effect with: cuttle apply");
    }

    if no_verify {
        return 0;
    }
    if agent.is_some() {
        println!("verified {} on {host}", plan.model_id);
        return 0;
    }

    let updated_site = match load_and_validate(&cluster_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error reading updated cluster: {e}");
            return 1;
        }
    };
    match load_and_verify(&client, &plan, &placement, &updated_site, &apply_opts).await {
        Ok(v) if v.completion_ok => {
            let preview = v.response_preview.as_deref().unwrap_or("ok");
            println!(
                "verified: {} ({}ms) -> {:?}",
                v.endpoint, v.latency_ms, preview
            );
            0
        }
        Ok(v) => {
            eprintln!(
                "verify failed ({}): {}",
                v.endpoint,
                v.error.unwrap_or_else(|| "unknown verification failure".into())
            );
            1
        }
        Err(e) => {
            eprintln!("verify failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::telemetry::MeasuredRecord;

    #[test]
    fn model_load_summary_is_human_not_raw_json() {
        let payload = json!({
            "model": "qwen3:14b", "backend": "omlx", "host": "studio", "status": "loaded"
        });
        let out = render_model_op_human(Op::Ensure, 200, &payload, None, None);
        assert!(out.contains("qwen3:14b"));
        assert!(out.contains("studio"));
        assert!(out.contains("loaded"));
        assert!(!out.contains("{\""), "human summary leaked raw JSON: {out}");
    }

    #[test]
    fn model_op_json_output_is_the_raw_controller_payload() {
        let body = r#"{"model":"qwen3:14b","backend":"omlx","host":"studio","status":"loaded","pid":421}"#;
        let out = raw_controller_body(body).expect("json passthrough");
        let expected = serde_json::to_string_pretty(&json!({
            "model": "qwen3:14b", "backend": "omlx", "host": "studio",
            "status": "loaded", "pid": 421
        }))
        .unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn ensure_202_message_names_loading_and_wait_budget() {
        let payload = json!({
            "model": "qwen3:14b", "backend": "omlx", "host": "studio", "status": "loading"
        });
        let out = render_model_op_human(Op::Ensure, 202, &payload, Some(30_000), None);
        assert!(out.contains("loading"));
        assert!(out.contains("30000"));
        assert!(out.contains("cuttle status"));
        assert!(!out.contains("{\""));
        // Retry-After from the controller wins over the CLI wait budget.
        let out2 = render_model_op_human(Op::Ensure, 202, &payload, Some(30_000), Some(5_000));
        assert!(out2.contains("5000"));
        assert!(out2.contains("loading"));
    }


    // Issue #19: measured tok/s store surfaced by `cuttle model list`.

    fn fabricated_stats() -> PersistedStats {
        PersistedStats {
            version: 1,
            models: std::collections::HashMap::new(),
            measured: vec![
                MeasuredRecord {
                    model: "qwen3:14b".to_string(),
                    node: "studio/omlx".to_string(),
                    samples: [42.0, 48.0].into(),
                    tps_mean: 45.0,
                    tps_p50: 45.0,
                    last_ts: 1_734_100_000.0,
                },
                MeasuredRecord {
                    model: "ghost:7b".to_string(),
                    node: "mini/omlx".to_string(),
                    samples: std::collections::VecDeque::new(),
                    tps_mean: 0.0,
                    tps_p50: 0.0,
                    last_ts: 0.0,
                },
            ],
        }
    }

    #[test]
    fn model_list_json_reports_measured_window_for_served_model() {
        let stats = fabricated_stats();
        let mut placement = serde_json::Map::new();
        placement.insert("host".into(), json!("studio"));
        placement.insert("backend".into(), json!("omlx"));
        merge_measured_tps(
            &mut placement,
            Some(&stats),
            "qwen3:14b",
            Some("studio"),
            Some("omlx"),
        );
        assert_eq!(placement["measured_tps_mean"], json!(45.0));
        assert_eq!(placement["measured_samples"], json!(2));
        assert_eq!(placement["measured_last_ts"], json!(1_734_100_000.0));
    }

    #[test]
    fn model_list_json_omits_measured_when_no_samples() {
        let stats = fabricated_stats();
        // Model never served: no measured keys at all.
        let mut unmeasured = serde_json::Map::new();
        merge_measured_tps(
            &mut unmeasured,
            Some(&stats),
            "unmeasured:7b",
            Some("studio"),
            Some("omlx"),
        );
        assert!(unmeasured.get("measured_tps_mean").is_none());
        assert!(unmeasured.get("measured_samples").is_none());
        // Record exists but its sample window is empty: never a zero.
        let mut rolled_off = serde_json::Map::new();
        merge_measured_tps(
            &mut rolled_off,
            Some(&stats),
            "ghost:7b",
            Some("mini"),
            Some("omlx"),
        );
        assert!(rolled_off.get("measured_samples").is_none());
        // No stats file at all: still absent, not zero.
        let mut no_stats = serde_json::Map::new();
        merge_measured_tps(
            &mut no_stats,
            None,
            "qwen3:14b",
            Some("studio"),
            Some("omlx"),
        );
        assert!(no_stats.get("measured_tps_mean").is_none());
    }

    #[test]
    fn measured_label_matches_prior_line_style() {
        let label = measured_tps_label(45.0, 7);
        assert!(label.starts_with('~'));
        assert!(label.contains("(measured"));
        assert!(label.contains("n=7"));
    }

    #[test]
    fn build_cloud_model_entry_marks_cloud_and_stores_params_without_key_material() {
        let entry = build_cloud_model_entry(
            "glm-4.6",
            "https://opencode.ai/zen/v1",
            Some("OPENCODE_API_KEY"),
        );
        assert_eq!(
            entry.get(serde_yaml_ng::Value::from("cloud")),
            Some(&serde_yaml_ng::Value::Bool(true))
        );
        let cp = entry
            .get(serde_yaml_ng::Value::from("cloud_params"))
            .expect("cloud_params");
        assert_eq!(
            cp.get(serde_yaml_ng::Value::from("model")).and_then(|v| v.as_str()),
            Some("glm-4.6")
        );
        assert_eq!(
            cp.get(serde_yaml_ng::Value::from("api_base"))
                .and_then(|v| v.as_str()),
            Some("https://opencode.ai/zen/v1")
        );
        assert_eq!(
            cp.get(serde_yaml_ng::Value::from("api_key_env"))
                .and_then(|v| v.as_str()),
            Some("OPENCODE_API_KEY")
        );
        // No key env supplied: the field is absent (render then defaults it),
        // and only the env var name is stored — never key material.
        let entry2 = build_cloud_model_entry("glm-4.6", "https://x/v1", None);
        assert!(entry2
            .get(serde_yaml_ng::Value::from("cloud_params"))
            .and_then(|cp| cp.get(serde_yaml_ng::Value::from("api_key_env")))
            .is_none());
        let yaml = serde_yaml_ng::to_string(&entry).unwrap();
        assert!(!yaml.contains("sk-"), "key material leaked: {yaml}");
    }

    #[test]
    fn model_add_cloud_writes_valid_placement_free_cluster_yaml() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("cluster.yaml");
        std::fs::write(
            &path,
            "version: 2\nhosts: {}\nrouting:\n  tiers: {}\nmodels: {}\n",
        )
        .unwrap();
        let code = cmd_model_add_cloud(
            "glm-4.6",
            "glm-4.6",
            "https://opencode.ai/zen/v1",
            Some("OPENCODE_API_KEY"),
            Some("normal"),
            Some(path.clone()),
        );
        assert_eq!(code, 0);
        // The result must survive load_and_validate with the model cloud-flagged
        // and placement-free.
        load_and_validate(&path).expect("cloud entry must validate");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("cloud: true"), "missing cloud flag: {text}");
        assert!(
            !text.contains("placements"),
            "cloud model must not carry placements: {text}"
        );
        assert!(
            text.contains("api_key_env: OPENCODE_API_KEY"),
            "missing api_key_env: {text}"
        );
        // Tier assignment landed on the same entry.
        assert!(text.contains("glm-4.6"), "missing model name: {text}");
    }

}

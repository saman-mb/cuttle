use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use serde_yaml_ng::Value as YamlValue;
use reqwest::Client;
use serde_json::json;
use std::fs;
use std::net::TcpListener as StdTcpListener;
use std::path::Path;
use reqwest::StatusCode;
use std::time::{Duration, Instant};

use crate::cluster_edit::{self, EditLock};
use crate::controller::adapters::{adapter_for, ensure_v1, strip_v1};
use crate::proc;
use crate::schema::{load_and_validate, validate_site, Site};

use super::hub::build_http_client;
use super::plan::detect_existing_llama_server;
use super::types::*;

// ---------------------------------------------------------------------------
// Auto-place, apply, load & verify
// ---------------------------------------------------------------------------

fn collect_used_ports(site: &Site) -> std::collections::HashSet<u16> {
    let mut ports = std::collections::HashSet::new();
    if let Some(hosts) = site.hosts_map() {
        for hval in hosts.values() {
            let Some(backends) = hval
                .as_mapping()
                .and_then(|h| h.get(YamlValue::from("backend")))
                .and_then(|v| v.as_mapping())
            else {
                continue;
            };
            for bval in backends.values() {
                let Some(bm) = bval.as_mapping() else {
                    continue;
                };
                if let Some(p) = bm.get(YamlValue::from("port")).and_then(|v| v.as_u64()) {
                    ports.insert(p as u16);
                }
                for key in ["control_url", "gateway_url"] {
                    if let Some(url) = bm.get(YamlValue::from(key)).and_then(|v| v.as_str()) {
                        if let Some(p) = parse_url_port(url) {
                            ports.insert(p);
                        }
                    }
                }
            }
        }
    }
    ports
}

fn parse_url_port(url: &str) -> Option<u16> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    let port_str = authority.rsplit_once(':')?.1;
    port_str.parse::<u16>().ok()
}

fn pick_free_local_port(site: &Site) -> u16 {
    let used = collect_used_ports(site);
    for port in 8081..=8098u16 {
        if used.contains(&port) {
            continue;
        }
        if StdTcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    if let Ok(listener) = StdTcpListener::bind(("127.0.0.1", 0)) {
        if let Ok(addr) = listener.local_addr() {
            return addr.port();
        }
    }
    8081
}

fn build_supervised_llama_cmd(bin: &Path) -> String {
    let raw = bin.to_string_lossy();
    let quoted = shlex::try_quote(&raw)
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| raw.into_owned());
    format!("{quoted} --model {{model_id}} --alias {{model_id}} --port {{port}}")
}

/// Write host backend (if missing on a local host), model placement, and optional tier
/// to `cluster.yaml` via `cluster_edit` (`validate -> backup -> write`), render configs,
/// and reload controller/router if reachable.
pub async fn place_and_apply(
    cfg: &HubConfig,
    plan: &InstallPlan,
    download: &DownloadOutcome,
    cluster_path: &Path,
    opts: &ApplyOptions,
) -> Result<PlacementOutcome> {
    place_with_tiers(cfg, plan, download, cluster_path, opts, &[]).await
}

pub(super) async fn place_with_tiers(
    cfg: &HubConfig,
    plan: &InstallPlan,
    download: &DownloadOutcome,
    cluster_path: &Path,
    opts: &ApplyOptions,
    extra_tiers: &[String],
) -> Result<PlacementOutcome> {
    fs::create_dir_all(cluster_edit::parent(cluster_path))?;
    let lock = EditLock::acquire(cluster_path)?;
    let site = if cluster_path.try_exists()? {
        load_and_validate(cluster_path)?
    } else {
        starter_site(cfg, plan, cluster_path, opts)?
    };
    let mut raw = site.raw.clone();
    let mut host_backend_added = false;

    if site
        .host_backend(&plan.target_host, &plan.backend_key)
        .is_none()
    {
        let hmap = site
            .hosts_map()
            .and_then(|h| h.get(YamlValue::from(plan.target_host.as_str())))
            .and_then(|v| v.as_mapping())
            .ok_or_else(|| {
                anyhow!(
                    "unknown host '{}' in {}",
                    plan.target_host,
                    cluster_path.display()
                )
            })?;
        let os = hmap
            .get(YamlValue::from("os"))
            .and_then(|v| v.as_str())
            .unwrap_or(std::env::consts::OS);
        let host_mem = hmap
            .get(YamlValue::from("memory_gb"))
            .and_then(|v| v.as_f64())
            .unwrap_or(32.0);
        let ceiling_gb = hmap
            .get(YamlValue::from("ceiling_gb"))
            .and_then(|v| v.as_f64());

        if plan.engine == TargetEngine::LlamaCpp && plan.target_host_is_local {
            let bin = opts
                .engine_binary
                .clone()
                .or_else(|| detect_existing_llama_server(cfg, Some(&site), &plan.target_host))
                .ok_or_else(|| anyhow!("llama-server binary not found locally"))?;
            let port = opts
                .supervised_port
                .unwrap_or_else(|| pick_free_local_port(&site));
            let cmd = build_supervised_llama_cmd(&bin);
            let url = format!("http://127.0.0.1:{port}");
            cluster_edit::add_host_to_value(
                &mut raw,
                &plan.target_host,
                os,
                host_mem,
                ceiling_gb,
                &plan.backend_key,
                &url,
                None,
                None,
                Some("supervised"),
                Some(&cmd),
                Some(port as u64),
                Some("/v1/models"),
            )?;
            host_backend_added = true;
        } else if plan.engine == TargetEngine::Ollama && plan.target_host_is_local {
            cluster_edit::add_host_to_value(
                &mut raw,
                &plan.target_host,
                os,
                host_mem,
                ceiling_gb,
                "ollama",
                &cfg.ollama_api_base,
                None,
                None,
                None,
                None,
                None,
                None,
            )?;
            host_backend_added = true;
        } else {
            bail!(
                "host '{}' has no backend '{}' — add it first with `cuttle host add`",
                plan.target_host,
                plan.backend_key
            );
        }
    }

    let real_memory_gb = if download.actual_memory_gb > 0.0 {
        download.actual_memory_gb
    } else {
        plan.estimated_memory_gb
    }
    .max(0.1);
    let real_context = if download.actual_context > 0 {
        download.actual_context
    } else {
        plan.context
    };

    let (placement_model_id, model_file) = match plan.engine {
        TargetEngine::LlamaCpp => {
            let p = download.dest_path.to_string_lossy().into_owned();
            (p.clone(), Some(p))
        }
        TargetEngine::LlamaSwap => (
            plan.model_name.clone(),
            Some(download.dest_path.to_string_lossy().into_owned()),
        ),
        TargetEngine::Ollama => (plan.model_id.clone(), None),
        TargetEngine::Omlx | TargetEngine::LmStudio | TargetEngine::Vllm | TargetEngine::Mtplx => (
            plan.model_id.clone(),
            Some(download.dest_path.to_string_lossy().into_owned()),
        ),
    };

    let model_file_note = cluster_edit::add_model_to_value(
        &mut raw,
        &plan.model_name,
        &plan.target_host,
        &plan.backend_key,
        &placement_model_id,
        Some(real_memory_gb),
        Some(real_context),
        model_file.as_deref(),
        plan.is_embedding,
        plan.quant.as_deref(),
    )?;

    let mut tier_added = None;
    if !plan.is_embedding {
        // Older starter clusters used one synthetic placement to seed the normal tier.
        let placeholder = plan.model_name != "replace-me"
            && matches!(site.placements("replace-me").as_slice(),
                [p] if p.get("model_id").and_then(YamlValue::as_str) == Some("replace-me"));
        if let Some(tier) = plan.tier.as_deref().or(placeholder.then_some("normal")) {
            let already_member = site
                .get("routing")
                .and_then(|r| r.get("tiers")?.get(tier)?.as_sequence())
                .is_some_and(|members| members.iter().any(|m| m.as_str() == Some(&plan.model_name)));
            if !already_member {
                cluster_edit::set_tier_on_value(&mut raw, tier, &plan.model_name, true)?;
                tier_added = Some(tier.to_string());
            }
        }
        if placeholder {
            cluster_edit::remove_model_from_value(&mut raw, "replace-me")?;
        }
    }

    for tier in extra_tiers {
        cluster_edit::set_tier_on_value(&mut raw, tier, &plan.model_name, true)?;
    }
    let candidate = cluster_edit::checked_site(cluster_path, &raw, true)?;
    let text = if cluster_path.try_exists()? {
        cluster_edit::edited_text(&fs::read_to_string(cluster_path)?, &raw)?
    } else {
        serde_yaml_ng::to_string(&raw)?
    };
    let commit = || cluster_edit::write_locked(cluster_path, &text, false);
    let (backup, published) = if opts.render {
        let out = opts.rendered_dir.clone().unwrap_or_else(|| crate::apply::rendered_dir(cluster_path));
        let (backup, published) = crate::apply::publish(&candidate, &out, commit)?;
        (backup, Some(published))
    } else {
        (commit()?, None)
    };
    drop(lock);

    let change = cluster_edit::Change {
        path: cluster_path.to_owned(),
        summary: format!("model {} → {}/{}:{placement_model_id}", plan.model_name, plan.target_host, plan.backend_key),
        backup,
        model_file_note,
    };
    let (activation, rendered_files) = if let Some(published) = published {
        let report = published.activate(
            &site, opts.controller_url.as_deref(), opts.router_url.as_deref(),
        ).await.context("placement saved, activation failed. Run cuttle apply")?;
        (Some(report), published.files)
    } else {
        (None, Vec::new())
    };
    let controller_reloaded = activation.as_ref().is_some_and(|r| r.controller_reloaded);
    let router_reloaded = activation.as_ref().is_some_and(|r| r.router_reloaded);
    Ok(PlacementOutcome {
        activation,
        change,
        host_backend_added,
        tier_added,
        rendered_files,
        controller_reloaded,
        router_reloaded,
        placement_model_id,
        memory_gb: real_memory_gb,
        context: real_context,
    })
}

/// Initialize a minimal valid `cluster.yaml` when starting from zero (`cuttle model get`
/// with no existing `cluster.yaml`).
pub fn init_minimal_cluster_for_plan(
    cfg: &HubConfig,
    plan: &InstallPlan,
    cluster_path: &Path,
    opts: &ApplyOptions,
) -> Result<()> {
    if cluster_path.exists() {
        return Ok(());
    }
    if let Some(parent) = cluster_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let site = starter_site(cfg, plan, cluster_path, opts)?;
    cluster_edit::apply_yaml_value(cluster_path, site.raw, "initialise cluster")?;
    Ok(())
}

fn starter_site(
    cfg: &HubConfig,
    plan: &InstallPlan,
    cluster_path: &Path,
    opts: &ApplyOptions,
) -> Result<Site> {
    let os = crate::probe::detect_os();
    let chip = crate::probe::detect_chip();
    let detected = plan.host_memory_gb.unwrap_or_else(crate::probe::detect_memory_gb);
    let mem = if detected > 0.0 { detected } else { 16.0 };

    let (backend_entry, port_used) = match plan.engine {
        TargetEngine::LlamaCpp => {
            let bin = opts
                .engine_binary
                .clone()
                .or_else(|| detect_existing_llama_server(cfg, None, &plan.target_host))
                .ok_or_else(|| anyhow!("llama-server binary not found locally"))?;
            let port = opts.supervised_port.unwrap_or(8081);
            let cmd = build_supervised_llama_cmd(&bin);
            (
                json!({
                    "kind": "supervised",
                    "gateway_url": format!("http://127.0.0.1:{port}/v1"),
                    "control_url": format!("http://127.0.0.1:{port}"),
                    "command": cmd,
                    "port": port,
                    "readiness_path": "/v1/models",
                }),
                port,
            )
        }
        TargetEngine::Ollama => (
            json!({
                "gateway_url": format!("{}/v1", strip_v1(&cfg.ollama_api_base)),
                "control_url": strip_v1(&cfg.ollama_api_base),
            }),
            11434,
        ),
        TargetEngine::Omlx => (
            json!({
                "gateway_url": "http://127.0.0.1:8000/v1",
                "control_url": "http://127.0.0.1:8000",
            }),
            8000,
        ),
        TargetEngine::LlamaSwap => (
            json!({
                "gateway_url": "http://127.0.0.1:8080/v1",
                "control_url": "http://127.0.0.1:8080",
                "launcher": "llama-server",
            }),
            8080,
        ),
        TargetEngine::LmStudio => (
            json!({
                "gateway_url": "http://127.0.0.1:1234/v1",
                "control_url": "http://127.0.0.1:1234",
            }),
            1234,
        ),
        TargetEngine::Vllm => (
            json!({
                "gateway_url": "http://127.0.0.1:8000/v1",
                "control_url": "http://127.0.0.1:8000",
            }),
            8000,
        ),
        TargetEngine::Mtplx => (
            json!({
                "gateway_url": "http://127.0.0.1:8004/v1",
                "control_url": "http://127.0.0.1:8004",
            }),
            8004,
        ),
    };
    let _ = port_used;

    let tier_key = plan.tier.as_deref().unwrap_or("normal");
    let tiers_json = if plan.is_embedding {
        json!({ "trivial": [], "normal": [], "heavy": [] })
    } else {
        json!({ tier_key: [plan.model_name] })
    };

    let (placement_model_id, model_file) = match plan.engine {
        TargetEngine::LlamaCpp => {
            let p = plan.dest_path.to_string_lossy().into_owned();
            (p.clone(), Some(p))
        }
        TargetEngine::LlamaSwap => (
            plan.model_name.clone(),
            Some(plan.dest_path.to_string_lossy().into_owned()),
        ),
        _ => (plan.model_id.clone(), None),
    };

    let mut placement_json = json!({
        "host": plan.target_host,
        "backend": plan.backend_key,
        "model_id": placement_model_id,
        "context": plan.context,
    });
    if let Some(mf) = model_file {
        placement_json["model_file"] = json!(mf);
    }

    let mut doc = json!({
        "version": 2,
        "name": "my-cluster",
        "hosts": {
            &plan.target_host: {
                "os": os,
                "chip": chip,
                "memory_gb": mem,
                "backend": {
                    &plan.backend_key: backend_entry,
                }
            }
        },
        "models": {
            &plan.model_name: {
                "memory_gb": plan.estimated_memory_gb,
                "embedding": plan.is_embedding,
                "placements": [placement_json],
            }
        },
        "routing": {
            "tiers": tiers_json,
            "fallbacks": {},
            "policy": {
                "idle_minutes": 15,
                "headroom_gb": crate::fit::starter_headroom_gb(plan.host_ceiling_gb.unwrap_or(mem)),
                "default_tier": "normal",
                "wait_ms": { "default": 5000, "trivial": 2000, "normal": 6000 },
            }
        }
    });

    crate::fit::enrich_local_hardware(&mut doc["hosts"][&plan.target_host]);
    let yaml_val: YamlValue = serde_json::from_value(doc)?;
    let site = Site::from_value(cluster_path, yaml_val.clone())?;
    let errs = validate_site(&site);
    if !errs.is_empty() {
        bail!("generated starter cluster is invalid: {}", errs.join("; "));
    }
    Ok(site)
}

/// Trigger model loading (via controller `/ensure` or backend adapter/supervised spawn)
/// and verify a minimal OpenAI-compatible completion (or embeddings request).
pub async fn load_and_verify(
    client: &Client,
    plan: &InstallPlan,
    placement: &PlacementOutcome,
    site: &Site,
    opts: &ApplyOptions,
) -> Result<VerifyOutcome> {
    let backend = site
        .host_backend(&plan.target_host, &plan.backend_key)
        .ok_or_else(|| {
            anyhow!(
                "placement backend {}/{} missing after apply",
                plan.target_host,
                plan.backend_key
            )
        })?;
    let gateway_url = backend
        .get(YamlValue::from("gateway_url"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("backend missing gateway_url"))?;
    let control_url = backend
        .get(YamlValue::from("control_url"))
        .and_then(|v| v.as_str())
        .unwrap_or(gateway_url);
    let api_key = backend
        .get(YamlValue::from("api_key"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let is_supervised =
        backend.get(YamlValue::from("kind")).and_then(|v| v.as_str()) == Some("supervised");

    let mut loaded = false;

    // 1. Trigger load via controller if reachable, otherwise directly via backend.
    if let Some(ctl_url) = &opts.controller_url {
        let ctl_base = ctl_url.trim_end_matches('/');
        let ensure_url = format!(
            "{ctl_base}/ensure?model={}&wait_ms={}",
            urlencoding::encode(&plan.model_name),
            opts.load_wait_ms
        );
        let resp = crate::credentials::controller(client.post(&ensure_url), Some(&site.path))
            .timeout(Duration::from_millis(opts.load_wait_ms.saturating_add(10_000)))
            .send()
            .await
            .with_context(|| format!("calling controller {ensure_url}"))?;
        let mut status = resp.status();
        let mut body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));

        let deadline = Instant::now() + Duration::from_millis(opts.load_wait_ms);
        while status == StatusCode::ACCEPTED && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let poll = crate::credentials::controller(client.post(&ensure_url), Some(&site.path))
                .timeout(Duration::from_secs(15))
                .send()
                .await;
            if let Ok(r) = poll {
                status = r.status();
                body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
            }
        }
        if !status.is_success() {
            let detail = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("load failed");
            return Ok(VerifyOutcome {
                loaded: false,
                completion_ok: false,
                endpoint: ensure_url,
                latency_ms: 0,
                response_preview: None,
                error: Some(format!("controller returned HTTP {}: {detail}", status.as_u16())),
            });
        }
        loaded = true;
    } else if is_supervised {
        let sup = adapter_for("supervised");
        let matches_target = |list: &[String]| {
            let fname = Path::new(&placement.placement_model_id)
                .file_name()
                .and_then(|n| n.to_str());
            list.iter()
                .any(|id| id == &placement.placement_model_id || fname == Some(id.as_str()))
        };
        let already_up = sup
            .available(client, control_url)
            .await
            .is_ok_and(|list| matches_target(&list));
        if already_up {
            loaded = true;
        } else if opts.start_supervised_if_no_controller {
            let cmd_tpl = backend
                .get(YamlValue::from("command"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("supervised backend missing command"))?;
            let port = backend
                .get(YamlValue::from("port"))
                .and_then(|v| v.as_u64())
                .unwrap_or(8081);
            let expanded = cmd_tpl
                .replace("{model_id}", &placement.placement_model_id)
                .replace("{port}", &port.to_string());
            let argv = shlex::split(&expanded)
                .ok_or_else(|| anyhow!("invalid supervised command: {expanded}"))?;
            let proc_name = format!("{}-{}", plan.target_host, plan.backend_key);
            proc::spawn(&proc_name, &argv, None)?;

            let deadline = Instant::now() + Duration::from_millis(opts.load_wait_ms.max(3000));
            while Instant::now() < deadline {
                if sup
                    .available(client, control_url)
                    .await
                    .is_ok_and(|list| matches_target(&list))
                {
                    proc::refresh_meta(&proc_name);
                    loaded = true;
                    break;
                }
                if !proc::running(&proc_name) {
                    let tail = proc::log_tail(&proc_name, 400);
                    return Ok(VerifyOutcome {
                        loaded: false,
                        completion_ok: false,
                        endpoint: control_url.to_string(),
                        latency_ms: 0,
                        response_preview: None,
                        error: Some(format!("supervised engine exited during startup: {tail}")),
                    });
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if !loaded {
                return Ok(VerifyOutcome {
                    loaded: false,
                    completion_ok: false,
                    endpoint: control_url.to_string(),
                    latency_ms: 0,
                    response_preview: None,
                    error: Some("supervised engine did not become ready before timeout".into()),
                });
            }
        }
    } else {
        let adapter = adapter_for(&plan.backend_key);
        if adapter.capabilities().supports_ensure {
            if let Err(e) = adapter
                .load(client, control_url, &placement.placement_model_id)
                .await
            {
                return Ok(VerifyOutcome {
                    loaded: false,
                    completion_ok: false,
                    endpoint: control_url.to_string(),
                    latency_ms: 0,
                    response_preview: None,
                    error: Some(format!("backend load failed: {e}")),
                });
            }
            loaded = true;
        } else {
            loaded = adapter
                .available(client, control_url)
                .await
                .is_ok_and(|list| list.iter().any(|id| id == &placement.placement_model_id));
        }
    }

    verify_inference(
        client,
        gateway_url,
        api_key,
        &placement.placement_model_id,
        plan.is_embedding,
        loaded,
    )
    .await
}

/// The worker uses the same inference probe before the coordinator commits a placement.
pub(crate) async fn verify_inference(
    client: &Client,
    gateway_url: &str,
    api_key: Option<&str>,
    model_id: &str,
    is_embedding: bool,
    loaded: bool,
) -> Result<VerifyOutcome> {
    let v1_base = ensure_v1(gateway_url);
    let (endpoint, payload) = if is_embedding {
        (
            format!("{v1_base}/embeddings"),
            json!({
                "model": model_id,
                "input": "ok",
            }),
        )
    } else {
        (
            format!("{v1_base}/chat/completions"),
            json!({
                "model": model_id,
                "messages": [{ "role": "user", "content": "Reply with OK." }],
                "max_tokens": 8,
                "temperature": 0,
                "stream": false,
            }),
        )
    };

    let started = Instant::now();
    let mut req = client
        .post(&endpoint)
        .timeout(Duration::from_secs(60))
        .json(&payload);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let latency_ms = started.elapsed().as_millis() as u64;
            let body_text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Ok(VerifyOutcome {
                    loaded,
                    completion_ok: false,
                    endpoint,
                    latency_ms,
                    response_preview: None,
                    error: Some(format!(
                        "completion probe returned HTTP {}: {}",
                        status.as_u16(),
                        body_text.chars().take(200).collect::<String>()
                    )),
                });
            }
            let json_body: Value = match serde_json::from_str(&body_text) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(VerifyOutcome {
                        loaded,
                        completion_ok: false,
                        endpoint,
                        latency_ms,
                        response_preview: None,
                        error: Some(format!("invalid JSON from completion probe: {e}")),
                    });
                }
            };
            let preview = probe_preview(&json_body, is_embedding);
            let ok = preview.is_some();
            Ok(VerifyOutcome {
                loaded: loaded || ok,
                completion_ok: ok,
                endpoint,
                latency_ms,
                response_preview: preview,
                error: (!ok).then(|| if is_embedding {
                    "probe returned no valid non-empty embedding vector".to_owned()
                } else {
                    "probe returned no usable chat text".to_owned()
                }),
            })
        }
        Err(err) => Ok(VerifyOutcome {
            loaded,
            completion_ok: false,
            endpoint,
            latency_ms: started.elapsed().as_millis() as u64,
            response_preview: None,
            error: Some(err.to_string()),
        }),
    }
}

/// Require a usable result for the single smoke input, even on HTTP 200.
pub(crate) fn probe_preview(body: &Value, embedding: bool) -> Option<String> {
    if embedding {
        let vector = body.pointer("/data/0/embedding")?.as_array()?;
        (!vector.is_empty() && vector.iter().all(|n| n.as_f64().is_some_and(f64::is_finite)))
            .then(|| format!("embedding ({} dimensions)", vector.len()))
    } else {
        let text = body.pointer("/choices/0/message/content")?.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

/// Build an HTTP client tuned for Hugging Face / Ollama / backend requests in `model_get`.
pub fn hub_http_client(cfg: &HubConfig) -> Result<Client> {
    build_http_client(&cfg.hf_api_base)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_checks_require_usable_text_or_a_numeric_vector() {
        for body in [json!({"choices":[{}]}), json!({"choices":[{"message":{"content":" "}}]}),
            json!({"choices":[{"text":"legacy"}]})] {
            assert_eq!(probe_preview(&body, false), None);
        }
        assert_eq!(probe_preview(&json!({"choices":[{"message":{"content":" OK "}}]}), false).as_deref(), Some("OK"));
        for vector in [json!([]), json!(null), json!(["1"]), json!([1, null])] {
            assert_eq!(probe_preview(&json!({"data":[{"embedding":vector}]}), true), None);
        }
        assert!(probe_preview(&json!({"data":[{"embedding":[0, -0.25, 1]}]}), true).is_some());
    }
}

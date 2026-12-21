use serde_yaml_ng::Value as YamlValue;
use std::fs;
use std::time::Duration;

use crate::model_families::{classify_family, family_defaults, Family};
use crate::schema::{MasterKeySource, ResolvedMasterKey, Site};

/// One doctor check result. `fix` (remedy) and `consequence` (what breaks)
/// are optional: absent is honest when no remedy or consequence is known.
/// Serialize skips them when None, so the JSON schema only carries the
/// fields a row actually has (issue #86).
#[derive(Debug, Clone, serde::Serialize)]
pub struct DoctorRow {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consequence: Option<String>,
}

impl DoctorRow {
    /// Row with no remedy and no consequence — the common case.
    pub fn new(name: impl Into<String>, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok,
            detail: detail.into(),
            fix: None,
            consequence: None,
        }
    }
}

async fn check_status(
    request: reqwest::RequestBuilder,
) -> (bool, String) {
    match request.timeout(Duration::from_secs(2)).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.map(|b| b.len()).unwrap_or(0);
            if (200..400).contains(&status) {
                (true, format!("HTTP {status} ({bytes} bytes)"))
            } else {
                (false, format!("HTTP {status} ({bytes} bytes)"))
            }
        }
        Err(e) => (false, e.to_string()),
    }
}

/// A gateway key still living in cluster.yaml is a migration notice, not a
/// failure: an ok row naming the two better sources (issue #22).
fn master_key_row(resolved: Option<&ResolvedMasterKey>) -> Option<DoctorRow> {
    let resolved = resolved?;
    (resolved.source == MasterKeySource::ClusterYaml).then(|| {
        DoctorRow::new(
            "master key source",
            true,
            "gateway key still in cluster.yaml; prefer CUTTLE_MASTER_KEY env or ~/.cuttle/master.key (`cuttle key rotate`)",
        )
    })
}

fn candidates(url: &str) -> Vec<String> {
    let mut out = vec![url.to_string()];
    let replaced = url.replace("host.docker.internal", "127.0.0.1");
    if replaced != url {
        out.push(replaced);
    }
    out
}

pub async fn run_doctor(site: &Site) -> (Vec<DoctorRow>, bool) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("doctor client");

    let gateway = site.gateway_map();
    let port = gateway
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_u64())
        .unwrap_or(4000);
    // Env → ~/.cuttle/master.key → legacy gateway.master_key (issue #22).
    let resolved_key = crate::schema::resolve_master_key(Some(&site.path)).ok();
    let key = resolved_key
        .as_ref()
        .map(|r| r.key.clone())
        .unwrap_or_else(|| "sk-local-gateway".to_string());

    let mut rows = Vec::new();
    if let Some(row) = master_key_row(resolved_key.as_ref()) {
        rows.push(row);
    }
    let mut ok = false;
    let mut detail = String::new();
    for url in candidates(&format!("http://127.0.0.1:{port}/v1/models")) {
        let (s, d) = check_status(crate::credentials::router(client.get(&url).bearer_auth(&key), site)).await;
        ok = s;
        detail = d;
        if ok {
            break;
        }
    }
    rows.push(DoctorRow::new(format!("gateway :{port}"), ok, detail));

    // Issue #89: a deployment whose slots litellm reports fully held with
    // zero in-flight must not hide behind a green gateway. Router
    // unreachable → no row at all; the `gateway :{port}` row above already
    // reports the outage (same semantics as the served-context rows).
    if let Some(wedged) = crate::status::fetch_wedged_deployments(&client, port as u16, Some(site)).await {
        rows.push(wedged_row(&wedged));
    }

    // Issue #119: collect llama-swap probes during the walk, then read them
    // all concurrently after the loop (see llama_swap_drift_rows_all).
    #[allow(clippy::type_complexity)]
    let mut llama_swap_probes: Vec<(String, String, Vec<(String, Option<u64>)>)> = Vec::new();
    let mut reachable = Vec::new();

    if let Some(hosts) = site.hosts_map() {
        for (h_key, h_val) in hosts {
            let Some(host) = h_key.as_str() else { continue };
            let Some(backends) = h_val
                .as_mapping()
                .and_then(|m| m.get(YamlValue::from("backend")))
                .and_then(|v| v.as_mapping())
            else {
                continue;
            };
            for (b_key, b_val) in backends {
                let Some(backend) = b_key.as_str() else { continue };
                let Some(params) = b_val.as_mapping() else {
                    continue;
                };
                let url = params
                    .get(YamlValue::from("control_url"))
                    .or_else(|| params.get(YamlValue::from("gateway_url")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let suffix = match backend {
                    "omlx" => "/admin/api/models",
                    "llama_swap" => "/running",
                    _ => "/v1/models",
                };

                let mut b_ok = false;
                let mut b_detail = String::new();
                for base in candidates(url.trim_end_matches('/')) {
                    let (s, d) = check_status(client.get(format!("{base}{suffix}"))).await;
                    b_ok = s;
                    b_detail = d;
                    if b_ok {
                        if let Ok(target) = crate::netcheck::parse_target(&base, None, Some(format!("{host}/{backend}"))) {
                            reachable.push(target);
                        }
                        break;
                    }
                }
                let is_sup = params.get(YamlValue::from("kind")).and_then(|v| v.as_str())
                    == Some("supervised");
                if !b_ok && is_sup {
                    rows.push(DoctorRow::new(
                        format!("{host}/{backend}"),
                        true,
                        "supervised, starts on demand",
                    ));
                    continue;
                }
                rows.push(DoctorRow::new(format!("{host}/{backend}"), b_ok, b_detail));
                if b_ok && supports_context_check(backend) {
                    rows.extend(served_context_rows(&client, site, host, backend, url).await);
                }
                // Issue #109: warn when the live llama-swap config (owned by
                // the backend service, #34 decision) drifts from cluster.yaml. Read-only.
                // Issue #119: resolve expectations here; the SSH read runs in
                // the concurrent fan-out after the walk.
                if backend == "llama_swap" {
                    if let Some((path, expectations)) =
                        llama_swap_expectations(site, host, params)
                    {
                        llama_swap_probes.push((host.to_string(), path, expectations));
                    }
                }
            }
        }
    }

    for mismatch in crate::netcheck::controller_mismatches(site, &reachable).await {
        let mut row = DoctorRow::new(mismatch.label, false, mismatch.detail);
        row.fix = mismatch.fix;
        row.consequence = Some("The controller cannot offer this backend to workers.".into());
        rows.push(row);
    }
    rows.extend(llama_swap_drift_rows_all(&llama_swap_probes, ssh_read_file).await);
    rows.extend(endpoint_rows(site, &client).await);
    for c in crate::cache_guard::enforce_engine_cache_caps(site, false).await {
        rows.push(DoctorRow::new(c.name, c.ok, c.detail));
    }
    rows.extend(fit_guard_and_audit_rows(site));
    rows.extend(untracked_child_rows(site));
    rows.extend(autostart_rows(site, &engine_autostart_installed));
    // #104: report worker vs coordinator version drift for every enrolled agent.
    rows.extend(
        version_drift_rows(crate::nodes::fetch_agent_fingerprint).await,
    );

    let all_ok = rows.iter().all(|r| r.ok);
    (rows, all_ok)
}

/// Report per-host bandwidth verification (enforcing the fallback gate),
/// pre-flight memory + KV-cache + warm-standby capacity guards, and
/// `audit_fleet` upgrade suggestions.
fn fit_guard_and_audit_rows(site: &Site) -> Vec<DoctorRow> {
    let mut out = Vec::new();
    let hosts = crate::fit::cluster_hosts_from_site(site);
    for host in &hosts {
        let bw = crate::fit::resolve_host_bandwidth(host);
        out.push(DoctorRow::new(
            format!("{} bandwidth", host.name),
            bw.verified && !bw.is_fallback,
            bw.summary(),
        ));
    }

    if !hosts.is_empty() {
        let preflight = crate::fit::preflight_check_site(site, None);
        if preflight.errors.is_empty() {
            let detail = if preflight.warnings.is_empty() {
                format!(
                    "{} placement(s) fit host memory + KV-cache ceilings",
                    preflight.placements.len()
                )
            } else {
                preflight.warnings.join("; ")
            };
            out.push(DoctorRow::new("preflight memory/KV", true, detail));
        } else {
            for err in &preflight.errors {
                out.push(DoctorRow::new("preflight memory/KV", false, err.clone()));
            }
        }
        for sb in &preflight.standby_budgets {
            if sb.ok {
                out.push(DoctorRow::new(
                    format!("{} warm-standby", sb.host),
                    true,
                    sb.reason.clone(),
                ));
            }
        }

        let audit = crate::fit::audit_fleet(site);
        for skip in &audit.skipped_hosts {
            if skip.is_fallback_bandwidth {
                out.push(DoctorRow::new(
                    format!("{} fleet audit", skip.host),
                    true,
                    format!("skipped (fallback bandwidth): {}", skip.reason),
                ));
            }
        }
        for s in &audit.suggestions {
            out.push(DoctorRow::new(
                format!("{}/{} upgrade", s.host, s.current_model),
                true,
                format!(
                    "consider {} ({}) — {}",
                    s.candidate_name, s.candidate_params, s.reason
                ),
            ));
        }
    }

    out
}

async fn endpoint_rows(site: &Site, client: &reqwest::Client) -> Vec<DoctorRow> {
    let mut out = Vec::new();

    let rendered = site
        .path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("rendered")
        .join("litellm.yaml");
    match fs::read_to_string(&rendered) {
        Ok(text) => match serde_yaml_ng::from_str::<YamlValue>(&text) {
            Ok(doc) => {
                let offenders: Vec<String> = doc
                    .get("model_list")
                    .and_then(|v| v.as_sequence())
                    .map(|list| {
                        list.iter()
                            .filter_map(|e| {
                                let base = e
                                    .get("litellm_params")
                                    .and_then(|p| p.get("api_base"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                (!crate::render::host_is_local(base))
                                    .then(|| base.to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(DoctorRow::new(
                    "local rendered",
                    offenders.is_empty(),
                    if offenders.is_empty() {
                        "only local endpoints endpoints in rendered config".to_string()
                    } else {
                        format!("off-box api_base: {}", offenders.join(", "))
                    },
                ));
            }
            Err(e) => out.push(DoctorRow::new(
                "local rendered",
                false,
                format!("cannot parse {}: {e}", rendered.display()),
            )),
        },
        Err(_) => out.push(DoctorRow::new(
            "local rendered",
            false,
            format!(
                "{} missing — run `cuttle apply` to render",
                rendered.display()
            ),
        )),
    }

    let decisioning = site
        .get("decisioning")
        .and_then(|v| v.as_mapping())
        .and_then(|d| d.get(YamlValue::from("base_url")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    out.push(DoctorRow::new(
        "local decisioning",
        true,
        if decisioning.is_empty() || crate::render::host_is_local(decisioning) {
            "local"
        } else {
            "off-box — the router degrades to the heuristic"
        },
    ));

    let _ = client;
    out
}

/// Issue #89: one row for the router `/telemetry` wedged list — deployments
/// with all slots stuck and 0 in flight. A live router reporting nothing
/// wedged proves it with an explicit OK row rather than silence.
fn wedged_row(wedged: &[String]) -> DoctorRow {
    if wedged.is_empty() {
        return DoctorRow::new(
            "gateway wedged",
            true,
            "no deployments with all slots stuck",
        );
    }
    DoctorRow {
        consequence: Some("requests to that placement fail and silently fall back".into()),
        ..DoctorRow::new(
            "gateway wedged",
            false,
            format!(
                "{} deployment(s) have all slots stuck, 0 in flight: {}",
                wedged.len(),
                wedged.join(", ")
            ),
        )
    }
}

/// Backends whose listing endpoint reports (or can reveal) the context the
/// engine actually serves. Other backends get no context comparison.
fn supports_context_check(backend: &str) -> bool {
    matches!(backend, "omlx" | "llama_swap" | "llama_cpp" | "mtplx")
}

/// Keys engines report the served context window under, in preference order
/// (oMLX `/admin/api/models`, llama-swap `/running`, llama.cpp `/props`,
/// LM Studio `/v1/models`). Mirrors the raw-field chain in the author TUI.
const SERVED_CONTEXT_KEYS: [&str; 7] = [
    "max_context_window",
    "max_context_length",
    "loaded_context_length",
    "context_length",
    "n_ctx",
    "num_ctx",
    "max_position_embeddings",
];

/// Context figure from one engine listing entry: a known context field, or
/// (llama-swap) a per-slot estimate from launch flags if live slot sizes
/// were unavailable, or (llama.cpp `/props`) the server's
/// default generation settings.
fn observed_context(entry: &serde_json::Value) -> Option<u64> {
    served_context_from(entry)
        .or_else(|| {
            entry
                .get("cmd")
                .and_then(|v| v.as_str())
                .and_then(context_from_cmdline)
        })
        .or_else(|| {
            entry
                .get("default_generation_settings")
                .and_then(|d| d.get("n_ctx"))
                .and_then(|v| v.as_u64())
        })
}

fn served_context_from(entry: &serde_json::Value) -> Option<u64> {
    SERVED_CONTEXT_KEYS
        .iter()
        .filter_map(|k| entry.get(*k).and_then(|v| v.as_u64()))
        .next()
        .or_else(|| entry.get("settings").and_then(served_context_from))
        .or_else(|| entry.get("model_context_length").and_then(|v| v.as_u64()))
}

/// An explicit context is shared by the configured parallel slots. Compare
/// the last flags with the per-request declaration. Auto sizing needs a live probe.
fn context_from_cmdline(cmd: &str) -> Option<u64> {
    let mut tokens = cmd.split_whitespace();
    let mut total = None;
    let mut parallel = Some(1_u64);
    while let Some(token) = tokens.next() {
        let (flag, inline) = token.split_once('=').map_or((token, None), |(k, v)| (k, Some(v)));
        let field = match flag {
            "-c" | "--ctx-size" => &mut total,
            "-np" | "--parallel" => &mut parallel,
            _ => continue,
        };
        *field = inline.or_else(|| tokens.next()).and_then(|v| v.parse::<u64>().ok());
    }
    total?.checked_div(parallel?).filter(|n| *n > 0)
}

/// Listing entries key models as `id` (oMLX, LM Studio) or `model`
/// (llama-swap).
fn entry_matches_model(entry: &serde_json::Value, model_id: &str) -> bool {
    ["id", "model"]
        .iter()
        .any(|k| entry.get(*k).and_then(|v| v.as_str()) == Some(model_id))
}

/// Lowercase display name for a `Family` variant, used in the served-context
/// row's source label (issue #74).
fn family_name(family: Family) -> &'static str {
    match family {
        Family::Qwen => "qwen",
        Family::Glm => "glm",
        Family::Inkling => "inkling",
        Family::Muse => "muse",
        Family::Bonsai => "bonsai",
        Family::Deepseek => "deepseek",
        Family::Llama => "llama",
        Family::Nemotron => "nemotron",
        Family::Gemma => "gemma",
        Family::Kimi => "kimi",
        Family::Grok => "grok",
        Family::Minimax => "minimax",
        Family::Iceman => "iceman",
        Family::Unknown => "unknown",
    }
}

/// Issue #90: compare a placement's declared `context` with what the engine
/// actually serves. oMLX defaults to a 32k window and llama-swap can launch
/// llama-server with a smaller `-c` than declared, so a declared large-context
/// model can silently be served smaller and reject real prompts. Issue #74:
/// when the placement declares no `context`, the family default for the model
/// id is the reference and the row names that source; a model whose family
/// makes no claim reports it cannot verify. Three states: loaded with a
/// figure → compare; loaded but silent → FAIL (cannot verify); not loaded at
/// all (`loaded == false`) → OK, nothing to verify. An unreachable endpoint
/// produces no rows at all, as before.
fn context_row(
    host: &str,
    model_id: &str,
    declared: Option<u64>,
    observed: Option<u64>,
    loaded: bool,
) -> DoctorRow {
    let name = format!("{host}/{model_id} context");
    let family = classify_family(model_id);
    let Some(reference) = declared.or_else(|| family_defaults(family).context) else {
        return DoctorRow::new(name, true, "no declared or known context; cannot verify");
    };
    // Source label: what the served figure is being compared against.
    let source = match declared {
        Some(_) => format!("declared {reference}"),
        None => format!("family default for {}", family_name(family)),
    };
    if !loaded {
        return DoctorRow::new(
            name,
            true,
            format!("not loaded; nothing to verify ({source})"),
        );
    }
    match observed {
        Some(obs) if obs < reference => DoctorRow {
            consequence: Some("long prompts will be rejected".into()),
            ..DoctorRow::new(
                name,
                false,
                if declared.is_some() {
                    format!("engine serves {obs} tokens but cluster.yaml declares {reference}")
                } else {
                    format!("engine serves {obs} tokens but {source} is {reference}")
                },
            )
        },
        Some(obs) => DoctorRow::new(
            name,
            true,
            if declared.is_some() {
                format!("engine serves {obs} tokens (declared {reference})")
            } else {
                format!("engine serves {obs} tokens ({source}: {reference})")
            },
        ),
        None => DoctorRow::new(
            name,
            false,
            if declared.is_some() {
                format!("engine reports no context figure; declared {reference} — cannot verify")
            } else {
                format!("engine reports no context figure; {source} is {reference} — cannot verify")
            },
        ),
    }
}

/// A snapshot of what a backend currently serves.
enum ServedSnapshot {
    /// Per-model listing (oMLX `/admin/api/models`, llama-swap `/running`,
    /// LM Studio `/v1/models`).
    Models(Vec<serde_json::Value>),
    /// Server-level `/props` document (llama.cpp): the figure applies to the
    /// single model that server runs.
    Server(serde_json::Value),
}

async fn fetch_served_snapshot(
    client: &reqwest::Client,
    backend: &str,
    base: &str,
) -> Option<ServedSnapshot> {
    let (suffix, array_key) = match backend {
        "omlx" => ("/admin/api/models", "models"),
        "llama_swap" => ("/running", "running"),
        "mtplx" => ("/v1/models", "data"),
        "llama_cpp" => ("/props", ""),
        _ => return None,
    };
    for candidate in candidates(base.trim_end_matches('/')) {
        let url = format!("{candidate}{suffix}");
        let Ok(resp) = client.get(&url).timeout(Duration::from_secs(2)).send().await else {
            continue;
        };
        let Ok(json) = resp.json::<serde_json::Value>().await else {
            continue;
        };
        if array_key.is_empty() {
            if json.is_object() {
                return Some(ServedSnapshot::Server(json));
            }
        } else if let Some(arr) = json.get(array_key).and_then(|v| v.as_array()) {
            let mut entries = arr.clone();
            if backend == "llama_swap" {
                use crate::controller::adapters::llama_swap::{slot_context, upstream_slots};
                // Probe only live instances. A request to an inactive upstream
                // can start a model. Keep failures on the launch-flag fallback.
                futures_util::future::join_all(entries.iter_mut().map(|entry| async {
                    if entry["state"].as_str().is_some_and(|s| s != "ready") {
                        entry["loaded"] = false.into();
                    } else if entry["state"] == "ready" {
                        let Some(id) = entry["model"].as_str() else { return };
                        if let Ok(slots) = upstream_slots(client, &candidate, id).await {
                            if let Some(limit) = slots.as_array().and_then(|arr| slot_context(arr)) {
                                entry["max_context_window"] = limit.into();
                            }
                        }
                    }
                })).await;
            }
            return Some(ServedSnapshot::Models(entries));
        }
    }
    None
}

/// (loaded, observed figure). A model is loaded when its engine listing
/// carries an entry for it; the llama.cpp `/props` document belongs to the
/// single model that server runs, so it is always loaded.
fn observed_for(snapshot: &ServedSnapshot, model_id: &str) -> (bool, Option<u64>) {
    match snapshot {
        ServedSnapshot::Server(props) => (true, observed_context(props)),
        ServedSnapshot::Models(entries) => match entries
            .iter()
            .find(|m| entry_matches_model(m, model_id))
        {
            Some(entry) => {
                if entry.get("loaded").and_then(|v| v.as_bool()) == Some(false) {
                    (false, None)
                } else {
                    (true, observed_context(entry))
                }
            }
            None => (false, None),
        },
    }
}

/// Compare each declared placement context with what the engine actually runs.
async fn served_context_rows(
    client: &reqwest::Client,
    site: &Site,
    host: &str,
    backend: &str,
    base: &str,
) -> Vec<DoctorRow> {
    let mut out = Vec::new();
    let Some(models) = site.models_map() else {
        return out;
    };
    // Unreachable or unparseable endpoint: no rows, as before generalisation.
    let Some(snapshot) = fetch_served_snapshot(client, backend, base).await else {
        return out;
    };

    for key in models.keys() {
        let Some(name) = key.as_str() else { continue };
        for placement in site.placements(name) {
            if placement.get(YamlValue::from("backend")).and_then(|v| v.as_str()) != Some(backend) {
                continue;
            }
            if placement.get(YamlValue::from("host")).and_then(|v| v.as_str()) != Some(host) {
                continue;
            }
            // Issue #74: an absent `context` is no longer skipped — the
            // family default (when the family makes one) becomes the
            // reference and the row names the source.
            let declared = placement
                .get(YamlValue::from("context"))
                .and_then(|v| v.as_u64());
            let model_id = placement
                .get(YamlValue::from("model_id"))
                .and_then(|v| v.as_str())
                .unwrap_or(name);
            let (loaded, observed) = observed_for(&snapshot, model_id);
            out.push(context_row(host, model_id, declared, observed, loaded));
        }
    }
    out
}

/// Issue #109: default live config location on the backend host. The backend
/// may override it with an optional `config_path` key.
const LLAMA_SWAP_DEFAULT_CONFIG_PATH: &str = "~/.config/llama-swap/config.yaml";

/// Resolve static llama-swap macros for diagnostics only. Never execute the
/// command, expand environment variables or print its potentially secret text.
/// Bound both recursion and growth even for cyclic or branching references.
fn swap_config_context(doc: &YamlValue, model: &YamlValue) -> Option<u64> {
    let mut cmd = model.get("cmd")?.as_str()?.to_owned();
    for _ in 0..64 {
        let Some(start) = cmd.find("${") else {
            return context_from_cmdline(&cmd);
        };
        let end = start + 2 + cmd[start + 2..].find('}')?;
        let name = &cmd[start + 2..end];
        let replacement = match name {
            "PORT" | "MODEL_ID" => "_runtime_".to_string(),
            _ if name.starts_with("env.") => return None,
            _ => {
                let value = model.get("macros").and_then(|m| m.get(name))
                    .or_else(|| doc.get("macros")?.get(name))?;
                match value {
                    YamlValue::String(s) => s.to_owned(),
                    YamlValue::Number(n) => n.to_string(),
                    YamlValue::Bool(b) => b.to_string(),
                    _ => return None,
                }
            }
        };
        if cmd.len() + replacement.len() > 65_536 {
            return None;
        }
        cmd.replace_range(start..=end, &replacement);
    }
    None
}

/// Issue #109: one row per host llama_swap backend comparing the live
/// llama-swap config against cluster.yaml. `expectations` are the
/// (model_id, declared context) pairs cluster.yaml places on the host; the
/// live YAML is read over SSH (a read failure is `Err`). Read-only: the backend service
/// owns the live config (#34 decision), so doctor never edits it — live-only
/// models (the backend service's own, always-on groups) never produce a row.
fn compare_llama_swap_config(
    host: &str,
    path: &str,
    expectations: &[(String, Option<u64>)],
    live: Result<&str, String>,
) -> DoctorRow {
    let name = format!("{host}/llama_swap config drift");
    let live = match live {
        Ok(text) => text,
        Err(e) => {
            return DoctorRow {
                fix: Some("SSH to the host, or set the backend's `config_path`".into()),
                ..DoctorRow::new(
                    name,
                    false,
                    format!("cannot read live config at {path} ({e}); the backend service owns it — drift unverifiable"),
                )
            }
        }
    };
    let doc = match serde_yaml_ng::from_str::<YamlValue>(live) {
        Ok(doc) => doc,
        Err(e) => {
            return DoctorRow {
                fix: Some("fix the YAML on the backend host".into()),
                ..DoctorRow::new(
                    name,
                    false,
                    format!("cannot parse live config at {path}: {e}"),
                )
            }
        }
    };
    let Some(models) = doc.get(YamlValue::from("models")).and_then(|v| v.as_mapping()) else {
        return DoctorRow {
            fix: Some("fix the YAML on the backend host".into()),
            ..DoctorRow::new(
                name,
                false,
                format!("live config at {path} has no `models:` mapping"),
            )
        };
    };

    let mut missing: Vec<&str> = Vec::new();
    let mut mismatched: Vec<String> = Vec::new();
    let mut unverified = Vec::new();
    for (model_id, declared) in expectations {
        let Some(entry) = models.get(YamlValue::from(model_id.as_str())) else {
            missing.push(model_id);
            continue;
        };
        let Some(declared) = declared else { continue };
        let Some(live_ctx) = swap_config_context(&doc, entry) else {
            unverified.push(model_id.as_str());
            continue;
        };
        if live_ctx != *declared {
            mismatched.push(format!(
                "{model_id}: cluster.yaml {declared} vs configured {live_ctx} per slot"
            ));
        }
    }

    if !missing.is_empty() {
        return DoctorRow {
            fix: Some("add the missing model(s) to the backend config".into()),
            ..DoctorRow::new(
                name,
                false,
                format!("missing live: {}", missing.join(", ")),
            )
        };
    }
    if !mismatched.is_empty() {
        return DoctorRow {
            fix: Some("reconcile the backend config with cluster.yaml".into()),
            consequence: Some(
                "the live config silently serves a different context than cluster.yaml declares".into(),
            ),
            ..DoctorRow::new(name, false, mismatched.join("; "))
        };
    }
    if !unverified.is_empty() {
        return DoctorRow::new(name, true, format!(
            "Models present. Context unverified for {}. Check live slots when loaded.",
            unverified.join(", ")
        ));
    }
    DoctorRow::new(
        name,
        true,
        format!("{} cluster.yaml model(s) match the live config", expectations.len()),
    )
}

/// Issue #109: the host's cluster.yaml expectations for its llama_swap
/// backend — the config path to read plus the (model_id, declared context)
/// pairs cluster.yaml places on the host. `None` when there is no live
/// config to verify.
#[allow(clippy::type_complexity)]
fn llama_swap_expectations(
    site: &Site,
    host: &str,
    backend_params: &serde_yaml_ng::Mapping,
) -> Option<(String, Vec<(String, Option<u64>)>)> {
    // No llama_swap backend, or no control_url → nothing live to verify.
    let backend = site.host_backend(host, "llama_swap")?;
    backend
        .get(YamlValue::from("control_url"))
        .and_then(|v| v.as_str())?;
    let path = backend_params
        .get(YamlValue::from("config_path"))
        .and_then(|v| v.as_str())
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(LLAMA_SWAP_DEFAULT_CONFIG_PATH)
        .to_string();

    let mut expectations: Vec<(String, Option<u64>)> = Vec::new();
    if let Some(models) = site.models_map() {
        for key in models.keys() {
            let Some(name) = key.as_str() else { continue };
            for placement in site.placements(name) {
                if placement.get(YamlValue::from("backend")).and_then(|v| v.as_str())
                    != Some("llama_swap")
                {
                    continue;
                }
                if !crate::render::resolve_placement_hosts(site, placement, "llama_swap")
                    .iter()
                    .any(|h| h == host)
                {
                    continue;
                }
                let model_id = placement
                    .get(YamlValue::from("model_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(name)
                    .to_string();
                let context = placement
                    .get(YamlValue::from("context"))
                    .and_then(|v| v.as_u64());
                expectations.push((model_id, context));
            }
        }
    }

    Some((path, expectations))
}

/// Issue #109 entry point used by `run_doctor`: fan the llama-swap drift SSH
/// reads out concurrently, capped at `LLAMA_SWAP_PROBE_CONCURRENCY` in flight,
/// so N unreachable hosts cannot cost 2N serial seconds (Issue #119).
/// `probes` holds pre-resolved `(host, path, expectations)` triples in walk
/// order; rows come back in the same order, grouped per host. `read_live` is
/// injected so tests never spawn real ssh.
const LLAMA_SWAP_PROBE_CONCURRENCY: usize = 8;

#[allow(clippy::type_complexity)]
async fn llama_swap_drift_rows_all(
    probes: &[(String, String, Vec<(String, Option<u64>)>)],
    read_live: impl Fn(&str, &str) -> Result<String, String> + Clone + Send + Sync + 'static,
) -> Vec<DoctorRow> {
    // join_all preserves input order; the semaphore caps concurrent reads.
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(
        LLAMA_SWAP_PROBE_CONCURRENCY,
    ));
    let reads = probes.iter().map(|(host, path, expectations)| {
        let read_live = read_live.clone();
        let semaphore = std::sync::Arc::clone(&semaphore);
        let (host, path) = (host.clone(), path.clone());
        let expectations = expectations.clone();
        async move {
            let _permit = semaphore.acquire().await.expect("semaphore not closed");
            // ssh_read_file caps at a 2s connect timeout; the blocking read
            // stays off the async workers.
            let (host_read, path_read) = (host.clone(), path.clone());
            let live = tokio::task::spawn_blocking(move || read_live(&host_read, &path_read))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            let live_ref: Result<&str, String> = live
                .as_ref()
                .map(String::as_str)
                .map_err(|e| e.clone());
            compare_llama_swap_config(&host, &path, &expectations, live_ref)
        }
    });
    futures_util::future::join_all(reads).await
}

/// Issue #109: read a file on a remote host over SSH. Read-only; the options
/// mirror the vitals SSH probe (BatchMode, 2s connect timeout) so doctor never
/// blocks on an unreachable host.
fn ssh_read_file(host: &str, path: &str) -> Result<String, String> {
    let output = std::process::Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=2",
            "-o",
            "StrictHostKeyChecking=accept-new",
            host,
            &format!("cat {path}"),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ssh exit {}: {}",
            output.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
            stderr.trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

/// #104: classify one agent's fingerprint against the coordinator version.
/// Pure so tests can drive every branch with mocked payloads: `None` (agent
/// unreachable), a fingerprint without `version` (pre-#104 worker), and
/// equal/older/newer versions each get an honest row.
fn version_drift_row(name: &str, fingerprint: Option<&serde_json::Value>) -> DoctorRow {
    let row_name = format!("{name} version drift");
    let Some(fp) = fingerprint else {
        return DoctorRow::new(
            row_name,
            false,
            "unverifiable: agent unreachable (no fingerprint)",
        );
    };
    let Some(worker) = fp.get("version").and_then(|v| v.as_str()) else {
        return DoctorRow::new(
            row_name,
            false,
            "unverifiable: worker fingerprint reports no version (pre-#104 worker; upgrade it to compare)",
        );
    };
    let coordinator = crate::upgrade::VERSION;
    use std::cmp::Ordering;
    match crate::upgrade::compare_versions(worker, coordinator) {
        Ordering::Equal => DoctorRow::new(row_name, true, format!("worker {worker} matches coordinator")),
        Ordering::Less => DoctorRow::new(
            row_name,
            false,
            format!("version drift: worker {worker} vs coordinator {coordinator} — worker is older; re-run `cuttle node install` or upgrade it"),
        ),
        Ordering::Greater => DoctorRow::new(
            row_name,
            false,
            format!("version drift: worker {worker} vs coordinator {coordinator} — worker is newer; upgrade the coordinator"),
        ),
    }
}

/// #104: per-enrolled-agent version-drift rows. `fetch` mirrors
/// [`crate::nodes::fetch_agent_fingerprint`] and is injected so tests can
/// mock payloads without network access.
pub(crate) async fn version_drift_rows<F, Fut>(fetch: F) -> Vec<DoctorRow>
where
    F: Fn(String, String) -> Fut + Copy,
    Fut: std::future::Future<Output = Option<serde_json::Value>>,
{
    let agents = match crate::nodes::load_enrolled_agents() {
        Ok(agents) => agents,
        Err(e) => return vec![DoctorRow::new("agent registry", false, e.to_string())],
    };
    if agents.is_empty() {
        return Vec::new();
    }
    let probes = agents.into_iter().map(|(name, agent)| {
        // F: Copy, so each async block copies the fetch seam out of scope.
        async move {
            let fp = fetch(agent.agent_url.clone(), agent.agent_token.clone()).await;
            (name, fp)
        }
    });
    let results = futures_util::future::join_all(probes).await;
    results
        .into_iter()
        .map(|(name, fp)| version_drift_row(&name, fp.as_ref()))
        .collect()
}

/// Human report: `OK/FAIL name detail` per row, plus a `  fix: <...>` line
/// only when the row carries a remedy. Rows without fix render byte-compatibly
/// with the pre-#86 format.
pub fn format_report(rows: &[DoctorRow]) -> String {
    let width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0) + 2;
    let mut out = String::new();
    for r in rows {
        let mark = if r.ok { "OK" } else { "FAIL" };
        out.push_str(&format!("{mark:<4} {:<width$} {}\n", r.name, r.detail));
        if let Some(fix) = &r.fix {
            out.push_str(&format!("  fix: {fix}\n"));
        }
    }
    out
}

pub fn print_report(rows: &[DoctorRow]) {
    print!("{}", format_report(rows));
}

/// Issue #86: stable JSON schema for `cuttle doctor --json` — a top-level
/// `{all_ok, rows}` wrapper; each row carries name/ok/detail plus fix and
/// consequence only when present (serde skip-if-none).
pub fn format_rows_json(rows: &[DoctorRow], all_ok: bool) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "all_ok": all_ok,
        "rows": rows,
    }))
    .unwrap_or_else(|_| "{\"all_ok\": false, \"rows\": []}".into())
}

/// Issue #36: a supervised child's port held by a process the daemon does not
/// track is a failure, not silence. Read-only: doctor never stops anything.
fn untracked_child_rows(site: &Site) -> Vec<DoctorRow> {
    use crate::daemon::default_children;
    let rendered = match site.path.parent() {
        Some(dir) => dir.join("rendered"),
        None => return Vec::new(),
    };
    let gw = site
        .gateway_map()
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
        .unwrap_or(4000) as u16;
    let mut out = Vec::new();
    if let Some(pid) = crate::proc::pid_listening_on(gw)
        .or_else(|| crate::daemon::port_in_use(gw).then(std::process::id))
    {
        if !crate::proc::owned("cuttle-router") {
            out.push(DoctorRow {
                fix: Some("`cuttle up` adopts it or `cuttle down` stops it".into()),
                ..DoctorRow::new(
                    "cuttle-router untracked",
                    false,
                    format!("pid {pid} holds gateway port {gw} but the daemon does not track it"),
                )
            });
        }
    }
    for child in default_children(&site.path, &rendered, gw, gw.saturating_add(1), gw.saturating_add(2)) {
        if child.name == "cuttle-litellm" && !crate::proc::check_binary_exists(&child.argv[0]) {
            continue;
        }
        if crate::proc::owned(&child.name) {
            continue;
        }
        if let Some(pid) = crate::proc::pid_listening_on(child.port)
            .or_else(|| crate::daemon::port_in_use(child.port).then(std::process::id))
        {
            out.push(DoctorRow {
                fix: Some("`cuttle up` adopts it or `cuttle down` stops it".into()),
                ..DoctorRow::new(
                    format!("{} untracked", child.name),
                    false,
                    format!(
                        "pid {pid} holds port {} but the daemon does not track it",
                        child.port
                    ),
                )
            });
        }
    }
    out
}

/// Issue #37: a local engine with no login autostart dies at reboot and
/// nothing says so. Doctor names it. `installed` is injected so tests do not
/// read the real login items.
fn autostart_rows(site: &Site, installed: &dyn Fn(&str) -> bool) -> Vec<DoctorRow> {
    let mut out = Vec::new();
    let Some(hosts) = site.hosts_map() else {
        return out;
    };
    for (h_key, h_val) in hosts {
        let host = h_key.as_str().unwrap_or("?");
        let local = h_val
            .as_mapping()
            .and_then(|m| m.get(YamlValue::from("is_local")))
            .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
            .unwrap_or(false);
        if !local {
            continue;
        }
        let Some(backends) = h_val
            .as_mapping()
            .and_then(|m| m.get(YamlValue::from("backend")))
            .and_then(|v| v.as_mapping())
        else {
            continue;
        };
        for (b_key, b_val) in backends {
            let backend = b_key.as_str().unwrap_or("?");
            let supervised = b_val
                .as_mapping()
                .and_then(|m| m.get(YamlValue::from("kind")))
                .and_then(|v| v.as_str())
                == Some("supervised");
            // Supervised engines are started by `cuttle up` (#38).
            if supervised || installed(backend) {
                continue;
            }
            out.push(DoctorRow {
                fix: Some("Install a login item or LaunchAgent for it.".into()),
                consequence: Some("it will not survive a reboot".into()),
                ..DoctorRow::new(
                    format!("{host}/{backend} autostart"),
                    false,
                    format!("{backend} has no login autostart"),
                )
            });
        }
    }
    out
}

/// True when a login item or user unit for this engine exists. Best-effort:
/// a probe failure is reported as missing rather than hidden.
fn engine_autostart_installed(backend: &str) -> bool {
    let needle = backend.to_ascii_lowercase();
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("osascript")
            .args(["-e", "tell application \"System Events\" to get the name of every login item"])
            .output()
        {
            if String::from_utf8_lossy(&out.stdout).to_ascii_lowercase().contains(&needle) {
                return true;
            }
        }
        let agents = crate::proc::home_dir().join("Library/LaunchAgents");
        if let Ok(entries) = std::fs::read_dir(agents) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.contains(&needle) {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        let unit = crate::proc::home_dir()
            .join(".config/systemd/user")
            .join(format!("{needle}.service"));
        unit.exists()
    }
}

#[cfg(test)]
mod master_key_tests {
    use super::*;
    use crate::daemon::master_key_tests::{cluster_yaml, setup_env, write_key_file};
    use crate::schema::{resolve_master_key, MasterKeySource};

    fn site_with_key(dir: &std::path::Path, master_key: Option<&str>) -> Site {
        let path = cluster_yaml(dir, master_key);
        let raw: YamlValue =
            serde_yaml_ng::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        Site::from_value(path, raw).unwrap()
    }

    #[test]
    fn yaml_sourced_key_emits_migration_row_naming_both_better_sources() {
        let env = setup_env();
        let site = site_with_key(env.dir.path(), Some("sk-yaml"));
        let resolved = resolve_master_key(Some(&site.path)).unwrap();
        assert_eq!(resolved.source, MasterKeySource::ClusterYaml);
        let row = master_key_row(Some(&resolved)).expect("yaml source must produce a row");
        assert!(row.ok, "migration is not a failure");
        assert!(
            row.detail.contains("CUTTLE_MASTER_KEY") && row.detail.contains("~/.cuttle/master.key"),
            "{row:?}"
        );
    }

    #[test]
    fn file_sourced_key_produces_no_row() {
        let env = setup_env();
        let site = site_with_key(env.dir.path(), Some("sk-yaml"));
        write_key_file(env.dir.path(), "sk-file");

        let resolved = resolve_master_key(Some(&site.path)).unwrap();
        assert_eq!(resolved.source, MasterKeySource::File);
        assert!(master_key_row(Some(&resolved)).is_none());
    }

    #[test]
    fn env_sourced_key_produces_no_row() {

                let env = setup_env();
        let site = site_with_key(env.dir.path(), Some("sk-yaml"));
        write_key_file(env.dir.path(), "sk-file");
        std::env::set_var("CUTTLE_MASTER_KEY", "sk-env");
        let resolved = resolve_master_key(Some(&site.path)).unwrap();
        assert_eq!(resolved.source, MasterKeySource::Env);
        assert!(master_key_row(Some(&resolved)).is_none());
    }
}

#[cfg(test)]
mod autostart_tests {
    use super::*;

    fn site_with_local_omlx() -> Site {
        let raw: YamlValue = serde_yaml_ng::from_str(
            r#"
version: 2
gateway:
  port: 4000
  master_key: sk-test
hosts:
  local:
    os: macos
    memory_gb: 64
    is_local: true
    backend:
      omlx:
        control_url: "http://127.0.0.1:8000"
        gateway_url: "http://127.0.0.1:8000/v1"
models:
  m:
    memory_gb: 1
    placements:
      - host: local
        backend: omlx
        model_id: m
routing:
  tiers:
    normal: [m]
"#,
        )
        .unwrap();
        Site::from_value("site.yaml", raw).unwrap()
    }

    #[test]
    fn missing_autostart_is_a_failed_row_naming_the_engine() {
        let rows = autostart_rows(&site_with_local_omlx(), &|_| false);
        let row = rows
            .iter()
            .find(|r| r.name.contains("autostart"))
            .expect("engine without autostart must produce a row");
        assert!(!row.ok);
        assert!(row.detail.contains("omlx"), "{row:?}");
        assert_eq!(
            row.consequence.as_deref(),
            Some("it will not survive a reboot")
        );
        assert_eq!(
            row.fix.as_deref(),
            Some("Install a login item or LaunchAgent for it.")
        );
    }

    #[test]
    fn installed_autostart_produces_no_row() {
        let rows = autostart_rows(&site_with_local_omlx(), &|_| true);
        assert!(
            !rows.iter().any(|r| r.name.contains("autostart")),
            "{rows:?}"
        );
    }
}

#[cfg(test)]
mod context_tests {
    use super::*;

    #[test]
    fn observed_below_declared_fails_naming_both_figures() {
        let row = context_row("framework", "qwen4-35b", Some(262144), Some(131072), true);
        assert!(!row.ok, "{row:?}");
        assert_eq!(row.name, "framework/qwen4-35b context");
        assert!(row.detail.contains("131072") && row.detail.contains("262144"), "{row:?}");
    }

    #[test]
    fn observed_equal_to_declared_is_ok() {
        let row = context_row("framework", "qwen4-35b", Some(262144), Some(262144), true);
        assert!(row.ok, "{row:?}");
        assert!(row.detail.contains("262144"), "{row:?}");
    }

    #[test]
    fn observed_above_declared_is_ok_and_reports_the_real_figure() {
        let row = context_row("framework", "qwen4-35b", Some(131072), Some(262144), true);
        assert!(row.ok, "{row:?}");
        assert!(row.detail.contains("262144"), "{row:?}");
    }

    #[test]
    fn observed_unknown_is_a_clear_fail_row_not_a_silent_pass() {
        let row = context_row("framework", "qwen4-35b", Some(262144), None, true);
        assert!(!row.ok, "{row:?}");
        assert!(
            row.detail.contains("no context figure") && row.detail.contains("262144"),
            "{row:?}"
        );
    }

    #[test]
    fn not_loaded_is_an_ok_row_with_nothing_to_verify() {
        // Issue #90 round 2: a model absent from the engine's loaded list is
        // not a defect — doctor must not go red for it.
        let row = context_row("framework", "inkling-2-mini", Some(262144), None, false);
        assert!(row.ok, "{row:?}");
        assert!(
            row.detail.contains("not loaded") && row.detail.contains("262144"),
            "{row:?}"
        );
    }

    // Issue #74: a placement that declares no context falls back to the
    // family default for its model id, and the row names that source.
    #[test]
    fn undeclared_context_verifies_against_family_default_and_names_the_source() {
        let row = context_row("studio", "qwen4-35b", None, Some(262144), true);
        assert!(row.ok, "{row:?}");
        assert!(
            row.detail.contains("family default for qwen") && row.detail.contains("262144"),
            "{row:?}"
        );

        let short = context_row("studio", "qwen4-35b", None, Some(131072), true);
        assert!(!short.ok, "{short:?}");
        assert!(
            short.detail.contains("family default for qwen") && short.detail.contains("131072"),
            "{short:?}"
        );
        assert!(
            short.consequence.as_deref() == Some("long prompts will be rejected"),
            "{short:?}"
        );
    }

    #[test]
    fn undeclared_context_from_a_family_with_no_claim_cannot_verify() {
        // Inkling is a known family but makes no context claim.
        let row = context_row("studio", "inkling-2-mini", None, Some(32768), true);
        assert!(row.ok, "{row:?}");
        assert!(
            row.detail.contains("no declared or known context") && row.detail.contains("cannot verify"),
            "{row:?}"
        );
    }

    #[test]
    fn unknown_family_without_declaration_stays_honest() {
        let row = context_row("studio", "tenet-125b-a6b", None, Some(32768), true);
        assert!(row.ok, "{row:?}");
        assert!(
            row.detail.contains("no declared or known context") && row.detail.contains("cannot verify"),
            "{row:?}"
        );
    }

    #[test]
    fn served_context_reads_engine_key_chain_and_nested_settings() {
        let swap_entry: serde_json::Value = serde_json::json!({"id": "m", "n_ctx": 16384});
        assert_eq!(observed_context(&swap_entry), Some(16384));
        let omlx_entry: serde_json::Value =
            serde_json::json!({"id": "m", "settings": {"max_context_window": 1048576}});
        assert_eq!(observed_context(&omlx_entry), Some(1048576));
        let props_entry: serde_json::Value = serde_json::json!({
            "default_generation_settings": {"n_ctx": 32768}
        });
        assert_eq!(observed_context(&props_entry), Some(32768));
        assert_eq!(observed_context(&serde_json::json!({"id": "m"})), None);
    }

    #[test]
    fn unloaded_omlx_entry_is_reported_not_loaded_not_fail() {
        let snap = ServedSnapshot::Models(vec![serde_json::json!({
            "id": "Qwen4-35B-A3B-oQ4e-mtp",
            "loaded": false,
            "model_context_length": 1048576,
            "settings": {"max_context_window": null}
        })]);
        assert_eq!(observed_for(&snap, "Qwen4-35B-A3B-oQ4e-mtp"), (false, None));
    }

    #[test]
    fn omlx_settings_override_wins_over_model_context_length_and_falls_back_when_null() {
        let with_override = serde_json::json!({
            "id": "m",
            "model_context_length": 1048576,
            "settings": {"max_context_window": 32768}
        });
        assert_eq!(observed_context(&with_override), Some(32768));

        let with_null = serde_json::json!({
            "id": "m",
            "model_context_length": 1048576,
            "settings": {"max_context_window": null}
        });
        assert_eq!(observed_context(&with_null), Some(1048576));
    }

    #[test]
    fn cmdline_context_takes_the_last_flag_like_llama_server() {
        let cmd = "llama-server --host 127.0.0.1 -c 131072 -np 1 -m /models/a.gguf -c 262144";
        assert_eq!(context_from_cmdline(cmd), Some(262144));
        assert_eq!(
            context_from_cmdline("llama-server --ctx-size 32768 -m a.gguf"),
            Some(32768)
        );
        assert_eq!(context_from_cmdline("llama-server -m a.gguf"), None);
    }

    #[test]
    fn swap_context_is_per_slot_and_unknown_parallelism_is_not_a_limit() {
        assert_eq!(context_from_cmdline("-np 4 -c 131072"), Some(32768));
        assert_eq!(context_from_cmdline("--ctx-size=131072 --parallel=8"), Some(16384));
        assert_eq!(context_from_cmdline("-np 3 -c 4096 --parallel 2"), Some(2048));
        assert_eq!(context_from_cmdline("-c 4096 --parallel auto"), None);
        assert_eq!(context_from_cmdline("-np 0 -c 4096"), None);
        assert_eq!(context_from_cmdline("-np 8 -c 65536 --ctx-size invalid"), None);
    }

    #[tokio::test]
    async fn swap_doctor_prefers_live_slot_size_and_only_probes_ready_models() {
        use axum::{routing::get, Json, Router};
        use serde_json::json;
        let app = Router::new()
            .route("/running", get(|| async {
                Json(json!({"running":[
                    {"model":"m","state":"ready","cmd":"server -c 8192 -np 3"},
                    {"model":"n","state":"starting","cmd":"server -c 4096"}
                ]}))
            }))
            .route("/upstream/m/slots", get(|| async { Json(json!([{"n_ctx":2816},{"n_ctx":3072}])) }))
            .route("/upstream/n/slots", get(|| async { Json(json!([{"n_ctx":1}])) }));
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", sock.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        let snapshot = fetch_served_snapshot(&reqwest::Client::new(), "llama_swap", &base).await.unwrap();
        server.abort();
        assert_eq!(observed_for(&snapshot, "m"), (true, Some(2816)));
        assert_eq!(observed_for(&snapshot, "n"), (false, None));
    }

    #[test]
    fn swap_running_entry_matches_on_model_field_and_falls_back_to_cmd() {
        let entry: serde_json::Value = serde_json::json!({
            "model": "qwen4-35b",
            "state": "ready",
            "cmd": "llama-server -c 131072 -np 1 -m /models/x.gguf"
        });
        assert!(entry_matches_model(&entry, "qwen4-35b"));
        assert!(!entry_matches_model(&entry, "other-model"));
        assert_eq!(observed_context(&entry), Some(131072));
    }

    #[test]
    fn context_check_covers_swap_style_backends_only() {
        for backend in ["omlx", "llama_swap", "llama_cpp", "mtplx"] {
            assert!(supports_context_check(backend), "{backend}");
        }
        assert!(!supports_context_check("ollama"));
        assert!(!supports_context_check("supervised"));
    }
}

#[cfg(test)]
mod llama_swap_drift_tests {
    use super::*;

    // cluster.yaml expectations for host `framework`, mirroring the real
    // 2026-12-14 drift: qwen4-35b declared 131072, muse-glimmer no context.
    fn expectations() -> Vec<(String, Option<u64>)> {
        vec![
            ("qwen4-35b".to_string(), Some(131072)),
            ("muse-glimmer".to_string(), None),
        ]
    }

    const OK_LIVE: &str = r#"
models:
  qwen4-35b:
    cmd: "llama-server -m /models/qwen4-35b.gguf -c 131072 -np 1"
  muse-glimmer:
    cmd: "llama-server -m /models/muse-glimmer.gguf"
  kev-9b:
    cmd: "llama-server -m /models/kev-9b.gguf"
"#;

    #[test]
    fn swap_config_uses_shared_flags_and_model_specific_overrides() {
        let config = r#"
macros:
  count: 4
  base: 'runner --port ${PORT} --parallel ${count} -c 4096'
  wrapper: '${base} --quiet'
models:
  small:
    cmd: '${wrapper} --ctx-size 16384'
  medium:
    macros:
      variant: '--parallel=2'
    cmd: '${wrapper} ${variant} --ctx-size=16384'
  large:
    macros:
      count: 2
    cmd: 'runner --parallel=${count} -c 65536'
"#;
        let declared = [
            ("small".to_string(), Some(4096)),
            ("medium".to_string(), Some(8192)),
            ("large".to_string(), Some(32768)),
        ];
        let row = compare_llama_swap_config("peer", "config.yaml", &declared, Ok(config));
        assert!(row.ok, "{row:?}");
        let wrong = [("small".to_string(), Some(16384))];
        let row = compare_llama_swap_config("peer", "config.yaml", &wrong, Ok(config));
        assert!(!row.ok && row.detail.contains("4096"), "{row:?}");
    }

    #[test]
    fn swap_config_never_claims_unresolved_parallelism_matches() {
        for value in ["${loop}", "${env.SLOTS}", "${missing}", "${loop}${loop}"] {
            let config = format!("macros:\n  loop: '{value}'\nmodels:\n  sample:\n    cmd: 'server ${{loop}} -c 8192'\n");
            let declared = [("sample".to_string(), Some(2048))];
            let row = compare_llama_swap_config("peer", "config.yaml", &declared, Ok(&config));
            assert!(row.ok && row.detail.contains("unverified"), "{row:?}");
        }
    }

    #[test]
    fn matching_live_config_is_an_ok_row() {
        let row = compare_llama_swap_config(
            "framework",
            LLAMA_SWAP_DEFAULT_CONFIG_PATH,
            &expectations(),
            Ok(OK_LIVE),
        );
        assert!(row.ok, "{row:?}");
        assert_eq!(row.name, "framework/llama_swap config drift");
        assert!(row.detail.contains('2'), "{row:?}");
    }

    #[test]
    fn context_mismatch_warns_naming_both_figures() {
        // The real #109 drift: cluster.yaml 131072 vs live 262144.
        let live = OK_LIVE.replace("-c 131072", "-c 262144");
        let row = compare_llama_swap_config(
            "framework",
            LLAMA_SWAP_DEFAULT_CONFIG_PATH,
            &expectations(),
            Ok(&live),
        );
        assert!(!row.ok, "{row:?}");
        assert!(
            row.detail.contains("qwen4-35b")
                && row.detail.contains("131072")
                && row.detail.contains("262144"),
            "{row:?}"
        );
        assert!(row.consequence.is_some(), "{row:?}");
    }

    #[test]
    fn live_only_models_never_warn() {
        // kev-9b / nomic-embed-text / always-on groups live only on the backend service:
        // FINE by definition — no row content may mention them.
        let row = compare_llama_swap_config(
            "framework",
            LLAMA_SWAP_DEFAULT_CONFIG_PATH,
            &expectations(),
            Ok(OK_LIVE),
        );
        assert!(row.ok, "{row:?}");
        assert!(!row.detail.contains("kev-9b"), "{row:?}");
    }

    #[test]
    fn missing_live_model_warns_with_missing_live_prefix() {
        let live = r#"
models:
  muse-glimmer:
    cmd: "llama-server -m /models/muse-glimmer.gguf"
"#;
        let row = compare_llama_swap_config(
            "framework",
            LLAMA_SWAP_DEFAULT_CONFIG_PATH,
            &expectations(),
            Ok(live),
        );
        assert!(!row.ok, "{row:?}");
        assert!(
            row.detail.contains("missing live: qwen4-35b"),
            "{row:?}"
        );
    }

    #[test]
    fn placement_without_context_skips_the_context_comparison() {
        // muse-glimmer declares no context; a live -c must not raise drift.
        let live = r#"
models:
  qwen4-35b:
    cmd: "llama-server -m q.gguf -c 131072"
  muse-glimmer:
    cmd: "llama-server -m m.gguf -c 65536"
"#;
        let row = compare_llama_swap_config(
            "framework",
            LLAMA_SWAP_DEFAULT_CONFIG_PATH,
            &expectations(),
            Ok(live),
        );
        assert!(row.ok, "{row:?}");
        assert!(!row.detail.contains("65536"), "{row:?}");
    }

    #[test]
    fn unparseable_live_config_is_an_unverifiable_row_naming_the_path() {
        let row = compare_llama_swap_config(
            "framework",
            "~/.config/llama-swap/config.yaml",
            &expectations(),
            Ok("models: [unclosed"),
        );
        assert!(!row.ok, "{row:?}");
        assert!(
            row.detail.contains("cannot parse")
                && row.detail.contains("~/.config/llama-swap/config.yaml"),
            "{row:?}"
        );
    }

    #[test]
    fn ssh_failure_is_an_unverifiable_row_explaining_llm_host_ownership() {
        let row = compare_llama_swap_config(
            "framework",
            "~/.config/llama-swap/config.yaml",
            &expectations(),
            Err("ssh exit 255: connect failed".to_string()),
        );
        assert!(!row.ok, "{row:?}");
        assert!(
            row.detail.contains("the backend service owns it")
                && row.detail.contains("~/.config/llama-swap/config.yaml")
                && row.detail.contains("ssh exit 255"),
            "{row:?}"
        );
    }

    #[test]
    fn unparseable_live_context_flag_skips_the_context_check_fail_closed() {
        let live = r#"
models:
  qwen4-35b:
    cmd: "llama-server -m q.gguf -c notanumber"
"#;
        let row = compare_llama_swap_config(
            "framework",
            "~/.config/llama-swap/config.yaml",
            &expectations(),
            Ok(live),
        );
        // muse-glimmer is missing → the missing-live warn fires; the context
        // check itself must stay silent (no mismatch row content).
        assert!(!row.ok, "{row:?}");
        assert!(!row.detail.contains("notanumber"), "{row:?}");
    }

    /// Collect probes the way `run_doctor` does: pre-resolve expectations for
    /// each llama_swap backend, skipping hosts where resolution fails.
    #[allow(clippy::type_complexity)]
    fn collect_probes(site: &Site) -> Vec<(String, String, Vec<(String, Option<u64>)>)> {
        let mut probes = Vec::new();
        if let Some(hosts) = site.hosts_map() {
            for (h_key, h_val) in hosts {
                let Some(host) = h_key.as_str() else { continue };
                let Some(backends) = h_val.as_mapping().and_then(|h| h.get("backend")).and_then(|b| b.as_mapping()) else { continue };
                for (b_key, b_val) in backends {
                    if b_key.as_str() != Some("llama_swap") {
                        continue;
                    }
                    let Some(params) = b_val.as_mapping() else { continue };
                    if let Some((path, expectations)) = llama_swap_expectations(site, host, params) {
                        probes.push((host.to_string(), path, expectations));
                    }
                }
            }
        }
        probes
    }

    #[tokio::test]
    async fn drift_rows_are_gated_on_control_url_and_honor_config_path() {
        // The mocked read seam: no test ever spawns real ssh.
        let mock_unreachable = |_host: &str, _path: &str| {
            Err("ssh exit 255: mocked unreachable".to_string())
        };

        // No llama_swap backend → no probes → no rows at all.
        let no_swap: YamlValue = serde_yaml_ng::from_str(
            r#"
version: 2
gateway:
  port: 4000
hosts:
  framework:
    os: linux
    memory_gb: 64
    backend:
      omlx:
        control_url: "http://10.0.0.50:8000"
models: {}
"#,
        )
        .unwrap();
        let site = Site::from_value("site.yaml", no_swap).unwrap();
        assert!(
            llama_swap_drift_rows_all(&collect_probes(&site), mock_unreachable).await.is_empty()
        );

        // llama_swap backend without control_url → expectations fail to
        // resolve → no probe → still no rows.
        let no_control: YamlValue = serde_yaml_ng::from_str(
            r#"
version: 2
gateway:
  port: 4000
hosts:
  framework:
    os: linux
    memory_gb: 64
    backend:
      llama_swap:
        gateway_url: "http://10.0.0.50:8080/v1"
models: {}
"#,
        )
        .unwrap();
        let site = Site::from_value("site.yaml", no_control).unwrap();
        assert!(
            llama_swap_drift_rows_all(&collect_probes(&site), mock_unreachable).await.is_empty()
        );

        // llama_swap with control_url → exactly one row; a failed read yields
        // the unverifiable row naming the configured config_path, never a panic.
        let with_control: YamlValue = serde_yaml_ng::from_str(
            r#"
version: 2
gateway:
  port: 4000
hosts:
  framework:
    os: linux
    memory_gb: 64
    backend:
      llama_swap:
        control_url: "http://10.0.0.50:8080"
        config_path: "/etc/llama-swap.yaml"
models: {}
"#,
        )
        .unwrap();
        let site = Site::from_value("site.yaml", with_control).unwrap();
        let probes = collect_probes(&site);
        assert_eq!(probes.len(), 1, "probe pre-resolution: {probes:?}");
        let rows = llama_swap_drift_rows_all(&probes, mock_unreachable).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].name, "framework/llama_swap config drift");
        assert!(!rows[0].ok, "{rows:?}");
        assert!(
            rows[0]
                .detail
                .contains("/etc/llama-swap.yaml")
                && rows[0].detail.contains("mocked unreachable"),
            "configured config_path and the read failure must be named: {rows:?}"
        );
    }
}

#[cfg(test)]
mod llama_swap_drift_concurrency_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Issue #119: the fan-out must run reads concurrently — overlapping
    /// in-flight reads are proven with an active/max counter in the injected
    /// read seam. No sleep-race assertions: the seam parks each read briefly
    /// so serial execution would provably never overlap.
    #[tokio::test]
    async fn fan_out_runs_reads_concurrently_and_caps_at_eight() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        // 12 probes: more than the cap of 8, so the cap is exercised too.
        #[allow(clippy::type_complexity)]
        let probes: Vec<(String, String, Vec<(String, Option<u64>)>)> = (0..12)
            .map(|i| (format!("host-{i:02}"), "/etc/llama-swap.yaml".to_string(), vec![]))
            .collect();

        let seam_active = Arc::clone(&active);
        let seam_max = Arc::clone(&max_seen);
        let seam_reads = Arc::clone(&reads);
        let rows = llama_swap_drift_rows_all(&probes, move |_host: &str, _path: &str| {
            let now = seam_active.fetch_add(1, Ordering::SeqCst) + 1;
            seam_max.fetch_max(now, Ordering::SeqCst);
            seam_reads.fetch_add(1, Ordering::SeqCst);
            // Park long enough that serial execution could never overlap,
            // but the whole fan-out still finishes well under a second.
            std::thread::sleep(Duration::from_millis(50));
            seam_active.fetch_sub(1, Ordering::SeqCst);
            Err("mocked read".to_string())
        })
        .await;

        assert_eq!(reads.load(Ordering::SeqCst), 12, "every probe read once");
        assert_eq!(rows.len(), 12, "one row per probe: {rows:?}");
        assert!(
            max_seen.load(Ordering::SeqCst) >= 2,
            "reads must overlap: max concurrent was {}",
            max_seen.load(Ordering::SeqCst)
        );
        assert!(
            max_seen.load(Ordering::SeqCst) <= LLAMA_SWAP_PROBE_CONCURRENCY,
            "fan-out must stay capped at {LLAMA_SWAP_PROBE_CONCURRENCY}"
        );
        // Order must follow the walk, not completion: rows[i] names host-i.
        for (i, row) in rows.iter().enumerate() {
            assert!(
                row.name.starts_with(&format!("host-{i:02}/")),
                "row {i} out of walk order: {}",
                row.name
            );
        }
    }
}

#[cfg(test)]
mod wedged_row_tests {
    use super::*;

    #[test]
    fn wedged_deployment_fails_the_row_naming_it() {
        let row = wedged_row(&["qwen4-35b@framework".to_string()]);
        assert!(!row.ok);
        assert_eq!(row.name, "gateway wedged");
        assert!(row.detail.contains("qwen4-35b@framework"), "{row:?}");
        assert!(
            row.detail.contains("all slots stuck") && row.detail.contains("0 in flight"),
            "{row:?}"
        );
    }

    #[test]
    fn no_wedged_deployments_is_an_explicit_ok_row() {
        let row = wedged_row(&[]);
        assert!(row.ok);
        assert_eq!(row.name, "gateway wedged");
    }
}

#[cfg(test)]
mod version_drift_tests {
    use super::*;
    use serde_json::json;

    fn fingerprint(version: Option<&str>) -> serde_json::Value {
        match version {
            Some(v) => json!({ "os": "linux", "version": v }),
            None => json!({ "os": "linux" }),
        }
    }

    #[test]
    fn equal_versions_are_an_ok_row() {
        let row =
            version_drift_row("framework", Some(&fingerprint(Some(crate::upgrade::VERSION))));
        assert!(row.ok, "{row:?}");
        assert_eq!(row.name, "framework version drift");
        assert!(row.detail.contains(crate::upgrade::VERSION), "{row:?}");
    }

    #[test]
    fn older_worker_warns_naming_both_versions() {
        let row = version_drift_row("framework", Some(&fingerprint(Some("0.1.0"))));
        assert!(!row.ok, "{row:?}");
        assert!(row.detail.contains("worker 0.1.0"), "{row:?}");
        assert!(
            row.detail.contains(crate::upgrade::VERSION),
            "coordinator version must be named: {row:?}"
        );
        assert!(row.detail.contains("older"), "{row:?}");
    }

    #[test]
    fn newer_worker_warns_naming_both_versions() {
        let row = version_drift_row("framework", Some(&fingerprint(Some("99.0.0"))));
        assert!(!row.ok, "{row:?}");
        assert!(row.detail.contains("worker 99.0.0"), "{row:?}");
        assert!(
            row.detail.contains(crate::upgrade::VERSION),
            "coordinator version must be named: {row:?}"
        );
        assert!(row.detail.contains("newer"), "{row:?}");
    }

    #[test]
    fn unreachable_agent_is_an_unverifiable_row() {
        let row = version_drift_row("framework", None);
        assert!(!row.ok, "{row:?}");
        assert!(row.detail.contains("unverifiable"), "{row:?}");
        assert!(row.detail.contains("unreachable"), "{row:?}");
    }

    #[test]
    fn fingerprint_without_version_degrades_to_unverifiable() {
        let row = version_drift_row("framework", Some(&fingerprint(None)));
        assert!(!row.ok, "{row:?}");
        assert!(row.detail.contains("unverifiable"), "{row:?}");
        assert!(row.detail.contains("no version"), "{row:?}");
    }

    #[tokio::test]
    async fn enrolled_agents_each_get_a_row_from_the_mocked_fetch() {
        // Isolated HOME so the agents registry is ours, never the real one.
        let env = crate::daemon::master_key_tests::setup_env();
        let registry = env.dir.path().join(".cuttle").join("agents.json");
        std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
        std::fs::write(
            &registry,
            serde_json::to_string(&json!({
                "framework": { "agent_url": "http://10.0.0.50:8100", "agent_token": "t-fw" },
                "mini": { "agent_url": "http://10.0.0.9:8100", "agent_token": "t-mini" }
            }))
            .unwrap(),
        )
        .unwrap();

        // Mocked fingerprint seam: no test ever hits the network.
        let rows = version_drift_rows(|url: String, _token: String| async move {
            match url.as_str() {
                "http://10.0.0.50:8100" => Some(fingerprint(Some(crate::upgrade::VERSION))),
                "http://10.0.0.9:8100" => Some(fingerprint(Some("0.1.0"))),
                _ => None,
            }
        })
        .await;

        assert_eq!(rows.len(), 2, "{rows:?}");
        let fw = rows
            .iter()
            .find(|r| r.name == "framework version drift")
            .unwrap();
        assert!(fw.ok, "{fw:?}");
        let mini = rows.iter().find(|r| r.name == "mini version drift").unwrap();
        assert!(!mini.ok, "{mini:?}");
        assert!(mini.detail.contains("worker 0.1.0"), "{mini:?}");
    }

    #[tokio::test]
    async fn no_enrolled_agents_means_no_rows_and_no_fetches() {
        // Isolated empty HOME: load_enrolled_agents() finds no registry.
        let env = crate::daemon::master_key_tests::setup_env();
        static FETCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let rows = version_drift_rows(|_url: String, _token: String| async move {
            FETCHED.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        })
        .await;
        assert!(rows.is_empty(), "{rows:?}");
        assert!(
            !FETCHED.load(std::sync::atomic::Ordering::SeqCst),
            "fetch must not run when no agents are enrolled"
        );
        let _ = env.dir;
    }
}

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
    client: &reqwest::Client,
    url: &str,
    auth_bearer: Option<&str>,
) -> (bool, String) {
    let mut req = client.get(url).timeout(Duration::from_secs(2));
    if let Some(key) = auth_bearer {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    match req.send().await {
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
        let (s, d) = check_status(&client, &url, Some(&key)).await;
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
    if let Some(wedged) = crate::status::fetch_wedged_deployments(&client, port as u16).await {
        rows.push(wedged_row(&wedged));
    }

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
                    let (s, d) = check_status(&client, &format!("{base}{suffix}"), None).await;
                    b_ok = s;
                    b_detail = d;
                    if b_ok {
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
            }
        }
    }

    rows.extend(local_only_rows(site, &client).await);
    for c in crate::cache_guard::enforce_engine_cache_caps(site, false).await {
        rows.push(DoctorRow::new(c.name, c.ok, c.detail));
    }
    rows.extend(fit_guard_and_audit_rows(site));
    rows.extend(untracked_child_rows(site));
    rows.extend(autostart_rows(site, &engine_autostart_installed));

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

/// When local-only is on, audit that the guarantee actually holds: the
/// rendered config must carry no off-box endpoint, and an off-box classifier
/// must have degraded to the heuristic.
async fn local_only_rows(site: &Site, client: &reqwest::Client) -> Vec<DoctorRow> {
    let enabled = site
        .gateway_map()
        .and_then(|g| g.get(YamlValue::from("local_only")))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return Vec::new();
    }
    let mut out = Vec::new();

    let cloud: Vec<String> = site
        .models_map()
        .map(|models| {
            models
                .iter()
                .filter(|(_, v)| {
                    v.as_mapping()
                        .and_then(|m| m.get(YamlValue::from("cloud")))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                })
                .filter_map(|(k, _)| k.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    out.push(DoctorRow::new(
        "local-only models",
        true,
        if cloud.is_empty() {
            "no cloud models configured".to_string()
        } else {
            format!("{} excluded at render", cloud.join(", "))
        },
    ));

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
                    "local-only rendered",
                    offenders.is_empty(),
                    if offenders.is_empty() {
                        "no cloud endpoints in rendered config".to_string()
                    } else {
                        format!("off-box api_base: {}", offenders.join(", "))
                    },
                ));
            }
            Err(e) => out.push(DoctorRow::new(
                "local-only rendered",
                false,
                format!("cannot parse {}: {e}", rendered.display()),
            )),
        },
        Err(_) => out.push(DoctorRow::new(
            "local-only rendered",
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
        "local-only decisioning",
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
/// (llama-swap) the last `-c`/`--ctx-size` on the launch command — the value
/// llama-server actually runs with — or (llama.cpp `/props`) the server's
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

/// llama-server's argument parser takes the *last* `-c`/`--ctx-size` on the
/// command line, so parse the final occurrence, not the first.
fn context_from_cmdline(cmd: &str) -> Option<u64> {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let mut found = None;
    let mut i = 0;
    while i + 1 < tokens.len() {
        if matches!(tokens[i], "-c" | "--ctx-size") {
            if let Ok(n) = tokens[i + 1].parse::<u64>() {
                found = Some(n);
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    found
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
            return Some(ServedSnapshot::Models(arr.clone()));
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

    for (key, value) in models {
        let Some(name) = key.as_str() else { continue };
        if value
            .as_mapping()
            .and_then(|m| m.get(YamlValue::from("cloud")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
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
        let (_r, _g, dir) = setup_env();
        let site = site_with_key(dir.path(), Some("sk-yaml"));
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
        let (_r, _g, dir) = setup_env();
        let site = site_with_key(dir.path(), Some("sk-yaml"));
        write_key_file(dir.path(), "sk-file");
        let resolved = resolve_master_key(Some(&site.path)).unwrap();
        assert_eq!(resolved.source, MasterKeySource::File);
        assert!(master_key_row(Some(&resolved)).is_none());
    }

    #[test]
    fn env_sourced_key_produces_no_row() {

                let (_r, _g, dir) = setup_env();
        let site = site_with_key(dir.path(), Some("sk-yaml"));
        write_key_file(dir.path(), "sk-file");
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

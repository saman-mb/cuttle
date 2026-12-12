use serde_yaml_ng::Value as YamlValue;
use std::fs;
use std::time::Duration;

use crate::schema::Site;

#[derive(Debug, Clone)]
pub struct DoctorRow {
    pub name: String,
    pub ok: bool,
    pub detail: String,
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
    let key = gateway
        .and_then(|g| g.get(YamlValue::from("master_key")))
        .and_then(|v| v.as_str())
        .unwrap_or("sk-local-gateway")
        .to_string();

    let mut rows = Vec::new();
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
    rows.push(DoctorRow {
        name: format!("gateway :{port}"),
        ok,
        detail,
    });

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
                    rows.push(DoctorRow {
                        name: format!("{host}/{backend}"),
                        ok: true,
                        detail: "supervised, starts on demand".to_string(),
                    });
                    continue;
                }
                rows.push(DoctorRow {
                    name: format!("{host}/{backend}"),
                    ok: b_ok,
                    detail: b_detail,
                });
                if backend == "omlx" && b_ok {
                    rows.extend(omlx_context_rows(&client, site, host, backend, url).await);
                }
            }
        }
    }

    rows.extend(local_only_rows(site, &client).await);
    for c in crate::cache_guard::enforce_engine_cache_caps(site, false).await {
        rows.push(DoctorRow {
            name: c.name,
            ok: c.ok,
            detail: c.detail,
        });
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
        out.push(DoctorRow {
            name: format!("{} bandwidth", host.name),
            ok: bw.verified && !bw.is_fallback,
            detail: bw.summary(),
        });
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
            out.push(DoctorRow {
                name: "preflight memory/KV".to_string(),
                ok: true,
                detail,
            });
        } else {
            for err in &preflight.errors {
                out.push(DoctorRow {
                    name: "preflight memory/KV".to_string(),
                    ok: false,
                    detail: err.clone(),
                });
            }
        }
        for sb in &preflight.standby_budgets {
            if sb.ok {
                out.push(DoctorRow {
                    name: format!("{} warm-standby", sb.host),
                    ok: true,
                    detail: sb.reason.clone(),
                });
            }
        }

        let audit = crate::fit::audit_fleet(site);
        for skip in &audit.skipped_hosts {
            if skip.is_fallback_bandwidth {
                out.push(DoctorRow {
                    name: format!("{} fleet audit", skip.host),
                    ok: true,
                    detail: format!("skipped (fallback bandwidth): {}", skip.reason),
                });
            }
        }
        for s in &audit.suggestions {
            out.push(DoctorRow {
                name: format!("{}/{} upgrade", s.host, s.current_model),
                ok: true,
                detail: format!(
                    "consider {} ({}) — {}",
                    s.candidate_name, s.candidate_params, s.reason
                ),
            });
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
    out.push(DoctorRow {
        name: "local-only models".to_string(),
        ok: true,
        detail: if cloud.is_empty() {
            "no cloud models configured".to_string()
        } else {
            format!("{} excluded at render", cloud.join(", "))
        },
    });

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
                out.push(DoctorRow {
                    name: "local-only rendered".to_string(),
                    ok: offenders.is_empty(),
                    detail: if offenders.is_empty() {
                        "no cloud endpoints in rendered config".to_string()
                    } else {
                        format!("off-box api_base: {}", offenders.join(", "))
                    },
                });
            }
            Err(e) => out.push(DoctorRow {
                name: "local-only rendered".to_string(),
                ok: false,
                detail: format!("cannot parse {}: {e}", rendered.display()),
            }),
        },
        Err(_) => out.push(DoctorRow {
            name: "local-only rendered".to_string(),
            ok: false,
            detail: format!(
                "{} missing — run `cuttle apply` to render",
                rendered.display()
            ),
        }),
    }

    let decisioning = site
        .get("decisioning")
        .and_then(|v| v.as_mapping())
        .and_then(|d| d.get(YamlValue::from("base_url")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    out.push(DoctorRow {
        name: "local-only decisioning".to_string(),
        ok: true,
        detail: if decisioning.is_empty() || crate::render::host_is_local(decisioning) {
            "local".to_string()
        } else {
            "off-box — the router degrades to the heuristic".to_string()
        },
    });

    let _ = client;
    out
}

/// Compare each declared placement context with what the engine actually runs.
/// oMLX defaults to a 32k window, so a declared 1M-context model can silently
/// be served at 32k and reject real prompts.
async fn omlx_context_rows(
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
    let mut data = None;
    for candidate in candidates(base.trim_end_matches('/')) {
        let url = format!("{candidate}/admin/api/models");
        let Ok(resp) = client.get(&url).timeout(Duration::from_secs(2)).send().await else {
            continue;
        };
        if let Ok(json) = resp.json::<serde_json::Value>().await {
            data = Some(json);
            break;
        }
    }
    let Some(data) = data else { return out };
    let Some(arr) = data.get("models").and_then(|v| v.as_array()) else {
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
            let Some(declared) = placement
                .get(YamlValue::from("context"))
                .and_then(|v| v.as_u64())
            else {
                continue;
            };
            let model_id = placement
                .get(YamlValue::from("model_id"))
                .and_then(|v| v.as_str())
                .unwrap_or(name);
            let effective = arr
                .iter()
                .find(|m| m.get("id").and_then(|v| v.as_str()) == Some(model_id))
                .and_then(|m| m.get("settings"))
                .and_then(|s| s.get("max_context_window"))
                .and_then(|v| v.as_u64());
            let row = match effective {
                Some(ctx) if ctx < declared => DoctorRow {
                    name: format!("{host}/{model_id} context"),
                    ok: false,
                    detail: format!(
                        "engine runs {ctx} tokens but cluster.yaml declares {declared}; long prompts will be rejected"
                    ),
                },
                Some(ctx) => DoctorRow {
                    name: format!("{host}/{model_id} context"),
                    ok: true,
                    detail: format!("{ctx} tokens"),
                },
                None => DoctorRow {
                    name: format!("{host}/{model_id} context"),
                    ok: false,
                    detail: format!("engine reports no max_context_window; declared {declared}"),
                },
            };
            out.push(row);
        }
    }
    out
}

pub fn print_report(rows: &[DoctorRow]) {    let width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0) + 2;
    for r in rows {
        let mark = if r.ok { "OK" } else { "FAIL" };
        println!("{mark:<4} {:<width$} {}", r.name, r.detail);
    }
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
                name: "cuttle-router untracked".to_string(),
                ok: false,
                detail: format!(
                    "pid {pid} holds gateway port {gw} but the daemon does not track it; `cuttle up` adopts it or `cuttle down` stops it"
                ),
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
                name: format!("{} untracked", child.name),
                ok: false,
                detail: format!(
                    "pid {pid} holds port {} but the daemon does not track it; `cuttle up` adopts it or `cuttle down` stops it",
                    child.port
                ),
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
                name: format!("{host}/{backend} autostart"),
                ok: false,
                detail: format!(
                    "{backend} has no login autostart; it will not survive a reboot. Install a login item or LaunchAgent for it."
                ),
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
        assert!(row.detail.contains("reboot"), "{row:?}");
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

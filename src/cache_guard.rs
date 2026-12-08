//! Generic, cluster-agnostic disk cache caps for local LLM engines.
//!
//! Engines such as oMLX, MTPLX, and LM Studio / Bionic often default their
//! SSD KV / prompt cache budgets to `"auto"` (which can grow to 50% of free
//! SSD space). `cuttle up` / `cuttle apply` automatically caps any unbounded
//! local engine cache at `DEFAULT_ENGINE_CACHE_MAX_GB` (or
//! `routing.policy.engine_cache_max_gb`), without overriding tighter user caps.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;

use crate::render::host_is_local;
use crate::schema::Site;

pub const DEFAULT_ENGINE_CACHE_MAX_GB: u64 = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheCheckRow {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub updated: bool,
}

pub fn configured_cache_cap_gb(site: &Site) -> u64 {
    site.routing_map()
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|p| p.get(YamlValue::from("engine_cache_max_gb")))
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_ENGINE_CACHE_MAX_GB)
}

fn is_unbounded(raw: Option<&str>) -> bool {
    match raw.map(str::trim) {
        None | Some("") => true,
        Some(s) => s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("unlimited"),
    }
}

/// Inspect (and optionally cap when `fix == true`) all configured engine caches.
pub async fn enforce_engine_cache_caps(site: &Site, fix: bool) -> Vec<CacheCheckRow> {
    let cap_gb = configured_cache_cap_gb(site);
    if cap_gb == 0 {
        return Vec::new();
    }

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("cache guard http client");

    let home = dirs::home_dir();
    let mut rows = Vec::new();
    let mut seen_backends: HashSet<(String, String)> = HashSet::new();

    let Some(hosts) = site.hosts_map() else {
        return rows;
    };

    for (hk, hv) in hosts {
        let Some(host) = hk.as_str() else { continue };
        let Some(backends) = hv
            .as_mapping()
            .and_then(|m| m.get(YamlValue::from("backend")))
            .and_then(|v| v.as_mapping())
        else {
            continue;
        };

        for (bk, bv) in backends {
            let Some(backend) = bk.as_str() else { continue };
            let Some(bmap) = bv.as_mapping() else { continue };
            let control_url = bmap
                .get(YamlValue::from("control_url"))
                .or_else(|| bmap.get(YamlValue::from("gateway_url")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let is_local = control_url.is_empty() || host_is_local(control_url);

            if !seen_backends.insert((host.to_string(), backend.to_string())) {
                continue;
            }

            match backend {
                "omlx" if !control_url.is_empty() => {
                    let omlx_cfg = home.as_ref().map(|h| h.join(".omlx").join("settings.json"));
                    let row = check_or_cap_omlx(
                        &client,
                        host,
                        control_url,
                        is_local.then_some(omlx_cfg).flatten().as_deref(),
                        cap_gb,
                        fix,
                    )
                    .await;
                    if let Some(r) = row {
                        rows.push(r);
                    }
                }
                "mtplx" if is_local => {
                    if let Some(ref h) = home {
                        let cfg_path = h.join(".mtplx").join("config.toml");
                        if let Some(r) = check_or_cap_mtplx(host, &cfg_path, cap_gb, fix) {
                            rows.push(r);
                        }
                    }
                }
                "lmstudio" if is_local => {
                    if let Some(ref h) = home {
                        let cfg_path = h.join(".lmstudio").join("settings.json");
                        if let Some(r) = check_or_cap_lmstudio(host, &cfg_path, cap_gb, fix) {
                            rows.push(r);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    rows
}

pub async fn check_or_cap_omlx(
    client: &reqwest::Client,
    host: &str,
    control_url: &str,
    local_settings_path: Option<&Path>,
    cap_gb: u64,
    fix: bool,
) -> Option<CacheCheckRow> {
    let base = control_url.trim_end_matches('/');
    let get_url = format!("{base}/admin/api/global-settings");
    let target_str = format!("{cap_gb}GB");
    let label = format!("{host}/omlx SSD cache cap");

    if let Ok(resp) = client.get(&get_url).send().await {
        if resp.status().is_success() {
            if let Ok(json) = resp.json::<JsonValue>().await {
                let current = json
                    .get("cache")
                    .and_then(|c| c.get("ssd_cache_max_size"))
                    .and_then(|v| v.as_str());
                if !is_unbounded(current) {
                    return Some(CacheCheckRow {
                        name: label,
                        ok: true,
                        detail: format!("ssd_cache_max_size = {}", current.unwrap_or("")),
                        updated: false,
                    });
                }
                if !fix {
                    return Some(CacheCheckRow {
                        name: label,
                        ok: false,
                        detail: format!(
                            "ssd_cache_max_size is '{}' (unbounded); run `cuttle apply` to cap at {target_str}",
                            current.unwrap_or("unset")
                        ),
                        updated: false,
                    });
                }
                let post_url = format!("{base}/admin/api/global-settings");
                let res = client
                    .post(&post_url)
                    .json(&serde_json::json!({ "ssd_cache_max_size": target_str }))
                    .send()
                    .await;
                if let Ok(pr) = res {
                    if pr.status().is_success() {
                        return Some(CacheCheckRow {
                            name: label,
                            ok: true,
                            detail: format!("capped 'auto' -> {target_str} (live + settings.json)"),
                            updated: true,
                        });
                    }
                }
            }
        }
    }

    let path = local_settings_path?;
    let raw = std::fs::read_to_string(path).ok()?;
    let mut doc: JsonValue = serde_json::from_str(&raw).ok()?;
    let current = doc
        .get("cache")
        .and_then(|c| c.get("ssd_cache_max_size"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if !is_unbounded(current.as_deref()) {
        return Some(CacheCheckRow {
            name: label,
            ok: true,
            detail: format!("ssd_cache_max_size = {}", current.unwrap_or_default()),
            updated: false,
        });
    }
    if !fix {
        return Some(CacheCheckRow {
            name: label,
            ok: false,
            detail: format!(
                "ssd_cache_max_size is '{}' (unbounded); run `cuttle apply` to cap at {target_str}",
                current.as_deref().unwrap_or("unset")
            ),
            updated: false,
        });
    }
    let obj = doc.as_object_mut()?;
    let cache_val = obj
        .entry("cache")
        .or_insert_with(|| JsonValue::Object(Default::default()));
    if let Some(cache_obj) = cache_val.as_object_mut() {
        cache_obj.insert("ssd_cache_max_size".into(), JsonValue::String(target_str.clone()));
    }
    if write_json_atomic(path, &doc).is_ok() {
        return Some(CacheCheckRow {
            name: label,
            ok: true,
            detail: format!("capped 'auto' -> {target_str} in {}", path.display()),
            updated: true,
        });
    }
    None
}

pub fn check_or_cap_mtplx(
    host: &str,
    config_path: &Path,
    cap_gb: u64,
    fix: bool,
) -> Option<CacheCheckRow> {
    if !config_path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(config_path).ok()?;
    let label = format!("{host}/mtplx SSD cache cap");
    let target_str = format!("{cap_gb}G");

    let mut found_val: Option<String> = None;
    let mut updated_lines: Vec<String> = Vec::new();
    let mut saw_key = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ssd_session_cache_max_size") {
            if let Some((_, rhs)) = rest.split_once('=') {
                saw_key = true;
                let clean = rhs.trim().trim_matches('"').trim_matches('\'').to_string();
                found_val = Some(clean.clone());
                if is_unbounded(Some(&clean)) && fix {
                    updated_lines.push(format!("ssd_session_cache_max_size = \"{target_str}\""));
                    continue;
                }
            }
        }
        updated_lines.push(line.to_string());
    }

    if !is_unbounded(found_val.as_deref()) {
        return Some(CacheCheckRow {
            name: label,
            ok: true,
            detail: format!("ssd_session_cache_max_size = {}", found_val.unwrap_or_default()),
            updated: false,
        });
    }
    if !fix {
        return Some(CacheCheckRow {
            name: label,
            ok: false,
            detail: format!(
                "ssd_session_cache_max_size is '{}' — run `cuttle apply` to cap at {target_str}",
                found_val.as_deref().unwrap_or("unset")
            ),
            updated: false,
        });
    }
    if !saw_key {
        updated_lines.push(format!("ssd_session_cache_max_size = \"{target_str}\""));
    }
    let mut out = updated_lines.join("\n");
    if raw.ends_with('\n') || !out.ends_with('\n') {
        out.push('\n');
    }
    if write_bytes_atomic(config_path, out.as_bytes()).is_ok() {
        return Some(CacheCheckRow {
            name: label,
            ok: true,
            detail: format!("capped 'auto'/unset -> {target_str} in {}", config_path.display()),
            updated: true,
        });
    }
    None
}

pub fn check_or_cap_lmstudio(
    host: &str,
    settings_path: &Path,
    cap_gb: u64,
    fix: bool,
) -> Option<CacheCheckRow> {
    if !settings_path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(settings_path).ok()?;
    let mut doc: JsonValue = serde_json::from_str(&raw).ok()?;
    let label = format!("{host}/lmstudio cache cap");
    let current = doc.get("omlxPromptCacheMaxSizeGiB");

    let unbounded = match current {
        None | Some(JsonValue::Null) => true,
        Some(JsonValue::String(s)) => is_unbounded(Some(s)),
        Some(JsonValue::Number(n)) => n.as_u64() == Some(0),
        _ => false,
    };

    if !unbounded {
        return Some(CacheCheckRow {
            name: label,
            ok: true,
            detail: format!("omlxPromptCacheMaxSizeGiB = {}", current.unwrap()),
            updated: false,
        });
    }
    if !fix {
        return Some(CacheCheckRow {
            name: label,
            ok: false,
            detail: format!(
                "omlxPromptCacheMaxSizeGiB is unbounded — run `cuttle apply` to cap at {cap_gb} GiB"
            ),
            updated: false,
        });
    }
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("omlxPromptCacheMaxSizeGiB".into(), serde_json::json!(cap_gb));
    }
    if write_json_atomic(settings_path, &doc).is_ok() {
        return Some(CacheCheckRow {
            name: label,
            ok: true,
            detail: format!("capped -> {cap_gb} GiB in {}", settings_path.display()),
            updated: true,
        });
    }
    None
}

fn write_json_atomic(path: &Path, doc: &JsonValue) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(doc)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_bytes_atomic(path, &bytes)
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Json, Router};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn omlx_cap_converts_auto_and_preserves_tighter_cap() {
        let cap_state = Arc::new(Mutex::new("auto".to_string()));
        let cs_get = cap_state.clone();
        let cs_post = cap_state.clone();

        let app = Router::new().route(
            "/admin/api/global-settings",
            get(move || {
                let val = cs_get.lock().unwrap().clone();
                async move { Json(serde_json::json!({ "cache": { "ssd_cache_max_size": val } })) }
            })
            .post(move |Json(body): Json<JsonValue>| {
                let s = body
                    .get("ssd_cache_max_size")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                *cs_post.lock().unwrap() = s;
                async { Json(serde_json::json!({ "success": true })) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");

        let check = check_or_cap_omlx(&client, "studio", &base, None, 32, false)
            .await
            .unwrap();
        assert!(!check.ok);

        let fixed = check_or_cap_omlx(&client, "studio", &base, None, 32, true)
            .await
            .unwrap();
        assert!(fixed.ok && fixed.updated);
        assert_eq!(*cap_state.lock().unwrap(), "32GB");

        // Tighter existing cap ("16GB") must not be overwritten.
        *cap_state.lock().unwrap() = "16GB".to_string();
        let kept = check_or_cap_omlx(&client, "studio", &base, None, 32, true)
            .await
            .unwrap();
        assert!(kept.ok && !kept.updated);
        assert_eq!(*cap_state.lock().unwrap(), "16GB");
    }

    #[test]
    fn mtplx_and_lmstudio_cap_auto_and_keep_tighter_values() {
        let dir = tempfile::tempdir().unwrap();

        let mtplx_auto = dir.path().join("mtplx_auto.toml");
        std::fs::write(&mtplx_auto, "ssd_session_cache_max_size = \"auto\"\n").unwrap();
        let r1 = check_or_cap_mtplx("studio", &mtplx_auto, 32, true).unwrap();
        assert!(r1.ok && r1.updated);
        assert!(std::fs::read_to_string(&mtplx_auto)
            .unwrap()
            .contains("\"32G\""));

        let mtplx_tight = dir.path().join("mtplx_tight.toml");
        std::fs::write(&mtplx_tight, "ssd_session_cache_max_size = \"16G\"\n").unwrap();
        let r2 = check_or_cap_mtplx("studio", &mtplx_tight, 32, true).unwrap();
        assert!(r2.ok && !r2.updated);

        let lms_auto = dir.path().join("lms_auto.json");
        std::fs::write(&lms_auto, "{\"omlxPromptCacheMaxSizeGiB\": \"auto\"}").unwrap();
        let r3 = check_or_cap_lmstudio("studio", &lms_auto, 32, true).unwrap();
        assert!(r3.ok && r3.updated);
        assert!(std::fs::read_to_string(&lms_auto)
            .unwrap()
            .contains("32"));

        let lms_tight = dir.path().join("lms_tight.json");
        std::fs::write(&lms_tight, "{\"omlxPromptCacheMaxSizeGiB\": 20}").unwrap();
        let r4 = check_or_cap_lmstudio("studio", &lms_tight, 32, true).unwrap();
        assert!(r4.ok && !r4.updated);
    }
}

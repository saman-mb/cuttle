pub mod claude;
pub mod codex;
pub mod opencode;
pub mod pi;
pub mod readiness;
pub mod receipt;
pub mod skill_clients;
pub mod swarm;

pub use claude::ClaudeInstallResult;
pub use codex::CodexInstallResult;
pub use opencode::OpencodeInstallResult;
pub use pi::{install_pi, pi_config, uninstall_pi, PiInstallResult, PiUninstallResult};

use anyhow::Result;
use chrono::Local;

use serde_yaml_ng::Value as YamlValue;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model_families::{classify_family, family_defaults, merge_defaults, ModelDecl};
use crate::schema::Site;

/// Result of checking whether a Cuttle gateway answers on `/v1/models`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayCheck {
    Ok { url: String, status: u16 },
    AuthRejected { url: String, status: u16 },
    HttpError { url: String, status: u16 },
    Unreachable { url: String, error: String },
}

pub fn gateway_port(site: &Site) -> u64 {
    site.gateway_map()
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_u64())
        .unwrap_or(4000)
}

/// Root gateway URL without a trailing slash or `/v1` suffix.
pub fn gateway_base_url(site: &Site) -> String {
    if let Some(base) = site
        .gateway_map()
        .and_then(|g| g.get(YamlValue::from("public_base")))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let trimmed = base.trim_end_matches('/');
        let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
        return root.trim_end_matches('/').to_string();
    }
    format!("http://127.0.0.1:{}", gateway_port(site))
}

/// OpenAI-compatible gateway base URL ending in `/v1`.
pub fn gateway_v1_url(site: &Site) -> String {
    format!("{}/v1", gateway_base_url(site))
}

/// Explicit `gateway.master_key` from `cluster.yaml`, if non-empty.
pub fn raw_gateway_master_key(site: &Site) -> Option<String> {
    site.gateway_map()
        .and_then(|g| g.get(YamlValue::from("master_key")))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Gateway master key, falling back to `"sk-local-gateway"` like OpenCode/Pi.
pub fn gateway_master_key(site: &Site) -> String {
    crate::schema::resolve_master_key(None).ok().map(|key| key.key)
        .or_else(|| raw_gateway_master_key(site))
        .unwrap_or_else(|| "sk-local-gateway".to_string())
}

/// Probe `<base_url>/v1/models` with optional Bearer authentication.
pub async fn verify_gateway(base_url: &str, api_key: Option<&str>) -> GatewayCheck {
    probe_gateway(base_url, api_key, None).await
}

pub(crate) async fn verify_site_gateway(site: &Site) -> GatewayCheck {
    probe_gateway(&gateway_base_url(site), None, Some(site)).await
}

async fn probe_gateway(base_url: &str, api_key: Option<&str>, site: Option<&Site>) -> GatewayCheck {
    let root = base_url.trim_end_matches('/');
    let root = root.strip_suffix("/v1").unwrap_or(root);
    let url = format!("{root}/v1/models");
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return GatewayCheck::Unreachable {
                url,
                error: e.to_string(),
            }
        }
    };
    let mut req = client.get(&url);
    if let Some(site) = site {
        req = crate::credentials::gateway(req, site);
    } else if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if resp.status().is_success() {
                GatewayCheck::Ok { url, status }
            } else if status == 401 || status == 403 {
                GatewayCheck::AuthRejected { url, status }
            } else {
                GatewayCheck::HttpError { url, status }
            }
        }
        Err(e) => GatewayCheck::Unreachable {
            url,
            error: e.to_string(),
        },
    }
}

// ---- capability derivation (issue #73, on #74's family table) ----

/// Capability facts derived for one served model: site-declared fields
/// merged over #74's family defaults. `None` means still unknown and must
/// never be read as a negative claim.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ModelCapabilities {
    pub context: Option<u64>,
    pub vision: Option<bool>,
}

/// The context `site` declares for `name`: the widest placement-level
/// `context`, else the model-level `context` (the same rule the rendered
/// harness cards use).
fn declared_context(site: &Site, name: &str) -> Option<u64> {
    let placement_widest = site
        .placements(name)
        .iter()
        .filter_map(|p| p.get(YamlValue::from("context")).and_then(|v| v.as_u64()))
        .max();
    let model_level = site
        .models_map()?
        .get(YamlValue::from(name))
        .and_then(|v| v.as_mapping())
        .and_then(|m| m.get(YamlValue::from("context")))
        .and_then(|v| v.as_u64());
    placement_widest.or(model_level)
}

/// The `vision` boolean `site` declares on the model, if any. A declared
/// `false` is a claim too -- it is what makes text-only cards differ.
fn declared_vision(site: &Site, name: &str) -> Option<bool> {
    site.models_map()?
        .get(YamlValue::from(name))
        .and_then(|v| v.as_mapping())
        .and_then(|m| m.get(YamlValue::from("vision")))
        .and_then(|v| v.as_bool())
}

/// Declared site facts merged over #74's family defaults: declared wins,
/// family defaults fill the gaps, still-unknown stays `None`.
pub(crate) fn model_capabilities(site: &Site, name: &str) -> ModelCapabilities {
    let declared = ModelDecl {
        model_id: name.to_string(),
        context: declared_context(site, name),
        vision: declared_vision(site, name),
    };
    let defaults = family_defaults(classify_family(name));
    let merged = merge_defaults(&declared, &defaults);
    ModelCapabilities {
        // merge_defaults passes declared facts through; the `.or` fills the
        // `None` gaps from the family defaults (idempotent if #74 later
        // folds the gap-fill into merge_defaults itself).
        context: merged.context.or(defaults.context),
        vision: merged.vision.or(defaults.vision),
    }
}

pub(crate) fn write_atomic_text(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(text.as_bytes())?;
    tmp.persist(path)?;
    Ok(())
}

pub(crate) fn backup_before_write(path: &Path, tag: &str) -> Result<PathBuf> {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let mut backup = path.with_file_name(format!("{fname}.bak-{tag}-{stamp}"));
    if backup.exists() {
        let precise = Local::now().format("%Y%m%d-%H%M%S%.3f");
        backup = path.with_file_name(format!("{fname}.bak-{tag}-{precise}"));
    }
    let mut n = 1u32;
    while backup.exists() {
        let precise = Local::now().format("%Y%m%d-%H%M%S%.3f");
        backup = path.with_file_name(format!("{fname}.bak-{tag}-{precise}-{n}"));
        n += 1;
    }
    fs::copy(path, &backup)?;
    Ok(backup)
}

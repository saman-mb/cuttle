//! Configure OpenCode for a cuttle gateway: detect its config, merge the
//! `litellm` provider, back up, and never touch anything else in the file.

use anyhow::{anyhow, Result};
use chrono::Local;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

use crate::proc;
use crate::render::render_opencode;
use crate::schema::Site;

#[derive(Debug, Clone)]
pub struct OpencodeInstallResult {
    pub path: PathBuf,
    pub actions: Vec<String>,
    pub backups: Vec<PathBuf>,
    pub url: String,
}

pub fn config_path() -> PathBuf {
    proc::home_dir().join(".config").join("opencode").join("opencode.json")
}

/// A harness only counts as detected when its config file is there — the
/// directory alone could belong to a different install.
pub fn detected() -> bool {
    config_path().exists()
}

fn write_atomic(path: &Path, root: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(root)?;
    text.push('\n');
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config.json".into()),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn provider_block(site: &Site) -> Result<Value> {
    let rendered = render_opencode(site);
    rendered
        .get("provider")
        .and_then(|p| p.get("litellm"))
        .cloned()
        .ok_or_else(|| anyhow!("could not build the OpenCode provider block"))
}

pub fn install(
    site: &Site,
    path: Option<&Path>,
    dry_run: bool,
) -> Result<OpencodeInstallResult> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    let mut provider = provider_block(site)?;
    provider["options"]["apiKey"] = json!(super::gateway_master_key(site));
    provider["options"]["baseURL"] = json!(super::gateway_v1_url(site));
    let url = provider
        .get("options")
        .and_then(|o| o.get("baseURL"))
        .and_then(|v| v.as_str())
        .unwrap_or("http://localhost:4000/v1")
        .to_string();

    let mut root = if path.exists() {
        let text = fs::read_to_string(&path)?;
        serde_json::from_str::<Value>(&text).map_err(|e| {
            anyhow!(
                "{} is not plain JSON ({e}); merge the provider manually to avoid corrupting it",
                path.display()
            )
        })?
    } else {
        json!({})
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("{} must contain a JSON object", path.display()))?;
    let providers = obj
        .entry("provider")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| anyhow!("{}: 'provider' must be an object", path.display()))?;
    let existed = providers.insert("litellm".into(), provider).is_some();

    let mut actions = Vec::new();
    actions.push(format!(
        "{}{} provider 'litellm' in {}",
        if existed { "replace" } else { "add" },
        "",
        path.display()
    ));
    let mut backups = Vec::new();
    if !dry_run {
        if path.exists() {
            let stamp = Local::now().format("%Y%m%d-%H%M%S");
            let backup = path.with_file_name(format!("opencode.json.bak-cuttle-{stamp}"));
            fs::copy(&path, &backup)?;
            backups.push(backup);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_atomic(&path, &root)?;
        actions.push(format!("wrote {}", path.display()));
    }

    Ok(OpencodeInstallResult {
        path,
        actions,
        backups,
        url,
    })
}

pub fn uninstall(path: Option<&Path>) -> Result<bool> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    if !path.exists() {
        return Ok(false);
    }
    let text = fs::read_to_string(&path)?;
    let mut root: Value = serde_json::from_str(&text)?;
    let removed = root
        .get_mut("provider")
        .and_then(|p| p.as_object_mut())
        .and_then(|p| p.remove("litellm"))
        .is_some();
    if removed {
        let stamp = Local::now().format("%Y%m%d-%H%M%S%.3f");
        let backup = path.with_file_name(format!(
            "opencode.json.bak-cuttle-removing-{stamp}"
        ));
        fs::copy(&path, &backup)?;
        write_atomic(&path, &root)?;
    }
    Ok(removed)
}

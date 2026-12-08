//! Configure Claude Code for a cuttle gateway: detect Claude Code, merge
//! only the cuttle `env` keys into `~/.claude/settings.json`, back up before
//! mutating, and leave every other setting untouched.

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

use crate::harness::{backup_before_write, gateway_base_url, gateway_master_key, write_atomic_text};
use crate::proc;
use crate::schema::Site;

pub const MANAGED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];

#[derive(Debug, Clone)]
pub struct ClaudeInstallResult {
    pub path: PathBuf,
    pub actions: Vec<String>,
    pub backups: Vec<PathBuf>,
    pub url: String,
    pub changed: bool,
}

pub fn config_dir() -> PathBuf {
    proc::home_dir().join(".claude")
}

pub fn config_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn detected_with(dir: &Path, has_bin: bool) -> bool {
    dir.is_dir() || has_bin
}

/// Claude Code is detected when `~/.claude/` exists or `claude` is on `PATH`.
pub fn detected() -> bool {
    detected_with(&config_dir(), which::which("claude").is_ok())
}

pub fn desired_env(site: &Site) -> Vec<(&'static str, String)> {
    vec![
        ("ANTHROPIC_BASE_URL", gateway_base_url(site)),
        ("ANTHROPIC_AUTH_TOKEN", gateway_master_key(site)),
        ("ANTHROPIC_MODEL", "auto".to_string()),
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "auto".to_string()),
    ]
}

/// True when `settings.json` points Claude Code at this site's cuttle gateway.
pub fn is_configured(site: &Site, path: Option<&Path>) -> bool {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    let expected_url = gateway_base_url(site);
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("env").and_then(|e| e.as_object()).cloned())
        .is_some_and(|env| {
            env.get("ANTHROPIC_BASE_URL").and_then(|v| v.as_str()) == Some(expected_url.as_str())
                && env
                    .get("ANTHROPIC_AUTH_TOKEN")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty())
        })
}

pub fn install(
    site: &Site,
    path: Option<&Path>,
    dry_run: bool,
) -> Result<ClaudeInstallResult> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    let url = gateway_base_url(site);
    let desired = desired_env(site);

    let file_existed = path.exists();
    let mut root = if file_existed {
        let text = fs::read_to_string(&path)?;
        if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(&text).map_err(|e| {
                anyhow!(
                    "{} is not valid JSON ({e}); merge the cuttle env keys manually to avoid corrupting it",
                    path.display()
                )
            })?
        }
    } else {
        json!({})
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("{} must contain a JSON object", path.display()))?;
    let env = obj
        .entry("env")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| anyhow!("{}: 'env' must be a JSON object", path.display()))?;

    let mut had_any = false;
    let mut changed = !file_existed;
    for (k, v) in &desired {
        match env.get(*k) {
            Some(existing) => {
                had_any = true;
                if existing.as_str() != Some(v.as_str()) {
                    changed = true;
                }
            }
            None => {
                changed = true;
            }
        }
    }

    if !changed {
        return Ok(ClaudeInstallResult {
            actions: vec![format!(
                "claude settings already up to date in {}",
                path.display()
            )],
            backups: Vec::new(),
            path,
            url,
            changed: false,
        });
    }

    for (k, v) in desired {
        env.insert(k.to_string(), Value::String(v));
    }

    let mut actions = vec![format!(
        "{} cuttle env in {}",
        if had_any { "update" } else { "add" },
        path.display()
    )];
    let mut backups = Vec::new();
    if !dry_run {
        if file_existed {
            backups.push(backup_before_write(&path, "cuttle")?);
        }
        let mut text = serde_json::to_string_pretty(&root)?;
        text.push('\n');
        write_atomic_text(&path, &text)?;
        actions.push(format!("wrote {}", path.display()));
    }

    Ok(ClaudeInstallResult {
        path,
        actions,
        backups,
        url,
        changed: true,
    })
}

pub fn uninstall(path: Option<&Path>) -> Result<bool> {
    let path = path.map(Path::to_path_buf).unwrap_or_else(config_path);
    if !path.exists() {
        return Ok(false);
    }
    let text = fs::read_to_string(&path)?;
    let mut root: Value = serde_json::from_str(&text).map_err(|e| {
        anyhow!(
            "{} is not valid JSON ({e}); remove the cuttle env keys manually",
            path.display()
        )
    })?;
    let mut removed = false;
    let mut remove_empty_env = false;
    if let Some(env) = root.get_mut("env").and_then(|e| e.as_object_mut()) {
        for key in MANAGED_ENV_KEYS {
            if env.remove(*key).is_some() {
                removed = true;
            }
        }
        if removed && env.is_empty() {
            remove_empty_env = true;
        }
    }
    if remove_empty_env {
        if let Some(obj) = root.as_object_mut() {
            obj.remove("env");
        }
    }
    if removed {
        backup_before_write(&path, "cuttle-removing")?;
        let mut out = serde_json::to_string_pretty(&root)?;
        out.push('\n');
        write_atomic_text(&path, &out)?;
    }
    Ok(removed)
}

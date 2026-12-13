//! Configure Claude Code for a cuttle gateway: detect Claude Code, merge
//! only the cuttle `env` keys into `~/.claude/settings.json`, back up before
//! mutating, and leave every other setting untouched.

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

use crate::harness::{
    backup_before_write, gateway_base_url, gateway_master_key, receipt, write_atomic_text,
};
use crate::proc;
use crate::schema::Site;

pub const MANAGED_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];

/// Gateway-connector keys: a re-install always refreshes these (#72).
const GATEWAY_ENV_KEYS: &[&str] = &["ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN"];

/// Model-projection keys: once the user moves them off cuttle's recorded
/// projection, a re-install never clobbers the override (#72).
const MODEL_ENV_KEYS: &[&str] = &["ANTHROPIC_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL"];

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

    // #72: split the desired writes into connector-owned gateway keys
    // (always refreshed) and model-projection keys (left alone once the
    // user has moved them off cuttle's recorded projection).
    let existing_receipt = receipt::load_receipt(&path);
    let mut left_alone = Vec::new();
    let mut writes: Vec<(&'static str, String)> = Vec::new();
    for (k, v) in &desired {
        let overridden = !GATEWAY_ENV_KEYS.contains(k)
            && MODEL_ENV_KEYS.contains(k)
            && existing_receipt.as_ref().is_some_and(|r| {
                r.projection.get(*k).is_some_and(|proj| {
                    env.get(*k).is_some_and(|cur| cur != proj)
                })
            });
        if overridden {
            left_alone.push((
                *k,
                env.get(*k)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            ));
            continue;
        }
        writes.push((*k, v.clone()));
    }

    let mut had_any = false;
    let mut changed = !file_existed;
    for (k, v) in &writes {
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
        let mut actions = vec![format!(
            "claude settings already up to date in {}",
            path.display()
        )];
        for (k, v) in &left_alone {
            actions.push(format!("user override, left alone: {k}={v}"));
        }
        return Ok(ClaudeInstallResult {
            actions,
            backups: Vec::new(),
            path,
            url,
            changed: false,
        });
    }

    let mut actions = vec![format!(
        "{} cuttle env in {}",
        if had_any { "update" } else { "add" },
        path.display()
    )];
    for (k, v) in &left_alone {
        actions.push(format!("user override, left alone: {k}={v}"));
    }

    // Receipt exactly what this write replaces before applying it, so
    // uninstall can restore the pre-cuttle values (#72).
    let mut replaced = existing_receipt.unwrap_or_default();
    if !dry_run {
        let written: Map<String, Value> = writes
            .iter()
            .map(|(k, v)| (k.to_string(), Value::String(v.clone())))
            .collect();
        receipt::record_replaced(&mut replaced, env, &written);
    }

    for (k, v) in &writes {
        env.insert(k.to_string(), Value::String(v.clone()));
    }

    let mut backups = Vec::new();
    if !dry_run {
        if file_existed {
            backups.push(backup_before_write(&path, "cuttle")?);
        }
        receipt::save_receipt(&path, &replaced)?;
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
    let existing_receipt = receipt::load_receipt(&path);
    let mut removed = false;
    let mut remove_empty_env = false;
    if let Some(env) = root.get_mut("env").and_then(|e| e.as_object_mut()) {
        match &existing_receipt {
            // #72: restore the receipted prior values for the keys cuttle
            // owned (only where the current value is still cuttle's
            // projection -- user edits survive); strip keys cuttle
            // created. No whole-file rollback; the .bak stays for emergencies.
            Some(r) => {
                let plan = receipt::restore_plan(r, env, MANAGED_ENV_KEYS);
                for (key, restore) in plan {
                    match restore {
                        Some(value) => {
                            if env.get(&key) != Some(&value) {
                                env.insert(key, value);
                                removed = true;
                            }
                        }
                        None => {
                            if env.remove(&key).is_some() {
                                removed = true;
                            }
                        }
                    }
                }
            }
            // No receipt (old install): today's behavior, unchanged.
            None => {
                for key in MANAGED_ENV_KEYS {
                    if env.remove(*key).is_some() {
                        removed = true;
                    }
                }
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
        if existing_receipt.is_some() {
            receipt::remove_receipt(&path);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Site;
    use tempfile::TempDir;

    fn site() -> Site {
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            "version: 2\nname: test-cluster\nhosts: {}\nmodels: {}\nrouting:\n  tiers:\n    normal: []\n",
        )
        .unwrap();
        Site::from_value("cluster.yaml", raw).unwrap()
    }

    fn read_env(path: &Path) -> Map<String, Value> {
        let v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        v.get("env").and_then(|e| e.as_object()).cloned().unwrap_or_default()
    }

    // (a) A pre-existing ANTHROPIC_MODEL is receipted as the replaced value;
    // uninstall restores it (not absent, not `auto`), unrelated user keys
    // survive, and the receipt is consumed.
    #[test]
    fn install_receipts_prior_model_and_uninstall_restores_it() {
        let tmp = TempDir::new().unwrap();
        let settings = tmp.path().join("settings.json");
        fs::write(
            &settings,
            serde_json::to_string_pretty(&json!({
                "env": {
                    "ANTHROPIC_MODEL": "claude-sonnet",
                    "MY_OWN_KEY": "keep-me",
                },
                "theme": "dark",
            }))
            .unwrap(),
        )
        .unwrap();

        let res = install(&site(), Some(&settings), false).unwrap();
        assert!(res.changed);
        let receipt = crate::harness::receipt::load_receipt(&settings).expect("receipt written");
        assert_eq!(receipt.previous["ANTHROPIC_MODEL"], json!("claude-sonnet"));
        assert_eq!(receipt.projection["ANTHROPIC_MODEL"], json!("auto"));
        assert_eq!(read_env(&settings)["ANTHROPIC_MODEL"], json!("auto"));

        assert!(uninstall(Some(&settings)).unwrap());
        let env = read_env(&settings);
        assert_eq!(env["ANTHROPIC_MODEL"], json!("claude-sonnet"));
        assert_eq!(env["MY_OWN_KEY"], json!("keep-me"));
        // No prior value for the gateway keys: cuttle-owned keys are stripped.
        assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
        assert!(!env.contains_key("ANTHROPIC_AUTH_TOKEN"));
        let root: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(root["theme"], json!("dark"));
        assert!(crate::harness::receipt::load_receipt(&settings).is_none());
    }

    // (b) A user who moves the model off cuttle's projection keeps it across
    // a second install; connector-owned gateway fields still refresh.
    #[test]
    fn second_install_leaves_user_model_override_alone() {
        let tmp = TempDir::new().unwrap();
        let settings = tmp.path().join("settings.json");
        install(&site(), Some(&settings), false).unwrap();

        // User overrides the model and a stale gateway URL slips in.
        let mut root: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        root["env"]["ANTHROPIC_MODEL"] = json!("claude-opus-4");
        root["env"]["ANTHROPIC_BASE_URL"] = json!("http://stale:9999");
        fs::write(&settings, serde_json::to_string_pretty(&root).unwrap()).unwrap();

        let res = install(&site(), Some(&settings), false).unwrap();
        let env = read_env(&settings);
        assert_eq!(env["ANTHROPIC_MODEL"], json!("claude-opus-4"));
        assert!(
            res.actions.iter().any(|a| a.contains("user override")),
            "actions: {:?}",
            res.actions
        );
        // Gateway-owned field refreshed even though the model was left alone.
        assert_eq!(env["ANTHROPIC_BASE_URL"], json!(gateway_base_url(&site())));
    }

    // (d) With no receipt (old install), uninstall behaves exactly as today:
    // managed keys stripped, unrelated keys untouched.
    #[test]
    fn uninstall_without_receipt_removes_managed_keys() {
        let tmp = TempDir::new().unwrap();
        let settings = tmp.path().join("settings.json");
        fs::write(
            &settings,
            serde_json::to_string_pretty(&json!({
                "env": {"ANTHROPIC_MODEL": "auto", "MY_OWN_KEY": "keep-me"},
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(uninstall(Some(&settings)).unwrap());
        let env = read_env(&settings);
        assert!(!env.contains_key("ANTHROPIC_MODEL"));
        assert_eq!(env["MY_OWN_KEY"], json!("keep-me"));
    }

    // A user edit made after the receipt was written survives uninstall.
    #[test]
    fn user_edit_after_receipt_survives_uninstall() {
        let tmp = TempDir::new().unwrap();
        let settings = tmp.path().join("settings.json");
        install(&site(), Some(&settings), false).unwrap();

        let mut root: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        root["env"]["ANTHROPIC_MODEL"] = json!("claude-opus-4");
        fs::write(&settings, serde_json::to_string_pretty(&root).unwrap()).unwrap();

        assert!(uninstall(Some(&settings)).unwrap());
        let env = read_env(&settings);
        assert_eq!(env["ANTHROPIC_MODEL"], json!("claude-opus-4"));
        assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
    }
}

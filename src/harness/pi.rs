use anyhow::{anyhow, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use serde_yaml_ng::Value as YamlValue;
use std::fs;
use std::path::{Path, PathBuf};

use crate::assets::HarnessAssets;
use crate::proc;
use crate::schema::Site;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiInstallResult {
    pub dry_run: bool,
    pub agent_dir: String,
    pub actions: Vec<String>,
    pub backups: Vec<String>,
    pub virtual_model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiUninstallResult {
    pub actions: Vec<String>,
    pub agent_dir: String,
}

pub fn pi_config(site: &Site) -> Value {
    let gateway = site.gateway_map();
    let routing = site.routing_map();
    let tiers = routing
        .and_then(|r| r.get(YamlValue::from("tiers")))
        .and_then(|v| v.as_mapping());
    let policy = routing
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|v| v.as_mapping());

    let default_tier = policy
        .and_then(|p| p.get(YamlValue::from("default_tier")))
        .and_then(|v| v.as_str())
        .unwrap_or("normal");

    let mut default_model = String::new();
    if let Some(tmap) = tiers {
        if let Some(first) = tmap
            .get(YamlValue::from(default_tier))
            .and_then(|v| v.as_sequence())
            .and_then(|s| s.first())
            .and_then(|v| v.as_str())
        {
            default_model = first.to_string();
        } else {
            for (_, v) in tmap {
                if let Some(first) = v
                    .as_sequence()
                    .and_then(|s| s.first())
                    .and_then(|x| x.as_str())
                {
                    default_model = first.to_string();
                    break;
                }
            }
        }
    }

    let port = gateway
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_i64())
        .unwrap_or(4000);
    let router_url = gateway
        .and_then(|g| g.get(YamlValue::from("public_base")))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("http://localhost:{port}"));
    let context_window = policy
        .and_then(|p| p.get(YamlValue::from("context_window")))
        .and_then(|v| v.as_i64())
        .unwrap_or(262144);

    json!({
        "router_url": router_url,
        "default_model": default_model,
        "context_window": context_window,
    })
}

fn gateway_models(site: &Site) -> Vec<Value> {
    let Some(models) = site.models_map() else {
        return vec![];
    };
    models
        .iter()
        .filter_map(|(k, v)| {
            let name = k.as_str()?;
            let m = v.as_mapping();
            let cw = m
                .and_then(|mm| mm.get(YamlValue::from("context_window")))
                .and_then(|x| x.as_i64())
                .unwrap_or(1048576);
            let mt = m
                .and_then(|mm| mm.get(YamlValue::from("max_tokens")))
                .and_then(|x| x.as_i64())
                .unwrap_or(32768);
            Some(json!({
                "id": name,
                "name": name,
                "contextWindow": cw,
                "maxTokens": mt,
                "input": ["text", "image"],
                "reasoning": true,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }))
        })
        .collect()
}

fn merge_classifier(providers: &mut Map<String, Value>, classifier: &serde_yaml_ng::Mapping) {
    let Some(provider) = classifier
        .get(YamlValue::from("provider"))
        .and_then(|v| v.as_str())
    else {
        return;
    };
    let Some(cls_id) = classifier
        .get(YamlValue::from("id"))
        .and_then(|v| v.as_str())
    else {
        return;
    };
    let base_url = classifier
        .get(YamlValue::from("base_url"))
        .and_then(|v| v.as_str())
        .unwrap_or("http://localhost:9931/v1");

    let entry_val = providers.entry(provider.to_string()).or_insert_with(|| {
        json!({
            "name": format!("{provider} (cuttle)"),
            "baseUrl": base_url,
            "api": "openai-completions",
            "apiKey": "llama",
            "authHeader": true,
            "models": [],
        })
    });
    if let Some(entry) = entry_val.as_object_mut() {
        entry
            .entry("baseUrl")
            .or_insert_with(|| json!(base_url));
        entry
            .entry("api")
            .or_insert_with(|| json!("openai-completions"));
        entry.entry("apiKey").or_insert_with(|| json!("llama"));
        entry.entry("authHeader").or_insert_with(|| json!(true));
        let mut models = entry
            .get("models")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        models.retain(|m| m.get("id").and_then(|v| v.as_str()) != Some(cls_id));
        models.push(json!({
            "id": cls_id,
            "name": format!("{cls_id} (classifier)"),
            "type": "classifier",
            "contextWindow": 32768,
            "maxTokens": 8192,
            "input": ["text"],
            "reasoning": false,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        }));
        entry.insert("models".into(), Value::Array(models));
    }
}

fn backup_file(path: &Path) -> Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let backup = path.with_file_name(format!("{fname}.bak-{stamp}"));
    fs::copy(path, &backup)?;
    Ok(Some(backup))
}

pub fn install_pi(
    site: &Site,
    pi_agent_dir: Option<&Path>,
    set_default: bool,
    dry_run: bool,
) -> Result<PiInstallResult> {
    let agent_dir = match pi_agent_dir {
        Some(p) => p.to_path_buf(),
        None => proc::home_dir().join(".pi").join("agent"),
    };
    let mut actions = Vec::new();
    let mut backups = Vec::new();

    let config_path = agent_dir.join("cuttle-router.json");
    let extension_path = agent_dir.join("extensions").join("cuttle-router.ts");
    let models_path = agent_dir.join("models.json");
    let settings_path = agent_dir.join("settings.json");

    if !dry_run {
        fs::create_dir_all(&agent_dir)?;
        fs::create_dir_all(agent_dir.join("extensions"))?;
    }

    let config = pi_config(site);
    actions.push(format!("write {}", config_path.display()));
    if !dry_run {
        let mut s = serde_json::to_string_pretty(&config)?;
        s.push('\n');
        fs::write(&config_path, s)?;
    }

    let template_file = HarnessAssets::get("pi_router.ts")
        .ok_or_else(|| anyhow!("embedded pi_router.ts asset missing"))?;
    let template = std::str::from_utf8(template_file.data.as_ref())?;
    actions.push(format!("write {}", extension_path.display()));
    if !dry_run {
        if let Some(b) = backup_file(&extension_path)? {
            backups.push(b.to_string_lossy().into_owned());
        }
        fs::write(&extension_path, template)?;
    }

    let mut models_root = if models_path.exists() {
        fs::read_to_string(&models_path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    } else {
        Map::new()
    };
    let providers_val = models_root
        .entry("providers")
        .or_insert_with(|| Value::Object(Map::new()));
    if !providers_val.is_object() {
        *providers_val = Value::Object(Map::new());
    }
    let providers = providers_val.as_object_mut().unwrap();

    let gw_map = site.gateway_map();
    let gw_port = gw_map
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_i64())
        .unwrap_or(4000);
    let gw_key = gw_map
        .and_then(|g| g.get(YamlValue::from("master_key")))
        .and_then(|v| v.as_str())
        .unwrap_or("sk-local-gateway");

    let gateway_entry = providers.entry("gateway").or_insert_with(|| {
        json!({
            "name": "Local Gateway (LiteLLM)",
            "baseUrl": format!("http://localhost:{gw_port}/v1"),
            "api": "openai-completions",
            "apiKey": gw_key,
            "authHeader": true,
            "models": [],
        })
    });
    if let Some(g) = gateway_entry.as_object_mut() {
        g.insert(
            "baseUrl".into(),
            json!(format!("http://localhost:{gw_port}/v1")),
        );
        g.entry("api")
            .or_insert_with(|| json!("openai-completions"));
        g.insert("apiKey".into(), json!(gw_key));
        g.entry("authHeader").or_insert_with(|| json!(true));
        g.insert("models".into(), Value::Array(gateway_models(site)));
    }
    if let Some(cls) = site.get("classifier").and_then(|v| v.as_mapping()) {
        merge_classifier(providers, cls);
    }

    actions.push(format!("write {}", models_path.display()));
    if !dry_run {
        if let Some(b) = backup_file(&models_path)? {
            backups.push(b.to_string_lossy().into_owned());
        }
        let mut s = serde_json::to_string_pretty(&Value::Object(models_root))?;
        s.push('\n');
        fs::write(&models_path, s)?;
    }

    if set_default {
        let mut settings = if settings_path.exists() {
            fs::read_to_string(&settings_path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        } else {
            Map::new()
        };
        settings.insert("defaultProvider".into(), json!("cuttle"));
        settings.insert("defaultModel".into(), json!("auto"));
        actions.push(format!("set default model in {}", settings_path.display()));
        if !dry_run {
            if let Some(b) = backup_file(&settings_path)? {
                backups.push(b.to_string_lossy().into_owned());
            }
            let mut s = serde_json::to_string_pretty(&Value::Object(settings))?;
            s.push('\n');
            fs::write(&settings_path, s)?;
        }
    }

    Ok(PiInstallResult {
        dry_run,
        agent_dir: agent_dir.to_string_lossy().into_owned(),
        actions,
        backups,
        virtual_model: "cuttle/auto".to_string(),
    })
}

pub fn uninstall_pi(pi_agent_dir: Option<&Path>) -> Result<PiUninstallResult> {
    let agent_dir = match pi_agent_dir {
        Some(p) => p.to_path_buf(),
        None => proc::home_dir().join(".pi").join("agent"),
    };
    let mut actions = Vec::new();
    let targets = [
        agent_dir.join("cuttle-router.json"),
        agent_dir.join("extensions").join("cuttle-router.ts"),
    ];

    for target in targets {
        if !target.exists() {
            continue;
        }
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let prefix = format!(
            "{}.bak-",
            target.file_name().and_then(|s| s.to_str()).unwrap_or("")
        );
        let mut backups: Vec<PathBuf> = fs::read_dir(parent)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect();
        backups.sort();

        if let Some(latest) = backups.last() {
            fs::copy(latest, &target)?;
            let bname = latest
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("backup");
            actions.push(format!("restored {} from {bname}", target.display()));
        } else {
            fs::remove_file(&target)?;
            actions.push(format!("removed {}", target.display()));
        }
    }

    Ok(PiUninstallResult {
        actions,
        agent_dir: agent_dir.to_string_lossy().into_owned(),
    })
}

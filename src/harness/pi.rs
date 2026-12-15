use anyhow::{anyhow, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use serde_yaml_ng::Value as YamlValue;
use std::fs;
use std::path::{Path, PathBuf};

use crate::assets::HarnessAssets;
use crate::harness::{model_capabilities, receipt};
use crate::proc;
use crate::schema::Site;

/// settings.json keys cuttle writes when `set_default` is on; the receipt
/// (#72) tracks exactly these so uninstall can restore a prior model.
const MANAGED_SETTINGS_KEYS: &[&str] = &["defaultProvider", "defaultModel"];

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
    let mut out: Vec<Value> = models
        .iter()
        .filter_map(|(k, v)| {
            let name = k.as_str()?;
            let m = v.as_mapping();
            let mt = m
                .and_then(|mm| mm.get(YamlValue::from("max_tokens")))
                .and_then(|x| x.as_i64())
                .unwrap_or(32768);
            // #73: context window and input modalities are derived from the
            // site's declared facts merged over #74's family defaults, never
            // hardcoded per model.
            let caps = model_capabilities(site, name);
            // Pi needs a numeric window; a model with no declared and no
            // family context keeps the pre-#73 fallback.
            let cw = caps.context.unwrap_or(1_048_576);
            let input = match caps.vision {
                // A declared (or family-derived) text-only model is the one
                // case where image input may be honestly withheld.
                Some(false) => json!(["text"]),
                // Vision or no claim at all: preserve the pre-#73 card.
                _ => json!(["text", "image"]),
            };
            // reasoning: #74's family table carries reasoning claims as
            // `reasoning_efforts` and declares none yet; a missing claim is
            // never a false one, so the card keeps today's `true` until the
            // table can claim otherwise.
            Some(json!({
                "id": name,
                "name": name,
                "contextWindow": cw,
                "maxTokens": mt,
                "input": input,
                "reasoning": true,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }))
        })
        .collect();

    let rcfg = crate::router::routing_config(site);
    if let Some(pools) = rcfg.get("pools").and_then(|v| v.as_object()) {
        let mut names: Vec<&String> = pools.keys().collect();
        names.sort();
        for pool_name in names {
            let members = pools[pool_name]
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let min_cw = members
                .iter()
                .filter_map(|m| m.as_str())
                .filter_map(|m| model_capabilities(site, m).context)
                .min()
                .unwrap_or(131_072);
            let pool_id = format!("pool/{pool_name}");
            out.push(json!({
                "id": pool_id,
                "name": pool_id,
                "contextWindow": min_cw,
                "maxTokens": 32768,
                "input": ["text", "image"],
                "reasoning": true,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }));
        }
    }
    out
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
    let gw_key = super::gateway_master_key(site);
    let gw_url = if gw_map.is_some_and(|g| g.get("public_base").is_some()) {
        super::gateway_v1_url(site)
    } else {
        format!("http://localhost:{gw_port}/v1")
    };

    let gateway_entry = providers.entry("gateway").or_insert_with(|| {
        json!({
            "name": "Local Gateway (LiteLLM)",
            "baseUrl": gw_url,
            "api": "openai-completions",
            "apiKey": gw_key,
            "authHeader": true,
            "models": [],
        })
    });
    if let Some(g) = gateway_entry.as_object_mut() {
        g.insert(
            "baseUrl".into(),
            json!(gw_url),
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
        // #72: if the user moved the default model off cuttle's recorded
        // projection, leave it and report -- there is no force flag, so a
        // re-install never clobbers the override.
        let existing_receipt = receipt::load_receipt(&settings_path);
        let overridden = existing_receipt.as_ref().is_some_and(|r| {
            r.projection.get("defaultModel").is_some_and(|proj| {
                settings
                    .get("defaultModel")
                    .is_some_and(|cur| cur != proj)
            })
        });
        if overridden {
            let cur = settings
                .get("defaultModel")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            actions.push(format!(
                "default model in {} left alone (user override: {cur})",
                settings_path.display()
            ));
        } else {
            actions.push(format!("set default model in {}", settings_path.display()));
            if !dry_run {
                if let Some(b) = backup_file(&settings_path)? {
                    backups.push(b.to_string_lossy().into_owned());
                }
                let written: Map<String, Value> =
                    [("defaultProvider", json!("cuttle")), ("defaultModel", json!("auto"))]
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect();
                let mut replaced = existing_receipt.unwrap_or_default();
                receipt::record_replaced(&mut replaced, &settings, &written);
                for (k, v) in written {
                    settings.insert(k, v);
                }
                let mut s = serde_json::to_string_pretty(&Value::Object(settings))?;
                s.push('\n');
                fs::write(&settings_path, s)?;
                receipt::save_receipt(&settings_path, &replaced)?;
            }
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

    // #72: restore the receipted pre-cuttle default model (only where the
    // current value is still cuttle's projection -- user edits survive) and
    // strip keys cuttle created. Without a receipt (old install) settings.json
    // is left untouched, exactly as today.
    let settings_path = agent_dir.join("settings.json");
    if let Some(r) = receipt::load_receipt(&settings_path) {
        if let Ok(text) = fs::read_to_string(&settings_path) {
            if let Ok(Value::Object(settings)) = serde_json::from_str::<Value>(&text) {
                let plan = receipt::restore_plan(&r, &settings, MANAGED_SETTINGS_KEYS);
                let mut updated = settings.clone();
                let mut touched = false;
                for (key, restore) in plan {
                    match restore {
                        Some(value) => {
                            if updated.get(&key) != Some(&value) {
                                updated.insert(key.clone(), value);
                                touched = true;
                            }
                        }
                        None => {
                            if updated.remove(&key).is_some() {
                                touched = true;
                            }
                        }
                    }
                }
                if touched {
                    if let Some(b) = backup_file(&settings_path)? {
                        actions.push(format!("backed up {} to {}", settings_path.display(), b.display()));
                    }
                    let mut s = serde_json::to_string_pretty(&Value::Object(updated))?;
                    s.push('\n');
                    fs::write(&settings_path, s)?;
                    actions.push(format!(
                        "restored prior default model in {}",
                        settings_path.display()
                    ));
                    receipt::remove_receipt(&settings_path);
                }
            }
        }
    }

    Ok(PiUninstallResult {
        actions,
        agent_dir: agent_dir.to_string_lossy().into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Site;

    fn site_with(models_yaml: &str) -> Site {
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(&format!(
            "version: 2\nname: test-cluster\nhosts: {{}}\nmodels:\n{models_yaml}\nrouting:\n  tiers:\n    normal: []\n"
        ))
        .unwrap();
        Site::from_value("cluster.yaml", raw).unwrap()
    }

    fn card(site: &Site, id: &str) -> Value {
        gateway_models(site)
            .into_iter()
            .find(|m| m["id"] == json!(id))
            .unwrap_or_else(|| panic!("no pi card for {id}"))
    }

    // (a) A vision-declaring model and a text-only model produce different
    // cards; an undeclared Gemma gets image input from its #74 family
    // defaults.
    #[test]
    fn vision_and_text_only_models_get_different_pi_cards() {
        let site = site_with(
            "  see-anything:\n    vision: true\n    placements:\n    - host: h\n      backend: b\n      model_id: see-anything\n\
             \x20 text-only:\n    vision: false\n    placements:\n    - host: h\n      backend: b\n      model_id: text-only\n",
        );
        assert_eq!(card(&site, "see-anything")["input"], json!(["text", "image"]));
        assert_eq!(card(&site, "text-only")["input"], json!(["text"]));
        assert_ne!(card(&site, "see-anything"), card(&site, "text-only"));

        let gemma = site_with(
            "  gemma-3-27b:\n    memory_gb: 20\n    placements:\n    - host: h\n      backend: b\n      model_id: gemma-3-27b\n",
        );
        assert_eq!(card(&gemma, "gemma-3-27b")["input"], json!(["text", "image"]));
    }

    // (b) An unknown-family model with nothing declared keeps the card it
    // has today: `reasoning: true`, the legacy context fallback, and
    // text+image input ("no claim" is never a negative claim, #74).
    #[test]
    fn unknown_family_model_keeps_today_card() {
        let site = site_with(
            "  totally-unnamed-gguf:\n    placements:\n    - host: h\n      backend: b\n      model_id: totally-unnamed-gguf\n",
        );
        let c = card(&site, "totally-unnamed-gguf");
        assert_eq!(c["reasoning"], json!(true));
        assert_eq!(c["contextWindow"], json!(1_048_576));
        assert_eq!(c["input"], json!(["text", "image"]));
    }

    // (c) Declared context wins over the family default (Qwen defaults to
    // 262144 in #74; the placement declares 131072).
    #[test]
    fn declared_context_beats_family_default() {
        let site = site_with(
            "  qwen4-35b:\n    memory_gb: 34\n    placements:\n    - host: studio\n      backend: llama_swap\n      model_id: qwen4-35b\n      context: 131072\n",
        );
        assert_eq!(card(&site, "qwen4-35b")["contextWindow"], json!(131072));
    }

    // (c') With nothing declared, the family default fills the gap.
    #[test]
    fn family_default_fills_undeclared_context() {
        let site = site_with(
            "  qwen4-35b:\n    memory_gb: 34\n    placements:\n    - host: studio\n      backend: omlx\n      model_id: Qwen4-35B-A3B-oQ4e-mtp\n",
        );
        assert_eq!(card(&site, "qwen4-35b")["contextWindow"], json!(262144));
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use tempfile::TempDir;

    fn site() -> Site {
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            "version: 2\nname: test-cluster\nhosts: {}\nmodels: {}\nrouting:\n  tiers:\n    normal: []\n",
        )
        .unwrap();
        Site::from_value("cluster.yaml", raw).unwrap()
    }

    fn read_settings(agent: &Path) -> Map<String, Value> {
        let v: Value =
            serde_json::from_str(&fs::read_to_string(agent.join("settings.json")).unwrap()).unwrap();
        v.as_object().cloned().unwrap_or_default()
    }

    // (a) A pre-existing default model is receipted; uninstall restores it
    // (not absent, not `auto`), unrelated keys survive, receipt is consumed.
    #[test]
    fn install_receipts_prior_default_and_uninstall_restores_it() {
        let tmp = TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        fs::create_dir_all(&agent).unwrap();
        fs::write(
            agent.join("settings.json"),
            serde_json::to_string_pretty(&json!({
                "defaultModel": "old-model",
                "theme": "dark",
            }))
            .unwrap(),
        )
        .unwrap();

        install_pi(&site(), Some(&agent), true, false).unwrap();
        let receipt = crate::harness::receipt::load_receipt(&agent.join("settings.json"))
            .expect("receipt written");
        assert_eq!(receipt.previous["defaultModel"], json!("old-model"));
        assert_eq!(receipt.projection["defaultModel"], json!("auto"));
        assert_eq!(read_settings(&agent)["defaultModel"], json!("auto"));

        uninstall_pi(Some(&agent)).unwrap();
        let settings = read_settings(&agent);
        assert_eq!(settings["defaultModel"], json!("old-model"));
        assert_eq!(settings["theme"], json!("dark"));
        // No prior provider: cuttle-owned key stripped, not left at `cuttle`.
        assert!(!settings.contains_key("defaultProvider"));
        assert!(crate::harness::receipt::load_receipt(&agent.join("settings.json")).is_none());
    }

    // (b) A user who points Pi off cuttle's projection keeps it across a
    // second install; the install reports the override instead of resetting.
    #[test]
    fn second_install_does_not_reset_user_model() {
        let tmp = TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        install_pi(&site(), Some(&agent), true, false).unwrap();

        fs::write(
            agent.join("settings.json"),
            serde_json::to_string_pretty(&json!({
                "defaultProvider": "cuttle",
                "defaultModel": "llama-local",
            }))
            .unwrap(),
        )
        .unwrap();

        let res = install_pi(&site(), Some(&agent), true, false).unwrap();
        assert_eq!(read_settings(&agent)["defaultModel"], json!("llama-local"));
        assert!(
            res.actions.iter().any(|a| a.contains("user override")),
            "actions: {:?}",
            res.actions
        );
    }

    // (d) No receipt (old install): uninstall leaves settings.json exactly
    // as it is today -- untouched.
    #[test]
    fn uninstall_without_receipt_leaves_settings_untouched() {
        let tmp = TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        fs::create_dir_all(&agent).unwrap();
        fs::write(
            agent.join("settings.json"),
            serde_json::to_string_pretty(&json!({"defaultModel": "keep-me"})).unwrap(),
        )
        .unwrap();

        uninstall_pi(Some(&agent)).unwrap();
        assert_eq!(read_settings(&agent)["defaultModel"], json!("keep-me"));
    }

    // A user edit made after the receipt was written survives uninstall.
    #[test]
    fn user_edit_after_receipt_survives_uninstall() {
        let tmp = TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        install_pi(&site(), Some(&agent), true, false).unwrap();

        fs::write(
            agent.join("settings.json"),
            serde_json::to_string_pretty(&json!({
                "defaultProvider": "cuttle",
                "defaultModel": "llama-local",
            }))
            .unwrap(),
        )
        .unwrap();

        uninstall_pi(Some(&agent)).unwrap();
        let settings = read_settings(&agent);
        // The user's model edit survives; `defaultProvider` still holds
        // cuttle's own projection with no prior value, so it is stripped.
        assert_eq!(settings["defaultModel"], json!("llama-local"));
        assert!(!settings.contains_key("defaultProvider"));
    }
}

use anyhow::{anyhow, Context, Result};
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

/// Settings managed by optional parent and worker configuration. The receipt
/// (#72) tracks exactly these so uninstall can restore a prior model.
const MANAGED_SETTINGS_KEYS: &[&str] = &["defaultProvider", "defaultModel", "subagents"];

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

    let router_url = pi_gateway_url(site).trim_end_matches("/v1").to_owned();
    let context_window = policy
        .and_then(|p| p.get(YamlValue::from("context_window")))
        .and_then(|v| v.as_i64())
        .unwrap_or(262144);

    json!({
        "router_url": router_url,
        "router_key": crate::credentials::router_key(site),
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
            let reasoning = pools[pool_name]["thinking_budget"] != 0
                && pools[pool_name]["reasoning_effort"] != "none";
            let pool_id = format!("pool/{pool_name}");
            out.push(json!({
                "id": pool_id,
                "name": pool_id,
                "contextWindow": min_cw,
                "maxTokens": min_cw.min(32768),
                "input": ["text", "image"],
                "reasoning": reasoning,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }));
        }
    }
    out
}

pub(crate) fn provider(site: &Site) -> Value {
    let mut gateway = json!({
        "name": "Local Gateway (LiteLLM)",
        "baseUrl": pi_gateway_url(site),
        "api": "openai-completions",
        "apiKey": super::gateway_master_key(site),
        "authHeader": true,
        "models": gateway_models(site),
    });
    if let Some(key) = crate::credentials::router_key(site) {
        gateway["headers"] = json!({"x-api-key":key});
    }
    gateway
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

fn same_worker_pools(allow: &Value, pools: &[String]) -> bool {
    allow.as_array().is_some_and(|ids| {
        ids.len() == pools.len() && pools.iter().all(|id| ids.iter().any(|value| value == id))
    })
}

fn local_worker_settings(path: &Path, pools: &[String]) -> Result<Map<String, Value>> {
    let default_pool = "gateway/pool/local-worker";
    if !pools.iter().any(|p| p == default_pool) {
        return Err(anyhow!("enable worker profiles before installing local Pi workers"));
    }
    let mut settings: Map<String, Value> = if path.exists() {
        serde_json::from_str(&fs::read_to_string(path)?)?
    } else {
        Map::new()
    };
    let workers = settings.entry("subagents").or_insert_with(|| json!({}))
        .as_object_mut().ok_or_else(|| anyhow!("expected an object for Pi subagents"))?;
    workers.insert("defaultModel".into(), json!(default_pool));
    workers.entry("defaultExtensions").or_insert_with(|| json!([]));
    let scope = workers.entry("modelScope").or_insert_with(|| json!({}))
        .as_object_mut().ok_or_else(|| anyhow!("expected an object for Pi modelScope"))?;
    scope.insert("enforce".into(), json!(true));
    scope.insert("strict".into(), json!(true));
    if !same_worker_pools(scope.get("allow").unwrap_or(&Value::Null), pools) {
        scope.insert("allow".into(), json!(pools));
    }
    Ok(settings)
}

fn local_worker_pools(site: &Site) -> Vec<String> {
    gateway_models(site).iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| crate::modes::worker_pool_id(id))
        .map(|id| format!("gateway/{id}")).collect()
}

fn pi_gateway_url(site: &Site) -> String {
    let gw_map = site.gateway_map();
    if gw_map.is_some_and(|g| g.get("public_base").is_some()) {
        return super::gateway_v1_url(site);
    }
    let port = gw_map
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_i64())
        .unwrap_or(4000);
    format!("http://localhost:{port}/v1")
}

fn worker_assets() -> impl Iterator<Item = (String, Vec<u8>)> {
    HarnessAssets::iter()
        .filter(|name| (name.starts_with("agents/cuttle-") && name.ends_with(".md"))
            || matches!(name.as_ref(), "agents/cuttle-guard.ts" | "agents/cuttle-stream.ts"))
        .map(|name| {
            let bytes = HarnessAssets::get(&name)
                .expect("embedded agent")
                .data
                .into_owned();
            (name.into_owned(), bytes)
        })
        .chain(std::iter::once(("extensions/cuttle-swarm.ts".into(),
            HarnessAssets::get("pi_swarm.ts").expect("embedded bridge").data.into_owned())))
}

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn worker_changes(agent: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    if agent.join("agents").is_symlink() || agent.join("extensions").is_symlink() {
        return Err(anyhow!("refusing symlinked agent directory"));
    }
    let mut changes = vec![];
    let receipt = receipt::load_receipt(&agent.join("settings.json")).unwrap_or_default();
    for (name, bytes) in worker_assets() {
        let path = agent.join(&name);
        if path.is_symlink() {
            return Err(anyhow!("refusing symlink {}", path.display()));
        }
        if path.try_exists()? {
            let old = fs::read(&path)?;
            if old == bytes {
                continue;
            }
            // Older builds did not receipt the bridge. Only adopt exact
            // shipped versions. A shared first line does not prove ownership.
            let legacy_bridge = name == "extensions/cuttle-swarm.ts"
                && receipt.projection.get(&name).is_none()
                && matches!(digest(&old).as_str(),
                    "59e29f7e3c7adaf87a5e24de24fc2305ae6f716124882dc7ee0d5f7f6aca74eb" |
                    "60503656b3597386d7c9d9297469c80bb4e3f641a7f853e452aaebccab3ef572" |
                    "d7e0276a9d5229c1ae643bf6472dfd5e8587ec6c13822edc87b1f816cf4f14e4" |
                    "d22b1315688746e46c1670f38930262cb990ecb69162623b2e08f04225d93d4a" |
                    "711d00b49004e88e719cf7cb5fb01145b024d321d4a1713db37c3e67f830bb2a");
            if !legacy_bridge && receipt.projection.get(&name).and_then(Value::as_str) != Some(digest(&old).as_str())
            {
                return Err(anyhow!("preserving customized worker {}", path.display()));
            }
        }
        changes.push((path, bytes));
    }
    Ok(changes)
}

pub(crate) fn router_current(site:&Site,agent:&Path)->bool {
    let Ok(bytes)=fs::read(agent.join("cuttle-router.json")) else { return false };
    serde_json::from_slice::<Value>(&bytes).ok()==Some(pi_config(site))
        && HarnessAssets::get("pi_router.ts").is_some_and(|asset|
            fs::read(agent.join("extensions/cuttle-router.ts")).is_ok_and(|v| v==asset.data.as_ref()))
}

/// Static user configuration only. Project overrides and runtime reachability
/// require an actual child request from the target project.
pub fn local_worker_status(site: &Site, agent: &Path) -> &'static str {
    let read = |name: &str| -> Option<Value> {
        serde_json::from_str(&fs::read_to_string(agent.join(name)).ok()?).ok()
    };
    let Some(settings) = read("settings.json") else {
        return "settings missing or invalid";
    };
    let workers = &settings["subagents"];
    if workers.is_null() {
        return "local restriction not configured";
    }
    let pools = local_worker_pools(site);
    let scope = &workers["modelScope"];
    if workers["defaultModel"] != "gateway/pool/local-worker"
        || !pools.iter().any(|p| p == "gateway/pool/local-worker")
        || scope["enforce"] != true
        || scope["strict"] != true
        || !same_worker_pools(&scope["allow"], &pools)
    {
        return "check worker default and strict model scope";
    }
    let models = read("models.json").unwrap_or_default();
    let gateway = &models["providers"]["gateway"];
    let expected=provider(site);
    if gateway["models"] != expected["models"]
        || gateway["apiKey"] != expected["apiKey"]
        || gateway["authHeader"] != true
        || gateway["headers"]["x-api-key"] != expected["headers"]["x-api-key"]
        || gateway["baseUrl"] != pi_gateway_url(site)
        || gateway["api"] != "openai-completions"
        || !gateway["models"].as_array().is_some_and(|cards| {
            pools.iter().all(|id| cards.iter().any(|m| m["id"] == id.trim_start_matches("gateway/")))
        })
    {
        return "check gateway and worker pools";
    }
    if !router_current(site, agent) { return "repair: gateway adapter"; }
    if !matches!(worker_changes(agent),Ok(v) if v.is_empty()) {
        return "repair: local worker definitions";
    }
    "local pools configured"
}

/// Refresh managed workers only after an explicit local-worker installation.
pub fn sync_pi(site: &Site, agent: &Path, dry_run: bool) -> Result<PiInstallResult> {
    let settings = agent.join("settings.json");
    let receipt = receipt::load_receipt(&settings).unwrap_or_default();
    if let Some(expected) = receipt.projection.get("subagents") {
        let current: Value = serde_json::from_slice(&fs::read(&settings)?)?;
        if current.get("subagents") != Some(expected) {
            return Err(anyhow!("local worker settings changed, preserving them. Use an explicit local-worker install to opt in again"));
        }
        install_local_workers(site, Some(agent), dry_run)
    } else {
        install_pi(site, Some(agent), false, dry_run)
    }
}

// pi-subagents consults its own config for result delivery. Preserve explicit
// preferences and keep the install receipt separate from Pi's settings.
fn worker_delivery(agent: &Path, install: bool, dry_run: bool) -> Result<Option<String>> {
    let path = agent.join("extensions/subagent/config.json");
    let mut record = receipt::load_receipt(&path).unwrap_or_default();
    if !install && record.projection.is_empty() {
        return Ok(None);
    }
    let mut config: Map<String, Value> = if path.exists() {
        serde_json::from_slice(&fs::read(&path)?)?
    } else {
        Map::new()
    };
    let key = "intercomBridge";
    if install {
        let mut bridge = match config.get(key) {
            None => Map::new(),
            Some(Value::Object(map)) if !map.contains_key("resultDelivery") => map.clone(),
            _ => return Ok(None),
        };
        bridge.insert("resultDelivery".into(), json!(true));
        let mut projection = Map::new();
        projection.insert(key.into(), Value::Object(bridge));
        receipt::record_replaced(&mut record, &config, &projection);
        config.extend(projection);
    } else {
        for (name, prior) in receipt::restore_plan(&record, &config, &[key]) {
            if let Some(value) = prior {
                config.insert(name, value);
            } else {
                config.remove(&name);
            }
        }
    }
    if !dry_run {
        if !install && config.is_empty() {
            if path.exists() {
                fs::remove_file(&path)?;
            }
        } else {
            let text = serde_json::to_string_pretty(&config)? + "\n";
            crate::harness::write_atomic_text(&path, &text)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
        }
        if install {
            receipt::save_receipt(&path, &record)?;
        } else {
            fs::remove_file(receipt::receipt_path_for(&path))?;
        }
    }
    Ok(Some(format!("update worker result delivery in {}", path.display())))
}

pub fn agent_dir(home: &Path) -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .filter(|value| !value.is_empty())
        .map(|value| proc::expand_tilde(&value.to_string_lossy()))
        .unwrap_or_else(|| home.join(".pi/agent"))
}

pub fn install_local_workers(
    site: &Site,
    pi_agent_dir: Option<&Path>,
    dry_run: bool,
) -> Result<PiInstallResult> {
    let agent = pi_agent_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| agent_dir(&proc::home_dir()));
    let path = agent.join("settings.json");
    let pools = local_worker_pools(site);
    let models = agent.join("models.json");
    if models.exists() {
        let root: Map<String, Value> = serde_json::from_str(&fs::read_to_string(models)?)?;
        if let Some(providers) = root.get("providers") {
            if !providers.is_object()
                || providers.get("gateway").is_some_and(|g| {
                    !g.is_object() || g.get("api").is_some_and(|api| api != "openai-completions")
                })
            {
                return Err(anyhow!(
                    "check the gateway provider in Pi models.json before installing local workers"
                ));
            }
        }
    }
    let changes = worker_changes(&agent)?;
    let settings = local_worker_settings(&path, &pools)?;
    let mut result = install_pi(site, Some(&agent), false, dry_run)?;
    if let Some(action) = worker_delivery(&agent, true, dry_run)? {
        result.actions.push(action);
    }
    for (file, bytes) in changes {
        result.actions.push(format!("write {}", file.display()));
        if !dry_run {
            if file.ends_with("cuttle-swarm.ts") {
                if let Some(backup)=backup_file(&file)? { result.backups.push(backup.display().to_string()); }
            }
            crate::harness::write_atomic_text(&file, std::str::from_utf8(&bytes)?)?;
        }
    }
    result.actions.push(format!(
        "Pi subagents: restrict children to {} and preserve the parent model. Requires pi-subagents. Check project overrides.",
        pools.join(", ")
    ));
    if !dry_run {
        let old: Map<String, Value> = if path.exists() {
            serde_json::from_str(&fs::read_to_string(&path)?)?
        } else {
            Map::new()
        };
        if old != settings {
            if let Some(backup) = backup_file(&path)? {
                result.backups.push(backup.to_string_lossy().into_owned());
            }
            let mut r = receipt::load_receipt(&path).unwrap_or_default();
            let mut projection = Map::new();
            projection.insert("subagents".into(), settings["subagents"].clone());
            receipt::record_replaced(&mut r, &old, &projection);
            super::write_atomic_text(&path, &format!("{}\n", serde_json::to_string_pretty(&settings)?))?;
            receipt::save_receipt(&path, &r)?;
        }
    }
    if !dry_run {
        let mut r = receipt::load_receipt(&path).unwrap_or_default();
        let before = r.projection.clone();
        for (name, bytes) in worker_assets() {
            r.projection.insert(name, json!(digest(&bytes)));
        }
        if before != r.projection {
            receipt::save_receipt(&path, &r)?;
        }
    }
    Ok(result)
}

pub fn install_pi(
    site: &Site,
    pi_agent_dir: Option<&Path>,
    set_default: bool,
    dry_run: bool,
) -> Result<PiInstallResult> {
    let agent_dir = match pi_agent_dir {
        Some(p) => p.to_path_buf(),
        None => agent_dir(&proc::home_dir()),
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

    let config=format!("{}\n",serde_json::to_string_pretty(&pi_config(site))?);
    let template_file=HarnessAssets::get("pi_router.ts").context("router template missing")?;
    let template=std::str::from_utf8(&template_file.data)?;
    let mut models_root: Map<String, Value> = if models_path.try_exists()? {
        serde_json::from_slice(&fs::read(&models_path)?)?
    } else {Map::new()};
    let providers=models_root.entry("providers").or_insert_with(||json!({}))
        .as_object_mut().context("invalid providers in models.json")?;
    let g=providers.entry("gateway").or_insert_with(||json!({})).as_object_mut()
        .context("invalid gateway provider")?;
    let mut desired=provider(site);
    let generated=desired.as_object_mut().unwrap();
    let headers=generated.remove("headers");
    if let Some(name)=g.get("name") {generated.insert("name".into(),name.clone());}
    g.extend(std::mem::take(generated));
    if headers.is_some() || g.contains_key("headers") {
        let h=g.entry("headers").or_insert_with(||json!({})).as_object_mut().context("invalid gateway headers")?;
        h.retain(|k,_|!k.eq_ignore_ascii_case("x-api-key"));
        if let Some(key)=crate::credentials::router_key(site) {h.insert("x-api-key".into(),json!(key));}
        if h.is_empty() {g.remove("headers");}
    }
    if let Some(cls) = site.get("classifier").and_then(|v| v.as_mapping()) {
        merge_classifier(providers, cls);
    }

    let models=format!("{}\n",serde_json::to_string_pretty(&models_root)?);
    for (file, content) in [(&config_path,config.as_str()),(&extension_path,template),(&models_path,&models)] {
        if file.is_symlink() {return Err(anyhow!("refusing symlink {}",file.display()));}
        if fs::read(file).is_ok_and(|old|old==content.as_bytes()) {continue;}
        actions.push(format!("write {}",file.display()));
        if !dry_run {
            if file!=&config_path {
                if let Some(b)=backup_file(file)? { backups.push(b.display().to_string()); }
            }
            super::write_atomic_text(file,content)?;
        }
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
                super::write_atomic_text(&settings_path, &s)?;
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
        None => agent_dir(&proc::home_dir()),
    };
    let mut actions = Vec::new();
    if let Some(action) = worker_delivery(&agent_dir, false, false)? {
        actions.push(action);
    }
    let worker_receipt=receipt::load_receipt(&agent_dir.join("settings.json")).unwrap_or_default();
    for (name,_) in worker_assets(){
        if agent_dir.join("agents").is_symlink() || agent_dir.join("extensions").is_symlink() {break;}
        let path=agent_dir.join(&name);
        if let Ok(bytes)=fs::read(&path) {
            if worker_receipt.projection.get(&name).and_then(Value::as_str)==Some(digest(&bytes).as_str()) {
                fs::remove_file(&path)?;
                actions.push(format!("removed {}",path.display()));
            }else{
                actions.push(format!("preserved modified {}",path.display()));
            }
        }
    }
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
                    super::write_atomic_text(&settings_path, &s)?;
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

#[cfg(test)]
mod local_workers_tests {
    use super::*;

    #[test]
    fn local_workers_leave_parent_and_other_settings_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let old = json!({"defaultProvider":"preferred","defaultModel":"large",
            "subagents":{"other":true,"defaultModel":"original"}});
        fs::write(&path, old.to_string()).unwrap();
        let settings = local_worker_settings(&path, &["gateway/pool/local-worker".to_string()]).unwrap();
        assert_eq!(settings["defaultProvider"], "preferred");
        assert_eq!(settings["defaultModel"], "large");
        assert_eq!(settings["subagents"]["defaultModel"], "gateway/pool/local-worker");
        assert_eq!(settings["subagents"]["other"], true);
        assert_eq!(settings["subagents"]["modelScope"]["strict"], true);
        assert_eq!(settings["subagents"]["modelScope"]["allow"], json!(["gateway/pool/local-worker"]));
        assert_eq!(fs::read_to_string(path).unwrap(), old.to_string());
    }

    #[test]
    fn local_workers_refuse_missing_pools_and_invalid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert!(local_worker_settings(&path, &[]).is_err());
        fs::write(&path, "broken").unwrap();
        assert!(local_worker_settings(&path, &["gateway/pool/local-worker".to_string()]).is_err());
    }

    #[test]
    fn allowlist_order_is_irrelevant_but_extra_entries_are_not() {
        let pools = vec!["one".to_string(), "two".to_string()];
        assert!(same_worker_pools(&json!(["two", "one"]), &pools));
        assert!(!same_worker_pools(&json!(["one", "two", "*"]), &pools));
        assert!(!same_worker_pools(&json!(["one", "one"]), &pools));
    }

    // Issue #140: read_only is enforced at the tool level, not by prompt.
    // Every manifest the bridge may render for a read_only task (the
    // extract/audit/review kinds plus the kindless fallback) must grant at
    // most read/search tools. The embedded assets are the source of truth
    // (rust_embed), so this checks the exact bytes a worker will receive.
    #[test]
    fn read_only_worker_renders_expose_no_write_capabilities() {
        let assets: Vec<(String, Vec<u8>)> = worker_assets().collect();
        for name in ["cuttle-audit", "cuttle-extract", "cuttle-review"] {
            let (_, bytes) = assets
                .iter()
                .find(|(asset, _)| asset == &format!("agents/{name}.md"))
                .unwrap_or_else(|| panic!("read-only manifest {name} missing from assets"));
            let text = std::str::from_utf8(bytes).unwrap();
            let tools = text
                .lines()
                .find_map(|line| line.strip_prefix("tools:"))
                .unwrap_or_else(|| panic!("{name} manifest has no tools frontmatter"));
            for tool in tools.split(',').map(str::trim) {
                assert!(
                    !matches!(tool, "write" | "edit" | "bash"),
                    "read-only manifest {name} grants {tool}; read_only must be tool-enforced"
                );
            }
            // The boundary is stated in the manifest body, not left implicit
            // (checked for the manifests this change owns; the tools-list
            // guarantee above still applies to every read-only manifest).
            if matches!(name, "cuttle-audit" | "cuttle-extract") {
                assert!(
                    text.contains("enforced at the tool level"),
                    "read-only manifest {name} must state the enforced boundary"
                );
            }
        }
    }

    // A write-capable kind must never appear in the read-only set the bridge
    // uses, and the write manifests stay disjoint from the read-only kinds.
    #[test]
    fn write_kinds_and_read_only_kinds_use_disjoint_manifests() {
        let text: Vec<(String, Vec<u8>)> = worker_assets().collect();
        let tools_of = |name: &str| -> String {
            let (_, bytes) = text
                .iter()
                .find(|(asset, _)| asset == &format!("agents/{name}.md"))
                .expect("manifest present");
            std::str::from_utf8(bytes)
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("tools:"))
                .unwrap_or_default()
                .to_string()
        };
        // Write kinds keep their capability: the boundary narrows only
        // read_only, it never silently disables write work.
        assert!(tools_of("cuttle-implement").contains("edit"));
        assert!(tools_of("cuttle-edit").contains("edit"));
        // ... while every kind the bridge treats as read-only stays read-only.
        for name in ["cuttle-audit", "cuttle-extract", "cuttle-review"] {
            let tools = tools_of(name);
            assert!(!tools.contains("edit") && !tools.contains("write") && !tools.contains("bash"));
        }
    }

    #[test]
    fn worker_delivery_respects_explicit_opt_out() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("extensions/subagent/config.json");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original = br#"{"intercomBridge":{"resultDelivery":false}}"#;
        fs::write(&config, original).unwrap();
        assert!(worker_delivery(dir.path(), true, false).unwrap().is_none());
        assert_eq!(fs::read(&config).unwrap(), original);
    }

    #[test]
    fn worker_install_is_reversible_and_detects_drift() {
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(
            "version: 2\nname: demo\nhosts: {}\nmodels: {}\nrouting:\n  pools:\n    local-worker: {models: [test]}\n    other: {models: [test]}\n",
        ).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path();
        let path = agent.join("settings.json");
        let old = json!({"defaultModel":"parent","subagents":{"custom":true}});
        fs::write(&path, old.to_string()).unwrap();
        install_local_workers(&site, Some(agent), true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), old.to_string());
        assert!(!agent.join("models.json").exists());
        let config = agent.join("extensions/subagent/config.json");
        assert!(!config.exists());
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original_config = json!({"timeoutMs": 5000, "intercomBridge":{"mode":"always"}});
        fs::write(&config, original_config.to_string()).unwrap();
        let bridge = agent.join("extensions/cuttle-swarm.ts");
        assert!(!bridge.exists());
        fs::write(&bridge, "// The existing pi-subagents runtime owns execution.\n// my edits").unwrap();
        assert!(install_local_workers(&site, Some(agent), false).is_err());
        assert!(fs::read_to_string(&bridge).unwrap().ends_with("my edits"));
        fs::remove_file(&bridge).unwrap();
        for _ in 0..2 {
            install_local_workers(&site, Some(agent), false).unwrap();
            let installed: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            assert_eq!(installed["intercomBridge"]["resultDelivery"], true);
            assert_eq!(installed["intercomBridge"]["mode"], "always");
            assert_eq!(installed["timeoutMs"], 5000);
            assert!(bridge.is_file());
            assert!(agent.join("agents/cuttle-extract.md").is_file());
        assert!(agent.join("agents/cuttle-guard.ts").is_file());
        assert!(agent.join("agents/cuttle-stream.ts").is_file());
            assert_eq!(local_worker_status(&site, agent), "local pools configured");
        }
        assert!(sync_pi(&site,agent,true).unwrap().actions.iter().all(|a| !a.starts_with("write ")));
        fs::remove_file(&bridge).unwrap();
        assert_ne!(local_worker_status(&site,agent), "local pools configured");
        sync_pi(&site,agent,false).unwrap();
        assert_eq!(local_worker_status(&site,agent), "local pools configured");
        let models = agent.join("models.json");
        let original = fs::read_to_string(&models).unwrap();
        let actual: Value=serde_json::from_str(&original).unwrap();
        assert_eq!(actual["providers"]["gateway"],crate::render::render_pi(&site)["providers"]["gateway"]);
        fs::write(&models, "{}").unwrap();
        assert_eq!(local_worker_status(&site, agent), "check gateway and worker pools");
        fs::write(&models, original).unwrap();
        fs::remove_file(agent.join("agents/cuttle-edit.md")).unwrap();
        sync_pi(&site,agent,false).unwrap();
        assert!(agent.join("agents/cuttle-edit.md").exists());
        let local = fs::read(&path).unwrap();
        let changed = br#"{"defaultModel":"parent","subagents":{"defaultModel":"custom"}}"#;
        fs::write(&path, changed).unwrap();
        assert!(sync_pi(&site, agent, false).is_err());
        assert_eq!(fs::read(&path).unwrap(),changed);
        fs::write(&path, local).unwrap();
        let custom=agent.join("agents/cuttle-audit.md");
        fs::write(&custom,"custom").unwrap();
        assert_eq!(local_worker_status(&site, agent),"repair: local worker definitions");
        assert!(install_local_workers(&site,Some(agent),false).is_err());
        uninstall_pi(Some(agent)).unwrap();
        assert_eq!(fs::read_to_string(custom).unwrap(),"custom");
        assert!(!agent.join("agents/cuttle-edit.md").exists());
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&config).unwrap()).unwrap(), original_config);
        assert!(!bridge.exists());
        let restored: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(restored, old);
    }
}

pub(super) const WORKER_GUIDANCE: &str = "For a new authorized swarm use cuttle_swarm action=prepare with data={objective,access,profile?} when available. For manual write readiness seed a file first and have cuttle-edit modify it. Inspect before resuming. Start with data={pool,slots,solo_cost?,delegated_cost?,tasks:[{id,title,objective,cwd,task,target,after,read_only,kind,check,escalate_to}]}, using the resolved pool/local-worker ID and free slots. It calls pi-subagents once per ready task. Never duplicate launches. Use advise before start. Yield between exceptions. After integration and final checks use accept with evidence. Review terminal tasks via verify/retry/block with data={id,evidence}. For manual dispatch use Pi's native subagent tool directly. Reuse an existing list result. If discovery is necessary, call subagent with action=list once, without options.view. Do not guess Code Mode aliases or request a JSON view. Launch one worker per native call with async=true, context=fresh and model=gateway/<resolved pool>.";

pub(super) fn readiness_files(home: &Path, cwd: &Path) -> Vec<PathBuf> {
    let agent = agent_dir(home);
    let mut files = [
        "install/current-version",
        "npm/node_modules/pi-subagents/package.json",
        "extensions/subagent/config.json",
        "extensions/cuttle-router.ts",
        "cuttle-router.json",
    ].map(|p| agent.join(p)).to_vec();
    for root in [agent, cwd.join(".pi")] {
        files.extend(worker_assets().map(|(name,_)|root.join(name)));
        for name in [
            "settings.json", "models.json", "agents/worker.md", "agents/reviewer.md",
            "skills/cuttle-swarm/SKILL.md", "skills/cuttle-swarm/references/readiness.md",
            "skills/cuttle-swarm/references/worker-brief.md", "skills/cuttle-swarm/references/recovery.md",
        ] {
            files.push(root.join(name));
        }
    }
    files
}

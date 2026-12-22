use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use serde_yaml_ng::{Mapping, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cluster_edit;
use crate::probe::{backend_kind, detect_models, ProbedModel};
use crate::proc;
use crate::schema::{load_and_validate, Site};

fn cmp_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(>=|<=|==|!=|>|<)\s*(-?\d+(?:\.\d+)?)$").expect("valid cmp regex")
    })
}

pub fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "True".into() } else { "False".into() }),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

pub fn value_to_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub fn matches_value(actual: Option<&Value>, expected: &Value) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    if actual.is_null() {
        return false;
    }
    if let Value::String(exp_str) = expected {
        if let Some(caps) = cmp_regex().captures(exp_str.trim()) {
            let op = &caps[1];
            let rhs: f64 = match caps[2].parse() {
                Ok(n) => n,
                Err(_) => return false,
            };
            let Some(a) = value_to_f64(actual) else {
                return false;
            };
            return match op {
                ">=" => a >= rhs,
                "<=" => a <= rhs,
                "==" => (a - rhs).abs() < f64::EPSILON,
                "!=" => (a - rhs).abs() >= f64::EPSILON,
                ">" => a > rhs,
                "<" => a < rhs,
                _ => false,
            };
        }
    }
    match (value_to_string(actual), value_to_string(expected)) {
        (Some(a), Some(e)) => a == e,
        _ => actual == expected,
    }
}

fn host_matches(host_map: &Mapping, select: &Mapping) -> bool {
    let mut combined: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(labels) = host_map
        .get(Value::from("labels"))
        .and_then(|v| v.as_mapping())
    {
        for (k, v) in labels {
            if let Some(ks) = k.as_str() {
                combined.insert(ks.to_string(), v.clone());
            }
        }
    }
    if let Some(mem) = host_map.get(Value::from("memory_gb")) {
        combined.insert("memory_gb".to_string(), mem.clone());
    }
    if let Some(os) = host_map.get(Value::from("os")) {
        combined.insert("os".to_string(), os.clone());
    }
    select.iter().all(|(k, v)| {
        let Some(ks) = k.as_str() else {
            return false;
        };
        matches_value(combined.get(ks), v)
    })
}

pub fn match_hosts(site: &Site, select: &Mapping) -> Vec<String> {
    let mut out = Vec::new();
    let Some(hosts) = site.hosts_map() else {
        return out;
    };
    for (name_val, host_val) in hosts {
        let Some(name) = name_val.as_str() else {
            continue;
        };
        let Some(host_map) = host_val.as_mapping() else {
            continue;
        };
        if host_matches(host_map, select) {
            out.push(name.to_string());
        }
    }
    out
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Read and parse cluster.yaml for mutation. A parse error is fatal: we must
/// never start from an empty mapping, or a corrupt file would be replaced by
/// an empty config (data loss).
fn read_cluster(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path)
        .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
    serde_yaml_ng::from_str(&text)
        .map_err(|e| anyhow!("refusing to edit {}: malformed YAML: {e}", path.display()))
}

pub fn apply_node(cluster_path: impl AsRef<Path>, name: &str, entry: &JsonValue) -> Result<()> {
    let path = cluster_path.as_ref();
    cluster_edit::update_yaml(path, &format!("node {name} enrolled"), |data| {
        merge_node(data, name, entry)
    })
    .map_err(|e| anyhow!("failed to update {}: {e}", path.display()))
}

fn merge_node(data: &mut Value, name: &str, entry: &JsonValue) -> Result<()> {
    let hosts = data
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?
        .entry(Value::from("hosts"))
        .or_insert_with(|| Value::Mapping(Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("hosts must be a mapping"))?;
    let host = hosts
        .entry(Value::from(name))
        .or_insert_with(|| Value::Mapping(Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("hosts.{name} must be a mapping"))?;
    let incoming: Mapping = serde_json::from_value(entry.clone())?;
    if let (Some(old), Some(new)) = (
        host.get("agent_url")
            .and_then(Value::as_str)
            .and_then(url_host),
        incoming
            .get("agent_url")
            .and_then(Value::as_str)
            .and_then(url_host),
    ) {
        if old != new {
            refresh_worker_urls(host, &old, &new);
        }
    }
    for (key, val) in incoming {
        match key.as_str() {
            Some("agent_url") => {
                host.insert(key, val);
            }
            Some("backend" | "labels") if host.contains_key(&key) => {
                if let (Some(existing), Some(new)) =
                    (host[&key].as_mapping_mut(), val.as_mapping())
                {
                    for (k, v) in new {
                        existing.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
            }
            _ => {
                host.entry(key).or_insert(val);
            }
        }
    }
    Ok(())
}

/// Only migrate endpoints that followed the old worker IP. Keep custom
/// addresses, ports and paths configured by the operator.
fn refresh_worker_urls(host: &mut Mapping, old: &str, new: &str) {
    let Some(backends) = host.get_mut("backend").and_then(Value::as_mapping_mut) else {
        return;
    };
    for backend in backends.values_mut() {
        for key in ["control_url", "gateway_url"] {
            let Some(value) = backend.get_mut(key) else {
                continue;
            };
            let Some(raw) = value.as_str() else { continue };
            if url_host(raw).as_deref() != Some(old) {
                continue;
            }
            if let Ok(mut url) = reqwest::Url::parse(raw) {
                let new_host = if new.contains(':') {
                    format!("[{new}]")
                } else {
                    new.into()
                };
                if url.set_host(Some(&new_host)).is_ok() {
                    *value = Value::from(url.as_str().trim_end_matches('/'));
                }
            }
        }
    }
}

/// Issue #56 join-time model warm-up: the model IDs the cluster config
/// already expects `name` to serve — placements pinned to the node by `host`
/// or whose `select` matches the enrolled host entry. Model IDs only (never
/// paths or secrets); deduplicated, in config order. Best-effort warm-up
/// signal: real model delivery stays lazy in the placement flow.
pub fn expected_models_for_node(site: &Site, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(host) = site
        .hosts_map()
        .and_then(|hosts| hosts.get(Value::from(name)))
        .and_then(|v| v.as_mapping())
    else {
        return out;
    };
    let Some(models) = site.models_map() else {
        return out;
    };
    for (_model_key, model_val) in models {
        let Some(placements) = model_val
            .as_mapping()
            .and_then(|m| m.get(Value::from("placements")))
            .and_then(|v| v.as_sequence())
        else {
            continue;
        };
        for p in placements.iter().filter_map(|v| v.as_mapping()) {
            let pinned = p.get(Value::from("host")).and_then(|v| v.as_str()) == Some(name);
            let selected = p
                .get(Value::from("select"))
                .and_then(|v| v.as_mapping())
                .is_some_and(|sel| host_matches(host, sel));
            if !(pinned || selected) {
                continue;
            }
            if let Some(mid) = p
                .get(Value::from("model_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !out.iter().any(|m| m == mid) {
                    out.push(mid.to_string());
                }
            }
        }
    }
    out
}

pub fn slice_for_node(site: &Site, name: &str) -> Option<JsonValue> {
    let host = site
        .hosts_map()?
        .get(Value::from(name))?
        .as_mapping()?;
    let os = host
        .get(Value::from("os"))
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or(JsonValue::Null);
    let memory_gb = host
        .get(Value::from("memory_gb"))
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or(JsonValue::Null);
    let labels = host
        .get(Value::from("labels"))
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!({}));
    let backends = host
        .get(Value::from("backend"))
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!({}));
    Some(json!({
        "node": name,
        "os": os,
        "memory_gb": memory_gb,
        "labels": labels,
        "backends": backends,
    }))
}

pub fn remove_node(cluster_path: impl AsRef<Path>, name: &str) -> Result<()> {
    let path = cluster_path.as_ref();
    let mut data = read_cluster(path)?;
    let original = data.clone();

    let hosts_snapshot = data
        .get("hosts")
        .and_then(|v| v.as_mapping())
        .cloned()
        .unwrap_or_default();
    if !hosts_snapshot.contains_key(Value::from(name)) {
        return Ok(());
    }

    let models_map = data
        .get("models")
        .and_then(|v| v.as_mapping())
        .cloned()
        .unwrap_or_default();

    let mut referencing = Vec::new();
    for (mk, mv) in &models_map {
        let Some(mname) = mk.as_str() else { continue };
        let Some(placements) = mv.get("placements").and_then(|v| v.as_sequence()) else {
            continue;
        };
        for (i, p) in placements.iter().enumerate() {
            if p.get("host").and_then(|v| v.as_str()) == Some(name) {
                referencing.push(format!("{mname}.{i}"));
            }
        }
    }
    if !referencing.is_empty() {
        return Err(anyhow!(
            "cannot remove node '{}': placements reference it ({}); remove or re-select those placements first",
            name,
            referencing.join(", ")
        ));
    }

    let mut pre_hosts = hosts_snapshot;
    pre_hosts.remove(Value::from(name));
    for (mk, mv) in &models_map {
        let Some(mname) = mk.as_str() else { continue };
        let Some(placements) = mv.get("placements").and_then(|v| v.as_sequence()) else {
            continue;
        };
        for (i, p) in placements.iter().enumerate() {
            let Some(select) = p.get("select").and_then(|v| v.as_mapping()) else {
                continue;
            };
            let survivors = pre_hosts.iter().any(|(_, hval)| {
                hval.as_mapping()
                    .is_some_and(|hm| host_matches(hm, select))
            });
            if !survivors {
                return Err(anyhow!(
                    "cannot remove node '{name}': models.{mname}.placements[{i}] select {select:?} would match no remaining host"
                ));
            }
        }
    }

    if let Some(root) = data.as_mapping_mut() {
        if let Some(hosts) = root
            .get_mut(Value::from("hosts"))
            .and_then(|v| v.as_mapping_mut())
        {
            hosts.remove(Value::from(name));
        }
    }

    cluster_edit::update_yaml(path, "remove node", |current| {
        anyhow::ensure!(*current == original, "cluster changed, retry");
        *current = data;
        Ok(())
    })?;
    load_and_validate(path)?;
    remove_enrolled_agent(name)?;
    Ok(())
}

fn tokens_path() -> PathBuf {
    proc::home_dir().join(".cuttle").join("join-tokens.json")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JoinCredential {
    pub code: String,
    pub token: String,
    pub ttl_seconds: i64,
}

pub fn issue_join_code(ttl_seconds: i64) -> Result<JoinCredential> {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = format!("cuttle-join-{}", URL_SAFE_NO_PAD.encode(bytes));
    let path = tokens_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut data: JsonMap<String, JsonValue> = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let now = now_secs();
    data.retain(|_, meta| {
        meta.get("expires")
            .and_then(|v| v.as_f64())
            .is_some_and(|exp| exp >= now)
    });

    // Ensure the short pairing code does not collide with an active entry.
    let mut code = crate::discovery::generate_pairing_code();
    while data
        .values()
        .any(|meta| meta.get("code").and_then(|v| v.as_str()) == Some(code.as_str()))
    {
        code = crate::discovery::generate_pairing_code();
    }

    data.insert(
        token.clone(),
        json!({
            "expires": now + ttl_seconds as f64,
            "code": code,
        }),
    );
    fs::write(&path, serde_json::to_string(&data)?)?;
    Ok(JoinCredential {
        code,
        token,
        ttl_seconds,
    })
}

pub fn issue_join_token(ttl_seconds: i64) -> Result<String> {
    Ok(issue_join_code(ttl_seconds)?.token)
}

pub fn verify_join_token(token: &str) -> bool {
    let path = tokens_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(mut data) = serde_json::from_str::<JsonMap<String, JsonValue>>(&text) else {
        return false;
    };
    let trimmed = token.trim();
    let meta = if let Some(m) = data.remove(trimmed) {
        m
    } else if let Some(norm_code) = crate::discovery::normalize_pairing_code(trimmed) {
        let matched_key = data
            .iter()
            .find(|(_, v)| v.get("code").and_then(|c| c.as_str()) == Some(norm_code.as_str()))
            .map(|(k, _)| k.clone());
        match matched_key.and_then(|k| data.remove(&k)) {
            Some(m) => m,
            None => return false,
        }
    } else {
        return false;
    };
    let valid = meta
        .get("expires")
        .and_then(|v| v.as_f64())
        .is_some_and(|exp| exp >= now_secs());
    let _ = fs::write(&path, serde_json::to_string(&data).unwrap_or_default());
    valid
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnrolledAgent {
    pub agent_url: String,
    pub agent_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscoveredModel {
    pub host: String,
    pub backend: String,
    pub model_id: String,
    pub size_gb: Option<f64>,
    pub control_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscoveredBackend {
    pub host: String,
    pub backend: String,
    pub control_url: String,
    pub gateway_url: String,
    pub newly_added: bool,
    pub models: Vec<ProbedModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProbeSyncResult {
    pub probed_nodes: Vec<String>,
    pub updated_nodes: Vec<String>,
    pub added_backends: Vec<DiscoveredBackend>,
    pub discovered_backends: Vec<DiscoveredBackend>,
    pub discovered_models: Vec<DiscoveredModel>,
    pub unreachable_nodes: Vec<String>,
}

pub fn agents_registry_path() -> PathBuf {
    proc::home_dir().join(".cuttle").join("agents.json")
}

type Registry = BTreeMap<String, EnrolledAgent>;

pub fn load_enrolled_agents() -> Result<Registry> {
    let path = agents_registry_path();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Registry::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .with_context(|| format!("corrupt agent registry at {}. Repair it before pairing", path.display()))
}

fn lock_registry() -> Result<cluster_edit::EditLock> {
    let path = agents_registry_path();
    fs::create_dir_all(cluster_edit::parent(&path))?;
    cluster_edit::EditLock::acquire(&path)
}

fn save_registry(agents: &Registry) -> Result<()> {
    let path = agents_registry_path();
    // NamedTempFile is private from creation. Publish only fully synced bytes.
    let mut staged = tempfile::NamedTempFile::new_in(cluster_edit::parent(&path))?;
    serde_json::to_writer_pretty(&mut staged, agents)?;
    staged.as_file().sync_all()?;
    staged.persist(&path).with_context(|| format!("cannot save {}", path.display()))?;
    Ok(())
}

fn agent_record(agent_url: &str, agent_token: &str) -> EnrolledAgent {
    EnrolledAgent {
        agent_url: agent_url.trim_end_matches('/').to_string(),
        agent_token: agent_token.to_string(),
    }
}

pub fn record_enrolled_agent(name: &str, agent_url: &str, agent_token: &str) -> Result<()> {
    let _lock = lock_registry()?;
    let mut agents = load_enrolled_agents()?;
    agents.insert(name.into(), agent_record(agent_url, agent_token));
    save_registry(&agents)
}

pub fn remove_enrolled_agent(name: &str) -> Result<()> {
    let _lock = lock_registry()?;
    let mut agents = load_enrolled_agents()?;
    if agents.remove(name).is_some() {
        save_registry(&agents)?;
    }
    Ok(())
}

/// Keep both locks through publication and any rollback. No network operations
/// run here, and a failed re-pair leaves the original agent credentials intact.
fn commit_enrollment(
    path: &Path,
    name: &str,
    entry: &JsonValue,
    agent: EnrolledAgent,
    save: impl FnOnce(&Registry) -> Result<()>,
) -> Result<Site> {
    let _site = cluster_edit::EditLock::acquire(path)?;
    let _registry = lock_registry()?;
    let mut agents = load_enrolled_agents()?;
    agents.insert(name.into(), agent);
    let original = fs::read_to_string(path)?;
    let mut data = serde_yaml_ng::from_str(&original)?;
    merge_node(&mut data, name, entry)?;
    let site = Site::from_value(path, data.clone())?;
    let change = cluster_edit::commit(path, data, format!("node {name} enrolled"))?;
    if let Err(error) = save(&agents) {
        cluster_edit::write_locked(path, &original, false).with_context(|| {
            format!("agent registry write failed ({error}) and rollback failed. Restore {} from {} and pair again",
                path.display(), change.backup.as_deref().unwrap_or(path).display())
        })?;
        return Err(error).context("agent registry write failed. Enrollment was rolled back");
    }
    Ok(site)
}

fn url_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let authority = rest.split('/').next()?;
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split(']').next().map(ToString::to_string);
    }
    let host = authority.split(':').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

fn url_port(url: &str) -> Option<u16> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let authority = rest.split('/').next()?;
    if let Some(v6) = authority.strip_prefix('[') {
        let after = v6.split(']').nth(1)?;
        return after.strip_prefix(':')?.parse::<u16>().ok();
    }
    let (_, port) = authority.rsplit_once(':')?;
    port.parse::<u16>().ok()
}

fn port_hint(backend: &str) -> u16 {
    match backend_kind(backend) {
        "omlx" | "vllm" => 8000,
        "ollama" => 11434,
        "lmstudio" => 1234,
        "llama_swap" | "llama_cpp" => 8080,
        "mtplx" => 8004,
        _ => 8000,
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "0.0.0.0" | "::")
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Resolve `(control_url, gateway_url)` for a backend discovered on a node.
/// Preserves odd/non-default ports reported by the agent and rewrites loopback
/// hosts to the node's advertised address.
pub fn rewrite_backend_urls(
    backend_name: &str,
    raw_value: &JsonValue,
    node_host: &str,
) -> (String, String) {
    let raw_url = raw_value.as_str().or_else(|| {
        let obj = raw_value.as_object()?;
        obj.get("control_url")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("url").and_then(|v| v.as_str()))
            .or_else(|| obj.get("gateway_url").and_then(|v| v.as_str()))
    });

    let explicit_port = raw_url
        .and_then(url_port)
        .or_else(|| {
            raw_value
                .as_object()
                .and_then(|o| o.get("port"))
                .and_then(|v| v.as_u64())
                .and_then(|p| u16::try_from(p).ok())
        })
        .unwrap_or_else(|| port_hint(backend_name));

    let effective_host = match raw_url.and_then(url_host) {
        Some(h) if !is_loopback_host(&h) => h,
        _ => node_host.to_string(),
    };

    let scheme = raw_url
        .filter(|u| u.trim_start().starts_with("https://"))
        .map(|_| "https")
        .unwrap_or("http");
    let control_url = format!("{scheme}://{}", format_host_port(&effective_host, explicit_port));
    let gateway_url = format!("{control_url}/v1");
    (control_url, gateway_url)
}

pub fn backend_entries_from_fingerprint(
    fingerprint: &JsonValue,
    advertise: &str,
) -> JsonMap<String, JsonValue> {
    let mut bmap = JsonMap::new();
    let Some(fp_backends) = fingerprint
        .get("backends")
        .and_then(|v| v.as_object())
    else {
        return bmap;
    };
    let node_host = url_host(advertise).unwrap_or_else(|| "127.0.0.1".to_string());
    for (backend, raw_val) in fp_backends {
        let (control_url, gateway_url) = rewrite_backend_urls(backend, raw_val, &node_host);
        bmap.insert(
            backend.clone(),
            json!({
                "gateway_url": gateway_url,
                "control_url": control_url,
            }),
        );
    }
    bmap
}

/// Probe a live enrolled agent at `agent_url/fingerprint` using `X-Cuttle-Token`.
pub async fn fetch_agent_fingerprint(agent_url: String, agent_token: String) -> Option<JsonValue> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?;
    let url = format!("{}/fingerprint", agent_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .header("X-Cuttle-Token", agent_token)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<JsonValue>().await.ok()
}

pub async fn handle_join<F, Fut>(
    cluster_path: impl AsRef<Path>,
    body: &JsonValue,
    dial_back: F,
) -> (u16, JsonValue)
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = bool>,
{
    handle_join_with_probe(cluster_path, body, dial_back, |_, _| async { None }).await
}

pub async fn handle_join_with_probe<F, Fut, P, PFut>(
    cluster_path: impl AsRef<Path>,
    body: &JsonValue,
    dial_back: F,
    post_probe: P,
) -> (u16, JsonValue)
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = bool>,
    P: FnOnce(String, String) -> PFut,
    PFut: Future<Output = Option<JsonValue>>,
{
    let token = body
        .get("token")
        .or_else(|| body.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let agent_token = body
        .get("agent_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(token);
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let advertise = body
        .get("advertise_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if name.is_empty() || !verify_join_token(token) {
        return (401, json!({ "error": "invalid or expired join token" }));
    }
    if advertise.is_empty() {
        return (400, json!({ "error": "advertise_url required" }));
    }

    let check_url = format!("{}/healthz", advertise.trim_end_matches('/'));
    if !dial_back(check_url).await {
        return (
            503,
            json!({
                "error": format!(
                    "cannot reach the agent back at {advertise} — enrollment aborted; check the agent is running and the port is open"
                )
            }),
        );
    }

    // Post-dial-back live probe against the node's agent (odd ports included).
    let live_fp = post_probe(advertise.to_string(), agent_token.to_string()).await;
    let body_fp = body.get("fingerprint");
    let merged_fp = merge_fingerprints(body_fp, live_fp.as_ref());
    let fingerprint = merged_fp.as_object();

    let mut host_entry = body
        .get("entry")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    if !host_entry.contains_key("os") {
        let os = fingerprint
            .and_then(|f| f.get("os"))
            .cloned()
            .unwrap_or_else(|| json!("unknown"));
        host_entry.insert("os".into(), os);
    }
    if !host_entry.contains_key("memory_gb") {
        let mem = fingerprint
            .and_then(|f| f.get("memory_gb"))
            .cloned()
            .unwrap_or_else(|| json!(0));
        host_entry.insert("memory_gb".into(), mem);
    }
    if !host_entry.contains_key("labels") || host_entry.get("labels").is_some_and(|v| v.is_null()) {
        host_entry.insert("labels".into(), json!({}));
    }
    if !host_entry.contains_key("chip") {
        if let Some(chip) = fingerprint.and_then(|f| f.get("chip")) {
            if !chip.is_null() {
                host_entry.insert("chip".into(), chip.clone());
            }
        }
    }
    host_entry.insert(
        "agent_url".into(),
        json!(advertise.trim_end_matches('/')),
    );

    let mut bmap = host_entry
        .get("backend")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let discovered = backend_entries_from_fingerprint(&merged_fp, advertise);
    for (k, v) in discovered {
        bmap.entry(k).or_insert(v);
    }
    let backends_found: Vec<String> = bmap.keys().cloned().collect();
    host_entry.insert("backend".into(), JsonValue::Object(bmap));

    let mut host_entry = JsonValue::Object(host_entry);
    crate::fit::merge_hardware(&mut host_entry, &merged_fp);
    let cpath = cluster_path.as_ref();
    let site = match commit_enrollment(
        cpath, name, &host_entry, agent_record(advertise, agent_token), save_registry,
    ) {
        Ok(site) => site,
        Err(e) => return (500, json!({"error": format!("enrollment failed: {e:#}")})),
    };
    let slice = slice_for_node(&site, name);
    // Issue #56 remainder: worker-side model warm-up signal. The worker pulls
    // each expected model it is missing onto its own disk (see
    // model_get::warm_join_models). Best-effort only — a newly enrolled node
    // usually has no placements yet, so an empty list here is normal and the
    // placement flow pulls models lazily later.
    let expected_models = expected_models_for_node(&site, name);
    (
        200,
        json!({
            "ok": true,
            "node": name,
            "slice": slice,
            "backends_found": backends_found,
            "expected_models": expected_models,
            // Issue #56 mixed-version check: the worker compares this against
            // its own version (see agent::version_handshake) and warns on mismatch.
            "cuttle_version": crate::upgrade::VERSION,
        }),
    )
}

fn merge_fingerprints(body_fp: Option<&JsonValue>, live_fp: Option<&JsonValue>) -> JsonValue {
    let mut out = body_fp
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut merged_backends = out
        .get("backends")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    if let Some(live_obj) = live_fp.and_then(|v| v.as_object()) {
        for (k, v) in live_obj {
            if k == "backends" {
                if let Some(lb) = v.as_object() {
                    for (bk, bv) in lb {
                        merged_backends.insert(bk.clone(), bv.clone());
                    }
                }
            } else if !v.is_null() {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if !merged_backends.is_empty() {
        out.insert("backends".into(), JsonValue::Object(merged_backends));
    }
    JsonValue::Object(out)
}

fn models_from_fingerprint(fp: &JsonValue, backend_name: &str) -> Option<Vec<ProbedModel>> {
    let arr = fp.get("models")?.get(backend_name)?.as_array()?;
    let mut out = Vec::new();
    for item in arr {
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let size_gb = item.get("size_gb").and_then(|v| v.as_f64());
        out.push(ProbedModel {
            id: id.to_string(),
            size_gb,
        });
    }
    Some(out)
}

/// Re-probe enrolled agent nodes and write missing hardware and backends
/// (including odd/non-default ports) into `cluster.yaml`, preserving existing
/// backends and creating a timestamped backup before writing.
pub async fn probe_enrolled_nodes(
    cluster_path: impl AsRef<Path>,
    target_node: Option<&str>,
) -> Result<ProbeSyncResult> {
    probe_enrolled_nodes_with(cluster_path, target_node, fetch_agent_fingerprint).await
}

pub async fn probe_enrolled_nodes_with<P, PFut>(
    cluster_path: impl AsRef<Path>,
    target_node: Option<&str>,
    mut probe_fn: P,
) -> Result<ProbeSyncResult>
where
    P: FnMut(String, String) -> PFut,
    PFut: Future<Output = Option<JsonValue>>,
{
    let path = cluster_path.as_ref();
    let data = read_cluster(path)?;

    let agents = load_enrolled_agents()?;
    let mut targets: Vec<(String, String, String)> = Vec::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();

    if let Some(hosts) = data.get("hosts").and_then(|v| v.as_mapping()) {
        for (hk, hv) in hosts {
            let Some(hname) = hk.as_str() else { continue };
            if let Some(filter) = target_node {
                if hname != filter {
                    continue;
                }
            }
            let agent_url_from_yaml = hv
                .as_mapping()
                .and_then(|m| m.get(Value::from("agent_url")))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            if let Some(entry) = agents.get(hname) {
                let url = agent_url_from_yaml.unwrap_or_else(|| entry.agent_url.clone());
                seen_nodes.insert(hname.to_string());
                targets.push((hname.to_string(), url, entry.agent_token.clone()));
            } else if let Some(url) = agent_url_from_yaml {
                seen_nodes.insert(hname.to_string());
                targets.push((hname.to_string(), url, String::new()));
            }
        }
    }

    if let Some(filter) = target_node {
        if !seen_nodes.contains(filter) {
            if let Some(entry) = agents.get(filter) {
                targets.push((
                    filter.to_string(),
                    entry.agent_url.clone(),
                    entry.agent_token.clone(),
                ));
            }
        }
    }

    let mut result = ProbeSyncResult::default();
    if targets.is_empty() {
        return Ok(result);
    }

    let http_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .ok();
    let mut observations = Vec::new();

    for (node_name, agent_url, agent_token) in targets {
        result.probed_nodes.push(node_name.clone());
        let Some(fp) = probe_fn(agent_url.clone(), agent_token.clone()).await else {
            result.unreachable_nodes.push(node_name);
            continue;
        };

        let discovered_map = backend_entries_from_fingerprint(&fp, &agent_url);
        let start = result.discovered_backends.len();
        for (bname, bval) in &discovered_map {
            let control_url = bval
                .get("control_url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let gateway_url = bval
                .get("gateway_url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();

            let models = match models_from_fingerprint(&fp, bname) {
                Some(m) => m,
                None => match http_client.as_ref() {
                    Some(c) if !control_url.is_empty() => {
                        detect_models(c, bname, &control_url).await
                    }
                    _ => Vec::new(),
                },
            };

            for m in &models {
                result.discovered_models.push(DiscoveredModel {
                    host: node_name.clone(),
                    backend: bname.clone(),
                    model_id: m.id.clone(),
                    size_gb: m.size_gb,
                    control_url: control_url.clone(),
                });
            }

            let disc_backend = DiscoveredBackend {
                host: node_name.clone(),
                backend: bname.clone(),
                control_url,
                gateway_url,
                newly_added: false,
                models,
            };
            result.discovered_backends.push(disc_backend);
        }

        let mut inventory = json!({});
        crate::fit::merge_hardware(&mut inventory, &fp);
        let range = start..result.discovered_backends.len();
        observations.push((node_name, agent_url, inventory, range));
    }

    // Never hold the edit lock during network I/O or write the pre-probe snapshot.
    cluster_edit::update_yaml(path, "probe: record hardware and backends", |raw| {
        for (name, url, inventory, range) in observations {
            let Some(host) = raw
                .get_mut("hosts")
                .and_then(|h| h.get_mut(name.as_str()))
                .and_then(Value::as_mapping_mut)
            else {
                continue;
            };
            if host
                .get("agent_url")
                .and_then(Value::as_str)
                .is_some_and(|s| s != url)
            {
                continue;
            }
            let before = host.clone();
            let fields: Mapping = serde_json::from_value(inventory)?;
            for (key, value) in fields {
                host.entry(key).or_insert(value);
            }
            for backend in &mut result.discovered_backends[range] {
                let backends = host
                    .entry(Value::from("backend"))
                    .or_insert_with(|| Value::Mapping(Mapping::new()))
                    .as_mapping_mut()
                    .ok_or_else(|| anyhow!("hosts.{name}.backend must be a mapping"))?;
                if !backends.contains_key(backend.backend.as_str()) {
                    backends.insert(
                        Value::from(backend.backend.as_str()),
                        serde_yaml_ng::to_value(json!({
                            "control_url": backend.control_url, "gateway_url": backend.gateway_url
                        }))?,
                    );
                    backend.newly_added = true;
                    result.added_backends.push(backend.clone());
                }
            }
            if *host != before {
                result.updated_nodes.push(name);
            }
        }
        Ok(())
    })?;

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{apply_node, handle_join};
    use crate::nodes::issue_join_token;
    use serde_json::json;
    use tempfile::TempDir;

    /// `issue_join_token`/`verify_join_token` resolve through HOME; tests that
    /// point HOME at a TempDir must not run concurrently with each other,
    /// nor with any other HOME-mutating lib test (shared cross-module lock).
    fn lock_home_env() -> std::sync::MutexGuard<'static, ()> {
        crate::daemon::master_key_tests::MASTER_KEY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    const VALID_CLUSTER: &str = "\
version: 2
name: nodes-unit
hosts:
  seed:
    os: linux
    memory_gb: 16
    labels: {role: light}
    backend:
      ollama: {gateway_url: \"http://127.0.0.1:11434/v1\"}
models:
  tiny:
    memory_gb: 1
    placements:
      - select: {role: light}
        backend: ollama
        model_id: tiny
routing:
  tiers: {normal: [tiny]}
  fallbacks: {}
  policy: {default_tier: normal}
";

    const CORRUPT_CLUSTER: &str = "hosts:\n  bigbox:\n   os: linux\n  broken: [unclosed\n";

    #[test]
    fn apply_node_refuses_corrupt_yaml_and_leaves_bytes_untouched() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cluster.yaml");
        std::fs::write(&path, CORRUPT_CLUSTER).unwrap();
        let before = std::fs::read(&path).unwrap();

        let err = apply_node(
            &path,
            "newnode",
            &json!({"os": "linux", "memory_gb": 8, "labels": {}, "backend": {}}),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(path.to_str().unwrap()),
            "error must name the offending path: {msg}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "a corrupt cluster.yaml must be left byte-identical, never replaced by an empty config"
        );
    }

    #[allow(clippy::await_holding_lock)] // current-thread test: the lock only serializes env mutation across parallel lib tests
    #[tokio::test]
    async fn handle_join_reports_the_coordinator_version_for_the_mixed_version_check() {
        let _home = lock_home_env();

                let dir = TempDir::new().unwrap();
        std::env::set_var("HOME", dir.path());
        let cluster = dir.path().join("cluster.yaml");
        std::fs::write(&cluster, VALID_CLUSTER).unwrap();

        let body = json!({
            "token": issue_join_token(600).unwrap(),
            "name": "worker",
            "advertise_url": "http://10.0.0.99:8100",
            "entry": {"os": "linux", "memory_gb": 16, "backend": {}},
        });
        let (code, payload) = handle_join(&cluster, &body, |_| async { true }).await;
        assert_eq!(code, 200, "{payload}");
        // The worker-side join compares this against its own version and warns
        // (never refuses) when the cluster runs mixed versions (issue #56).
        assert_eq!(
            payload["cuttle_version"].as_str(),
            Some(crate::upgrade::VERSION),
            "join response must carry the coordinator version: {payload}"
        );
    }

    #[allow(clippy::await_holding_lock)] // current-thread test: the lock only serializes env mutation across parallel lib tests
    #[tokio::test]
    async fn join_payload_lists_expected_models_matching_the_enrolled_node() {
        let _home = lock_home_env();
        let dir = TempDir::new().unwrap();
        std::env::set_var("HOME", dir.path());
        let cluster = dir.path().join("cluster.yaml");
        std::fs::write(&cluster, EXPECTED_MODELS_CLUSTER).unwrap();

        let body = json!({
            "token": issue_join_token(600).unwrap(),
            "name": "worker",
            "advertise_url": "http://10.0.0.99:8100",
            "entry": {"os": "linux", "memory_gb": 16, "backend": {"ollama": {"gateway_url": "http://127.0.0.1:11434/v1"}}},
        });
        let (code, payload) = handle_join(&cluster, &body, |_| async { true }).await;
        assert_eq!(code, 200, "{payload}");

        let expected = payload["expected_models"]
            .as_array()
            .unwrap_or_else(|| panic!("join payload must carry expected_models: {payload}"));
        // Pinned to the new node by explicit host, deduped despite two placements.
        assert_eq!(
            expected.iter().filter(|m| *m == &json!("llama3.2:latest")).count(),
            1,
            "pinned placement must appear exactly once: {expected:?}"
        );
        // Label/os-selected placement matching the freshly enrolled host entry.
        assert!(
            expected.contains(&json!("qwen2.5:7b")),
            "select-matched placement must be expected: {expected:?}"
        );
        // Placement pinned to a different host is not this node's business.
        assert!(
            !expected.contains(&json!("mistral:7b")),
            "other host's placement must not leak: {expected:?}"
        );
    }

    const EXPECTED_MODELS_CLUSTER: &str = "\
version: 2
name: expected-models-unit
hosts:
  seed:
    os: linux
    memory_gb: 16
    labels: {role: light}
    backend:
      ollama: {gateway_url: \"http://127.0.0.1:11434/v1\"}
models:
  pinned:
    memory_gb: 4
    placements:
      - host: worker
        backend: ollama
        model_id: llama3.2:latest
      - host: worker
        backend: ollama
        model_id: llama3.2:latest
  byselect:
    memory_gb: 8
    placements:
      - select: {os: linux}
        backend: ollama
        model_id: qwen2.5:7b
  elsewhere:
    memory_gb: 4
    placements:
      - host: seed
        backend: ollama
        model_id: mistral:7b
routing:
  tiers: {normal: [pinned, byselect, elsewhere]}
  fallbacks: {}
  policy: {default_tier: normal}
";

    #[test]
    fn apply_node_backs_up_before_writing_the_node_entry() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cluster.yaml");
        std::fs::write(&path, VALID_CLUSTER).unwrap();

        apply_node(
            &path,
            "alpha",
            &json!({
                "os": "linux",
                "memory_gb": 16,
                "labels": {"role": "light"},
                "backend": {"ollama": {"gateway_url": "http://10.0.0.9:11434/v1"}},
            }),
        )
        .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("alpha"), "node entry must be written: {text}");
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("cluster.yaml.bak."))
            .count();
        assert_eq!(
            backups, 1,
            "the atomic edit path must leave a backup before writing"
        );
    }

    #[test]
    fn reliability_concurrent_enrollments_preserve_both_config_and_registry() {
        let home = crate::daemon::master_key_tests::setup_env();
        let cluster = home.dir.path().join("cluster.yaml");
        std::fs::write(&cluster, VALID_CLUSTER).unwrap();
        let cluster = cluster.as_path();
        std::thread::scope(|scope| {
            for name in ["first", "second"] {
                scope.spawn(move || {
                    let url = format!("http://{name}.invalid");
                    let entry = json!({"agent_url":url, "memory_gb":8, "os":"linux", "backend":{}});
                    super::commit_enrollment(
                        cluster, name, &entry, super::agent_record(&url, "private"), super::save_registry,
                    ).unwrap();
                });
            }
        });
        let agents = super::load_enrolled_agents().unwrap();
        let yaml = super::read_cluster(cluster).unwrap();
        for name in ["first", "second"] {
            assert_eq!(yaml["hosts"][name]["agent_url"], agents[name].agent_url);
        }
    }

    #[test]
    fn reliability_failed_registry_publish_rolls_back_repair_and_preserves_credentials() {
        use std::fs;
        let home = crate::daemon::master_key_tests::setup_env();
        let path = home.dir.path().join("cluster.yaml");
        fs::write(&path, VALID_CLUSTER).unwrap();
        super::record_enrolled_agent("seed", "http://original.invalid", "previous").unwrap();
        let err = super::commit_enrollment(
            &path, "seed", &json!({"agent_url":"http://new.invalid"}),
            super::agent_record("http://new.invalid", "new"),
            |_| {
                assert_ne!(fs::read_to_string(&path).unwrap(), VALID_CLUSTER);
                anyhow::bail!("disk full")
            },
        ).unwrap_err();
        assert!(err.to_string().contains("rolled back"));
        assert_eq!(fs::read_to_string(&path).unwrap(), VALID_CLUSTER);
        assert_eq!(super::load_enrolled_agents().unwrap()["seed"].agent_token, "previous");
    }

    #[tokio::test]
    async fn inventory_join_fills_missing_fields_without_replacing_host_settings() {
        let home = crate::daemon::master_key_tests::setup_env();
        let path = home.dir.path().join("cluster.yaml");
        std::fs::write(&path, VALID_CLUSTER).unwrap();
        let body = json!({
            "name": "seed", "token": issue_join_token(600).unwrap(),
            "advertise_url": "http://10.0.0.2:8100",
            "entry": {"gpu_vram_gb": 8}, "fingerprint": {"gpu": "RTX 3060", "memory_gb": 64}
        });
        let (status, _) = super::handle_join_with_probe(
            &path,
            &body,
            |_| async { true },
            |_, _| async {
                Some(json!({"gpu_backend": "cuda", "cpu_cores": 6, "gpu_vram_gb": 12}))
            },
        )
        .await;
        assert_eq!(status, 200);
        let data = super::read_cluster(&path).unwrap();
        let seed = &data["hosts"]["seed"];
        assert_eq!(seed["memory_gb"], 16);
        assert_eq!(seed["gpu"], "RTX 3060");
        assert_eq!(seed["gpu_vram_gb"], 8);
        assert_eq!(seed["gpu_backend"], "cuda");
        assert_eq!(seed["cpu_cores"], 6);
        assert!(seed["backend"]["ollama"].is_mapping());
    }

    #[tokio::test]
    async fn inventory_probe_preserves_operator_changes_made_during_network_io() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cluster.yaml");
        let initial = VALID_CLUSTER.replace(
            "os: linux",
            "os: linux\n    agent_url: http://10.0.0.2:8100",
        );
        std::fs::write(&path, &initial).unwrap();
        let result = super::probe_enrolled_nodes_with(&path, Some("seed"), |_, _| {
            let changed = initial.replace("os: linux", "os: linux\n    gpu_vram_gb: 12");
            std::fs::write(&path, changed).unwrap();
            async {
                Some(json!({
                    "gpu": "NVIDIA RTX 4090", "gpu_vram_gb": 24, "cpu_cores": 12,
                    "gpu_backend": "cuda", "unified_memory": false, "memory_gb": 64,
                    "backends": {"llama_cpp": "http://localhost:8989"},
                    "models": {"llama_cpp": []}
                }))
            }
        })
        .await
        .unwrap();
        assert_eq!(result.updated_nodes, ["seed"]);
        let data = super::read_cluster(&path).unwrap();
        let seed = &data["hosts"]["seed"];
        assert_eq!(seed["gpu_vram_gb"], 12);
        assert_eq!(seed["memory_gb"], 16);
        assert_eq!(seed["cpu_cores"], 12);
        assert_eq!(seed["gpu_backend"], "cuda");
        assert_eq!(seed["unified_memory"], false);
        assert!(seed["backend"]["llama_cpp"].is_mapping());
    }

    #[test]
    fn inventory_rejoin_updates_the_worker_address_but_keeps_custom_endpoints() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("cluster.yaml");
        let initial = VALID_CLUSTER
            .replace(
                "os: linux",
                "os: linux\n    agent_url: http://10.0.0.2:8100",
            )
            .replace("127.0.0.1:11434", "10.0.0.2:11434")
            .replace(
                "gateway_url:",
                "control_url: \"https://10.0.0.15:1234\", gateway_url:",
            );
        std::fs::write(&path, initial).unwrap();
        apply_node(&path, "seed", &json!({
            "agent_url":"http://10.0.0.3:8100",
            "backend":{"ollama":{"gateway_url":"http://10.0.0.3:11434/v1", "control_url":"http://10.0.0.3:11434"}}
        })).unwrap();
        let data = super::read_cluster(&path).unwrap();
        let backend = &data["hosts"]["seed"]["backend"]["ollama"];
        assert_eq!(backend["gateway_url"], "http://10.0.0.3:11434/v1");
        assert_eq!(backend["control_url"], "https://10.0.0.15:1234");
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    #[test]
    fn reliability_corrupt_registry_is_preserved_and_concurrent_updates_survive() {
        let _env = crate::daemon::master_key_tests::setup_env();
        let path = agents_registry_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "partial").unwrap();
        assert!(record_enrolled_agent("node", "http://example.invalid", "secret").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "partial");
        fs::remove_file(&path).unwrap();
        std::thread::scope(|scope| {
            for i in 0..12 {
                scope.spawn(move || record_enrolled_agent(&format!("node-{i}"), "http://example.invalid", "secret").unwrap());
            }
        });
        let agents = load_enrolled_agents().unwrap();
        assert_eq!(agents.len(), 12);
        assert_eq!(agents["node-8"].agent_token, "secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}

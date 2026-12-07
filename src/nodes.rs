use anyhow::{anyhow, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use serde_yaml_ng::{Mapping, Value};
use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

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

pub fn apply_node(cluster_path: impl AsRef<Path>, name: &str, entry: &JsonValue) -> Result<()> {
    let path = cluster_path.as_ref();
    let text = fs::read_to_string(path)?;
    let mut data: Value =
        serde_yaml_ng::from_str(&text).unwrap_or_else(|_| Value::Mapping(Mapping::new()));
    let root = data
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let hosts_val = root
        .entry(Value::from("hosts"))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    let hosts = hosts_val
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("hosts must be a mapping"))?;
    let yaml_entry: Value = serde_json::from_value(entry.clone())?;
    hosts.insert(Value::from(name), yaml_entry);

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let backup_dir = parent.join("backups");
    fs::create_dir_all(&backup_dir)?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("cluster");
    let ts = now_secs() as u64;
    fs::copy(path, backup_dir.join(format!("{stem}.node-add-{ts}.yaml")))?;
    fs::write(path, serde_yaml_ng::to_string(&data)?)?;
    Ok(())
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
    let text = fs::read_to_string(path)?;
    let mut data: Value =
        serde_yaml_ng::from_str(&text).unwrap_or_else(|_| Value::Mapping(Mapping::new()));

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

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let backup_dir = parent.join("backups");
    fs::create_dir_all(&backup_dir)?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("cluster");
    let ts = now_secs() as u64;
    fs::copy(path, backup_dir.join(format!("{stem}.node-rm-{ts}.yaml")))?;
    fs::write(path, serde_yaml_ng::to_string(&data)?)?;
    load_and_validate(path)?;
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

/// Host part of an advertised agent URL, so engine backends enrolled from a
/// remote node point at that node rather than at the coordinator's loopback.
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

fn port_hint(backend: &str) -> &'static str {    match backend {
        "omlx" | "vllm" => ":8000",
        "ollama" => ":11434",
        "lmstudio" => ":1234",
        "llama_swap" => ":8080",
        "mtplx" => ":8004",
        _ => ":8000",
    }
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
    let token = body
        .get("token")
        .or_else(|| body.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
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

    let fingerprint = body.get("fingerprint").and_then(|v| v.as_object());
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
    let has_backend = host_entry
        .get("backend")
        .and_then(|v| v.as_object())
        .is_some_and(|m| !m.is_empty());
    if !has_backend {
        if let Some(fp_backends) = fingerprint
            .and_then(|f| f.get("backends"))
            .and_then(|v| v.as_object())
        {
            let node_host = url_host(advertise).unwrap_or_else(|| "127.0.0.1".to_string());
            let mut bmap = JsonMap::new();
            for backend in fp_backends.keys() {
                let hint = port_hint(backend);
                bmap.insert(
                    backend.clone(),
                    json!({
                        "gateway_url": format!("http://{node_host}{hint}/v1"),
                        "control_url": format!("http://{node_host}{hint}"),
                    }),
                );
            }
            host_entry.insert("backend".into(), JsonValue::Object(bmap));
        }
    }

    let cpath = cluster_path.as_ref();
    if let Err(e) = apply_node(cpath, name, &JsonValue::Object(host_entry)) {
        return (
            500,
            json!({ "error": format!("failed to write node into config: {e}") }),
        );
    }
    let site = match load_and_validate(cpath) {
        Ok(s) => s,
        Err(e) => {
            return (
                500,
                json!({ "error": format!("failed to write node into config: {e}") }),
            )
        }
    };
    let slice = slice_for_node(&site, name);
    (200, json!({ "ok": true, "node": name, "slice": slice }))
}

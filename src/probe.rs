use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::time::Duration;

pub const DEFAULT_BACKENDS: &[(&str, &str, &str)] = &[
    ("omlx", "http://127.0.0.1:8000", "/admin/api/models"),
    ("vllm", "http://127.0.0.1:8000", "/v1/models"),
    ("ollama", "http://127.0.0.1:11434", "/api/tags"),
    ("lmstudio", "http://127.0.0.1:1234", "/api/v0/models"),
    ("llama_swap", "http://127.0.0.1:8080", "/running"),
    ("mtplx", "http://127.0.0.1:8004", "/v1/models"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbedModel {
    pub id: String,
    pub size_gb: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeInfo {
    pub os: String,
    pub chip: String,
    pub memory_gb: f64,
    pub backends: Vec<(String, String)>,
    pub models: HashMap<String, Vec<ProbedModel>>,
}

fn run_cmd(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn detect_os() -> String {
    std::env::consts::OS.to_string()
}

pub fn detect_memory_gb() -> f64 {
    let os = std::env::consts::OS;
    if os == "macos" {
        let raw = run_cmd("sysctl", &["-n", "hw.memsize"]);
        if let Ok(bytes) = raw.parse::<u64>() {
            return ((bytes as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0;
        }
    } else if os == "linux" {
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            for line in text.lines() {
                if line.starts_with("MemTotal:") {
                    if let Some(kb) = line.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()) {
                        return ((kb as f64 / 1024_f64.powi(2)) * 10.0).round() / 10.0;
                    }
                }
            }
        }
    }
    0.0
}

pub fn detect_chip() -> String {
    let os = std::env::consts::OS;
    if os == "macos" {
        let s = run_cmd("sysctl", &["-n", "machdep.cpu.brand_string"]);
        if !s.is_empty() {
            return s;
        }
        return "Apple Silicon".to_string();
    } else if os == "linux" {
        if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
            for line in text.lines() {
                if line.starts_with("model name") {
                    if let Some((_, rhs)) = line.split_once(':') {
                        return rhs.trim().to_string();
                    }
                }
            }
        }
    }
    std::env::consts::ARCH.to_string()
}

pub async fn detect_backends(backends: Option<&[(&str, &str, &str)]>) -> Vec<(String, String)> {
    let list = backends.unwrap_or(DEFAULT_BACKENDS);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1500))
        .build()
        .expect("probe client");
    let mut found = Vec::new();
    let mut claimed = HashSet::new();

    for &(name, base, path) in list {
        if claimed.contains(base) {
            continue;
        }
        let url = format!("{}{}", base.trim_end_matches('/'), path);
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().as_u16() < 500 {
                found.push((name.to_string(), base.to_string()));
                claimed.insert(base);
            }
        }
    }
    found
}

pub async fn detect_models(client: &reqwest::Client, name: &str, base: &str) -> Vec<ProbedModel> {
    let b = base.trim_end_matches('/');
    let get = |url: String| async move {
        let resp = client
            .get(url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<Value>().await.ok()
    };

    match name {
        "omlx" => {
            let Some(data) = get(format!("{b}/admin/api/models")).await else {
                return vec![];
            };
            data.get("models")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
                            if id.is_empty() {
                                return None;
                            }
                            let size = m
                                .get("actual_size")
                                .and_then(|v| v.as_u64())
                                .or_else(|| m.get("estimated_size").and_then(|v| v.as_u64()))
                                .unwrap_or(0);
                            let size_gb = if size > 0 {
                                Some(((size as f64 / 1024_f64.powi(3)) * 100.0).round() / 100.0)
                            } else {
                                None
                            };
                            Some(ProbedModel { id, size_gb })
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        "ollama" => {
            let Some(data) = get(format!("{b}/api/tags")).await else {
                return vec![];
            };
            data.get("models")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            let id = m.get("name").and_then(|v| v.as_str())?.to_string();
                            if id.is_empty() {
                                return None;
                            }
                            let size = m.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                            let size_gb = if size > 0 {
                                Some(((size as f64 / 1024_f64.powi(3)) * 100.0).round() / 100.0)
                            } else {
                                None
                            };
                            Some(ProbedModel { id, size_gb })
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        "llama_swap" | "mtplx" | "vllm" | "supervised" => {
            let Some(data) = get(format!("{b}/v1/models")).await else {
                return vec![];
            };
            data.get("data")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
                            if id.is_empty() {
                                return None;
                            }
                            Some(ProbedModel { id, size_gb: None })
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        "lmstudio" => {
            let root = b.strip_suffix("/v1").unwrap_or(b);
            let Some(data) = get(format!("{root}/api/v0/models")).await else {
                return vec![];
            };
            data.get("data")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
                            if id.is_empty() {
                                return None;
                            }
                            Some(ProbedModel { id, size_gb: None })
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        _ => vec![],
    }
}

pub async fn probe() -> ProbeInfo {
    let backends = detect_backends(None).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("probe client");
    let mut models = HashMap::new();
    for (name, base) in &backends {
        let items = detect_models(&client, name, base).await;
        models.insert(name.clone(), items);
    }
    ProbeInfo {
        os: detect_os(),
        chip: detect_chip(),
        memory_gb: detect_memory_gb(),
        backends,
        models,
    }
}

fn docker_base(base: &str) -> String {
    base.replace("127.0.0.1", "host.docker.internal")
        .replace("localhost", "host.docker.internal")
}

pub fn probe_bandwidth_profile(info: &ProbeInfo) -> crate::fit::HostBandwidth {
    crate::fit::resolve_local_bandwidth(&info.chip, None, info.memory_gb)
}

pub fn starter_site(info: &ProbeInfo, docker: bool) -> Value {
    let mut host_backend = Map::new();
    for (name, base) in &info.backends {
        let mut b = base.clone();
        if docker {
            b = docker_base(&b);
        }
        let mut entry = Map::new();
        entry.insert("gateway_url".into(), json!(format!("{b}/v1")));
        entry.insert("control_url".into(), json!(b));
        if name == "llama_swap" {
            entry.insert("launcher".into(), json!("llama-server"));
        }
        if name == "mtplx" {
            entry.insert("manual".into(), json!(true));
        }
        host_backend.insert(name.clone(), Value::Object(entry));
    }
    if host_backend.is_empty() {
        host_backend.insert(
            "llama_swap".into(),
            json!({
                "gateway_url": "http://127.0.0.1:8080/v1",
                "control_url": "http://127.0.0.1:8080",
                "launcher": "llama-server",
            }),
        );
    }

    let mut models = Map::new();
    for (backend, items) in &info.models {
        for item in items {
            let mut key = item.id.clone();
            if models.contains_key(&key) {
                key = format!("{}@{backend}", item.id);
            }
            let mut placement = Map::new();
            placement.insert("host".into(), json!("primary"));
            placement.insert("backend".into(), json!(backend));
            placement.insert("model_id".into(), json!(item.id));
            if backend == "llama_swap" {
                let tail = item.id.rsplit('/').next().unwrap_or(&item.id);
                placement.insert("model_file".into(), json!(format!("/path/to/{tail}.gguf")));
            }
            let mem = item.size_gb.unwrap_or(1.0);
            models.insert(
                key,
                json!({
                    "memory_gb": mem,
                    "placements": [Value::Object(placement)],
                }),
            );
        }
    }

    if models.is_empty() {
        let first = host_backend.keys().next().cloned().unwrap_or_else(|| "llama_swap".into());
        let mut placement = Map::new();
        placement.insert("host".into(), json!("primary"));
        placement.insert("backend".into(), json!(first));
        placement.insert("model_id".into(), json!("replace-me"));
        if first == "llama_swap" {
            placement.insert("model_file".into(), json!("/path/to/replace-me.gguf"));
        }
        models.insert(
            "replace-me".into(),
            json!({
                "memory_gb": 1,
                "placements": [Value::Object(placement)],
            }),
        );
    }

    let mut ordered: Vec<(String, f64)> = models
        .iter()
        .map(|(k, v)| (k.clone(), v.get("memory_gb").and_then(|x| x.as_f64()).unwrap_or(0.0)))
        .collect();
    ordered.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let ordered_names: Vec<String> = ordered.into_iter().map(|(n, _)| n).collect();

    let mut tiers = Map::new();
    match ordered_names.len() {
        0 => {
            tiers.insert("trivial".into(), json!([]));
            tiers.insert("normal".into(), json!([]));
            tiers.insert("heavy".into(), json!([]));
        }
        1 => {
            tiers.insert("trivial".into(), json!([]));
            tiers.insert("normal".into(), json!(ordered_names));
            tiers.insert("heavy".into(), json!([]));
        }
        2 => {
            tiers.insert("trivial".into(), json!([ordered_names[0]]));
            tiers.insert("normal".into(), json!([ordered_names[1]]));
            tiers.insert("heavy".into(), json!([]));
        }
        n => {
            tiers.insert("trivial".into(), json!([ordered_names[0]]));
            tiers.insert("normal".into(), json!(ordered_names[1..n - 1]));
            tiers.insert("heavy".into(), json!([ordered_names[n - 1]]));
        }
    }

    let mut fallbacks = Map::new();
    if ordered_names.len() > 1 {
        for i in 0..ordered_names.len() - 1 {
            fallbacks.insert(
                ordered_names[i].clone(),
                json!(ordered_names[i + 1..]),
            );
        }
    }

    let mem = if info.memory_gb > 0.0 {
        info.memory_gb
    } else {
        32.0
    };
    let bw = probe_bandwidth_profile(info);
    let mut primary_host = Map::new();
    primary_host.insert("os".into(), json!(info.os));
    primary_host.insert("chip".into(), json!(info.chip));
    primary_host.insert("memory_gb".into(), json!(mem));
    if bw.verified && !bw.is_fallback {
        if let Some(gbps) = bw.gbps {
            primary_host.insert("memory_bandwidth_gbps".into(), json!(gbps));
        }
        if let Some(ref prof) = bw.hardware_profile {
            primary_host.insert("hardware_profile".into(), json!(prof));
        }
    }
    primary_host.insert("backend".into(), Value::Object(host_backend));

    json!({
        "version": 2,
        "name": "my-cluster",
        "hosts": {
            "primary": Value::Object(primary_host)
        },
        "models": Value::Object(models),
        "routing": {
            "tiers": Value::Object(tiers),
            "fallbacks": Value::Object(fallbacks),
            "policy": {
                "idle_minutes": 15,
                "headroom_gb": 8,
                "default_tier": "normal",
                "preflight": {"trivial": "ensure", "normal": "ensure", "heavy": "skip"},
                "wait_ms": {"default": 5000, "trivial": 2000, "normal": 6000},
            },
        },
    })
}

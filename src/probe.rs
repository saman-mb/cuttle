use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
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

/// Convert a byte count to whole GiB rounded to one decimal — the shared
/// rounding rule for every platform's total-memory reading.
fn memory_gb_from_bytes(bytes: u64) -> f64 {
    ((bytes as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0
}

pub fn detect_memory_gb() -> f64 {
    let os = std::env::consts::OS;
    if os == "macos" {
        let raw = run_cmd("sysctl", &["-n", "hw.memsize"]);
        if let Ok(bytes) = raw.parse::<u64>() {
            return memory_gb_from_bytes(bytes);
        }
    } else if os == "linux" {
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            for line in text.lines() {
                if line.starts_with("MemTotal:") {
                    if let Some(kb) = line.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()) {
                        return memory_gb_from_bytes(kb * 1024);
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        return memory_gb_from_bytes(sys.total_memory());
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
    #[cfg(windows)]
    {
        let mut sys = sysinfo::System::new();
        if let Some(cpu) = sys.cpus().first() {
            let brand = clean_cpu_brand(&cpu.brand());
            if !brand.is_empty() {
                return brand;
            }
        }
    }
    std::env::consts::ARCH.to_string()
}

/// Normalize a sysinfo CPU brand string (Windows often pads or double-spaces).
/// Only the Windows probe calls this; the unit test exercises it everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
fn clean_cpu_brand(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod probe_hardware_tests {
    use super::*;

    #[test]
    fn memory_gb_from_bytes_rounds_to_one_decimal() {
        assert_eq!(memory_gb_from_bytes(16 * 1024 * 1024 * 1024), 16.0);
        // 24.5 GiB
        assert_eq!(
            memory_gb_from_bytes((24.5 * 1024_f64.powi(3)) as u64),
            24.5
        );
        assert_eq!(memory_gb_from_bytes(0), 0.0);
    }

    #[test]
    fn clean_cpu_brand_collapses_whitespace() {
        assert_eq!(clean_cpu_brand("  Intel(R)  Core(TM)  i9-13900K  "), "Intel(R) Core(TM) i9-13900K");
        assert_eq!(clean_cpu_brand(""), "");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListeningPort {
    pub port: u16,
    pub process: Option<String>,
}

/// Normalize a disambiguated backend key like `"ollama_11435"` back to its
/// canonical engine kind (`"ollama"`).
pub fn backend_kind(name: &str) -> &str {
    match name {
        "omlx" | "vllm" | "ollama" | "lmstudio" | "llama_swap" | "mtplx" | "llama_cpp"
        | "supervised" => name,
        _ => {
            if let Some((prefix, suffix)) = name.rsplit_once('_') {
                if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                    return prefix;
                }
            }
            name
        }
    }
}

fn is_cuttle_or_proxy_process(comm: Option<&str>) -> bool {
    let Some(c) = comm else { return false };
    let lower = c.to_ascii_lowercase();
    lower.contains("cuttle") || lower.contains("litellm")
}

fn managed_cuttle_ports_in(run_dir: &std::path::Path) -> std::collections::HashSet<u16> {
    let mut ports = std::collections::HashSet::new();
    for name in [
        "cuttle-router.json",
        "cuttle-litellm.json",
        "cuttle-controller.json",
        "cuttle-dashboard.json",
    ] {
        let Ok(text) = std::fs::read_to_string(run_dir.join(name)) else {
            continue;
        };
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if let Some(p) = v.get("port").and_then(|x| x.as_u64()).and_then(|p| u16::try_from(p).ok()) {
                ports.insert(p);
            }
        }
    }
    ports
}

fn managed_cuttle_ports() -> std::collections::HashSet<u16> {
    managed_cuttle_ports_in(&crate::proc::home_dir().join(".cuttle").join("run"))
}

fn loopback_port(base: &str) -> Option<u16> {
    let rest = base
        .trim()
        .strip_prefix("http://")
        .or_else(|| base.trim().strip_prefix("https://"))?;
    let host_port = rest.split('/').next()?;
    let (host, port_str) = host_port.rsplit_once(':')?;
    if matches!(host, "127.0.0.1" | "localhost" | "0.0.0.0") {
        port_str.parse::<u16>().ok()
    } else {
        None
    }
}

/// Parse `lsof -nP -iTCP -sTCP:LISTEN -F pcn` output into candidate local listening ports.
pub fn parse_lsof_listeners(output: &str) -> Vec<ListeningPort> {
    let mut by_port: BTreeMap<u16, Option<String>> = BTreeMap::new();
    let mut current_comm: Option<String> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix('p') {
            if !rest.is_empty() {
                current_comm = None;
            }
        } else if let Some(comm) = line.strip_prefix('c') {
            let trimmed = comm.trim();
            if !trimmed.is_empty() {
                current_comm = Some(trimmed.to_string());
            }
        } else if let Some(name) = line.strip_prefix('n') {
            let local = name.split("->").next().unwrap_or(name).trim();
            let Some((_, port_str)) = local.rsplit_once(':') else {
                continue;
            };
            let Ok(port) = port_str.parse::<u16>() else {
                continue;
            };
            if port < 1024 {
                continue;
            }
            by_port
                .entry(port)
                .and_modify(|existing| {
                    if existing.is_none() {
                        *existing = current_comm.clone();
                    }
                })
                .or_insert_with(|| current_comm.clone());
        }
    }

    by_port
        .into_iter()
        .map(|(port, process)| ListeningPort { port, process })
        .collect()
}

/// Parse Linux `/proc/net/tcp` or `/proc/net/tcp6` contents into listening ports (>= 1024).
pub fn parse_proc_net_tcp(content: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = Vec::new();
    let mut seen = HashSet::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        // State 0A = TCP_LISTEN
        if !cols[3].eq_ignore_ascii_case("0A") {
            continue;
        }
        let Some((_, hex_port)) = cols[1].rsplit_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(hex_port, 16) else {
            continue;
        };
        if port >= 1024 && seen.insert(port) {
            ports.push(port);
        }
    }
    ports.sort_unstable();
    ports
}

/// Enumerate local listening TCP ports (>= 1024) on this machine.
pub fn list_listening_tcp_ports() -> Vec<ListeningPort> {
    if let Ok(out) = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"])
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed = parse_lsof_listeners(&stdout);
        if !parsed.is_empty() {
            return parsed;
        }
    }

    let mut by_port: BTreeMap<u16, Option<String>> = BTreeMap::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            for port in parse_proc_net_tcp(&text) {
                by_port.entry(port).or_insert(None);
            }
        }
    }
    by_port
        .into_iter()
        .map(|(port, process)| ListeningPort { port, process })
        .collect()
}

async fn get_json_with_timeout(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Option<Value> {
    let resp = client.get(url).timeout(timeout).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// Identify which inference engine (if any) is listening at `base`.
/// Uses strict endpoint + JSON payload checks so unrelated local services and
/// cuttle's own processes are never misclassified as engines.
pub async fn probe_port_engine(
    client: &reqwest::Client,
    base: &str,
    process_hint: Option<&str>,
) -> Option<String> {
    if is_cuttle_or_proxy_process(process_hint) {
        return None;
    }
    if let Some(port) = loopback_port(base) {
        if managed_cuttle_ports().contains(&port) {
            return None;
        }
    }
    let b = base.trim_end_matches('/');
    let t = Duration::from_millis(500);

    if let Some(v) = get_json_with_timeout(client, &format!("{b}/admin/api/models"), t).await {
        if v.get("models").is_some_and(|m| m.is_array()) {
            return Some("omlx".to_string());
        }
    }
    if let Some(v) = get_json_with_timeout(client, &format!("{b}/api/tags"), t).await {
        if v.get("models").is_some_and(|m| m.is_array()) {
            return Some("ollama".to_string());
        }
    }
    if let Some(v) = get_json_with_timeout(client, &format!("{b}/api/v0/models"), t).await {
        if v.get("data").is_some_and(|m| m.is_array()) {
            return Some("lmstudio".to_string());
        }
    }
    if let Some(v) = get_json_with_timeout(client, &format!("{b}/running"), t).await {
        if v.get("running").is_some_and(|m| m.is_array()) {
            return Some("llama_swap".to_string());
        }
    }
    if let Some(v) = get_json_with_timeout(client, &format!("{b}/v1/models"), t).await {
        if v.get("data").is_some_and(|m| m.is_array()) {
            // Avoid mistaking cuttle's own agent/router/controller or LiteLLM for an engine.
            if let Some(hz) = get_json_with_timeout(client, &format!("{b}/healthz"), t).await {
                if hz.get("role").and_then(|r| r.as_str()) == Some("agent") {
                    return None;
                }
            }
            if let Ok(live) = client
                .get(format!("{b}/health/liveliness"))
                .timeout(t)
                .send()
                .await
            {
                if live.status().is_success() {
                    return None;
                }
            }
            let proc_lower = process_hint.unwrap_or("").to_ascii_lowercase();
            if proc_lower.contains("mtplx") || b.ends_with(":8004") {
                return Some("mtplx".to_string());
            }
            if let Some(props) = get_json_with_timeout(client, &format!("{b}/props"), t).await {
                if props.get("default_generation_settings").is_some()
                    || props.get("total_slots").is_some()
                {
                    return Some("llama_cpp".to_string());
                }
            }
            return Some("vllm".to_string());
        }
    }
    None
}

fn default_probe_ports() -> Vec<u16> {
    vec![8000, 11434, 1234, 8080, 8004]
}

/// Probe default engine ports plus a caller-provided set of listening TCP ports
/// (excluding any ports in `exclude_ports`, such as the agent's own listener).
pub async fn detect_backends_with_candidates(
    candidates: &[ListeningPort],
    exclude_ports: &[u16],
) -> Vec<(String, String)> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1500))
        .build()
        .expect("probe client");

    let excluded: HashSet<u16> = exclude_ports.iter().copied().collect();
    let mut proc_by_port: HashMap<u16, Option<String>> = HashMap::new();
    for c in candidates {
        proc_by_port
            .entry(c.port)
            .and_modify(|existing| {
                if existing.is_none() {
                    *existing = c.process.clone();
                }
            })
            .or_insert_with(|| c.process.clone());
    }

    let mut ordered_ports: Vec<u16> = Vec::new();
    let mut seen_ports: HashSet<u16> = HashSet::new();
    for p in default_probe_ports() {
        if !excluded.contains(&p) && seen_ports.insert(p) {
            ordered_ports.push(p);
        }
    }
    let mut extra_ports: Vec<u16> = candidates
        .iter()
        .map(|c| c.port)
        .filter(|p| *p >= 1024 && !excluded.contains(p) && seen_ports.insert(*p))
        .collect();
    extra_ports.sort_unstable();
    ordered_ports.extend(extra_ports);

    let futs = ordered_ports.into_iter().map(|port| {
        let client = client.clone();
        let hint = proc_by_port.get(&port).cloned().flatten();
        async move {
            let base = format!("http://127.0.0.1:{port}");
            let kind = probe_port_engine(&client, &base, hint.as_deref()).await;
            (port, base, kind)
        }
    });

    let results = join_all(futs).await;
    // A swap child exposes its own API on a temporary port. Advertising it
    // separately bypasses the manager and leaves stale placements on unload.
    let mut managed = HashSet::new();
    if results.iter().any(|(_, _, kind)| kind.as_deref() == Some("llama_cpp")) {
        for (_, base, kind) in &results {
            if kind.as_deref() != Some("llama_swap") {
                continue;
            }
            if let Some(snapshot) = get_json_with_timeout(
                &client, &format!("{base}/running"), Duration::from_millis(1500),
            ).await {
                for model in snapshot["running"].as_array().into_iter().flatten() {
                    if let Some(port) = model["proxy"].as_str().and_then(loopback_port) {
                        managed.insert(port);
                    }
                }
            }
        }
    }
    let mut found: Vec<(String, String)> = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    for (port, base, kind) in results {
        let Some(kind) = kind else { continue };
        if kind == "llama_cpp" && managed.contains(&port) {
            continue;
        }
        let key = if used_names.insert(kind.clone()) {
            kind
        } else {
            let suffixed = format!("{kind}_{port}");
            used_names.insert(suffixed.clone());
            suffixed
        };
        found.push((key, base));
    }
    found
}

/// Probe both default engine ports and all local listening TCP ports (odd ports
/// included), skipping any ports listed in `exclude_ports`.
pub async fn detect_backends_excluding(exclude_ports: &[u16]) -> Vec<(String, String)> {
    let listeners = tokio::task::spawn_blocking(list_listening_tcp_ports)
        .await
        .unwrap_or_default();
    detect_backends_with_candidates(&listeners, exclude_ports).await
}

pub async fn detect_backends(backends: Option<&[(&str, &str, &str)]>) -> Vec<(String, String)> {
    if let Some(list) = backends {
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
        return found;
    }

    detect_backends_excluding(&[]).await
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

    match backend_kind(name) {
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
        "llama_swap" | "mtplx" | "vllm" | "llama_cpp" | "supervised" => {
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

/// Enrich real probes without injecting this machine's GPU into fixtures or remote probes.
pub fn local_starter(info: &ProbeInfo, docker: bool) -> Value {
    let mut filtered = info.clone();
    let capacity = crate::fit::local_hardware().effective_ceiling_gb();
    if capacity > 0.0 {
        filtered.memory_gb = capacity;
    }
    let mut raw = starter_site(&filtered, docker);
    let host = &mut raw["hosts"]["primary"];
    if info.memory_gb > 0.0 {
        host["memory_gb"] = json!(info.memory_gb);
    }
    crate::fit::enrich_local_hardware(host);
    raw
}

/// Exclude known non-chat artifacts during automatic setup.
pub fn chat_candidate(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    !name.is_empty()
        && !["replace-me", "embed", "rerank", "bge-", "all-minilm", "mmproj", "clip-vit"]
            .iter()
            .any(|pattern| name.contains(pattern))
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
    for (backend, _) in &info.backends {
        for item in info.models.get(backend).into_iter().flatten() {
            if !chat_candidate(&item.id)
                || item.size_gb.is_some_and(|size| info.memory_gb > 0.0
                    && size + crate::fit::starter_headroom_gb(info.memory_gb) > info.memory_gb)
            {
                continue;
            }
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
                "headroom_gb": crate::fit::starter_headroom_gb(mem),
                "default_tier": "normal",
                "preflight": {"trivial": "ensure", "normal": "ensure", "heavy": "skip"},
                "wait_ms": {"default": 5000, "trivial": 2000, "normal": 6000},
            },
        },
    })
}

#[cfg(test)]
mod managed_port_tests {
    use super::*;

    #[tokio::test]
    async fn discovery_skips_swap_children_but_keeps_independent_servers() {
        use axum::{routing::get, Json, Router};
        let mut candidates = Vec::new();
        for _ in 0..2 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            candidates.push(ListeningPort { port, process: Some("llama-server".into()) });
            let app = Router::new()
                .route("/v1/models", get(|| async { Json(json!({"data": []})) }))
                .route("/props", get(|| async { Json(json!({"total_slots": 3})) }));
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        }
        let child = candidates[0].port;
        let independent = candidates[1].port;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let swap = listener.local_addr().unwrap().port();
        candidates.push(ListeningPort { port: swap, process: None });
        let app = Router::new().route("/running", get(move || async move {
            Json(json!({"running": [{"model":"example","proxy":format!("http://localhost:{child}")}]}))
        }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let found = detect_backends_with_candidates(&candidates, &default_probe_ports()).await;
        let ports: Vec<_> = found.iter().filter_map(|(_, base)| loopback_port(base)).collect();
        assert!(ports.contains(&swap) && ports.contains(&independent), "{found:?}");
        assert!(!ports.contains(&child), "{found:?}");
    }

    #[test]
    fn managed_cuttle_ports_in_reads_daemon_state_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cuttle-litellm.json"), r#"{"port": 4001}"#).unwrap();
        std::fs::write(dir.path().join("cuttle-router.json"), r#"{"port": 4000}"#).unwrap();
        let ports = managed_cuttle_ports_in(dir.path());
        assert!(ports.contains(&4001));
        assert!(ports.contains(&4000));
        assert!(!ports.contains(&8000));
    }

    #[test]
    fn loopback_port_extracts_local_ports_only() {
        assert_eq!(loopback_port("http://127.0.0.1:4001"), Some(4001));
        assert_eq!(loopback_port("http://localhost:8000/v1"), Some(8000));
        assert_eq!(loopback_port("http://10.0.0.50:8080"), None);
    }
}

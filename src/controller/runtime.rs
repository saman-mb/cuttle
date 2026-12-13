use chrono::{DateTime, NaiveDateTime, Utc};
use futures_util::future::join_all;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, RwLock};

use crate::controller::adapters::mtplx::{
    parse_active_requests, parse_loaded_model, swap_plan, MtplxSwap,
};
use crate::controller::adapters::{
    adapter_for, ensure_v1, get_json, Adapter, BackendActivity, BackendModel,
};
use crate::proc;
use crate::vitals::{
    aggregate_cluster_vitals, collect_local_vitals, collect_remote_vitals, NodeVitals,
};

pub type PortBusyFn = Arc<dyn Fn(u16) -> bool + Send + Sync>;

#[derive(Debug, Clone)]
pub struct ControllerConfig {
    pub raw: Value,
    pub models: Map<String, Value>,
    pub hosts: Map<String, Value>,
    pub idle_minutes: f64,
    pub headroom_gb: f64,
    pub max_host_memory_pct: f64,
    pub sweep_seconds: f64,
    pub wait_ms_default: u64,
    /// Issue #24: models kept resident — exempt from idle sweeps and
    /// re-loaded by the sweep when their host has room.
    pub warm_standby: Vec<String>,
}

impl ControllerConfig {
    pub fn from_value(raw: Value) -> Self {
        let models = raw
            .get("models")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let hosts = raw
            .get("hosts")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let idle_minutes = raw
            .get("idle_minutes")
            .and_then(|v| v.as_f64())
            .unwrap_or(15.0);
        let headroom_gb = raw
            .get("headroom_gb")
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0);
        let max_host_memory_pct = raw
            .get("max_host_memory_pct")
            .and_then(|v| v.as_f64())
            .map(|v| if v <= 1.0 { v * 100.0 } else { v })
            .unwrap_or(85.0)
            .clamp(50.0, 98.0);
        let sweep_seconds = raw
            .get("sweep_seconds")
            .and_then(|v| v.as_f64())
            .unwrap_or(60.0);
        let wait_ms_default = raw
            .get("wait_ms")
            .and_then(|w| w.get("normal"))
            .and_then(|v| v.as_u64())
            .unwrap_or(6000);
        let warm_standby = parse_warm_standby(raw.get("warm_standby").or(raw.get("standby")));
        Self {
            raw,
            models,
            hosts,
            idle_minutes,
            headroom_gb,
            max_host_memory_pct,
            sweep_seconds,
            wait_ms_default,
            warm_standby,
        }
    }
}

/// Issue #24: normalize the rendered warm-standby policy into a model list.
/// Accepted shapes: `["model", ...]`, `{"models": [...]}`, or
/// `{"model": minutes, ...}` (numeric value = per-model keep-warm minutes).
/// Anything else yields an empty list — the policy is optional.
fn parse_warm_standby(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(v) = v else { return out };
    if let Some(arr) = v.as_array() {
        for item in arr {
            push_warm_standby_name(&mut out, item.as_str().unwrap_or(""));
        }
    } else if let Some(map) = v.as_object() {
        if let Some(arr) = map.get("models").and_then(|v| v.as_array()) {
            for item in arr {
                push_warm_standby_name(&mut out, item.as_str().unwrap_or(""));
            }
        }
        for (k, val) in map {
            if k == "models" || k == "budget_gb" || !val.is_number() {
                continue;
            }
            push_warm_standby_name(&mut out, k);
        }
    }
    out
}

fn push_warm_standby_name(out: &mut Vec<String>, name: &str) {
    if !name.is_empty() && !out.iter().any(|m| m == name) {
        out.push(name.to_string());
    }
}

pub fn parse_ts(value: Option<&Value>) -> Option<f64> {
    let val = value?;
    if val.is_null() {
        return None;
    }
    if let Some(n) = val.as_f64() {
        return Some(n);
    }
    let s = val.as_str()?.trim();
    if let Ok(n) = s.parse::<f64>() {
        return Some(n);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp() as f64);
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).timestamp() as f64);
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).timestamp() as f64);
    }
    None
}

fn default_port_busy(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    let Ok(out) = Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:ESTABLISHED"])
        .output()
    else {
        return false;
    };
    !String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Persisted per-host health memory: when the host was last healthy and,
/// while down, when the up→down transition happened. Survives across
/// `state()` calls so `down_since` is stable while a host stays down.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostHealthState {
    pub last_ok_ts: Option<f64>,
    pub down_since_ts: Option<f64>,
}

/// Derived per-host health published on the state() nodes payload.
#[derive(Debug, Clone, PartialEq)]
pub struct HostHealth {
    /// `"up"` | `"degraded"` | `"down"`.
    pub state: String,
    /// Epoch seconds of the up→down transition; only set while `state` is
    /// `"down"`, and only when a prior `last_ok_ts` is known.
    pub down_since: Option<f64>,
}

/// Host is up while a probe succeeded within this window, degraded until the
/// newest probe is older than this, down beyond it.
const HEALTH_UP_WINDOW_S: f64 = 30.0;
const HEALTH_DOWN_AFTER_S: f64 = 300.0;

/// Issue #17: pressure-aware preemption ratio. oMLX starts evicting models
/// — possibly the hot, actively-streaming one — the moment used memory
/// crosses `memory_pressure.soft_bytes`, so cuttle acts first: once usage
/// reaches this fraction of the soft ceiling, the sweep unloads the largest
/// idle model on that host and lets the engine stay out of the victim
/// selection.
const PRESSURE_PREEMPT_SOFT_RATIO: f64 = 0.85;

/// Derive per-host health from the fresh `backends` payload (#92 `probed_at`
/// stamps + `error` markers) and persist down-transition memory in `health`.
/// Hosts with no backend probe entries get no health — absence of signal is
/// not a verdict. Mutates `health` in place (last_ok on up, down_since on the
/// first down) and returns one entry per probed host.
pub fn derive_host_health(
    backends: &Map<String, Value>,
    health: &mut HashMap<String, HostHealthState>,
    now: f64,
) -> HashMap<String, HostHealth> {
    let mut newest_probed: HashMap<&str, f64> = HashMap::new();
    let mut any_ok: HashSet<&str> = HashSet::new();
    for entry in backends.values() {
        let Some(host) = entry.get("host").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(p) = entry.get("probed_at").and_then(|v| v.as_f64()) {
            let slot = newest_probed.entry(host).or_insert(p);
            *slot = (*slot).max(p);
        }
        if entry.get("error").map(|v| v.is_null()).unwrap_or(false) {
            any_ok.insert(host);
        }
    }

    let mut out = HashMap::new();
    for (host, newest_ts) in newest_probed {
        let age = now - newest_ts;
        let st = health.entry(host.to_string()).or_default();
        let hh = if any_ok.contains(host) && age <= HEALTH_UP_WINDOW_S {
            st.last_ok_ts = Some(newest_ts);
            st.down_since_ts = None;
            HostHealth {
                state: "up".to_string(),
                down_since: None,
            }
        } else if age <= HEALTH_DOWN_AFTER_S {
            HostHealth {
                state: "degraded".to_string(),
                down_since: None,
            }
        } else {
            // Up→down transition: down_since is the last known-good instant.
            if st.down_since_ts.is_none() {
                st.down_since_ts = st.last_ok_ts;
            }
            HostHealth {
                state: "down".to_string(),
                down_since: st.down_since_ts,
            }
        };
        out.insert(host.to_string(), hh);
    }
    out
}

/// Idle term for a placement that cannot report byte headroom.
///
/// `unobservable_score` is `IDLE_UNOBSERVABLE_SCORE - load_penalty - host_penalty`.
/// Sized at ~50 GB of headroom: below a healthy idle oMLX placement's byte
/// headroom (so fresh sessions land on the faster engine instead of piling
/// onto an idle llama_swap), above a nearly-full oMLX's (so spread onto an
/// idle unobservable host still happens there). Spread under load is
/// unaffected: `BUSY_REQUEST_PENALTY` (10 TB) dwarfs this term, so any busy
/// placement still loses to any idle one.
const IDLE_UNOBSERVABLE_SCORE: f64 = 50_000_000_000.0; // 50 GB
/// Per-request penalty applied to any placement with active/in-flight requests
/// so idle healthy placements always outrank busy ones, regardless of engine.
const BUSY_REQUEST_PENALTY: f64 = 10_000_000_000_000.0; // 10 TB
/// Bonus for the host already holding this conversation's warm KV cache.
/// Larger than `IDLE_UNOBSERVABLE_SCORE` (50 GB) and non-saturated utilization
/// penalties (<= 10 TB), smaller than `SATURATED_PENALTY` (20 TB) and
/// `HOST_STRESS_PENALTY` (50 TB), so warm sessions stay pinned until their
/// host actually saturates or hits memory stress.
const AFFINITY_BONUS: f64 = 15_000_000_000_000.0; // 15 TB
/// Additional penalty when `active_requests >= max_parallel`.
const SATURATED_PENALTY: f64 = 20_000_000_000_000.0; // 20 TB
/// Penalty when host OS RAM utilization reaches or would exceed `max_host_memory_pct`.
const HOST_STRESS_PENALTY: f64 = 50_000_000_000_000.0; // 50 TB
/// Modest tie-breaker bonus for an already-loaded, idle placement.
const LOADED_IDLE_BONUS: f64 = 1_000_000_000.0; // 1 GB

fn host_memory_assessment(
    host: &str,
    model_mem_gb: f64,
    is_loaded: Option<bool>,
    node_vitals: &HashMap<String, NodeVitals>,
    max_host_memory_pct: f64,
) -> (bool, f64, Option<String>) {
    let Some(nv) = node_vitals.get(host) else {
        return (true, 0.0, None);
    };
    let (Some(mem_total_gb), Some(mem_used_gb)) = (nv.mem_total_gb, nv.mem_used_gb) else {
        return (true, 0.0, None);
    };
    if mem_total_gb <= 0.0 || mem_used_gb <= 0.0 {
        return (true, 0.0, None);
    }
    let cur_pct = (mem_used_gb / mem_total_gb) * 100.0;
    let cap_gb = (max_host_memory_pct / 100.0) * mem_total_gb;
    let host_free_gb = (cap_gb - mem_used_gb).max(0.0);
    let pressure_stressed = nv
        .mem_pressure
        .as_deref()
        .is_some_and(|p| p != "ok");
    let stressed = cur_pct >= max_host_memory_pct || pressure_stressed;

    if is_loaded != Some(true) {
        let proj_pct = ((mem_used_gb + model_mem_gb) / mem_total_gb) * 100.0;
        if stressed || proj_pct > max_host_memory_pct {
            return (
                false,
                HOST_STRESS_PENALTY,
                Some(format!(
                    "host '{host}' at {cur_pct:.1}% OS RAM (loading +{model_mem_gb:.1}G -> {proj_pct:.1}% exceeds {max_host_memory_pct:.0}% cap)"
                )),
            );
        }
    } else if stressed {
        return (true, HOST_STRESS_PENALTY / 2.0, None);
    }

    // Small positive bonus proportional to real host headroom breaks ties in
    // favor of the machine with more free OS RAM.
    let headroom_bonus = -(host_free_gb * 1_000_000_000.0);
    (true, headroom_bonus, None)
}

/// Free-memory signal for a non-oMLX (llama.cpp / llama-swap) placement.
///
/// The llama_swap adapter reports no engine memory figures, so the signal is
/// assembled from existing plumbing: the host's declared `ceiling_gb` (or
/// `memory_gb` fallback) is the ceiling, and OS vitals `mem_used_gb` is
/// current usage. `None` means the figure is unknown — callers must keep the
/// placement's previous score; unknown memory is never treated as zero.
///
/// Returns `(fits, free_gb, needed_gb, ceiling_gb)` where `needed_gb` is the
/// model size plus the configured headroom.
fn non_omlx_memory_signal(
    host: &str,
    host_ceilings: &HashMap<String, f64>,
    node_vitals: &HashMap<String, NodeVitals>,
    model_mem_gb: f64,
    headroom_gb: f64,
) -> Option<(bool, f64, f64, f64)> {
    let ceiling_gb = *host_ceilings.get(host)?;
    let used_gb = node_vitals.get(host)?.mem_used_gb?;
    if ceiling_gb <= 0.0 || used_gb <= 0.0 {
        return None;
    }
    let free_gb = (ceiling_gb - used_gb).max(0.0);
    let needed_gb = model_mem_gb + headroom_gb;
    Some((free_gb >= needed_gb, free_gb, needed_gb, ceiling_gb))
}

fn placement_load_penalty(active_requests: u64, placement: &Value) -> f64 {
    if active_requests == 0 {
        return 0.0;
    }
    let max_parallel = placement
        .get("max_parallel")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1);
    let mut penalty = (active_requests as f64 / max_parallel as f64) * BUSY_REQUEST_PENALTY;
    if active_requests >= max_parallel {
        penalty += SATURATED_PENALTY;
    }
    penalty
}

/// Non-oMLX score. Load is subtracted from the idle term; the 2 TB value does
/// not sit under a busy placement.
fn unobservable_score(active_requests: u64, placement: &Value, host_penalty: f64) -> f64 {
    let load = placement_load_penalty(active_requests, placement);
    IDLE_UNOBSERVABLE_SCORE - load - host_penalty
}

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
}

/// In-flight count carried on a model object (`active_requests`, or `inflight`).
fn json_active_requests(v: &Value) -> u64 {
    for key in ["active_requests", "inflight", "in_flight"] {
        if let Some(n) = v.get(key).and_then(json_u64) {
            return n;
        }
    }
    0
}

fn reported_active_requests(models: &[BackendModel]) -> u64 {
    models.iter().fold(0u64, |acc, model| {
        acc.saturating_add(json_active_requests(&model.raw))
    })
}

/// `host=count` pairs from the router's live streams, comma-separated.
pub(crate) fn parse_host_inflight(raw: &str) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((host, n)) = part.split_once('=') else {
            continue;
        };
        let host = host.trim();
        if host.is_empty() {
            continue;
        }
        let Ok(n) = n.trim().parse::<u64>() else {
            continue;
        };
        if n > 0 {
            out.insert(host.to_string(), n);
        }
    }
    out
}

/// Uniform 409 for lifecycle ops blocked by router-tracked streams: the
/// payload names the model and the in-flight count that held it up.
fn inflight_busy_refusal(model: &str, host: &str, inflight: u64, op: &str) -> (u16, Value) {
    (
        409,
        json!({
            "model": model,
            "host": host,
            "status": "busy",
            "active_requests": inflight,
            "error": format!(
                "busy: {inflight} in-flight router stream(s) on host '{host}'; refusing to {op}"
            ),
        }),
    )
}

/// Attach the scored memory exclusions (#43) to an ensure response so a
/// caller can tell an excluded placement from one that merely scored lower.
/// No-op when nothing was excluded, keeping existing response shapes intact.
fn with_exclusions(mut body: Value, excluded: &[Value]) -> Value {
    if !excluded.is_empty() {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("excluded".into(), json!(excluded));
        }
    }
    body
}

fn is_supervised(placement: &Value) -> bool {
    placement.get("kind").and_then(|v| v.as_str()) == Some("supervised")
}

fn supervised_name(placement: &Value) -> String {
    let host = placement
        .get("host")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let backend = placement
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    format!("{host}-{backend}")
}

/// Issue #89: the litellm gateway child the controller may restart to clear
/// a wedged deployment — never the router, never the engines.
const LITELLM_CHILD_NAME: &str = "cuttle-litellm";

/// Issue #89: tuning for the controller's wedged auto-recovery pass.
/// Defaults are production values; tests inject shorter windows.
#[derive(Debug, Clone, Copy)]
pub struct WedgedRecoveryLimits {
    /// Seconds a deployment must stay continuously wedged before a restart.
    pub sustained_secs: f64,
    /// Minimum seconds between recovery attempts for one deployment.
    pub cooldown_secs: f64,
}

impl Default for WedgedRecoveryLimits {
    fn default() -> Self {
        Self {
            sustained_secs: 120.0,
            cooldown_secs: 15.0 * 60.0,
        }
    }
}

/// Issue #89: cross-sweep memory for wedged recovery. `first_seen` only
/// holds deployments wedged in the latest observation (consecutive-sighting
/// rule); `manual` is surfaced by `state()` so `cuttle status` never reports
/// green for a deployment the controller could not recover.
#[derive(Default)]
struct WedgedRecoveryState {
    first_seen: HashMap<String, (Instant, u32)>,
    last_attempt: HashMap<String, Instant>,
    manual: Vec<Value>,
}

/// Issue #89: env for a restarted litellm child — the same recipe as
/// `daemon::default_children` (cluster `.env` plus the resolved master key).
/// Without it the fresh process loses the backend credentials litellm.yaml
/// interpolates and the router's auth.
fn litellm_restart_env(cluster: Option<&Path>) -> HashMap<String, String> {
    let Some(cluster) = cluster else {
        return HashMap::new();
    };
    let cluster_dir = cluster.parent().unwrap_or(Path::new("."));
    let mut env = crate::daemon::load_env_file(cluster_dir.join(".env"));
    if let Ok(resolved) = crate::schema::resolve_master_key(Some(cluster)) {
        env.insert("LITELLM_MASTER_KEY".into(), resolved.key);
    }
    env
}

/// Issue #89: one decision-log line per recovery attempt — the same
/// append + rotation pattern as `cloud_budget::append_flip_decision`.
fn append_wedged_recovery_decision(path: &Path, ts: f64, deployment: &str, outcome: &str) {
    use std::io::Write;
    let entry = json!({
        "ts": ts,
        "event": "wedged_recovery",
        "deployment": deployment,
        "outcome": outcome,
    });
    let _ = crate::router::telemetry::rotate_log_if_over_cap(
        path,
        crate::router::telemetry::log_cap_bytes(),
    );
    if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(fh, "{entry}");
    }
}

/// Issue #17: one decision-log line per pressure preempt — the same
/// append + rotation pattern as `append_wedged_recovery_decision`.
fn append_pressure_preempt_decision(path: &Path, ts: f64, host: &str, model: &str, pressure: &str) {
    use std::io::Write;
    let entry = json!({
        "ts": ts,
        "event": "pressure_preempt",
        "host": host,
        "model": model,
        "pressure": pressure,
    });
    let _ = crate::router::telemetry::rotate_log_if_over_cap(
        path,
        crate::router::telemetry::log_cap_bytes(),
    );
    if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(fh, "{entry}");
    }
}

pub struct Controller {
    config: RwLock<ControllerConfig>,
    client: reqwest::Client,
    port_busy: PortBusyFn,
    model_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    vitals_cache: Mutex<Option<(Instant, HashMap<String, NodeVitals>)>>,
    host_health: Mutex<HashMap<String, HostHealthState>>,
    last_touched: Mutex<HashMap<(String, String, String), Instant>>,
    wedged_recovery_state: Mutex<WedgedRecoveryState>,
}

impl Controller {
    pub fn new(config: Value) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            // One host off the network (ARP blackhole) otherwise holds every
            // `/state` snapshot for the OS connect timeout (~6s here), which
            // reads as a dead cluster in the dashboard. Bounding the connect
            // keeps the snapshot fast; per-probe read timeouts stay as they are.
            .connect_timeout(Duration::from_millis(800))
            .build()
            .expect("reqwest client");
        Self {
            config: RwLock::new(ControllerConfig::from_value(config)),
            client,
            port_busy: Arc::new(default_port_busy),
            model_locks: Mutex::new(HashMap::new()),
            vitals_cache: Mutex::new(None),
            host_health: Mutex::new(HashMap::new()),
            last_touched: Mutex::new(HashMap::new()),
            wedged_recovery_state: Mutex::new(WedgedRecoveryState::default()),
        }
    }

    pub fn with_port_busy(config: Value, port_busy: PortBusyFn) -> Self {
        let mut ctl = Self::new(config);
        ctl.port_busy = port_busy;
        ctl
    }

    pub async fn config_snapshot(&self) -> ControllerConfig {
        self.config.read().await.clone()
    }

    pub async fn reload(&self, config: Value) {
        let mut guard = self.config.write().await;
        *guard = ControllerConfig::from_value(config);
    }

    async fn model_lock(&self, model: &str) -> Arc<Mutex<()>> {
        let mut map = self.model_locks.lock().await;
        map.entry(model.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn adapter_for(&self, placement: &Value) -> Box<dyn Adapter> {
        if is_supervised(placement) {
            return adapter_for("supervised");
        }
        let backend = placement
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or("generic");
        adapter_for(backend)
    }

    /// Test helper / external vitals injection so unit tests can simulate stressed hosts.
    pub async fn set_vitals_cache(&self, vitals: HashMap<String, NodeVitals>) {
        *self.vitals_cache.lock().await = Some((Instant::now(), vitals));
    }

    /// Start every stopped supervised engine declared in cluster.yaml.
    ///
    /// Issue #38: `cuttle up` must not leave the cluster half-up. Engines are
    /// detached processes with their own pidfiles, so a daemon restart does
    /// not bring them back. Manual backends are the user's to start.
    pub async fn start_supervised_backends(&self) -> Vec<String> {
        let cfg = self.config_snapshot().await;
        let mut seen = HashSet::new();
        let mut started = Vec::new();
        for model in cfg.models.values() {
            let Some(placements) = model.get("placements").and_then(|v| v.as_array()) else {
                continue;
            };
            for p in placements {
                if p.get("manual").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                if !is_supervised(p) {
                    continue;
                }
                let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
                let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
                let key = format!("{host}/{backend}");
                if !seen.insert(key.clone()) {
                    continue;
                }
                let name = supervised_name(p);
                if proc::running(&name) {
                    continue;
                }
                let cmd = p.get("command").and_then(|v| v.as_str()).unwrap_or("");
                let port = p.get("port").and_then(|v| v.as_u64()).unwrap_or(0);
                let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
                let expanded = cmd
                    .replace("{model_id}", model_id)
                    .replace("{port}", &port.to_string());
                let Some(argv) = shlex::split(&expanded) else {
                    started.push(format!("{key}: invalid command"));
                    continue;
                };
                match proc::spawn(&name, &argv, None) {
                    Ok(info) => {
                        if !proc::running_pid(info.pid) {
                            let tail = proc::log_tail(&name, 200);
                            started.push(format!("{key}: exited immediately ({tail})"));
                        } else {
                            started.push(format!("{key}: started"));
                        }
                    }
                    Err(err) => started.push(format!("{key}: failed ({err})")),
                }
            }
        }
        started
    }

    pub async fn state(&self) -> Value {
        let cfg = self.config_snapshot().await;
        let mut unique_backends: Vec<(String, Value)> = Vec::new();
        let mut seen = HashSet::new();

        for model in cfg.models.values() {
            let Some(placements) = model.get("placements").and_then(|v| v.as_array()) else {
                continue;
            };
            for p in placements {
                let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
                let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
                let key = format!("{host}/{backend}");
                if seen.insert(key.clone()) {
                    unique_backends.push((key, p.clone()));
                }
            }
        }

        // Also include host backends declared in cluster.yaml even if no model
        // placement references them yet (e.g. a newly enrolled worker node).
        for (host, hval) in &cfg.hosts {
            let Some(bmap) = hval.get("backends").and_then(|v| v.as_object()) else {
                continue;
            };
            for (backend, bcfg) in bmap {
                let key = format!("{host}/{backend}");
                if !seen.insert(key.clone()) {
                    continue;
                }
                let control_url = bcfg
                    .get("control_url")
                    .or_else(|| bcfg.get("gateway_url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mut entry = Map::new();
                entry.insert("host".into(), json!(host));
                entry.insert("backend".into(), json!(backend));
                entry.insert("control_url".into(), json!(control_url));
                if let Some(kind) = bcfg.get("kind") {
                    entry.insert("kind".into(), kind.clone());
                }
                if let Some(manual) = bcfg.get("manual") {
                    entry.insert("manual".into(), manual.clone());
                }
                unique_backends.push((key, Value::Object(entry)));
            }
        }

        let futs = unique_backends.into_iter().map(|(key, p)| {
            let client = self.client.clone();
            let adapter = self.adapter_for(&p);
            let sup = is_supervised(&p);
            let sup_name = supervised_name(&p);
            let host = p
                .get("host")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let backend = p
                .get("backend")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let control_url = p
                .get("control_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            async move {
                let caps = adapter.capabilities();
                let mut entry = Map::new();
                entry.insert("host".into(), json!(host));
                entry.insert("backend".into(), json!(backend.clone()));
                entry.insert("control_url".into(), json!(control_url.clone()));
                entry.insert("models".into(), json!([]));
                entry.insert("error".into(), Value::Null);
                entry.insert(
                    "capabilities".into(),
                    if sup {
                        json!({"load": true, "unload": true, "supervise": true})
                    } else {
                        json!({
                            "load": caps.supports_ensure,
                            "unload": caps.supports_unload,
                            "supervise": false,
                        })
                    },
                );

                if sup {
                    let info = proc::adopt(&sup_name);
                    match info {
                        Some(i) => {
                            entry.insert("pid".into(), json!(i.pid));
                            let up = (now_ts() - i.started_ts).max(0.0) as i64;
                            entry.insert("uptime_s".into(), json!(up));
                        }
                        None => {
                            entry.insert("pid".into(), Value::Null);
                            entry.insert("uptime_s".into(), json!(0));
                        }
                    }
                }

                match adapter.models(&client, &control_url).await {
                    Ok(models) => {
                        let loaded: Vec<Value> = models
                            .into_iter()
                            .filter(|m| m.loaded)
                            .map(|m| {
                                let gb = ((m.size_bytes as f64 / 1024_f64.powi(3)) * 10.0).round()
                                    / 10.0;
                                json!({ "id": m.id, "size_gb": gb })
                            })
                            .collect();
                        entry.insert("models".into(), Value::Array(loaded));
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if let Some(hint) = crate::netcheck::lan_privacy_hint(
                            &control_url,
                            &msg,
                            crate::netcheck::detect_launchd_managed(),
                        ) {
                            entry.insert("hint".into(), json!(hint));
                        }
                        entry.insert("error".into(), json!(msg));
                        // #92: a failed models probe must never read as
                        // "nothing loaded" — models: null is the explicit
                        // unknown, models: [] stays the probed-and-idle shape.
                        entry.insert("models".into(), Value::Null);
                    }
                }

                if backend == "omlx" {
                    let round_gb = |bytes: u64| {
                        ((bytes as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0
                    };
                    // #92: activity probe result is explicit — Ok fills the
                    // figures, Err emits nulls + activity_error so an
                    // unprobeable backend never reads as idle/current.
                    match adapter.activity(&client, &control_url).await {
                        Ok(act) => {
                        if act.max_bytes > 0 {
                            entry.insert("used_gb".into(), json!(round_gb(act.used_bytes)));
                            entry.insert("max_gb".into(), json!(round_gb(act.max_bytes)));
                        }
                        if let Some(mp) = act.raw.get("memory_pressure") {
                            if let Some(soft) = mp.get("soft_bytes").and_then(|v| v.as_u64()).filter(|&b| b > 0) {
                                entry.insert("soft_gb".into(), json!(round_gb(soft)));
                            }
                            if let Some(hard) = mp.get("hard_bytes").and_then(|v| v.as_u64()).filter(|&b| b > 0) {
                                entry.insert("hard_gb".into(), json!(round_gb(hard)));
                            }
                        }
                        entry.insert("active_requests".into(), json!(act.active_requests));
                        entry.insert("pressure".into(), json!(act.pressure));

                        if let Some(act_models) = act.raw.get("models").and_then(|v| v.as_array()) {
                            let by_id: HashMap<&str, &Value> = act_models
                                .iter()
                                .filter_map(|am| Some((am.get("id")?.as_str()?, am)))
                                .collect();
                            if let Some(Value::Array(loaded_arr)) = entry.get_mut("models") {
                                for mobj in loaded_arr.iter_mut() {
                                    let Some(id) = mobj.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
                                        continue;
                                    };
                                    let Some(am) = by_id.get(id.as_str()) else {
                                        continue;
                                    };
                                    if let Some(obj) = mobj.as_object_mut() {
                                        if let Some(ar) = am.get("active_requests").and_then(|v| v.as_u64()) {
                                            obj.insert("active_requests".into(), json!(ar));
                                        }
                                        if let Some(wr) = am.get("waiting_requests").and_then(|v| v.as_u64()) {
                                            obj.insert("waiting_requests".into(), json!(wr));
                                        }
                                        if let Some(idle) = am.get("idle_seconds").and_then(|v| v.as_f64()) {
                                            obj.insert("idle_seconds".into(), json!((idle * 10.0).round() / 10.0));
                                        }
                                        let pref = am.get("prefilling").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                                        let gen = am.get("generating").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                                        obj.insert("prefilling".into(), json!(pref));
                                        obj.insert("generating".into(), json!(gen));
                                    }
                                }
                            }
                        }
                        }
                        Err(err) => {
                            entry.insert("used_gb".into(), Value::Null);
                            entry.insert("max_gb".into(), Value::Null);
                            entry.insert("activity_error".into(), json!(err.to_string()));
                        }
                    }

                    let usage_url = format!("{}/admin/api/usage", control_url.trim_end_matches('/'));
                    if let Ok(usage) = get_json(&client, &usage_url, Duration::from_millis(1500)).await {
                        if let Some(arr) = usage.get("models").and_then(|v| v.as_array()) {
                            let mut usage_map = Map::new();
                            for u in arr {
                                let Some(mid) = u.get("model_id").and_then(|v| v.as_str()) else {
                                    continue;
                                };
                                let cache_eff = u.get("cache_efficiency").and_then(|v| v.as_f64()).map(|c| {
                                    let pct = if c <= 1.0 { c * 100.0 } else { c };
                                    (pct * 10.0).round() / 10.0
                                });
                                let gen_tps = u.get("generation_tps").and_then(|v| v.as_f64()).map(|t| (t * 10.0).round() / 10.0);
                                let pref_tps = u.get("prefill_tps").and_then(|v| v.as_f64()).map(|t| (t * 10.0).round() / 10.0);
                                usage_map.insert(
                                    mid.to_string(),
                                    json!({
                                        "requests": u.get("requests").and_then(|v| v.as_u64()).unwrap_or(0),
                                        "prompt_tokens": u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                                        "completion_tokens": u.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                                        "generation_tps": gen_tps,
                                        "prefill_tps": pref_tps,
                                        "cache_efficiency": cache_eff,
                                    }),
                                );
                            }
                            if !usage_map.is_empty() {
                                entry.insert("usage_by_model".into(), Value::Object(usage_map));
                            }
                        }
                    }
                }

                // #92: freshness stamp — consumers can compute the entry's
                // age instead of guessing whether the figures are current.
                entry.insert("probed_at".into(), json!(now_ts()));
                (key, Value::Object(entry))
            }
        });

        let results = join_all(futs).await;
        let mut backends_map = Map::new();
        for (k, v) in results {
            backends_map.insert(k, v);
        }

        let mut models_out = Map::new();
        for (name, m) in &cfg.models {
            let mem = m.get("memory_gb").cloned().unwrap_or(Value::Null);
            let cloud = m.get("cloud").and_then(|v| v.as_bool()).unwrap_or(false);
            let placements_out: Vec<Value> = m
                .get("placements")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|p| {
                            let mut obj = Map::new();
                            obj.insert("host".into(), p.get("host").cloned().unwrap_or(Value::Null));
                            obj.insert(
                                "backend".into(),
                                p.get("backend").cloned().unwrap_or(Value::Null),
                            );
                            obj.insert(
                                "model_id".into(),
                                p.get("model_id").cloned().unwrap_or(Value::Null),
                            );
                            obj.insert(
                                "manual".into(),
                                json!(p.get("manual").and_then(|v| v.as_bool()).unwrap_or(false)),
                            );
                            if let Some(k) = p.get("kind") {
                                obj.insert("kind".into(), k.clone());
                            }
                            Value::Object(obj)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut m_entry = Map::new();
            m_entry.insert("memory_gb".into(), mem);
            if cloud {
                m_entry.insert("cloud".into(), json!(true));
            }
            m_entry.insert("placements".into(), Value::Array(placements_out));
            models_out.insert(name.clone(), Value::Object(m_entry));
        }

        let node_map = self.collect_all_vitals(&cfg, false).await;
        let node_vec: Vec<NodeVitals> = node_map.values().cloned().collect();
        let cluster_vitals = aggregate_cluster_vitals(&node_vec);
        let mut nodes_out = Map::new();
        for (h, nv) in node_map {
            if let Ok(val) = serde_json::to_value(nv) {
                nodes_out.insert(h, val);
            }
        }

        // Host health rides on the nodes payload: `health` is always set for
        // probed hosts, `down_since` (epoch) only while the host is down.
        let now = now_ts();
        let host_health_out = {
            let mut health = self.host_health.lock().await;
            derive_host_health(&backends_map, &mut health, now)
        };
        for (host, hh) in &host_health_out {
            if let Some(Some(obj)) = nodes_out.get_mut(host).map(|v| v.as_object_mut()) {
                obj.insert("health".into(), json!(hh.state));
                if let Some(ds) = hh.down_since {
                    obj.insert("down_since".into(), json!(ds));
                }
            }
        }

        let local_only = cfg
            .raw
            .get("gateway")
            .and_then(|g| g.get("local_only"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let decisioning = {
            let dec = cfg.raw.get("decisioning");
            let model = dec
                .and_then(|d| d.get("model"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let base_url = dec
                .and_then(|d| d.get("base_url"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if !model.is_empty() && !base_url.is_empty() {
                "up"
            } else {
                "heuristic"
            }
        };

        let mut out = json!({
            "ts": now,
            "idle_minutes": cfg.idle_minutes,
            "headroom_gb": cfg.headroom_gb,
            "max_host_memory_pct": cfg.max_host_memory_pct,
            "local_only": local_only,
            "decisioning": decisioning,
            "backends": Value::Object(backends_map),
            "models": Value::Object(models_out),
            "nodes": Value::Object(nodes_out),
            "cluster_vitals": serde_json::to_value(cluster_vitals).unwrap_or(Value::Null),
        });
        // Issue #26: the sticky auto-flip marker (written by the sweep when
        // cloud quota died) so status/TUI can show why local-only is on.
        match crate::cloud_budget::read_flip_marker(
            &crate::cloud_budget::default_flip_marker_path(),
        ) {
            Some((ts, models)) => {
                out["local_only_auto"] = json!(true);
                out["local_only_auto_models"] = json!(models);
                out["local_only_auto_ts"] = json!(ts);
            }
            None => {
                out["local_only_auto"] = json!(false);
            }
        }
        // Issue #89: deployments the controller could not auto-recover must
        // surface instead of reporting green.
        let wedged_manual = self.wedged_recovery_state.lock().await.manual.clone();
        out["wedged_manual_restart"] = json!(!wedged_manual.is_empty());
        if !wedged_manual.is_empty() {
            out["wedged_manual_deployments"] = json!(wedged_manual);
        }
        out
    }

    /// Collect vitals for every configured/placed host. `hot_path` forbids
    /// SSH probing: the ensure path calls this per load, so an unreachable
    /// node must not add seconds of `ssh ConnectTimeout` per host. Explicit
    /// status/sweep paths may keep SSH.
    async fn collect_all_vitals(
        &self,
        cfg: &ControllerConfig,
        hot_path: bool,
    ) -> HashMap<String, NodeVitals> {
        {
            let guard = self.vitals_cache.lock().await;
            if let Some((at, ref map)) = *guard {
                if at.elapsed() < Duration::from_secs(3) {
                    return map.clone();
                }
            }
        }

        let mut host_entries: HashMap<String, Value> = cfg
            .hosts
            .iter()
            .map(|(k, v)| {
                let mut val = v.clone();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("allow_ssh".into(), json!(true));
                }
                (k.clone(), val)
            })
            .collect();

        for model in cfg.models.values() {
            let Some(placements) = model.get("placements").and_then(|v| v.as_array()) else {
                continue;
            };
            for p in placements {
                let Some(host) = p.get("host").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if host_entries.contains_key(host) {
                    continue;
                }
                let ctrl = p
                    .get("control_url")
                    .or_else(|| p.get("gateway_url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let is_local = ctrl.contains("127.0.0.1")
                    || ctrl.contains("localhost")
                    || ctrl.contains("::1");
                host_entries.insert(
                    host.to_string(),
                    json!({ "is_local": is_local, "allow_ssh": false }),
                );
            }
        }

        let futs = host_entries.into_iter().map(|(host, hcfg)| {
            let client = self.client.clone();
            async move {
                let is_local = hcfg
                    .get("is_local")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let chip = hcfg
                    .get("chip")
                    .or_else(|| hcfg.get("gpu"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let mem = hcfg.get("memory_gb").and_then(|v| v.as_f64());
                let v = if is_local {
                    let h = host.clone();
                    tokio::task::spawn_blocking(move || {
                        collect_local_vitals(&h, chip.as_deref(), mem)
                    })
                    .await
                    .unwrap_or_default()
                } else {
                    collect_remote_vitals(&client, &host, &hcfg, !hot_path).await
                };
                (host, v)
            }
        });

        let mut out = HashMap::new();
        for (h, v) in join_all(futs).await {
            out.insert(h, v);
        }
        *self.vitals_cache.lock().await = Some((Instant::now(), out.clone()));
        out
    }

    pub async fn ensure(
        &self,
        model: &str,
        wait_ms: Option<u64>,
        check_only: bool,
    ) -> (u16, Value) {
        self.ensure_with_options(model, wait_ms, check_only, false, &HashMap::new())
            .await
    }

    pub async fn ensure_with_options(
        &self,
        model: &str,
        wait_ms: Option<u64>,
        check_only: bool,
        respect_host_cap: bool,
        host_inflight: &HashMap<String, u64>,
    ) -> (u16, Value) {
        self.ensure_with_affinity(
            model,
            wait_ms,
            check_only,
            respect_host_cap,
            host_inflight,
            None,
        )
        .await
    }

    pub async fn ensure_with_affinity(
        &self,
        model: &str,
        wait_ms: Option<u64>,
        check_only: bool,
        respect_host_cap: bool,
        host_inflight: &HashMap<String, u64>,
        preferred_host: Option<&str>,
    ) -> (u16, Value) {
        let lock = self.model_lock(model).await;
        let _guard = lock.lock().await;

        let cfg = self.config_snapshot().await;
        let Some(model_obj) = cfg.models.get(model) else {
            return (404, json!({ "error": format!("unknown model {model}") }));
        };
        let wait = wait_ms.unwrap_or(cfg.wait_ms_default);
        let placements = model_obj
            .get("placements")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        if placements.is_empty() {
            return (
                200,
                json!({ "model": model, "status": "cloud_or_unmanaged" }),
            );
        }

        let controllable: Vec<&Value> = placements
            .iter()
            .filter(|p| !p.get("manual").and_then(|v| v.as_bool()).unwrap_or(false))
            .collect();

        // Scored selection: every controllable, non-supervised placement is
        // scored once, in configured order. Supervised placements are excluded
        // entirely — their models() reports loaded:true for anything, which
        // would pin them to score 0; their start-up path is unchanged via the
        // Pass 3 fallback → ensure_supervised.
        let model_mem_gb = model_obj
            .get("memory_gb")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let node_vitals = if cfg.hosts.is_empty() {
            let guard = self.vitals_cache.lock().await;
            guard.as_ref().map(|(_, m)| m.clone()).unwrap_or_default()
        } else {
            // Ensure is latency-sensitive: never shell out to SSH here.
            self.collect_all_vitals(&cfg, true).await
        };

        // Host memory ceilings for non-oMLX scoring (#30): the declared
        // ceiling_gb, falling back to memory_gb, per the host config.
        let host_ceilings: HashMap<String, f64> = cfg
            .hosts
            .iter()
            .filter_map(|(h, hv)| {
                hv.get("ceiling_gb")
                    .or_else(|| hv.get("memory_gb"))
                    .and_then(|v| v.as_f64())
                    .filter(|&c| c > 0.0)
                    .map(|c| (h.clone(), c))
            })
            .collect();

        let (ranked, errors, excluded) = self
            .score_placements(
                &controllable,
                cfg.headroom_gb,
                model_mem_gb,
                &node_vitals,
                cfg.max_host_memory_pct,
                host_inflight,
                &host_ceilings,
                preferred_host,
            )
            .await;

        // Winner = highest score; ties break by configured order (the first
        // declared placement wins).
        let winner = ranked
            .iter()
            .fold(None, |best, cand| match best {
                None => Some((cand.0, cand.1, cand.2)),
                Some((best_score, _, _)) if cand.0 > best_score => {
                    Some((cand.0, cand.1, cand.2))
                }
                Some(best) => Some(best),
            });

        if check_only {
            let Some((_, winner_p, winner_loaded_flag)) = winner else {
                // No scored winner — but if the controllable set holds a
                // supervised placement, probe it (never start the process):
                // available() lists the model means it's loaded, so answer 200.
                if let Some(p) = controllable.iter().find(|p| is_supervised(p)) {
                    let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
                    let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
                    let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
                    let sup = adapter_for("supervised");
                    if let Ok(avail) = sup.available(&self.client, base).await {
                        if avail.iter().any(|id| id == model_id) {
                            return (
                                200,
                                json!({
                                    "model": model,
                                    "backend": "supervised",
                                    "host": host,
                                    "status": "loaded",
                                    "reason": "loaded_best_fit",
                                }),
                            );
                        }
                    }
                }
                let mut detail = Map::new();
                detail.insert("model".into(), json!(model));
                detail.insert("status".into(), json!("unavailable"));
                if !errors.is_empty() {
                    detail.insert("errors".into(), json!(errors));
                }
                if !excluded.is_empty() {
                    detail.insert("excluded".into(), json!(excluded));
                }
                return (409, Value::Object(detail));
            };
            // Inspect-only — never load.
            let backend = winner_p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
            let host = winner_p.get("host").and_then(|v| v.as_str()).unwrap_or("");
            let model_id = winner_p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
            let loaded = self.winner_loaded(winner_p, model_id, winner_loaded_flag).await;
            let status = if loaded { "loaded" } else { "available" };
            let reason = if loaded {
                "loaded_best_fit"
            } else {
                "spread_best_fit"
            };
            return (
                200,
                with_exclusions(
                    json!({
                        "model": model,
                        "backend": backend,
                        "host": host,
                        "status": status,
                        "reason": reason,
                    }),
                    &excluded,
                ),
            );
        }

        let Some((_, winner_p, winner_loaded_flag)) = winner else {
            if respect_host_cap && !errors.is_empty() {
                return (
                    409,
                    with_exclusions(
                        json!({
                            "model": model,
                            "status": "host_memory_cap",
                            "errors": errors,
                        }),
                        &excluded,
                    ),
                );
            }
            // Pass 3: nothing fits anywhere — fall back to the first controllable
            // placement so its guard produces the refusal (with eviction semantics
            // preserved for the single-host case).
            return self
                .pass3_fallback(&controllable, model, wait, &cfg, host_inflight, &excluded)
                .await;
        };

        let backend = winner_p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
        let model_id = winner_p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
        let host = winner_p.get("host").and_then(|v| v.as_str()).unwrap_or("");
        let control_url = winner_p
            .get("control_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !control_url.is_empty() {
            self.last_touched.lock().await.insert(
                (backend.to_string(), control_url.to_string(), model_id.to_string()),
                Instant::now(),
            );
        }

        if backend == "omlx" {
            // Status strings and JSON shape preserved (no reason field); it
            // performs the load. Exclusion diagnostics are attached around it.
            let (code, body) = self.ensure_omlx(winner_p, model_id, wait, cfg.headroom_gb).await;
            return (code, with_exclusions(body, &excluded));
        }

        let loaded = self.winner_loaded(winner_p, model_id, winner_loaded_flag).await;
        let status = if loaded { "loaded" } else { "available" };
        let reason = if loaded {
            "loaded_best_fit"
        } else {
            "spread_best_fit"
        };
        (
            200,
            with_exclusions(
                json!({
                    "model": model,
                    "backend": backend,
                    "host": host,
                    "status": status,
                    "reason": reason,
                }),
                &excluded,
            ),
        )
    }

    /// Score every controllable, non-supervised placement for the request.
    /// Omlx placements: models() + activity(); ceiling = soft > 0 ? soft : max;
    /// ceiling == 0 stays in the loop with score 0 (the zero-limits branch —
    /// it only wins when nothing else is a candidate, and ensure_omlx takes
    /// over); placements that would evict (used + size + headroom > ceiling)
    /// are excluded. Every other placement: one available() call; an
    /// available-but-absent model scores the spread-first coarse value, plus a
    /// headroom bonus against the host's declared ceiling when both the
    /// ceiling and current usage are known (issue #30) — a placement that
    /// cannot fit is excluded rather than scored.
    ///
    /// Error responses are collected for the check_only 409 path. The third
    /// return value lists every placement dropped for a memory reason, each
    /// with its own `reason` (`excluded_host_memory`, `excluded_eviction`,
    /// `excluded_memory`) so callers can tell "excluded" from "scored lower"
    /// (issue #43).
    #[allow(clippy::too_many_arguments)]
    async fn score_placements<'a>(
        &self,
        controllable: &[&'a Value],
        headroom_gb: f64,
        model_mem_gb: f64,
        node_vitals: &HashMap<String, NodeVitals>,
        max_host_memory_pct: f64,
        host_inflight: &HashMap<String, u64>,
        host_ceilings: &HashMap<String, f64>,
        preferred_host: Option<&str>,
    ) -> (Vec<(f64, &'a Value, Option<bool>)>, Vec<String>, Vec<Value>) {
        let mut ranked = Vec::new();
        let mut errors = Vec::new();
        let mut excluded: Vec<Value> = Vec::new();
        for p in controllable.iter().copied() {
            if is_supervised(p) {
                continue;
            }
            let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
            let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
            let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
            let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
            if backend == "omlx" {
                let omlx = adapter_for("omlx");
                let models = match omlx.models(&self.client, base).await {
                    Ok(m) => m,
                    Err(e) => {
                        errors.push(e.to_string());
                        continue;
                    }
                };
                let Some(target) = models.iter().find(|m| m.id == model_id) else {
                    continue;
                };
                let (fits_host, host_penalty, host_err) = host_memory_assessment(
                    host,
                    model_mem_gb,
                    Some(target.loaded),
                    node_vitals,
                    max_host_memory_pct,
                );
                if !fits_host {
                    if let Some(msg) = host_err {
                        errors.push(msg.clone());
                        excluded.push(json!({
                            "host": host,
                            "backend": backend,
                            "reason": "excluded_host_memory",
                            "detail": msg,
                        }));
                    }
                    continue;
                }
                let act = match omlx.activity(&self.client, base).await {
                    Ok(a) => a,
                    Err(e) => {
                        errors.push(e.to_string());
                        continue;
                    }
                };
                let ceiling = if act.soft_bytes > 0 {
                    act.soft_bytes
                } else {
                    act.max_bytes
                };
                let base_score = if ceiling == 0 {
                    0.0
                } else {
                    let needed = target.size_bytes + (headroom_gb * 1024_f64.powi(3)) as u64;
                    if act.used_bytes.saturating_add(needed) > ceiling {
                        // Eviction risk — leave this host serving. Recorded
                        // with its own reason so the exclusion is observable
                        // (#43), not silently indistinguishable from a lower
                        // score.
                        let gb = |b: u64| ((b as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0;
                        excluded.push(json!({
                            "host": host,
                            "backend": backend,
                            "reason": "excluded_eviction",
                            "detail": format!(
                                "host '{host}': {} GB free under its {} GB ceiling; {} needs {} GB (model + headroom)",
                                gb(ceiling.saturating_sub(act.used_bytes)),
                                gb(ceiling),
                                model_id,
                                gb(needed)
                            ),
                        }));
                        continue;
                    }
                    ceiling.saturating_sub(act.used_bytes) as f64
                };
                let warm_bonus = if target.loaded && act.active_requests == 0 {
                    LOADED_IDLE_BONUS
                } else {
                    0.0
                };
                let affinity_bonus = if preferred_host == Some(host) {
                    AFFINITY_BONUS
                } else {
                    0.0
                };
                let score = base_score
                    + warm_bonus
                    + affinity_bonus
                    - host_penalty
                    - placement_load_penalty(act.active_requests, p);
                ranked.push((score, p, Some(target.loaded)));
                continue;
            }
            let adapter = self.adapter_for(p);
            let avail = match adapter.available(&self.client, base).await {
                Ok(a) => a,
                Err(e) => {
                    errors.push(e.to_string());
                    continue;
                }
            };
            if !avail.iter().any(|id| id == model_id) {
                continue;
            }
            let listed = adapter.models(&self.client, base).await.ok();
            let is_loaded = listed
                .as_ref()
                .map(|ms| ms.iter().any(|m| m.id == model_id && m.loaded));
            let (fits_host, host_penalty, host_err) = host_memory_assessment(
                host,
                model_mem_gb,
                is_loaded,
                node_vitals,
                max_host_memory_pct,
            );
            if !fits_host {
                if let Some(msg) = host_err {
                    errors.push(msg.clone());
                    excluded.push(json!({
                        "host": host,
                        "backend": backend,
                        "reason": "excluded_host_memory",
                        "detail": msg,
                    }));
                }
                continue;
            }
            // Activity is real for oMLX and empty for most other adapters.
            // Also read counters already on the model payload, and streams the
            // router is forwarding to this host. The highest of the three is
            // the in-flight load; penalties then apply before the idle term.
            let from_activity = adapter
                .activity(&self.client, base)
                .await
                .map(|a| a.active_requests)
                .unwrap_or(0);
            let from_models = listed
                .as_ref()
                .map(|ms| reported_active_requests(ms))
                .unwrap_or(0);
            let from_router = host_inflight.get(host).copied().unwrap_or(0);
            let active_reqs = from_activity.max(from_models).max(from_router);
            let affinity_bonus = if preferred_host == Some(host) {
                AFFINITY_BONUS
            } else {
                0.0
            };
            let mut score = unobservable_score(active_reqs, p, host_penalty) + affinity_bonus;
            // Issue #30: llama.cpp/llama-swap placements score against the
            // host's declared memory ceiling when both figures are known. The
            // bonus uses the same per-GB unit as the OS-RAM headroom bonus and
            // stays far below BUSY_REQUEST_PENALTY. Unknown figures leave the
            // score untouched.
            if let Some((fits, free_gb, needed_gb, ceiling_gb)) = non_omlx_memory_signal(
                host,
                host_ceilings,
                node_vitals,
                model_mem_gb,
                headroom_gb,
            ) {
                if !fits {
                    excluded.push(json!({
                        "host": host,
                        "backend": backend,
                        "reason": "excluded_memory",
                        "detail": format!(
                            "host '{host}' has {free_gb:.1} GB free under its {ceiling_gb:.0} GB ceiling; {model_id} needs {needed_gb:.1} GB (model + headroom)"
                        ),
                    }));
                    continue;
                }
                score += free_gb * 1_000_000_000.0;
            }
            ranked.push((score, p, is_loaded));
        }
        (ranked, errors, excluded)
    }

    /// Resolve the winner's loaded flag: omlx keeps the models() read from the
    /// scoring loop; other backends get one extra models() call (winner only).
    async fn winner_loaded(
        &self,
        placement: &Value,
        model_id: &str,
        already: Option<bool>,
    ) -> bool {
        if let Some(loaded) = already {
            return loaded;
        }
        let base = placement.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
        let adapter = self.adapter_for(placement);
        adapter
            .models(&self.client, base)
            .await
            .map(|ms| ms.iter().any(|m| m.id == model_id && m.loaded))
            .unwrap_or(false)
    }

    /// Pass 3: nothing fit anywhere — fall back to the first controllable
    /// placement so its guard produces the refusal (with eviction semantics
    /// preserved for the single-host case).
    async fn pass3_fallback(
        &self,
        controllable: &[&Value],
        model: &str,
        wait: u64,
        cfg: &ControllerConfig,
        host_inflight: &HashMap<String, u64>,
        excluded: &[Value],
    ) -> (u16, Value) {
        // Supervised placements are excluded from the scored loop, so the
        // first controllable placement is almost never one — find the first
        // supervised placement anywhere in the set before falling back.
        if let Some(p) = controllable.iter().find(|p| is_supervised(p)) {
            return self.ensure_supervised(p, wait, host_inflight).await;
        }
        if let Some(p) = controllable.first() {
            let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
            let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
            let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
            if backend == "omlx" {
                return self.ensure_omlx(p, model_id, wait, cfg.headroom_gb).await;
            }
            let adapter = self.adapter_for(p);
            let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
            let avail = match adapter.available(&self.client, base).await {
                Ok(a) => a,
                Err(e) => {
                    return (
                        503,
                        json!({ "model": model, "backend": backend, "error": e.to_string() }),
                    )
                }
            };
            if avail.iter().any(|id| id == model_id) {
                let loaded = adapter
                    .models(&self.client, base)
                    .await
                    .map(|ms| ms.into_iter().any(|m| m.id == model_id && m.loaded))
                    .unwrap_or(false);
                return (
                    200,
                    json!({
                        "model": model,
                        "backend": backend,
                        "host": host,
                        "status": if loaded { "loaded" } else { "available" },
                    }),
                );
            }
            return (
                409,
                with_exclusions(
                    json!({
                        "model": model,
                        "backend": backend,
                        "status": "unavailable",
                        "error": format!("{backend} does not list model {model_id}"),
                    }),
                    excluded,
                ),
            );
        }

        (
            409,
            with_exclusions(
                json!({
                    "model": model,
                    "status": "no_controllable_placement",
                    "error": "no backend can load this model",
                }),
                excluded,
            ),
        )
    }

    async fn ensure_supervised(
        &self,
        placement: &Value,
        wait_ms: u64,
        host_inflight: &HashMap<String, u64>,
    ) -> (u16, Value) {
        let base = placement
            .get("control_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let port = placement
            .get("port")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u16;
        let model_id = placement
            .get("model_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let backend = placement
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let host = placement
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cmd_template = placement
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let name = supervised_name(placement);
        let sup = adapter_for("supervised");

        let (avail, probe_ok) = match sup.available(&self.client, base).await {
            Ok(a) => (a, true),
            Err(_) => (Vec::new(), false),
        };

        if probe_ok && avail.iter().any(|id| id == model_id) {
            let info = proc::adopt(&name);
            return (
                200,
                json!({
                    "model": model_id,
                    "backend": backend,
                    "status": "loaded",
                    "pid": info.map(|i| i.pid),
                }),
            );
        }

        // Issue #52: an mtplx engine is single-model, so the adapter's swap
        // plan is the authoritative verdict before any stop. Busy (the engine
        // reports in-flight work on its flight endpoint while serving a
        // different model) refuses with the #68 shape and leaves the process
        // untouched; Serve is already answered above, and NeedsSwap/Launch
        // fall through to the existing stop/start path, relaunched with
        // `--model <plan target>` from the command template.
        let mut mtplx_target: Option<String> = None;
        if backend == "mtplx" {
            let root = ensure_v1(base);
            let loaded = get_json(&self.client, &format!("{root}/models"), Duration::from_secs(2))
                .await
                .ok()
                .and_then(|v| parse_loaded_model(&v));
            let active = get_json(
                &self.client,
                &format!("{root}/mtplx/flight"),
                Duration::from_secs(2),
            )
            .await
            .map(|v| parse_active_requests(&v))
            .unwrap_or(0);
            match swap_plan(loaded.as_deref(), model_id, active) {
                MtplxSwap::Busy { .. } => {
                    return inflight_busy_refusal(model_id, host, active, "swap");
                }
                MtplxSwap::NeedsSwap { to, .. } | MtplxSwap::Launch { to } => {
                    mtplx_target = Some(to);
                }
                MtplxSwap::Serve { .. } => {}
            }
        }

        if proc::running(&name) && probe_ok && !avail.is_empty() {
            // Issue #68: never stop/restart an engine the router is still
            // streaming to; the port_busy check below only sees established
            // TCP connections on this host.
            let inflight = host_inflight.get(host).copied().unwrap_or(0);
            if inflight > 0 {
                return inflight_busy_refusal(model_id, host, inflight, "swap");
            }
            if (self.port_busy)(port) {
                return (
                    409,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "error": "busy: live connections on the engine port; refusing to swap",
                    }),
                );
            }
            proc::stop(&name, Duration::from_secs(10));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let launch_model = mtplx_target.as_deref().unwrap_or(model_id);
        if !proc::running(&name) {
            let expanded = cmd_template
                .replace("{model_id}", launch_model)
                .replace("{port}", &port.to_string());
            let Some(argv) = shlex::split(&expanded) else {
                return (
                    500,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "status": "failed",
                        "error": format!("invalid supervised command syntax: {expanded}"),
                    }),
                );
            };
            if let Err(err) = proc::spawn(&name, &argv, None) {
                return (
                    500,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "status": "failed",
                        "error": err.to_string(),
                    }),
                );
            }
        }

        let deadline = Instant::now() + Duration::from_millis(wait_ms.max(3000));
        while Instant::now() < deadline {
            if let Ok(list) = sup.available(&self.client, base).await {
                if list.iter().any(|id| id == launch_model) {
                    proc::refresh_meta(&name);
                    let info = proc::adopt(&name);
                    return (
                        200,
                        json!({
                            "model": model_id,
                            "backend": backend,
                            "status": "loaded",
                            "pid": info.map(|i| i.pid),
                        }),
                    );
                }
            }
            if !proc::running(&name) {
                let tail = proc::log_tail(&name, 400);
                return (
                    500,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "status": "failed",
                        "error": format!("engine process exited during startup: {tail}"),
                    }),
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        (
            202,
            json!({ "model": model_id, "backend": backend, "status": "loading" }),
        )
    }

    async fn ensure_omlx(
        &self,
        placement: &Value,
        model_id: &str,
        wait_ms: u64,
        headroom_gb: f64,
    ) -> (u16, Value) {
        let base = placement
            .get("control_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let host = placement.get("host").and_then(|v| v.as_str()).unwrap_or("");
        let omlx = adapter_for("omlx");
        let models = match omlx.models(&self.client, base).await {
            Ok(m) => m,
            Err(e) => {
                return (
                    503,
                    json!({ "model": model_id, "backend": "omlx", "error": e.to_string() }),
                )
            }
        };
        let Some(target) = models.iter().find(|m| m.id == model_id).cloned() else {
            return (
                404,
                json!({ "model": model_id, "backend": "omlx", "error": "unknown model" }),
            );
        };
        if target.loaded {
            return (
                200,
                json!({ "model": model_id, "backend": "omlx", "host": host, "status": "loaded" }),
            );
        }
        if target.loading {
            return (
                202,
                json!({ "model": model_id, "backend": "omlx", "host": host, "status": "loading" }),
            );
        }

        // Persist the declared context window before loading. oMLX defaults
        // max_context_window to 32k regardless of what the checkpoint supports,
        // which quietly turns a 1M-token model into a 32k model.
        if let Some(context) = placement
            .get("context")
            .and_then(|v| v.as_u64())
        {
            let _ = omlx
                .set_context(&self.client, base, model_id, context)
                .await;
        }
        if let Some(budget) = placement
            .get("thinking_budget")
            .and_then(|v| v.as_u64())
        {
            let _ = omlx
                .set_thinking_budget(&self.client, base, model_id, budget)
                .await;
        }

        let act = match omlx.activity(&self.client, base).await {
            Ok(a) => a,
            Err(e) => {
                return (
                    503,
                    json!({ "model": model_id, "backend": "omlx", "error": e.to_string() }),
                )
            }
        };
        // The honest ceiling is the engine's eviction threshold, not the
        // absolute max: crossing the soft limit makes oMLX evict serving
        // models mid-stream. Without a reported soft limit, fall back to max.
        let ceiling = if act.soft_bytes > 0 {
            act.soft_bytes
        } else {
            act.max_bytes
        };
        let mut evicted: Vec<String> = Vec::new();
        let busy_models = active_model_ids(&act);

        let solo = ceiling > 0 && (target.size_bytes as f64) > (ceiling as f64) * 0.6;
        let headroom_bytes = (headroom_gb * 1024_f64.powi(3)) as u64;

        if solo {
            if !busy_models.is_empty() {
                return (
                    409,
                    json!({
                        "model": model_id,
                        "backend": "omlx",
                        "error": "busy: solo model requires all memory; other models have active requests",
                        "busy_models": busy_models,
                    }),
                );
            }
            for m in &models {
                if m.loaded && m.id != model_id && !m.pinned && !m.is_default
                    && omlx.unload(&self.client, base, &m.id).await.is_ok()
                {
                    evicted.push(m.id.clone());
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        } else if ceiling > 0 {
            let total_needed = act
                .used_bytes
                .saturating_add(target.size_bytes)
                .saturating_add(headroom_bytes);
            if total_needed > ceiling {
                if !busy_models.is_empty() {
                    return (
                        409,
                        json!({
                            "model": model_id,
                            "backend": "omlx",
                            "error": "busy: active requests on other models; cannot evict",
                            "busy_models": busy_models,
                        }),
                    );
                }
                let mut candidates: Vec<BackendModel> = models
                    .iter()
                    .filter(|m| m.loaded && m.id != model_id && !m.pinned && !m.is_default)
                    .cloned()
                    .collect();
                candidates.sort_by(|a, b| {
                    let ta = parse_ts(a.last_access.as_ref()).unwrap_or(0.0);
                    let tb = parse_ts(b.last_access.as_ref()).unwrap_or(0.0);
                    ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
                });
                let mut used = act.used_bytes;
                for m in candidates {
                    if used
                        .saturating_add(target.size_bytes)
                        .saturating_add(headroom_bytes)
                        <= ceiling
                    {
                        break;
                    }
                    if omlx.unload(&self.client, base, &m.id).await.is_ok() {
                        used = used.saturating_sub(m.size_bytes);
                        evicted.push(m.id);
                    }
                }
            }
        }

        // Final guard: even after (or without) eviction the load may not fit.
        // Loading anyway hands the decision to oMLX, which answers by evicting
        // whatever is serving — exactly the swap storm this guard exists to
        // prevent.
        if ceiling > 0 {
            let free = ceiling.saturating_sub(act.used_bytes);
            let needed = target
                .size_bytes
                .saturating_add(headroom_bytes);
            if act
                .used_bytes
                .saturating_add(needed)
                .saturating_sub(evicted_bytes(&models, &evicted))
                > ceiling
            {
                let free_gb = ((free as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0;
                let need_gb = ((needed as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0;
                return (
                    409,
                    json!({
                        "model": model_id,
                        "backend": "omlx",
                        "host": host,
                        "error": format!(
                            "insufficient memory: {model_id} needs {need_gb} GB with headroom, \
                             {free_gb} GB free on the engine's soft limit"
                        ),
                        "free_gb": free_gb,
                        "needed_gb": need_gb,
                        "evicted": evicted,
                    }),
                );
            }
        }

        if let Err(e) = omlx.load(&self.client, base, model_id).await {
            return (
                500,
                json!({
                    "model": model_id,
                    "backend": "omlx",
                    "status": "failed",
                    "evicted": evicted,
                    "error": e.to_string(),
                }),
            );
        }

        let end = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < end {
            if let Ok(cur_models) = omlx.models(&self.client, base).await {
                if let Some(cur) = cur_models.into_iter().find(|m| m.id == model_id) {
                    if cur.loaded {
                        return (
                            200,
                            json!({
                                "model": model_id,
                                "backend": "omlx",
                                "host": host,
                                "status": "loaded",
                                "evicted": evicted,
                                "solo": solo,
                            }),
                        );
                    }
                    if !cur.loading {
                        return (
                            500,
                            json!({
                                "model": model_id,
                                "backend": "omlx",
                                "status": "failed",
                                "evicted": evicted,
                                "solo": solo,
                            }),
                        );
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        (
            202,
            json!({
                "model": model_id,
                "backend": "omlx",
                "host": host,
                "status": "loading",
                "evicted": evicted,
                "solo": solo,
            }),
        )
    }

    pub async fn unload(&self, model: &str) -> (u16, Value) {
        self.unload_with_options(model, false).await
    }

    /// Back-compat shim: this call site carries no router in-flight signal
    /// yet, so it passes an empty map. The guard lives in `unload_with_inflight`.
    pub async fn unload_with_options(&self, model: &str, force: bool) -> (u16, Value) {
        self.unload_with_inflight(model, force, &HashMap::new()).await
    }

    /// Unload with the router in-flight map (`host=count` live streams).
    /// A placement whose host is streaming is never unloaded unless `force`:
    /// the 409 names the model and the in-flight count.
    pub async fn unload_with_inflight(
        &self,
        model: &str,
        force: bool,
        host_inflight: &HashMap<String, u64>,
    ) -> (u16, Value) {
        let lock = self.model_lock(model).await;
        let _guard = lock.lock().await;

        let cfg = self.config_snapshot().await;
        let Some(model_obj) = cfg.models.get(model) else {
            return (404, json!({ "error": format!("unknown model {model}") }));
        };
        let placements = model_obj
            .get("placements")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        // A model can be placed on several hosts. Unload must visit every placement:
        // an empty first placement (or a stale one) must never mask a loaded one.
        let mut unloaded: Vec<Value> = Vec::new();
        let mut skipped: Vec<Value> = Vec::new();
        let mut errors: Vec<Value> = Vec::new();
        let mut controllable = false;

        for p in &placements {
            let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
            let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
            let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
            let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");

            if is_supervised(p) {
                let name = supervised_name(p);
                if !proc::running(&name) {
                    skipped.push(json!({ "host": host, "backend": backend, "reason": "not_loaded" }));
                    continue;
                }
                controllable = true;
                let port = p.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                if !force {
                    let inflight = host_inflight.get(host).copied().unwrap_or(0);
                    if inflight > 0 {
                        return inflight_busy_refusal(model, host, inflight, "unload");
                    }
                }
                if !force && (self.port_busy)(port) {
                    return (
                        409,
                        json!({
                            "model": model,
                            "error": "busy: live connections on the engine port; refusing to unload",
                        }),
                    );
                }
                proc::stop(&name, Duration::from_secs(10));
                unloaded.push(json!({ "host": host, "backend": backend }));
                continue;
            }

            let adapter = adapter_for(backend);
            if !adapter.capabilities().supports_unload {
                skipped.push(json!({ "host": host, "backend": backend, "reason": "unsupported" }));
                continue;
            }
            controllable = true;

            if backend != "omlx" {
                let models = match adapter.models(&self.client, base).await {
                    Ok(ms) => ms,
                    Err(e) => {
                        errors.push(json!({
                            "host": host,
                            "backend": backend,
                            "error": format!("cannot verify model state ({e})"),
                        }));
                        continue;
                    }
                };
                if !models.iter().any(|m| m.loaded && m.id == model_id) {
                    skipped.push(json!({ "host": host, "backend": backend, "reason": "not_loaded" }));
                    continue;
                }
                if !force {
                    let inflight = host_inflight.get(host).copied().unwrap_or(0);
                    if inflight > 0 {
                        return inflight_busy_refusal(model, host, inflight, "unload");
                    }
                }
                match adapter.unload(&self.client, base, model_id).await {
                    Ok(()) => unloaded.push(json!({ "host": host, "backend": backend })),
                    Err(e) => errors.push(json!({
                        "host": host,
                        "backend": backend,
                        "error": e.to_string(),
                    })),
                }
                continue;
            }

            // oMLX fail-closed busy check
            let models = match adapter.models(&self.client, base).await {
                Ok(ms) => ms,
                Err(e) => {
                    errors.push(json!({
                        "host": host,
                        "backend": backend,
                        "error": format!("cannot verify model state ({e})"),
                    }));
                    continue;
                }
            };
            if !models.iter().any(|m| m.loaded && m.id == model_id) {
                skipped.push(json!({ "host": host, "backend": backend, "reason": "not_loaded" }));
                continue;
            }
            if !force {
                let inflight = host_inflight.get(host).copied().unwrap_or(0);
                if inflight > 0 {
                    return inflight_busy_refusal(model, host, inflight, "unload");
                }
            }
            let act = match adapter.activity(&self.client, base).await {
                Ok(a) => a,
                Err(e) => {
                    errors.push(json!({
                        "host": host,
                        "backend": backend,
                        "error": format!("cannot verify model is idle ({e})"),
                    }));
                    continue;
                }
            };
            let per_model = act
                .raw
                .get("models")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|am| am.get("id").and_then(|v| v.as_str()) == Some(model_id))
                });
            if !force {
                match per_model {
                    Some(am) => {
                        let reqs = am
                            .get("active_requests")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if reqs > 0 {
                            return (
                                409,
                                json!({
                                    "model": model,
                                    "error": "busy: model has active requests; refusing to unload",
                                    "active_requests": reqs,
                                }),
                            );
                        }
                    }
                    None => {
                        if act.active_requests > 0 {
                            return (
                                409,
                                json!({
                                    "model": model,
                                    "error": "busy: global active requests present; refusing to unload",
                                    "active_requests": act.active_requests,
                                }),
                            );
                        }
                    }
                }
            }

            match adapter.unload(&self.client, base, model_id).await {
                Ok(()) => unloaded.push(json!({ "host": host, "backend": "omlx" })),
                Err(e) => errors.push(json!({
                    "host": host,
                    "backend": "omlx",
                    "error": e.to_string(),
                })),
            }
        }

        if !unloaded.is_empty() {
            return (
                200,
                json!({
                    "model": model,
                    "status": "unloaded",
                    "placements": unloaded,
                    "skipped": skipped,
                    "errors": errors,
                }),
            );
        }
        if !errors.is_empty() {
            return (
                503,
                json!({
                    "model": model,
                    "error": "cannot verify or unload every placement",
                    "errors": errors,
                    "skipped": skipped,
                }),
            );
        }
        if !controllable {
            return (
                409,
                json!({
                    "model": model,
                    "error": "no controllable placement: backend cannot unload models",
                    "skipped": skipped,
                }),
            );
        }
        (
            200,
            json!({ "model": model, "status": "not_loaded", "skipped": skipped }),
        )
    }

    pub async fn sweep(&self, idle_minutes: Option<f64>) -> Value {
        let cfg = self.config_snapshot().await;
        let idle = idle_minutes.unwrap_or(cfg.idle_minutes);
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut unloaded: Vec<Value> = Vec::new();
        let now = now_ts();
        let id_map = build_id_map(&cfg.models);
        // Issue #24: (backend, model_id) pairs whose config name is on the
        // warm-standby list — never idle-unloaded, re-loaded when unloaded.
        let warm_ids: Vec<(String, String)> = id_map
            .iter()
            .filter(|(_, (name, _))| cfg.warm_standby.iter().any(|w| w == name))
            .map(|(k, _)| k.clone())
            .collect();
        let node_vitals = if cfg.hosts.is_empty() {
            let guard = self.vitals_cache.lock().await;
            guard.as_ref().map(|(_, m)| m.clone()).unwrap_or_default()
        } else {
            self.collect_all_vitals(&cfg, false).await
        };

        for model in cfg.models.values() {
            let Some(placements) = model.get("placements").and_then(|v| v.as_array()) else {
                continue;
            };
            for p in placements {
                let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
                let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
                if !seen.insert((backend.to_string(), base.to_string())) {
                    continue;
                }
                if is_supervised(p) {
                    continue;
                }
                let adapter = adapter_for(backend);
                if !adapter.capabilities().supports_unload {
                    continue;
                }

                if backend == "llama_swap" {
                    match adapter.models(&self.client, base).await {
                        Ok(ms) => {
                            let idle_secs = (idle.max(0.0)) * 60.0;
                            let touched = self.last_touched.lock().await.clone();
                            for m in ms {
                                if !m.loaded {
                                    continue;
                                }
                                if warm_ids.iter().any(|(b, i)| b.as_str() == backend && i == &m.id)
                                {
                                    // Issue #24: warm-standby stays hot.
                                    continue;
                                }
                                if idle_secs > 0.0 {
                                    if let Some(last) = touched.get(&(
                                        backend.to_string(),
                                        base.to_string(),
                                        m.id.clone(),
                                    )) {
                                        if last.elapsed().as_secs_f64() < idle_secs {
                                            continue;
                                        }
                                    }
                                }
                                match adapter.unload(&self.client, base, &m.id).await {
                                    Ok(()) => {
                                        let (name, mem) = id_map
                                            .get(&(backend.to_string(), m.id.clone()))
                                            .cloned()
                                            .unwrap_or_else(|| (m.id.clone(), Value::Null));
                                        unloaded.push(json!({
                                            "id": m.id,
                                            "model": name,
                                            "memory_gb": mem,
                                            "reason": "swappable",
                                        }));
                                    }
                                    Err(e) => unloaded.push(json!({ "id": m.id, "error": e.to_string() })),
                                }
                            }
                        }
                        Err(e) => unloaded.push(json!({ "backend": base, "error": e.to_string() })),
                    }
                    continue;
                }

                if backend != "omlx" {
                    continue;
                }
                let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
                let host_stressed = node_vitals.get(host).is_some_and(|nv| {
                    let pct_high = match (nv.mem_used_gb, nv.mem_total_gb) {
                        (Some(used), Some(total)) if total > 0.0 => {
                            (used / total) * 100.0 >= cfg.max_host_memory_pct
                        }
                        _ => false,
                    };
                    let pressure_high = nv
                        .mem_pressure
                        .as_deref()
                        .is_some_and(|p| p != "ok");
                    pct_high || pressure_high
                });

                let act = match adapter.activity(&self.client, base).await {
                    Ok(a) => a,
                    Err(e) => {
                        unloaded.push(json!({ "backend": base, "error": e.to_string() }));
                        continue;
                    }
                };
                let busy_ids = active_model_ids(&act);

                // Issue #17: pressure-aware preemption — beat the engine to
                // the victim pick. When used memory is above the soft
                // ceiling ratio, unload the largest idle model on this host
                // (never one with active streams, never pinned) and skip
                // the regular idle sweep: one victim per sweep per host.
                // No pressure data (soft_bytes == 0) means no action.
                if act.soft_bytes > 0
                    && (act.used_bytes as f64) >= PRESSURE_PREEMPT_SOFT_RATIO * act.soft_bytes as f64
                {
                    if let Ok(ms) = adapter.models(&self.client, base).await {
                        let victim = ms
                            .iter()
                            .filter(|m| m.loaded && !m.pinned)
                            .filter(|m| !busy_ids.iter().any(|b| b == &m.id))
                            .max_by_key(|m| m.size_bytes);
                        if let Some(v) = victim {
                            match adapter.unload(&self.client, base, &v.id).await {
                                Ok(()) => {
                                    let (name, mem) = id_map
                                        .get(&(backend.to_string(), v.id.clone()))
                                        .cloned()
                                        .unwrap_or_else(|| (v.id.clone(), Value::Null));
                                    unloaded.push(json!({
                                        "id": v.id,
                                        "model": name,
                                        "memory_gb": mem,
                                        "reason": "pressure_preempt",
                                    }));
                                    append_pressure_preempt_decision(
                                        &crate::cloud_budget::flip_decision_log_path(),
                                        now,
                                        host,
                                        &name,
                                        &act.pressure,
                                    );
                                }
                                Err(e) => unloaded.push(json!({ "id": v.id, "error": e.to_string() })),
                            }
                        }
                    }
                    continue;
                }

                if !busy_ids.is_empty() {
                    continue;
                }
                match adapter.models(&self.client, base).await {
                    Ok(ms) => {
                        for m in ms {
                            if !m.loaded || m.pinned || (m.is_default && !host_stressed) {
                                continue;
                            }
                            if warm_ids.iter().any(|(b, i)| b.as_str() == backend && i == &m.id) {
                                // Issue #24: warm-standby stays hot.
                                continue;
                            }
                            if busy_ids.iter().any(|b| b == &m.id) {
                                continue;
                            }
                            if let Some(ts) = parse_ts(m.last_access.as_ref()) {
                                if now - ts > idle * 60.0 {
                                    match adapter.unload(&self.client, base, &m.id).await {
                                        Ok(()) => {
                                            let (name, mem) = id_map
                                                .get(&(backend.to_string(), m.id.clone()))
                                                .cloned()
                                                .unwrap_or_else(|| (m.id.clone(), Value::Null));
                                            unloaded.push(json!({
                                                "id": m.id,
                                                "model": name,
                                                "memory_gb": mem,
                                                "idle_s": (now - ts) as i64,
                                            }));
                                        }
                                        Err(e) => unloaded.push(json!({ "id": m.id, "error": e.to_string() })),
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => unloaded.push(json!({ "backend": base, "error": e.to_string() })),
                }
            }
        }

        let warm_restore = if cfg.warm_standby.is_empty() {
            Value::Null
        } else {
            self.warm_standby_restore(&cfg, &node_vitals).await
        };
        let quota = self.quota_watch().await;
        let wedged_recovery = self.wedged_auto_recovery().await;
        let mut out = json!({ "unloaded": unloaded, "idle_minutes": idle });
        if !warm_restore.is_null() {
            out["warm_standby"] = warm_restore;
        }
        if let Some(q) = quota {
            out["quota"] = q;
        }
        if !wedged_recovery.is_empty() {
            out["wedged_recovery"] = json!(wedged_recovery);
        }
        out
    }

    /// Issue #24: keep warm-standby models resident. Each standby model that
    /// is not loaded anywhere gets exactly one action per sweep: when at least
    /// one non-managed placement host has room for the model + headroom it is
    /// loaded through the regular ensure path (which carries its own #68
    /// in-flight and memory-ceiling guards); when no host fits, the skip is
    /// logged instead of forcing a load that would starve a serving model.
    async fn warm_standby_restore(
        &self,
        cfg: &ControllerConfig,
        node_vitals: &HashMap<String, NodeVitals>,
    ) -> Value {
        let mut restored = Vec::new();
        let mut skipped = Vec::new();
        let host_ceilings: HashMap<String, f64> = cfg
            .hosts
            .iter()
            .filter_map(|(h, hv)| {
                hv.get("ceiling_gb")
                    .or_else(|| hv.get("memory_gb"))
                    .and_then(|v| v.as_f64())
                    .filter(|&c| c > 0.0)
                    .map(|c| (h.clone(), c))
            })
            .collect();
        for name in &cfg.warm_standby {
            let Some(model_obj) = cfg.models.get(name) else {
                continue;
            };
            let Some(placements) = model_obj.get("placements").and_then(|v| v.as_array()) else {
                continue;
            };
            let mem_gb = model_obj
                .get("memory_gb")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let mut loaded_anywhere = false;
            let mut any_host_has_room = false;
            for p in placements {
                if p.get("manual").and_then(|v| v.as_bool()).unwrap_or(false) || is_supervised(p) {
                    continue;
                }
                let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
                let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
                let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
                let host = p.get("host").and_then(|v| v.as_str()).unwrap_or("");
                if base.is_empty() || model_id.is_empty() {
                    continue;
                }
                let adapter = adapter_for(backend);
                if let Ok(ms) = adapter.models(&self.client, base).await {
                    if ms.iter().any(|m| m.id == model_id && m.loaded) {
                        loaded_anywhere = true;
                        break;
                    }
                }
                // Room gate: the same memory signals ensure's scoring uses, so
                // the sweep never loads where ensure would exclude the host.
                let (fits_os, _, _) = host_memory_assessment(
                    host,
                    mem_gb,
                    Some(false),
                    node_vitals,
                    cfg.max_host_memory_pct,
                );
                let fits_ceiling = non_omlx_memory_signal(
                    host,
                    &host_ceilings,
                    node_vitals,
                    mem_gb,
                    cfg.headroom_gb,
                )
                .map(|(fits, _, _, _)| fits)
                .unwrap_or(true);
                if fits_os && fits_ceiling {
                    any_host_has_room = true;
                }
            }
            if loaded_anywhere {
                continue;
            }
            if !any_host_has_room {
                skipped.push(json!({
                    "model": name,
                    "reason": "no placement host has room for the model + headroom; warm-standby load skipped, not forced",
                }));
                eprintln!("cuttle: warm-standby '{name}' skipped: no host has room (not forced)");
                continue;
            }
            let (code, body) = self.ensure(name, None, false).await;
            restored.push(json!({
                "model": name,
                "status": code,
                "result": body.get("status").cloned().unwrap_or(Value::Null),
            }));
        }
        json!({ "restored": restored, "skipped": skipped })
    }

    /// Issue #89: production path — derive the local router's `/telemetry`
    /// URL from the resolved cluster and run one auto-recovery pass.
    async fn wedged_auto_recovery(&self) -> Vec<Value> {
        let Some(cluster) = crate::daemon::resolve_cluster_path() else {
            return Vec::new();
        };
        let (router_port, _, _) = crate::daemon::cluster_ports(Some(&cluster));
        let url = format!("http://127.0.0.1:{router_port}/telemetry");
        self.wedged_recovery(
            &url,
            &crate::cloud_budget::flip_decision_log_path(),
            WedgedRecoveryLimits::default(),
        )
        .await
    }

    /// Issue #89: wedged-deployment auto-recovery — the closing piece of #89
    /// after detection/surfacing (router `wedged[]`, status/doctor). A
    /// deployment is wedged when litellm reports all concurrency slots in use
    /// while cuttle shows zero in-flight streams for it. The one bounded
    /// recovery is restarting the pidfile-tracked `cuttle-litellm` child with
    /// its recorded argv: the issue's evidence shows a gateway restart clears
    /// stuck slot accounting without touching the router or the engines.
    /// Guards, in order: no action on a single sighting (two consecutive
    /// observations required), no action while anything is in-flight anywhere
    /// in the cluster (#68 rule — the restart would kill live streams), and
    /// one attempt per deployment per cooldown (default 15 min). An
    /// unreachable router is inert, never an error. An untracked litellm
    /// child records a `manual_restart_needed` decision and a state flag
    /// `state()` surfaces.
    pub async fn wedged_recovery(
        &self,
        telemetry_url: &str,
        decision_log_path: &Path,
        limits: WedgedRecoveryLimits,
    ) -> Vec<Value> {
        // Short timeout, tolerate unreachable: a dead router must not wedge the sweep.
        let Ok(snap) = get_json(&self.client, telemetry_url, Duration::from_millis(1500)).await
        else {
            return Vec::new();
        };
        let observed: Vec<String> = snap
            .get("wedged")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.get("deployment").and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let now = Instant::now();
        let candidates: Vec<String> = {
            let mut st = self.wedged_recovery_state.lock().await;
            // Consecutive-sighting rule: a deployment not wedged in the
            // latest observation loses its streak.
            st.first_seen.retain(|dep, _| observed.contains(dep));
            st.manual.retain(|e| {
                e.get("deployment")
                    .and_then(|v| v.as_str())
                    .is_some_and(|d| observed.iter().any(|o| o == d))
            });
            for dep in &observed {
                let entry = st.first_seen.entry(dep.clone()).or_insert((now, 0));
                entry.1 = entry.1.saturating_add(1);
            }
            observed
                .iter()
                .filter(|dep| {
                    let Some((first, sightings)) = st.first_seen.get(dep.as_str()) else {
                        return false;
                    };
                    if *sightings < 2 || first.elapsed().as_secs_f64() < limits.sustained_secs {
                        return false;
                    }
                    !st
                        .last_attempt
                        .get(dep.as_str())
                        .is_some_and(|t| t.elapsed().as_secs_f64() < limits.cooldown_secs)
                })
                .cloned()
                .collect()
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        // #68 rule: the restart kills every live stream, so act only when
        // nothing is in flight cluster-wide.
        if snap.get("active_count").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
            return Vec::new();
        }

        // One bounded recovery: restart the tracked litellm child with its
        // recorded argv and the daemon's env recipe.
        let cluster = crate::daemon::resolve_cluster_path();
        let outcome = match proc::adopt(LITELLM_CHILD_NAME) {
            Some(info) => {
                proc::stop(LITELLM_CHILD_NAME, Duration::from_secs(10));
                let env = litellm_restart_env(cluster.as_deref());
                match proc::spawn(LITELLM_CHILD_NAME, &info.argv, Some(&env)) {
                    Ok(info2) if proc::running_pid(info2.pid) => "restarted".to_string(),
                    Ok(_) => "spawn_failed".to_string(),
                    Err(e) => format!("spawn_failed: {e}"),
                }
            }
            None => "manual_restart_needed".to_string(),
        };

        let ts = now_ts();
        {
            let mut st = self.wedged_recovery_state.lock().await;
            for dep in &candidates {
                st.last_attempt.insert(dep.clone(), now);
                st.first_seen.remove(dep);
                if outcome == "manual_restart_needed" {
                    st.manual.push(json!({
                        "deployment": dep,
                        "ts": ts,
                        "reason": "litellm child untracked — restart manually",
                    }));
                } else {
                    // The shared gateway restart cleared the wedge for all of them.
                    st.manual.retain(|e| e["deployment"] != json!(dep));
                }
                append_wedged_recovery_decision(decision_log_path, ts, dep, &outcome);
            }
        }
        candidates
            .into_iter()
            .map(|dep| json!({ "deployment": dep, "outcome": outcome }))
            .collect()
    }

    /// Issue #26: quota-aware auto local-only flip against the default
    /// paths — the run-dir quota-events file the router appends, the
    /// resolved cluster.yaml, and the router's decision log.
    pub async fn quota_watch(&self) -> Option<Value> {
        let cluster = crate::daemon::resolve_cluster_path()?;
        self.quota_watch_paths(
            &crate::cloud_budget::default_quota_events_path(),
            &cluster,
            &crate::cloud_budget::flip_decision_log_path(),
            &crate::cloud_budget::default_flip_marker_path(),
        )
        .await
    }

    /// Issue #26, with explicit paths (test seam). Tails the quota-events
    /// JSONL and applies the `gateway.cloud_budget` decision; when it fires,
    /// sets `gateway.local_only` through the same edit path as
    /// `cuttle local on` (`cluster_edit::set_local_only`: validate → backup
    /// → atomic write), then applies the rendered cluster so the router
    /// picks it up, and reloads this controller's own config. The flip is
    /// sticky — nothing here flips back; once `cuttle local off` returns the
    /// cluster to cloud, the next sweep clears the visibility marker.
    /// Inert (and side-effect-free) when there is no events file, no
    /// `cloud_budget` config, or no cloud models configured.
    pub async fn quota_watch_paths(
        &self,
        events_path: &Path,
        cluster_path: &Path,
        decision_log_path: &Path,
        marker_path: &Path,
    ) -> Option<Value> {
        // Events first: no file means nothing to decide, and the sweep must
        // never touch cluster config on a cluster with no quota signal.
        let events = crate::cloud_budget::parse_quota_events_file(events_path);
        if events.is_empty() {
            return None;
        }
        let raw: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(cluster_path).ok()?).ok()?;
        let gateway = raw
            .get(serde_yaml_ng::Value::from("gateway"))
            .and_then(|g| g.as_mapping());
        let local_only = gateway
            .and_then(|g| g.get(serde_yaml_ng::Value::from("local_only")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if local_only {
            // Sticky: already local-only; the marker (if any) stays as the record.
            return None;
        }
        if marker_path.exists() {
            // Cloud is serving again — the user ran `cuttle local off`.
            // Clear the auto-flip visibility; never flip back ourselves.
            let _ = std::fs::remove_file(marker_path);
            return Some(json!({ "local_only_auto_cleared": true }));
        }
        let budget = match gateway.and_then(|g| g.get(serde_yaml_ng::Value::from("cloud_budget"))) {
            Some(v) => crate::cloud_budget::CloudBudgetConfig::parse(v)?,
            None => return None,
        };
        let cfg = self.config_snapshot().await;
        let has_cloud_models = cfg
            .models
            .values()
            .any(|m| m.get("cloud").and_then(|v| v.as_bool()) == Some(true));
        if !has_cloud_models {
            return None;
        }
        let now = now_ts();
        let decision = crate::cloud_budget::evaluate_flip(&events, &budget, now, has_cloud_models)?;
        if let Err(e) = crate::cluster_edit::set_local_only(cluster_path, true) {
            return Some(json!({ "local_only_auto_flip_failed": e.to_string() }));
        }
        let apply_error = match crate::apply::apply_rendered_cluster(cluster_path).await {
            Ok(_) => Value::Null,
            Err(e) => json!(e.to_string()),
        };
        if let Ok(new_config) = crate::controller::build_config(Some(cluster_path), None) {
            self.reload(new_config).await;
        }
        let _ = crate::cloud_budget::append_flip_decision(
            decision_log_path,
            now,
            &decision.models,
            &decision.triggers,
        );
        let _ = crate::cloud_budget::write_flip_marker(marker_path, now, &decision.models);
        Some(json!({
            "local_only_auto_flipped": true,
            "models": decision.models,
            "apply_error": apply_error,
        }))
    }

    pub async fn unload_all(&self) -> Value {
        let cfg = self.config_snapshot().await;
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut unloaded: Vec<Value> = Vec::new();
        let mut busy: Vec<Value> = Vec::new();
        let mut skipped: Vec<Value> = Vec::new();
        let mut errors: Vec<Value> = Vec::new();
        let id_map = build_id_map(&cfg.models);

        for model in cfg.models.values() {
            let Some(placements) = model.get("placements").and_then(|v| v.as_array()) else {
                continue;
            };
            for p in placements {
                let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
                let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
                if !seen.insert((backend.to_string(), base.to_string())) {
                    continue;
                }

                if is_supervised(p) {
                    let proc_name = supervised_name(p);
                    if !proc::running(&proc_name) {
                        continue;
                    }
                    let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
                    let port = p.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                    let (site_name, site_mem) = id_map
                        .get(&(backend.to_string(), model_id.to_string()))
                        .cloned()
                        .unwrap_or_else(|| (model_id.to_string(), Value::Null));
                    if (self.port_busy)(port) {
                        busy.push(json!({
                            "id": model_id,
                            "model": site_name,
                            "reason": "live connections on the engine port",
                        }));
                        continue;
                    }
                    proc::stop(&proc_name, Duration::from_secs(10));
                    unloaded.push(json!({
                        "id": model_id,
                        "model": site_name,
                        "memory_gb": site_mem,
                        "backend": backend,
                    }));
                    continue;
                }

                let adapter = adapter_for(backend);
                if !adapter.capabilities().supports_unload {
                    continue;
                }

                let loaded: Vec<BackendModel> = match adapter.models(&self.client, base).await {
                    Ok(ms) => ms.into_iter().filter(|m| m.loaded).collect(),
                    Err(e) => {
                        errors.push(json!({ "backend": base, "error": e.to_string() }));
                        continue;
                    }
                };

                let mut active: HashMap<String, u64> = HashMap::new();
                if backend == "omlx" {
                    match adapter.activity(&self.client, base).await {
                        Ok(act) => {
                            if let Some(arr) = act.raw.get("models").and_then(|v| v.as_array()) {
                                for am in arr {
                                    if let Some(id) = am.get("id").and_then(|v| v.as_str()) {
                                        let reqs = am
                                            .get("active_requests")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        active.insert(id.to_string(), reqs);
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            errors.push(json!({ "backend": base, "error": e.to_string() }));
                            continue;
                        }
                    }
                }

                for m in loaded {
                    let (name, site_mem) = id_map
                        .get(&(backend.to_string(), m.id.clone()))
                        .cloned()
                        .unwrap_or_else(|| (m.id.clone(), Value::Null));
                    let mem = if m.size_bytes > 0 {
                        let gb = ((m.size_bytes as f64 / 1024_f64.powi(3)) * 100.0).round() / 100.0;
                        json!(gb)
                    } else {
                        site_mem
                    };
                    if backend == "omlx" && (m.pinned || m.is_default) {
                        skipped.push(json!({
                            "id": m.id,
                            "model": name,
                            "reason": if m.pinned { "pinned" } else { "default" },
                        }));
                        continue;
                    }
                    let active_reqs = active.get(&m.id).copied().unwrap_or(0);
                    if active_reqs > 0 {
                        busy.push(json!({
                            "id": m.id,
                            "model": name,
                            "active_requests": active_reqs,
                        }));
                        continue;
                    }
                    match adapter.unload(&self.client, base, &m.id).await {
                        Ok(()) => unloaded.push(json!({
                            "id": m.id,
                            "model": name,
                            "memory_gb": mem,
                            "backend": backend,
                        })),
                        Err(e) => errors.push(json!({
                            "id": m.id,
                            "model": name,
                            "error": e.to_string(),
                        })),
                    }
                }
            }
        }

        let freed: f64 = unloaded
            .iter()
            .filter_map(|u| u.get("memory_gb").and_then(|v| v.as_f64()))
            .sum();
        let freed_gb = if freed == 0.0 {
            0.0
        } else {
            (freed * 100.0).round() / 100.0
        };
        json!({
            "unloaded": unloaded,
            "busy": busy,
            "skipped": skipped,
            "errors": errors,
            "freed_gb": freed_gb,
        })
    }
}

fn active_model_ids(act: &BackendActivity) -> Vec<String> {
    act.raw
        .get("models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|am| am.get("active_requests").and_then(|v| v.as_u64()).unwrap_or(0) > 0)
                .filter_map(|am| am.get("id").and_then(|v| v.as_str()).map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn build_id_map(models: &Map<String, Value>) -> HashMap<(String, String), (String, Value)> {
    let mut id_map = HashMap::new();
    for (name, model) in models {
        let mem = model.get("memory_gb").cloned().unwrap_or(Value::Null);
        if let Some(placements) = model.get("placements").and_then(|v| v.as_array()) {
            for p in placements {
                let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
                let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
                id_map.insert(
                    (backend.to_string(), model_id.to_string()),
                    (name.clone(), mem.clone()),
                );
            }
        }
    }
    id_map
}

/// Sum of the sizes of the models that were evicted for this load, so the
/// final memory guard judges post-eviction usage rather than pre-eviction.
fn evicted_bytes(models: &[BackendModel], evicted: &[String]) -> u64 {
    models
        .iter()
        .filter(|m| evicted.contains(&m.id))
        .map(|m| m.size_bytes)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::any;
    use axum::Router;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn gib(n: u64) -> u64 {
        n * 1024u64.pow(3)
    }

    async fn start_mock(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(l, app).await.unwrap();
        });
        format!("http://127.0.0.1:{port}")
    }

    /// Idle llama_swap host: model listed as available, nothing running.
    fn llama_swap_mock() -> Router {
        Router::new()
            .route(
                "/v1/models",
                any(|| async { axum::Json(json!({"data": [{"id": "m"}]})) }),
            )
            .route("/running", any(|| async { axum::Json(json!({"running": []})) }))
    }

    /// Busy oMLX host: 100 GiB model loaded, 90 GiB used of a 95 GiB soft
    /// ceiling — a load needing model + headroom can never fit (issue #43
    /// eviction-exclusion fixture).
    fn busy_omlx_mock() -> Router {
        Router::new()
            .route(
                "/admin/api/models",
                any(|| async {
                    axum::Json(json!({"models": [
                        {"id": "m", "loaded": true, "actual_size": gib(100)}
                    ]}))
                }),
            )
            .route(
                "/admin/api/activity",
                any(|| async {
                    axum::Json(json!({"active_models": {
                        "model_memory_used": gib(90),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }}))
                }),
            )
    }

    fn vitals(host: &str, used_gb: f64, total_gb: f64) -> HashMap<String, NodeVitals> {
        HashMap::from([(
            host.to_string(),
            NodeVitals {
                host: host.to_string(),
                mem_used_gb: Some(used_gb),
                mem_total_gb: Some(total_gb),
                ..Default::default()
            },
        )])
    }

    // Issue #43: an eviction-excluded placement must be observable with its
    // own reason, distinguishable from a placement that merely scored lower.
    #[tokio::test]
    async fn excluded_omlx_eviction_reports_distinct_reason() {
        let omlx_base = start_mock(busy_omlx_mock()).await;
        let swap_base = start_mock(llama_swap_mock()).await;
        let ctl = Controller::new(json!({
            "models": { "m": { "memory_gb": 100, "placements": [
                {"host": "busy", "backend": "omlx", "model_id": "m", "control_url": omlx_base},
                {"host": "idle", "backend": "llama_swap", "model_id": "m", "control_url": swap_base},
            ]}},
            "headroom_gb": 8,
            "wait_ms": {"normal": 1000},
        }));
        let (code, body) = ctl.ensure("m", None, true).await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["host"], "idle", "{body}");
        let excluded = body["excluded"]
            .as_array()
            .expect("exclusion diagnostics must be reported in the response");
        assert_eq!(excluded.len(), 1, "{excluded:?}");
        assert_eq!(excluded[0]["reason"], "excluded_eviction", "{excluded:?}");
        assert_eq!(excluded[0]["host"], "busy", "{excluded:?}");
    }

    // Issue #43: when every placement is excluded, the check_only 409 must
    // carry the exclusion reasons, not an empty errors list.
    #[tokio::test]
    async fn check_only_409_reports_exclusions() {
        let omlx_base = start_mock(busy_omlx_mock()).await;
        let ctl = Controller::new(json!({
            "models": { "m": { "memory_gb": 100, "placements": [
                {"host": "busy", "backend": "omlx", "model_id": "m", "control_url": omlx_base},
            ]}},
            "headroom_gb": 8,
        }));
        let (code, body) = ctl.ensure("m", None, true).await;
        assert_eq!(code, 409, "{body}");
        let excluded = body["excluded"]
            .as_array()
            .expect("409 must report why the placement was excluded");
        assert_eq!(excluded[0]["reason"], "excluded_eviction", "{excluded:?}");
    }

    // Issue #30: with the host's declared ceiling and current OS usage known,
    // a roomy llama_swap host must outscore an otherwise-identical
    // low-headroom one.
    #[tokio::test]
    async fn low_headroom_llama_swap_host_scores_below_roomy_host() {
        let tight_base = start_mock(llama_swap_mock()).await;
        let roomy_base = start_mock(llama_swap_mock()).await;
        let tight = json!({"host": "tight", "backend": "llama_swap", "model_id": "m", "control_url": tight_base});
        let roomy = json!({"host": "roomy", "backend": "llama_swap", "model_id": "m", "control_url": roomy_base});
        let controllable: Vec<&Value> = vec![&tight, &roomy];
        let mut node_vitals = vitals("tight", 10.0, 64.0);
        node_vitals.extend(vitals("roomy", 10.0, 64.0));
        let ceilings: HashMap<String, f64> =
            HashMap::from([("tight".to_string(), 40.0), ("roomy".to_string(), 128.0)]);
        let ctl = Controller::new(json!({}));
        let (ranked, _errors, excluded) = ctl
            .score_placements(
                &controllable,
                5.0,
                10.0,
                &node_vitals,
                85.0,
                &HashMap::new(),
                &ceilings,
                None,
            )
            .await;
        assert!(excluded.is_empty(), "{excluded:?}");
        assert_eq!(ranked.len(), 2);
        let tight_score = ranked
            .iter()
            .find(|(_, p, _)| p["host"] == "tight")
            .map(|(s, _, _)| *s)
            .unwrap();
        let roomy_score = ranked
            .iter()
            .find(|(_, p, _)| p["host"] == "roomy")
            .map(|(s, _, _)| *s)
            .unwrap();
        assert!(
            roomy_score > tight_score,
            "roomy {roomy_score} must outrank tight {tight_score}"
        );
    }

    // Issue #30: a llama_swap host whose ceiling leaves no room for the model
    // + headroom is excluded with a distinct memory reason naming free GB.
    #[tokio::test]
    async fn llama_swap_host_without_room_is_excluded_with_memory_reason() {
        let tight_base = start_mock(llama_swap_mock()).await;
        let tight =
            json!({"host": "tight", "backend": "llama_swap", "model_id": "m", "control_url": tight_base});
        let controllable: Vec<&Value> = vec![&tight];
        // ceiling 40, used 34 → 6 GB free < 10 GB model + 5 GB headroom.
        let node_vitals = vitals("tight", 34.0, 64.0);
        let ceilings: HashMap<String, f64> = HashMap::from([("tight".to_string(), 40.0)]);
        let ctl = Controller::new(json!({}));
        let (ranked, _errors, excluded) = ctl
            .score_placements(
                &controllable,
                5.0,
                10.0,
                &node_vitals,
                85.0,
                &HashMap::new(),
                &ceilings,
                None,
            )
            .await;
        assert!(ranked.is_empty(), "{ranked:?}");
        assert_eq!(excluded.len(), 1, "{excluded:?}");
        assert_eq!(excluded[0]["reason"], "excluded_memory", "{excluded:?}");
        let detail = excluded[0]["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("6"), "detail must name free GB: {detail}");
        assert!(detail.contains("15"), "detail must name needed GB: {detail}");
    }

    // Issue #30: a backend that reports no memory figure (no declared ceiling
    // or no vitals usage) keeps its previous score — unknown is never zero.
    #[tokio::test]
    async fn unknown_memory_host_keeps_previous_score() {
        let base = start_mock(llama_swap_mock()).await;
        let p = json!({"host": "h", "backend": "llama_swap", "model_id": "m", "control_url": base});
        let controllable: Vec<&Value> = vec![&p];
        let ctl = Controller::new(json!({}));

        // No ceilings, no vitals: the idle sentinel score stands.
        let (ranked, _errors, excluded) = ctl
            .score_placements(
                &controllable,
                5.0,
                10.0,
                &HashMap::new(),
                85.0,
                &HashMap::new(),
                &HashMap::new(),
                None,
            )
            .await;
        assert!(excluded.is_empty(), "{excluded:?}");
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].0, IDLE_UNOBSERVABLE_SCORE);

        // Ceiling declared but usage unknown: still unchanged, still ranked.
        let ceilings: HashMap<String, f64> = HashMap::from([("h".to_string(), 64.0)]);
        let (ranked2, _errors2, excluded2) = ctl
            .score_placements(
                &controllable,
                5.0,
                10.0,
                &HashMap::new(),
                85.0,
                &HashMap::new(),
                &ceilings,
                None,
            )
            .await;
        assert!(excluded2.is_empty(), "{excluded2:?}");
        assert_eq!(ranked2.len(), 1);
        assert_eq!(ranked2[0].0, IDLE_UNOBSERVABLE_SCORE);
    }

    /// Idle llama_swap host with two models loaded and ready; unload is a no-op.
    fn llama_swap_two_loaded_mock() -> Router {
        Router::new()
            .route(
                "/running",
                any(|| async {
                    axum::Json(json!({"running": [
                        {"model": "hot", "state": "ready"},
                        {"model": "cold", "state": "ready"}
                    ]}))
                }),
            )
            .route("/api/models/unload/{id}", any(|| async { axum::Json(json!({"ok": true})) }))
    }

    /// oMLX host with one declared-but-unloaded model. The `loaded` flag is
    /// stateful: the `/load` route flips it so the ensure wait-loop can see
    /// the model become loaded.
    fn omlx_restorable_mock() -> (Router, Arc<AtomicBool>) {
        let loaded = Arc::new(AtomicBool::new(false));
        let s1 = loaded.clone();
        let s2 = loaded.clone();
        let router = Router::new()
            .route("/admin/api/models", any(move || {
                let s = s1.clone();
                async move {
                    axum::Json(json!({"models": [
                        {"id": "workhorse", "loaded": s.load(Ordering::SeqCst), "actual_size": gib(10)}
                    ]}))
                }
            }))
            .route(
                "/admin/api/activity",
                any(|| async {
                    axum::Json(json!({"active_models": {
                        "model_memory_used": gib(10),
                        "model_memory_max": gib(64),
                        "memory_pressure": {"soft_bytes": gib(64)},
                        "total_active_requests": 0,
                        "models": []
                    }}))
                }),
            )
            .route("/admin/api/models/{id}/load", any(move || {
                let s = s2.clone();
                async move {
                    s.store(true, Ordering::SeqCst);
                    axum::Json(json!({"ok": true}))
                }
            }));
        (router, loaded)
    }

    // Issue #24: the warm-standby policy reaches ControllerConfig in every
    // accepted shape: a plain list, `{models: [...]}`, and `{model: minutes}`.
    #[tokio::test]
    async fn warm_standby_config_accepts_list_models_and_minutes_forms() {
        let a = Controller::new(json!({"warm_standby": ["workhorse", "router"]}))
            .config_snapshot()
            .await;
        assert_eq!(a.warm_standby, vec!["workhorse", "router"]);
        let b = Controller::new(json!({
            "warm_standby": {"models": ["workhorse"], "budget_gb": 100}
        }))
        .config_snapshot()
        .await;
        assert_eq!(b.warm_standby, vec!["workhorse"]);
        let c = Controller::new(json!({"standby": {"workhorse": 30}}))
            .config_snapshot()
            .await;
        assert_eq!(c.warm_standby, vec!["workhorse"]);
        let d = Controller::new(json!({})).config_snapshot().await;
        assert!(d.warm_standby.is_empty());
    }

    // Issue #24: a warm-standby model idle longer than idle_minutes is never
    // idle-unloaded, while a non-standby model on the same host is.
    #[tokio::test]
    async fn warm_standby_model_survives_idle_sweep_while_others_are_unloaded() {
        let base = start_mock(llama_swap_two_loaded_mock()).await;
        let ctl = Controller::new(json!({
            "models": {
                "hot": {"memory_gb": 10, "placements": [
                    {"host": "h1", "backend": "llama_swap", "model_id": "hot", "control_url": base}
                ]},
                "cold": {"memory_gb": 10, "placements": [
                    {"host": "h1", "backend": "llama_swap", "model_id": "cold", "control_url": base}
                ]},
            },
            "warm_standby": ["hot"],
            "idle_minutes": 15,
        }));
        let out = ctl.sweep(None).await;
        let swept: Vec<String> = out["unloaded"]
            .as_array()
            .expect("sweep must report unloads")
            .iter()
            .map(|e| e["model"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(swept.contains(&"cold".to_string()), "{out}");
        assert!(
            !swept.contains(&"hot".to_string()),
            "warm-standby model must survive the idle sweep: {out}"
        );
    }

    // Issue #24: a warm-standby model that is not loaded gets loaded back
    // through the ensure path when its host has room.
    #[tokio::test]
    async fn warm_standby_unloaded_model_is_restored_when_host_has_room() {
        let (router, loaded) = omlx_restorable_mock();
        let base = start_mock(router).await;
        let ctl = Controller::new(json!({
            "models": {"workhorse": {"memory_gb": 10, "placements": [
                {"host": "workhorse-host", "backend": "omlx", "model_id": "workhorse", "control_url": base}
            ]}},
            "warm_standby": ["workhorse"],
            "wait_ms": {"normal": 1500},
        }));
        let out = ctl.sweep(None).await;
        let restored = out["warm_standby"]["restored"]
            .as_array()
            .unwrap_or_else(|| panic!("sweep must report warm-standby restores: {out}"));
        assert_eq!(restored.len(), 1, "{out}");
        assert_eq!(restored[0]["model"], "workhorse", "{out}");
        assert_eq!(restored[0]["result"], "loaded", "{out}");
        assert!(
            loaded.load(Ordering::SeqCst),
            "the engine load call must have been made"
        );
    }

    // Issue #24: a warm-standby load that does not fit the host's memory cap
    // is skipped with a logged reason — never forced.
    #[tokio::test]
    async fn warm_standby_restore_is_skipped_without_headroom() {
        let (router, loaded) = omlx_restorable_mock();
        let base = start_mock(router).await;
        let ctl = Controller::new(json!({
            "models": {"workhorse": {"memory_gb": 20, "placements": [
                {"host": "workhorse-host", "backend": "omlx", "model_id": "workhorse", "control_url": base}
            ]}},
            "warm_standby": ["workhorse"],
            "wait_ms": {"normal": 1500},
        }));
        // 60/64 GB used = 93.75% >= the 85% cap: loading +20 GB never fits.
        ctl.set_vitals_cache(vitals("workhorse-host", 60.0, 64.0))
            .await;
        let out = ctl.sweep(None).await;
        let ws = out["warm_standby"]
            .as_object()
            .unwrap_or_else(|| panic!("sweep must report warm-standby outcomes: {out}"));
        assert!(
            ws["restored"].as_array().unwrap_or(&Vec::new()).is_empty(),
            "no load may be forced without headroom: {out}"
        );
        let skipped = ws["skipped"].as_array().expect("skip must be logged");
        assert_eq!(skipped.len(), 1, "{out}");
        assert_eq!(skipped[0]["model"], "workhorse", "{out}");
        assert!(
            !loaded.load(Ordering::SeqCst),
            "the engine load call must NOT have been made"
        );
    }

    // Ensure-path vitals collection must never shell out to SSH: with two
    // dead TEST-NET-1 hosts (192.0.2.0/24, guaranteed non-answering) the
    // hot-path call has to return honest config-only vitals quickly. The
    // bounded agent-HTTP probe (1.2s) is the floor for an unreachable
    // address; the pre-fix SSH fallthrough added ~2s ConnectTimeout per
    // host on top (≈3.2s total here), so the 2.5s timeout fails on the old
    // behavior and passes on the new one.
    #[tokio::test]
    async fn collect_all_vitals_hot_path_skips_ssh_for_dead_hosts() {
        let ctl = Controller::new(json!({
            "hosts": {
                "dead-a": { "address": "192.0.2.1" },
                "dead-b": { "address": "192.0.2.2" }
            }
        }));
        let cfg = ctl.config_snapshot().await;
        let map = tokio::time::timeout(Duration::from_millis(2500), ctl.collect_all_vitals(&cfg, true))
            .await
            .expect("hot-path vitals must not block on ssh probes");
        for host in ["dead-a", "dead-b"] {
            let v = map.get(host).unwrap_or_else(|| panic!("missing vitals for {host}"));
            assert_eq!(v.source, "config", "{host} must fall back to config vitals");
            assert!(!v.online, "{host} must not be claimed online");
        }
    }
}

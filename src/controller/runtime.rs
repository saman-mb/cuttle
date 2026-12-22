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
    aggregate_cluster_vitals, collect_local_vitals, collect_remote_vitals, mem_pressure_stressed,
    unknown_memory_admission_block, vitals_cache_covers, NodeVitals,
};

mod lifecycle;

pub type PortBusyFn = Arc<dyn Fn(u16) -> bool + Send + Sync>;

/// Named async-lock handle for the per-model and per-host serialization
/// maps on `Controller` (issue #133).
type SharedLock = Arc<Mutex<()>>;

#[derive(Debug, Clone)]
pub struct ControllerConfig {
    pub raw: Value,
    generation: u64,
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
            generation: 0,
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

pub(crate) fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Persisted per-host health memory: when the host was last healthy and,
/// while down, the last good probe or the first observed cold failure.
/// The latter is an internal timer, not a known up→down transition.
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

/// Host is up while a probe succeeded within this window; degraded until
/// `HEALTH_DOWN_AFTER_S` of wall clock has passed since the last *successful*
/// probe (issue #142 — stamp age alone would let failing-but-stamping probes
/// hold a host degraded forever). Start the clock on the first failure
/// when no success was ever observed.
pub(crate) const HEALTH_UP_WINDOW_S: f64 = 30.0;
const HEALTH_DOWN_AFTER_S: f64 = 300.0;

/// Issue #142: exponential backoff for a failing backend probe. The router
/// refresh loop pulls `/state` every ~2s, so without backoff a dead endpoint
/// is re-probed at that cadence forever. The base delay doubles per
/// consecutive failure, capped so a recovered backend is picked up promptly.
const PROBE_BACKOFF_BASE_S: f64 = 4.0;
pub(crate) const PROBE_BACKOFF_MAX_S: f64 = 60.0;

/// Backoff delay for the given number of consecutive failed probes:
/// `BASE * 2^(fails - 1)`, capped at `PROBE_BACKOFF_MAX_S`.
fn probe_backoff_delay_s(fails: u32) -> f64 {
    let shift = fails.saturating_sub(1).min(10);
    (PROBE_BACKOFF_BASE_S * 2f64.powi(shift as i32)).min(PROBE_BACKOFF_MAX_S)
}

/// Issue #142: per-backend probe backoff memory. While `now < next_probe_ts`
/// the backend is not re-probed and its last-failed entry is re-served from
/// `cached` with its original collection time. A successful probe removes the
/// entry entirely.
#[derive(Debug, Clone, Default)]
struct ProbeBackoff {
    fails: u32,
    next_probe_ts: f64,
    cached: Option<Map<String, Value>>,
}

/// Issue #134: stale-reaper tuning shared by the router scheduler. A crashed
/// or wedged worker pins its slot lease until TCP death; the reaper releases
/// leases held longer than `lease_ttl_s` and prunes session-KV records whose
/// last sight is older than `session_ttl_s`. Both are configurable, but the
/// floors below prevent a misconfigured TTL from reaping healthy in-flight
/// work — the reaper only ever reclaims what is already lost.
pub(crate) const DEFAULT_LEASE_TTL_S: f64 = 900.0;
pub(crate) const LEASE_TTL_FLOOR_S: f64 = 60.0;
pub(crate) const DEFAULT_SESSION_TTL_S: f64 = 1800.0;
pub(crate) const SESSION_TTL_FLOOR_S: f64 = 300.0;

/// Parse a TTL field from config (seconds). Non-numeric or missing values
/// fall back to the default; anything below the floor is clamped up to it.
/// Production lease/session TTLs are milliseconds in the scheduler; this
/// seconds parser is the shared helper those tests pin.
#[cfg(test)]
pub(crate) fn parse_ttl_seconds(v: Option<&Value>, default_s: f64, floor_s: f64) -> Duration {
    let secs = v
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite())
        .unwrap_or(default_s);
    Duration::from_secs_f64(secs.max(floor_s))
}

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
/// not a verdict. Start the outage clock at the last success or, for a host
/// that has never been up, the first observed failure. Issue #142: fresh
/// failure timestamps must never hold a host degraded indefinitely.
pub fn derive_host_health(
    backends: &Map<String, Value>,
    health: &mut HashMap<String, HostHealthState>,
    now: f64,
) -> HashMap<String, HostHealth> {
    // Keep the timestamps separate. A failed sibling must never refresh a
    // successful probe, and retrying a cold host must not restart its grace period.
    let mut probes: HashMap<&str, (f64, Option<f64>)> = HashMap::new();
    for entry in backends.values() {
        let (Some(host), Some(ts)) = (
            entry.get("host").and_then(Value::as_str),
            entry.get("probed_at").and_then(Value::as_f64),
        ) else {
            continue;
        };
        let (first, success) = probes.entry(host).or_insert((ts, None));
        *first = first.min(ts);
        if entry.get("error").is_some_and(Value::is_null) {
            *success = Some(success.map_or(ts, |prev| prev.max(ts)));
        }
    }

    let mut out = HashMap::new();
    for (host, (first, success)) in probes {
        let st = health.entry(host.to_string()).or_default();
        if let Some(ok) = success {
            st.last_ok_ts = Some(st.last_ok_ts.map_or(ok, |prev| prev.max(ok)));
        }
        let up = success.is_some_and(|ok| now - ok <= HEALTH_UP_WINDOW_S);
        let state = if up {
            st.down_since_ts = None;
            "up"
        } else {
            let since = st.last_ok_ts.unwrap_or_else(|| *st.down_since_ts.get_or_insert(first));
            if now - since > HEALTH_DOWN_AFTER_S {
                st.down_since_ts = Some(since);
                "down"
            } else {
                "degraded"
            }
        };
        out.insert(host.to_string(), HostHealth {
            state: state.to_string(),
            // A cold outage has no last known-good timestamp to publish.
            down_since: if state == "down" { st.last_ok_ts } else { None },
        });
    }
    out
}

/// Format an `anyhow::Error` with its full source chain (`{err:#}`) so
/// `reqwest::Error` retains the underlying OS cause (e.g. `Connection refused`,
/// `operation timed out`, `No route to host`) instead of stopping at
/// `"error sending request for url (...)"`.
pub(crate) fn format_probe_error(err: &anyhow::Error) -> String {
    format!("{err:#}")
}

/// Remove `hint` from any backend entry whose `control_url` resolves to an IP
/// where at least one other backend probe succeeded (`error` is null/absent).
/// macOS Local Network Privacy is per-process, so a reachable port on the same
/// IP disproves a privacy block.
pub(crate) fn strip_disproven_lan_privacy_hints(backends_map: &mut Map<String, Value>) {
    let reachable_ips: HashSet<std::net::IpAddr> = backends_map
        .values()
        .filter(|entry| entry.get("error").map(|v| v.is_null()).unwrap_or(true))
        .filter_map(|entry| entry.get("control_url").and_then(|v| v.as_str()))
        .filter_map(|url| crate::netcheck::parse_target(url, None, None).ok())
        .filter_map(|target| target.host.parse::<std::net::IpAddr>().ok())
        .collect();

    if reachable_ips.is_empty() {
        return;
    }

    for entry in backends_map.values_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        if !obj.contains_key("hint") {
            continue;
        }
        let Some(url) = obj.get("control_url").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(ip) = crate::netcheck::parse_target(url, None, None)
            .ok()
            .and_then(|t| t.host.parse::<std::net::IpAddr>().ok())
        else {
            continue;
        };
        if reachable_ips.contains(&ip) {
            obj.remove("hint");
        }
    }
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
    // Issue #135: measured memory unknown ⇒ fail closed. Unmeasured or
    // stale vitals never green-light a new load; a host already serving
    // the model is exempt (there is nothing new to admit).
    if is_loaded != Some(true) {
        if let Some(reason) = unknown_memory_admission_block(host, nv) {
            return (false, HOST_STRESS_PENALTY, Some(reason));
        }
    }
    let (Some(mem_total_gb), Some(mem_used_gb)) = (nv.mem_total_gb, nv.mem_used_gb) else {
        return (true, 0.0, None);
    };
    if mem_total_gb <= 0.0 || mem_used_gb <= 0.0 {
        return (true, 0.0, None);
    }
    let cur_pct = (mem_used_gb / mem_total_gb) * 100.0;
    let cap_gb = (max_host_memory_pct / 100.0) * mem_total_gb;
    let host_free_gb = (cap_gb - mem_used_gb).max(0.0);
    // Issue #135: pressure is compared in one canonical form; an explicit
    // unknown level counts as stressed and never admits.
    let pressure_stressed = mem_pressure_stressed(nv.mem_pressure.as_deref());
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

/// Free-memory signal for engines that do not report engine-level memory
/// (llama.cpp / llama-swap / any adapter without an activity figure).
///
/// The signal is assembled from existing plumbing: the host's declared
/// `ceiling_gb` (or
/// `memory_gb` fallback) is the ceiling, and OS vitals `mem_used_gb` is
/// current usage. `None` means the figure is unknown — callers must keep the
/// placement's previous score; unknown memory is never treated as zero.
///
/// Returns `(fits, free_gb, needed_gb, ceiling_gb)` where `needed_gb` is the
/// model size plus the configured headroom.
fn host_ram_memory_signal(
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

/// Engine adapters speak native IDs. The router reserves the configured
/// alias. Translate only the exact ID of the selected placement.
fn placement_result(
    model: &str,
    placement: &Value,
    (code, mut body): (u16, Value),
) -> (u16, Value) {
    if let Some(id) = placement["model_id"].as_str().filter(|id| !id.is_empty()) {
        if id != model && body["model"].as_str() == Some(id) {
            body["model_id"] = json!(id);
            body["model"] = json!(model);
        }
    }
    (code, body)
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
/// append + rotation pattern as `decision log`.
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

pub(crate) enum HostChoice<'a> {
    Prefer(Option<&'a str>),
    Require(&'a str),
}

pub struct Controller {
    config: RwLock<ControllerConfig>,
    client: reqwest::Client,
    port_busy: PortBusyFn,
    model_locks: Mutex<HashMap<String, SharedLock>>,
    /// Issue #133: per-host/per-engine locks (keyed by host + control_url)
    /// in addition to the per-model locks. Two ensures for *different*
    /// models on the same host used to run their snapshot→evict→load
    /// critical sections concurrently on stale listings and could mutually
    /// evict each other.
    host_load_locks: Mutex<HashMap<(String, String), SharedLock>>,
    vitals_cache: Mutex<Option<(Instant, HashMap<String, NodeVitals>)>>,
    host_health: Mutex<HashMap<String, HostHealthState>>,
    probe_backoff: Mutex<HashMap<String, ProbeBackoff>>,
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
            host_load_locks: Mutex::new(HashMap::new()),
            vitals_cache: Mutex::new(None),
            host_health: Mutex::new(HashMap::new()),
            probe_backoff: Mutex::new(HashMap::new()),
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
        // Issue #135: vitals cached under a previous config generation are
        // stale — drop the cache whenever the generation actually changes.
        let mut guard = self.config.write().await;
        if guard.raw == config {
            return;
        }
        let mut next = ControllerConfig::from_value(config);
        next.generation = guard.generation.wrapping_add(1);
        *guard = next;
        // A host/backend label can be reused for a different endpoint.
        // Hold the config write lock until its old observations are gone.
        self.probe_backoff.lock().await.clear();
        self.host_health.lock().await.clear();
        *self.vitals_cache.lock().await = None;
    }

    async fn model_lock(&self, model: &str) -> SharedLock {
        let mut map = self.model_locks.lock().await;
        map.entry(model.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Issue #133: serialize the snapshot→evict→load critical section for
    /// every model sharing one engine endpoint. The per-model lock only
    /// stops two ensures of the *same* model; different models on one host
    /// would otherwise compute eviction decisions from the same stale
    /// listing and evict each other.
    async fn host_load_lock(&self, host: &str, base: &str) -> SharedLock {
        let mut map = self.host_load_locks.lock().await;
        map.entry((host.to_string(), base.to_string()))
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
        self.state_for(None, false).await
    }

    /// Evaluator and network checks need no SSH, usage, or host health collection.
    pub(super) async fn state_for(&self, target: Option<&str>, backends_only: bool) -> Value {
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

        if let Some(target) = target {
            unique_backends.retain(|(key, _)| key == target);
        }

        // #142: per-backend exponential backoff — a backend whose last probe
        // failed is not re-probed until its backoff window elapses. Inside the
        // window the cached failure entry retains its original `probed_at`
        // stamp instead of hitting the dead endpoint on every ~2s refresh.
        let mut skipped: Map<String, Value> = Map::new();
        {
            let current = self.config.read().await;
            let bo = self.probe_backoff.lock().await;
            let now = now_ts();
            for (key, _) in &unique_backends {
                let Some(b) = bo.get(key) else { continue };
                if now < b.next_probe_ts && current.generation == cfg.generation {
                    if let Some(cached) = b.cached.clone() {
                        skipped.insert(key.clone(), Value::Object(cached));
                    }
                }
            }
        }

        let futs = unique_backends
            .into_iter()
            .filter(|(key, _)| !skipped.contains_key(key))
            .map(|(key, p)| {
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

                // #63: the models and activity probes are independent, so
                // they run concurrently — a hanging engine must not stack
                // two sequential probe timeouts inside one state() pass.
                let (models_res, act_res) = tokio::join!(
                    adapter.models(&client, &control_url),
                    adapter.activity(&client, &control_url),
                );
                match models_res {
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
                        let msg = format_probe_error(&err);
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

                // #63/#92: activity figures come from the placement adapter — oMLX
                // reports memory/pressure/per-model request counts, llama_swap reports
                // slot load, lmstudio reports loaded-model counts. An engine that cannot
                // report returns None and simply carries no activity fields. A probe
                // error (fail-closed engines like oMLX) emits explicit nulls so an
                // unprobeable backend never reads as idle/current.
                match act_res {
                    Ok(Some(act)) => {
                        let round_gb = |bytes: u64| {
                            ((bytes as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0
                        };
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
                        if adapter.backend_name() == "omlx" &&
                            (act.raw["total_active_requests"].as_u64().is_none()
                                || act.raw["model_memory_used"].as_u64().is_none()) {
                            entry.insert("activity_error".into(), json!("incomplete activity report"));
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
                                        if let Some(limit) = am["slot_context"].as_u64() {
                                            obj.insert("slot_context".into(), json!(limit));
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
                    Ok(None) => {}
                    Err(err) => {
                        entry.insert("used_gb".into(), Value::Null);
                        entry.insert("max_gb".into(), Value::Null);
                        entry.insert("activity_error".into(), json!(format_probe_error(&err)));
                    }
                }

                if !backends_only && target.is_none() && adapter.backend_name() == "omlx" {
                    // oMLX-only admin API: per-model token/TPS/cache usage figures.
                    // No cross-engine endpoint exists for these; other backends
                    // simply carry no usage_by_model.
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
        // #142: refresh the per-backend backoff — a successful probe clears it,
        // a failed one extends the window exponentially.
        {
            let current = self.config.read().await;
            let mut bo = self.probe_backoff.lock().await;
            for (k, v) in &results {
                if current.generation != cfg.generation {
                    break;
                }
                let ok = v.get("error").map(|e| e.is_null()).unwrap_or(false);
                if ok {
                    bo.remove(k);
                } else {
                    let b = bo.entry(k.clone()).or_default();
                    b.fails = b.fails.saturating_add(1);
                    b.next_probe_ts = now_ts() + probe_backoff_delay_s(b.fails);
                    b.cached = v.as_object().cloned();
                }
            }
        }
        let mut backends_map = Map::new();
        for (k, v) in skipped {
            backends_map.insert(k, v);
        }
        for (k, v) in results {
            backends_map.insert(k, v);
        }
        strip_disproven_lan_privacy_hints(&mut backends_map);

        if backends_only || target.is_some() {
            return json!({"ts":now_ts(), "headroom_gb":cfg.headroom_gb, "backends": backends_map});
        }

        let mut models_out = Map::new();
        for (name, m) in &cfg.models {
            let mem = m.get("memory_gb").cloned().unwrap_or(Value::Null);
            let placements_out: Vec<Value> = m
                .get("placements")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|p| {
                            let mut obj = Map::new();
                            if let Some(label) = p.get("display_name") {
                                obj.insert("display_name".into(), label.clone());
                            }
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
            let current = self.config.read().await;
            if current.generation == cfg.generation {
                let mut health = self.host_health.lock().await;
                derive_host_health(&backends_map, &mut health, now)
            } else {
                derive_host_health(&backends_map, &mut HashMap::new(), now)
            }
        };
        for (host, hh) in &host_health_out {
            if let Some(Some(obj)) = nodes_out.get_mut(host).map(|v| v.as_object_mut()) {
                obj.insert("health".into(), json!(hh.state));
                if let Some(ds) = hh.down_since {
                    obj.insert("down_since".into(), json!(ds));
                }
            }
        }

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
            "decisioning": decisioning,
            "backends": Value::Object(backends_map),
            "models": Value::Object(models_out),
            "nodes": Value::Object(nodes_out),
            "cluster_vitals": serde_json::to_value(cluster_vitals).unwrap_or(Value::Null),
        });
        // Issue #26: the sticky auto-flip marker (written by the sweep when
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

        {
            let guard = self.vitals_cache.lock().await;
            if let Some((at, ref map)) = *guard {
                // Issue #135: a cached generation is trusted only while it is
                // fresh AND covers exactly the current host set — after a
                // host-set change the cache is stale and must recompute.
                if at.elapsed() < Duration::from_secs(3) && vitals_cache_covers(map, &host_entries) {
                    return map.clone();
                }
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
        let current = self.config.read().await;
        if current.generation == cfg.generation {
            *self.vitals_cache.lock().await = Some((Instant::now(), out.clone()));
        }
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
        self.ensure_placement(
            model, wait_ms, check_only, respect_host_cap, host_inflight, HostChoice::Prefer(preferred_host),
        ).await
    }

    pub(crate) async fn ensure_placement(
        &self,
        model: &str,
        wait_ms: Option<u64>,
        check_only: bool,
        respect_host_cap: bool,
        host_inflight: &HashMap<String, u64>,
        choice: HostChoice<'_>,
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

        let mut controllable: Vec<&Value> = placements
            .iter()
            .filter(|p| !p.get("manual").and_then(|v| v.as_bool()).unwrap_or(false))
            .collect();
        let preferred_host = match choice {
            HostChoice::Require(host) => {
                controllable.retain(|p| !host.is_empty() && p["host"] == host);
                if controllable.is_empty() {
                    return (404, json!({"error":"no managed placement on required host"}));
                }
                Some(host)
            }
            HostChoice::Prefer(_) if placements.is_empty() => {
                return (200, json!({ "model": model, "status": "unmanaged" }));
            }
            HostChoice::Prefer(host) => host,
        };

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

        // #63: controller-managed load is a capability, not an engine name —
        // every engine whose adapter declares supports_ensure is loaded
        // through its own adapter (oMLX today).
        if self.adapter_for(winner_p).capabilities().supports_ensure {
            // Status strings and JSON shape preserved (no reason field); it
            // performs the load. Exclusion diagnostics are attached around it.
            let result = self.ensure_managed_load(winner_p, model_id, wait, cfg.headroom_gb).await;
            let (code, body) = placement_result(model, winner_p, result);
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
    /// Placements whose adapter declares supports_ensure (controller-managed
    /// loads — oMLX today): models() + activity(); ceiling = soft > 0 ?
    /// soft : max; ceiling == 0 stays in the loop with score 0 (the
    /// zero-limits branch — it only wins when nothing else is a candidate,
    /// and ensure_managed_load takes over); placements that would evict
    /// (used + size + headroom > ceiling) are excluded. Every other
    /// placement: one available() call; an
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
            let adapter = self.adapter_for(p);
            // #63: eviction-aware scoring is gated by the adapter's
            // supports_ensure capability, not the engine name — an engine
            // that manages its own loads also reports byte-level activity
            // (oMLX today). The scoring math itself is engine-agnostic.
            if adapter.capabilities().supports_ensure {
                let models = match adapter.models(&self.client, base).await {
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
                let act = match adapter.activity(&self.client, base).await {
                    Ok(Some(a)) => a,
                    Ok(None) => {
                        errors.push(format!(
                            "backend '{backend}' manages its own loads but reports no activity"
                        ));
                        continue;
                    }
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
                // A newly reserved stream can precede the engine's activity sample.
                let active = act
                    .active_requests
                    .max(host_inflight.get(host).copied().unwrap_or(0));
                let warm_bonus = if target.loaded && active == 0 {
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
                    - placement_load_penalty(active, p);
                ranked.push((score, p, Some(target.loaded)));
                continue;
            }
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
            // Engines that report activity contribute it here (oMLX memory
            // pressure, llama_swap slot load); an engine that cannot report
            // (None) contributes zero — never a fabricated figure. Also read
            // counters already on the model payload, and streams the router is
            // forwarding to this host. The highest of the three is the
            // in-flight load; penalties then apply before the idle term.
            let from_activity = adapter
                .activity(&self.client, base)
                .await
                .ok()
                .flatten()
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
            if let Some((fits, free_gb, needed_gb, ceiling_gb)) = host_ram_memory_signal(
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

    /// Resolve the winner's loaded flag: managed-load engines keep the models()
    /// read from the scoring loop; other backends get one extra models() call
    /// (winner only).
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
            let result = self.ensure_supervised(p, wait, host_inflight).await;
            return placement_result(model, p, result);
        }
        if let Some(p) = controllable.first() {
            let backend = p.get("backend").and_then(|v| v.as_str()).unwrap_or("");
            let model_id = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
            let base = p.get("control_url").and_then(|v| v.as_str()).unwrap_or("");
            let adapter = self.adapter_for(p);
            // #63: capability gate, not an engine name — managed-load engines
            // go through their adapter's ensure path.
            if adapter.capabilities().supports_ensure {
                let result = self.ensure_managed_load(p, model_id, wait, cfg.headroom_gb).await;
                return placement_result(model, p, result);
            }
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

    /// #63: engine-agnostic name; oMLX is today's implementation of the
    /// supports_ensure capability. Engine-specific behaviour (control load
    /// endpoint, memory ceilings, max_context_window persistence) lives in
    /// the engine's adapter; what remains here is the controller policy:
    /// verify -> load-if-absent -> evict-to-fit -> wait-for-load -> recheck.
    async fn ensure_managed_load(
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
        let adapter = self.adapter_for(placement);
        let backend = placement.get("backend").and_then(|v| v.as_str()).unwrap_or("");
        // Issue #133: hold a per-host lock across the whole
        // snapshot→evict→load critical section so a concurrent ensure of a
        // different model on the same engine cannot hand us (or act on) a
        // stale listing. Complements the per-model lock, which only covers
        // duplicate ensures of one model.
        let host_lk = self.host_load_lock(host, base).await;
        let _host_guard = host_lk.lock().await;
        let models = match adapter.models(&self.client, base).await {
            Ok(m) => m,
            Err(e) => {
                return (
                    503,
                    json!({ "model": model_id, "backend": backend, "error": e.to_string() }),
                )
            }
        };
        let Some(target) = models.iter().find(|m| m.id == model_id).cloned() else {
            return (
                404,
                json!({ "model": model_id, "backend": backend, "error": "unknown model" }),
            );
        };
        if target.loaded {
            return (
                200,
                json!({ "model": model_id, "backend": backend, "host": host, "status": "loaded" }),
            );
        }
        if target.loading {
            return (
                202,
                json!({ "model": model_id, "backend": backend, "host": host, "status": "loading" }),
            );
        }

        // Persist the declared context window before loading. oMLX defaults
        // max_context_window to 32k regardless of what the checkpoint supports,
        // which quietly turns a 1M-token model into a 32k model.
        if let Some(context) = placement
            .get("context")
            .and_then(|v| v.as_u64())
        {
            let _ = adapter
                .set_context(&self.client, base, model_id, context)
                .await;
        }
        if let Some(budget) = placement
            .get("thinking_budget")
            .and_then(|v| v.as_u64())
        {
            let _ = adapter
                .set_thinking_budget(&self.client, base, model_id, budget)
                .await;
        }

        let act = match adapter.activity(&self.client, base).await {
            Ok(Some(a)) => a,
            // supports_ensure engines always report activity; None is
            // treated as a probe failure so the ensure path stays fail-closed.
            Ok(None) => {
                return (
                    503,
                    json!({ "model": model_id, "backend": backend, "error": "backend reports no activity" }),
                );
            }
            Err(e) => {
                return (
                    503,
                    json!({ "model": model_id, "backend": backend, "error": e.to_string() }),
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
        // Issue #133: unloads that failed (after one retry) or that the
        // engine acknowledged without actually freeing memory are reported,
        // never silently treated as freed RAM.
        let mut unload_failures: Vec<String> = Vec::new();
        let busy_models = active_model_ids(&act);

        let solo = ceiling > 0 && (target.size_bytes as f64) > (ceiling as f64) * 0.6;
        let headroom_bytes = (headroom_gb * 1024_f64.powi(3)) as u64;

        if solo {
            if !busy_models.is_empty() {
                return (
                    409,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "error": "busy: solo model requires all memory; other models have active requests",
                        "busy_models": busy_models,
                    }),
                );
            }
            for m in &models {
                if m.loaded && m.id != model_id && !m.pinned && !m.is_default {
                    match unload_verified(&*adapter, &self.client, base, &m.id).await {
                        Ok(()) => evicted.push(m.id.clone()),
                        Err(e) => {
                            eprintln!(
                                "controller: unload of {model_id} candidate {} on {host} failed: {e}",
                                m.id
                            );
                            unload_failures.push(m.id.clone());
                        }
                    }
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
                            "backend": backend,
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
                    match unload_verified(&*adapter, &self.client, base, &m.id).await {
                        Ok(()) => {
                            used = used.saturating_sub(m.size_bytes);
                            evicted.push(m.id);
                        }
                        Err(e) => {
                            eprintln!(
                                "controller: unload of {model_id} candidate {} on {host} failed: {e}",
                                m.id
                            );
                            unload_failures.push(m.id);
                        }
                    }
                }
            }
        }

        // Issue #133: verify eviction actually happened before loading.
        // An unload we assumed freed memory may have failed (or been
        // acknowledged while the model stayed resident); re-read the model
        // list and activity so the final guard judges on real post-eviction
        // state instead of the pre-eviction snapshot.
        let models_after = match adapter.models(&self.client, base).await {
            Ok(m) => m,
            Err(e) => {
                return (
                    503,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "error": format!("post-eviction re-check failed: {e}")
                    }),
                )
            }
        };
        let act_after = match adapter.activity(&self.client, base).await {
            Ok(Some(a)) => a,
            Ok(None) => {
                return (
                    503,
                    json!({ "model": model_id, "backend": backend, "error": "backend reports no activity" }),
                );
            }
            Err(e) => {
                return (
                    503,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "error": format!("post-eviction activity re-check failed: {e}")
                    }),
                )
            }
        };
        // Anything we believed we evicted but that is still loaded (or
        // loading) did not free memory: report it and let the memory guard
        // below judge on the fresh usage figure.
        for id in &evicted {
            if models_after
                .iter()
                .any(|m| &m.id == id && (m.loaded || m.loading))
            {
                eprintln!(
                    "controller: {model_id} eviction on {host} unverified: {} still loaded after unload",
                    id
                );
                unload_failures.push(id.clone());
            }
        }
        evicted.retain(|id| !unload_failures.contains(id));

        let target_after = match models_after.iter().find(|m| m.id == model_id) {
            Some(m) => m.clone(),
            None => {
                return (
                    503,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "error": "model disappeared from the engine listing after eviction"
                    }),
                )
            }
        };

        // Final guard: even after (or without) eviction the load may not fit.
        // Loading anyway hands the decision to oMLX, which answers by evicting
        // whatever is serving — exactly the swap storm this guard exists to
        // prevent.
        if ceiling > 0 {
            let free = ceiling.saturating_sub(act_after.used_bytes);
            let needed = target_after
                .size_bytes
                .saturating_add(headroom_bytes);
            if act_after.used_bytes.saturating_add(needed) > ceiling {
                let free_gb = ((free as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0;
                let need_gb = ((needed as f64 / 1024_f64.powi(3)) * 10.0).round() / 10.0;
                return (
                    409,
                    json!({
                        "model": model_id,
                        "backend": backend,
                        "host": host,
                        "error": format!(
                            "insufficient memory: {model_id} needs {need_gb} GB with headroom, \
                             {free_gb} GB free on the engine's soft limit"
                        ),
                        "free_gb": free_gb,
                        "needed_gb": need_gb,
                        "evicted": evicted,
                        "unload_failures": unload_failures,
                    }),
                );
            }
        }

        if let Err(e) = adapter.load(&self.client, base, model_id).await {
            return (
                500,
                json!({
                    "model": model_id,
                    "backend": backend,
                    "status": "failed",
                    "evicted": evicted,
                    "unload_failures": unload_failures,
                    "error": format_probe_error(&e),
                }),
            );
        }

        let end = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < end {
            if let Ok(cur_models) = adapter.models(&self.client, base).await {
                if let Some(cur) = cur_models.into_iter().find(|m| m.id == model_id) {
                    if cur.loaded {
                        return (
                            200,
                            json!({
                                "model": model_id,
                                "backend": backend,
                                "host": host,
                                "status": "loaded",
                                "evicted": evicted,
                                "unload_failures": unload_failures,
                                "solo": solo,
                            }),
                        );
                    }
                    if !cur.loading {
                        return (
                            500,
                            json!({
                                "model": model_id,
                                "backend": backend,
                                "status": "failed",
                                "evicted": evicted,
                                "unload_failures": unload_failures,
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
                "backend": backend,
                "host": host,
                "status": "loading",
                "evicted": evicted,
                "unload_failures": unload_failures,
                "solo": solo,
            }),
        )
    }
}

/// Issue #133: unload with one retry. A failed unload must never be treated
/// as "memory freed": callers record the failure and verify against a fresh
/// engine listing before loading anything new.
async fn unload_verified(
    adapter: &dyn Adapter,
    client: &reqwest::Client,
    base: &str,
    model_id: &str,
) -> anyhow::Result<()> {
    let first = adapter.unload(client, base, model_id).await;
    if first.is_ok() {
        return Ok(());
    }
    adapter.unload(client, base, model_id).await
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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod iss135_tests {
    use super::*;

    fn fake_vitals(host: &str, used: f64, total: f64) -> HashMap<String, NodeVitals> {
        HashMap::from([(host.to_string(), NodeVitals {
            host: host.to_string(),
            mem_used_gb: Some(used),
            mem_total_gb: Some(total),
            ..Default::default()
        })])
    }

    // Issue #135: a cache built for one host set must not be served after
    // the host set changes — the stale generation is dropped and recomputed.
    #[tokio::test]
    async fn vitals_cache_recomputed_after_host_set_change() {
        let ctl = Controller::new(json!({"hosts": {"alpha": {"is_local": true}}}));
        ctl.set_vitals_cache(fake_vitals("ghost", 1.0, 2.0)).await;
        let cfg = ctl.config_snapshot().await;
        let map = tokio::time::timeout(Duration::from_secs(20), ctl.collect_all_vitals(&cfg, true))
            .await
            .expect("local vitals must not block");
        assert!(map.contains_key("alpha"), "host-set change must recompute: {map:?}");
        assert!(
            !map.contains_key("ghost"),
            "stale entry from the old host set must not survive: {map:?}"
        );
    }

    // Issue #135: a config-generation change drops the vitals cache, while
    // an identical reload keeps trusting it.
    #[tokio::test]
    async fn vitals_reload_invalidates_cache_only_when_config_changes() {
        let ctl = Controller::new(json!({"hosts": {"alpha": {"is_local": true}}}));
        ctl.set_vitals_cache(fake_vitals("alpha", 1234.5, 9999.0)).await;

        // Identical generation: the cached sample survives and is served.
        ctl.reload(json!({"hosts": {"alpha": {"is_local": true}}})).await;
        let cfg = ctl.config_snapshot().await;
        let map = ctl.collect_all_vitals(&cfg, true).await;
        assert_eq!(
            map.get("alpha").and_then(|v| v.mem_used_gb),
            Some(1234.5),
            "unchanged config generation must keep trusting the cache"
        );

        // Changed generation: the cache is dropped and recomputed fresh.
        ctl.reload(
            json!({"hosts": {"alpha": {"is_local": true}, "beta": {"is_local": true}}}),
        )
        .await;
        let cfg = ctl.config_snapshot().await;
        let map = ctl.collect_all_vitals(&cfg, true).await;
        assert!(map.contains_key("beta"), "new host must be collected after reload");
        assert_ne!(
            map.get("alpha").and_then(|v| v.mem_used_gb),
            Some(1234.5),
            "stale cached sample must not survive a config generation change"
        );
    }

    // Issue #135: unknown measured memory never green-lights a new load —
    // admission fails closed with an observable reason; an already-loaded
    // host is exempt and a measured host still fits.
    #[test]
    fn vitals_unknown_memory_admission_fails_closed() {
        let unmeasured = NodeVitals {
            host: "h".into(),
            mem_total_gb: Some(64.0),
            ..Default::default()
        };
        let map = HashMap::from([("h".to_string(), unmeasured)]);
        let (fits, _, reason) = host_memory_assessment("h", 8.0, Some(false), &map, 85.0);
        assert!(!fits, "unknown memory must not admit a new load");
        assert!(reason.is_some(), "the exclusion must be observable");

        let (fits_loaded, _, _) = host_memory_assessment("h", 8.0, Some(true), &map, 85.0);
        assert!(fits_loaded, "an already-loaded host is not a new admission");

        let measured = NodeVitals {
            host: "h".into(),
            mem_used_gb: Some(10.0),
            mem_total_gb: Some(64.0),
            ..Default::default()
        };
        let map = HashMap::from([("h".to_string(), measured)]);
        let (fits, _, _) = host_memory_assessment("h", 8.0, Some(false), &map, 85.0);
        assert!(fits, "measured roomy host must still admit");
    }
}

#[cfg(test)]
mod iss133_tests {
    use super::*;
    use axum::extract::Path;
    use axum::routing::any;
    use axum::Router;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    fn gib(n: u64) -> u64 {
        n * 1024u64.pow(3)
    }

    /// Stateful oMLX-shaped engine fixture: models with load/unload endpoints
    /// that track how many models are loaded simultaneously.
    #[derive(Clone)]
    struct EngineState {
        /// Listing in fixed order: (id, loaded, size_bytes).
        models: Arc<std::sync::Mutex<Vec<(String, bool, u64)>>>,
        /// Transient unload failures: this many unload calls 500 before
        /// succeeding.
        fail_unloads_remaining: Arc<AtomicU64>,
        /// Every unload call fails with 500.
        fail_unloads_m0: Arc<AtomicBool>,
        /// Unload acknowledges (200) but the model stays loaded.
        ignore_unloads_m0: Arc<AtomicBool>,
        unload_calls_m0: Arc<AtomicU64>,
        current_loaded: Arc<AtomicU64>,
        peak_loaded: Arc<AtomicU64>,
    }

    impl EngineState {
        fn new(initial: Vec<(&str, bool, u64)>) -> Self {
            let models: Vec<(String, bool, u64)> = initial
                .into_iter()
                .map(|(id, loaded, size)| (id.to_string(), loaded, size))
                .collect();
            let current = models.iter().filter(|(_, l, _)| *l).count() as u64;
            Self {
                models: Arc::new(std::sync::Mutex::new(models)),
                fail_unloads_remaining: Arc::new(AtomicU64::new(0)),
                fail_unloads_m0: Arc::new(AtomicBool::new(false)),
                ignore_unloads_m0: Arc::new(AtomicBool::new(false)),
                unload_calls_m0: Arc::new(AtomicU64::new(0)),
                current_loaded: Arc::new(AtomicU64::new(current)),
                peak_loaded: Arc::new(AtomicU64::new(current)),
            }
        }

        fn used_bytes(&self) -> u64 {
            self.models
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, loaded, _)| *loaded)
                .map(|(_, _, size)| *size)
                .sum()
        }
    }

    fn engine_router(st: EngineState, soft_ceiling: u64) -> Router {
        let listing_st = st.clone();
        let activity_st = st.clone();
        let load_st = st.clone();
        let unload_st = st.clone();
        Router::new()
            .route(
                "/admin/api/models",
                any(move || {
                    let st = listing_st.clone();
                    async move {
                        let list: Vec<Value> = st
                            .models
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|(id, loaded, size)| {
                                json!({"id": id, "loaded": loaded, "actual_size": size})
                            })
                            .collect();
                        axum::Json(json!({"models": list}))
                    }
                }),
            )
            .route(
                "/admin/api/activity",
                any(move || {
                    let st = activity_st.clone();
                    async move {
                        axum::Json(json!({"active_models": {
                            "model_memory_used": st.used_bytes(),
                            "model_memory_max": soft_ceiling,
                            "memory_pressure": {"soft_bytes": soft_ceiling},
                            "total_active_requests": 0,
                            "models": []
                        }}))
                    }
                }),
            )
            .route(
                "/admin/api/models/{id}/load",
                any(move |Path(id): Path<String>| {
                    let st = load_st.clone();
                    async move {
                        let mut models = st.models.lock().unwrap();
                        if let Some(entry) = models.iter_mut().find(|(m, _, _)| *m == id) {
                            if !entry.1 {
                                entry.1 = true;
                                let now =
                                    st.current_loaded.fetch_add(1, Ordering::SeqCst) + 1;
                                st.peak_loaded.fetch_max(now, Ordering::SeqCst);
                            }
                        }
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"status": "loading"})),
                        )
                    }
                }),
            )
            .route(
                "/admin/api/models/{id}/unload",
                any(move |Path(id): Path<String>| {
                    let st = unload_st.clone();
                    async move {
                        if id == "m0" {
                            st.unload_calls_m0.fetch_add(1, Ordering::SeqCst);
                            if st.fail_unloads_m0.load(Ordering::SeqCst) {
                                return (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    axum::Json(json!({"error": "unload refused"})),
                                );
                            }
                            let remaining =
                                st.fail_unloads_remaining.load(Ordering::SeqCst);
                            if remaining > 0 {
                                st.fail_unloads_remaining
                                    .store(remaining - 1, Ordering::SeqCst);
                                return (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    axum::Json(json!({"error": "transient unload failure"})),
                                );
                            }
                            if st.ignore_unloads_m0.load(Ordering::SeqCst) {
                                // Engine acknowledges the unload but keeps
                                // the model resident.
                                return (
                                    axum::http::StatusCode::OK,
                                    axum::Json(json!({"status": "ok"})),
                                );
                            }
                        }
                        let mut models = st.models.lock().unwrap();
                        if let Some(entry) = models.iter_mut().find(|(m, _, _)| *m == id) {
                            if entry.1 {
                                entry.1 = false;
                                st.current_loaded.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"status": "ok"})),
                        )
                    }
                }),
            )
    }

    async fn start_mock(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(l, app).await.unwrap();
        });
        format!("http://127.0.0.1:{port}")
    }

    fn placement(base: &str, model_id: &str) -> Value {
        json!({
            "host": "fixture",
            "backend": "omlx",
            "model_id": model_id,
            "control_url": base,
        })
    }

    // Issue #133: two concurrent ensures for different models on one host
    // serialize: both succeed in sequence and the models are never loaded
    // simultaneously (the mutual-eviction/swap-storm race).
    #[tokio::test]
    async fn concurrent_ensures_on_one_host_serialize_without_mutual_eviction() {
        // 100 GiB ceiling; m1 and m2 are 60 GiB each — both can never fit.
        let st = EngineState::new(vec![("m1", false, gib(60)), ("m2", false, gib(60))]);
        let base = start_mock(engine_router(st.clone(), gib(100))).await;
        let ctl = Controller::new(json!({}));
        let p1 = placement(&base, "m1");
        let p2 = placement(&base, "m2");
        let (r1, r2) = tokio::join!(
            ctl.ensure_managed_load(&p1, "m1", 10_000, 0.5),
            ctl.ensure_managed_load(&p2, "m2", 10_000, 0.5),
        );
        assert_eq!(r1.0, 200, "first ensure must load: {:?}", r1.1);
        assert_eq!(
            r2.0, 200,
            "second ensure must load after re-snapshotting and evicting the first: {:?}",
            r2.1
        );
        assert_eq!(
            st.peak_loaded.load(Ordering::SeqCst),
            1,
            "two models must never have been loaded on the host at once"
        );
        let loaded: Vec<String> = {
            let models = st.models.lock().unwrap();
            models
                .iter()
                .filter(|(_, l, _)| *l)
                .map(|(id, _, _)| id.clone())
                .collect()
        };
        assert_eq!(loaded.len(), 1, "exactly one model resident at the end: {loaded:?}");
    }

    // Issue #133: a failing unload is retried once. A transient failure
    // succeeds on retry and the eviction counts; a persistent failure is
    // reported and the load is refused instead of silently assuming memory
    // was freed.
    #[tokio::test]
    async fn failed_unload_is_retried_then_reported() {
        // Transient: the first unload attempt fails, the retry succeeds.
        let st = EngineState::new(vec![("m0", true, gib(60)), ("m1", false, gib(60))]);
        st.fail_unloads_remaining.store(1, Ordering::SeqCst);
        let base = start_mock(engine_router(st.clone(), gib(100))).await;
        let ctl = Controller::new(json!({}));
        let (status, body) = ctl
            .ensure_managed_load(&placement(&base, "m1"), "m1", 10_000, 0.5)
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["evicted"], json!(["m0"]), "{body}");
        assert_eq!(body["unload_failures"], json!([]), "{body}");
        assert_eq!(
            st.unload_calls_m0.load(Ordering::SeqCst),
            2,
            "a failed unload must be retried once"
        );

        // Persistent: every unload attempt fails. The load must be refused
        // (409) with the failure reported, and nothing loaded.
        let st2 = EngineState::new(vec![("m0", true, gib(60)), ("m1", false, gib(60))]);
        st2.fail_unloads_m0.store(true, Ordering::SeqCst);
        let base2 = start_mock(engine_router(st2.clone(), gib(100))).await;
        let ctl2 = Controller::new(json!({}));
        let (status, body) = ctl2
            .ensure_managed_load(&placement(&base2, "m1"), "m1", 10_000, 0.5)
            .await;
        assert_eq!(status, 409, "must not load on top of un-freed memory: {body}");
        assert_eq!(body["unload_failures"], json!(["m0"]), "{body}");
        assert_eq!(body["evicted"], json!([]), "{body}");
        assert_eq!(st2.unload_calls_m0.load(Ordering::SeqCst), 2, "must retry before giving up");
        assert!(
            !st2
                .models
                .lock()
                .unwrap()
                .iter()
                .any(|(id, l, _)| id == "m1" && *l),
            "m1 must not have been loaded"
        );
    }

    // Issue #133: an unload the engine acknowledges (200) but does not
    // honor must be caught by the post-eviction re-read — the caller must
    // not assume the memory was freed.
    #[tokio::test]
    async fn acknowledged_but_ignored_unload_is_detected() {
        let st = EngineState::new(vec![("m0", true, gib(60)), ("m1", false, gib(60))]);
        st.ignore_unloads_m0.store(true, Ordering::SeqCst);
        let base = start_mock(engine_router(st.clone(), gib(100))).await;
        let ctl = Controller::new(json!({}));
        let (status, body) = ctl
            .ensure_managed_load(&placement(&base, "m1"), "m1", 10_000, 0.5)
            .await;
        assert_eq!(status, 409, "must refuse to load: {body}");
        assert_eq!(body["unload_failures"], json!(["m0"]), "{body}");
        assert_eq!(body["evicted"], json!([]), "{body}");
    }
}

#[cfg(test)]
mod reap_ttl_tests {
    use crate::controller::runtime::{
        parse_ttl_seconds, DEFAULT_LEASE_TTL_S, DEFAULT_SESSION_TTL_S, LEASE_TTL_FLOOR_S,
        SESSION_TTL_FLOOR_S,
    };
    use serde_json::{json, Value};
    use std::time::Duration;

    /// Issue #134: TTL config parsing defaults, floors and fallbacks.
    #[test]
    fn ttl_config_defaults_and_floors() {
        assert_eq!(
            parse_ttl_seconds(None, DEFAULT_LEASE_TTL_S, LEASE_TTL_FLOOR_S),
            Duration::from_secs(900)
        );
        assert_eq!(
            parse_ttl_seconds(Some(&json!(120.0)), DEFAULT_LEASE_TTL_S, LEASE_TTL_FLOOR_S),
            Duration::from_secs(120)
        );
        // A misconfigured TTL below the floor must not permit reaping
        // healthy in-flight work.
        assert_eq!(
            parse_ttl_seconds(Some(&json!(5.0)), DEFAULT_LEASE_TTL_S, LEASE_TTL_FLOOR_S),
            Duration::from_secs(60)
        );
        // Non-numeric, negative and NaN values fall back or clamp.
        assert_eq!(
            parse_ttl_seconds(Some(&json!("soon")), DEFAULT_SESSION_TTL_S, SESSION_TTL_FLOOR_S),
            Duration::from_secs(1800)
        );
        assert_eq!(
            parse_ttl_seconds(Some(&json!(-5.0)), DEFAULT_SESSION_TTL_S, SESSION_TTL_FLOOR_S),
            Duration::from_secs(300)
        );
        assert_eq!(
            parse_ttl_seconds(Some(&Value::Null), DEFAULT_LEASE_TTL_S, LEASE_TTL_FLOOR_S),
            Duration::from_secs(900)
        );
    }
}

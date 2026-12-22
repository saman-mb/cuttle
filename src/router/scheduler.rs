use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use crate::controller::runtime::{
    now_ts, DEFAULT_SESSION_TTL_S, HEALTH_UP_WINDOW_S, LEASE_TTL_FLOOR_S, SESSION_TTL_FLOOR_S,
};

const DEFAULT_EXPECTED_OUT_TOKENS: f64 = 1200.0;
const COLD_LOAD_PENALTY_MS: f64 = 25_000.0;
const QUEUE_SLOT_PENALTY_MS: f64 = 35_000.0;
const STRESSED_PENALTY_MS: f64 = 60_000.0;
const LIVE_SESSION_WINDOW: Duration = Duration::from_secs(90);
const SESSION_KV_CAP: usize = 512;

/// Issue #134: the stale reaper piggybacks on the router's periodic
/// controller-refresh loop, throttled to at most one sweep per interval.
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// Issue #129: admit-never-serve circuit breaker defaults. When a placement
/// holds admitted leases with zero served progress for `breaker_idle_timeout`,
/// the breaker opens, withdraws those leases, and excludes the placement until
/// `breaker_cooldown` elapses, after which one half-open probe is permitted.
const DEFAULT_BREAKER_IDLE_MS: u64 = 60_000;
const DEFAULT_BREAKER_COOLDOWN_MS: u64 = 60_000;
const HALF_OPEN_PENALTY_MS: f64 = 500.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

impl BreakerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PlacementBreaker {
    admitted_without_progress: u64,
    tokens_served: u64,
    zero_progress_since: Option<Instant>,
    opened_at: Option<Instant>,
    half_open_in_flight: bool,
}

fn default_true() -> bool {
    true
}

fn default_decay(backend: &str) -> f64 {
    match backend {
        "omlx" => 0.50,
        "mtplx" => 0.35,
        "llama_swap" | "llama_cpp" => 0.40,
        _ => 0.45,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Priority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
}

impl Priority {
    pub fn from_header(val: Option<&str>) -> Self {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("high") => Self::High,
            Some("low") => Self::Low,
            _ => Self::Normal,
        }
    }
}

fn default_prefill_tps(backend: &str) -> f64 {
    match backend {
        "omlx" => 2500.0,
        "mtplx" => 2000.0,
        "lmstudio" => 1200.0,
        "llama_swap" | "llama_cpp" => 1000.0,
        _ => 1000.0,
    }
}

fn default_decode_tps(backend: &str) -> f64 {
    match backend {
        "omlx" => 85.0,
        "mtplx" => 65.0,
        "llama_swap" | "llama_cpp" => 45.0,
        "lmstudio" => 40.0,
        _ => 40.0,
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PlacementSpec {
    pub model: String,
    pub host: String,
    pub backend: String,
    pub model_id: String,
    pub max_parallel: u64,
    pub context: u64,
    pub memory_gb: f64,
    pub family: String,
    #[serde(default)]
    pub gateway_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub exclusive_group: Option<String>,
    #[serde(default = "default_true")]
    pub supports_vision: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PoolSpec {
    #[serde(default)]
    pub limits: HashMap<String, u64>,
    #[serde(default)]
    pub hosts: HashMap<String, Vec<String>>,
    pub name: String,
    pub models: Vec<String>,
    #[serde(default)]
    pub thinking_budget: Option<u64>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

impl PoolSpec {
    fn host_limit(&self, host: &str) -> u64 {
        self.limits.get(host).copied().unwrap_or(u64::MAX)
    }

    fn accepts(&self, p: &PlacementSpec) -> bool {
        self.models.contains(&p.model) && self.hosts.get(&p.model).is_none_or(|hosts| hosts.contains(&p.host))
    }
}

pub type PlacementKey = (String, String, String);

#[derive(Debug, Clone, Default)]
pub struct BackendLiveState {
    pub loaded_models: HashSet<String>,
    pub slot_context: HashMap<String, u64>,
    pub healthy: bool,
    pub pressure_stressed: bool,
    pub prefill_tps_by_model: HashMap<String, f64>,
}

#[derive(Debug, Clone)]
pub struct SessionKv {
    pub key: PlacementKey,
    pub kv_tokens: u64,
    pub last_seen: Instant,
    pub last_migrated_at: Option<Instant>,
}

#[derive(Debug, Clone, Default)]
pub struct ScheduleRequest {
    pub pool: String,
    pub explicit_model: Option<String>,
    /// A hard placement constraint for host verification, including retries.
    pub required_host: Option<String>,
    /// A cold load requires approval of this exact model, host and backend.
    pub approved: Option<PlacementKey>,
    /// A warm preview cannot authorize a new cold load while waiting for capacity.
    pub warm_only: bool,
    pub session_key: Option<String>,
    pub need_tokens: u64,
    pub exclude_families: Vec<String>,
    pub requires_vision: bool,
    pub has_tools: bool,
    pub priority: Priority,
}

#[derive(Debug, Clone, Serialize)]
pub struct LeaseDecision {
    pub lease_id: u64,
    pub pool: String,
    pub model: String,
    pub model_id: String,
    pub host: String,
    pub backend: String,
    pub gateway_url: String,
    pub api_key: String,
    pub loaded: bool,
    pub etc_ms: u64,
    pub active_before: u64,
    pub kv_hit: bool,
    pub migrated_from: Option<String>,
    pub queued_ms: u64,
    pub thinking_budget: Option<u64>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TelemetrySnapshot {
    pub measured_tps: HashMap<(String, String), f64>,
    pub measured_tps_by_k: HashMap<(String, String, u64), f64>,
    pub measured_prefill_tps: HashMap<(String, String), f64>,
    pub avg_out_tokens: HashMap<(String, String), f64>,
    pub wedged: HashSet<(String, String)>,
    pub observed_duty_cycle: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    NoEligiblePlacement,
    QueueTimeout,
}

#[derive(Debug, Clone)]
struct ActiveLease {
    key: PlacementKey,
    /// Issue #126: when the lease was granted, so the TTL safety net can
    /// force-release a lease whose forward wedged without dropping its guard.
    acquired_at: Instant,
    session_key: Option<String>,
    kv_tokens: u64,
}

/// Issue #126: default lease TTL when the config neither sets `lease_ttl_ms`
/// nor a derivable request budget. Comfortably above the 300s default
/// request timeout so healthy long generations are never reaped.
#[cfg(test)]
const LEASE_TTL_DEFAULT: Duration = Duration::from_secs(900);

#[derive(Debug, Clone)]
struct QueuedWaiter {
    id: u64,
    request: ScheduleRequest,
    wedged: HashSet<(String, String)>,
    session_kv_key: Option<PlacementKey>,
    enqueued_at: Instant,
    woken: Arc<Notify>,
}

struct WaiterGuard<'a> {
    scheduler: &'a ClusterScheduler,
    id: u64,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.scheduler.inner.lock().unwrap();
        st.waiters.retain(|w| w.id != self.id);
        // The cancelled future may already hold the notification for a free slot.
        ClusterScheduler::wake_next_waiter_locked(&mut st, None);
    }
}

struct SchedulerState {
    // Profiles conservatively budget one model per engine unless actual
    // residency proves a concurrent request needs no swap.
    profiled: bool,
    placements: Vec<PlacementSpec>,
    pools: HashMap<String, PoolSpec>,
    backends: HashMap<(String, String), BackendLiveState>,
    last_refresh: Option<Instant>,
    active_leases: HashMap<u64, ActiveLease>,
    // Issue #137: lifetime lease counters (counters only, no behavior
    // change) so tests and telemetry can prove that guard-refused requests
    // cause zero acquire/release churn.
    leases_acquired: u64,
    leases_released: u64,
    session_kv: HashMap<String, SessionKv>,
    next_lease_id: u64,
    next_waiter_id: u64,
    waiters: VecDeque<QueuedWaiter>,
    queued_total: u64,
    queue_wait_ms: VecDeque<u64>,
    migration_hysteresis: f64,
    migration_cooldown_s: u64,
    migration_horizon_turns: u64,
    /// Issue #126: leases older than this are force-released (see
    /// `reap_stale_locked`). Zero means "reap anything" — useful for tests.
    lease_ttl: Duration,
    session_ttl: Duration,
    last_sweep: Option<Instant>,
    /// Issue #129: per-placement admit-never-serve circuit breakers.
    breakers: HashMap<PlacementKey, PlacementBreaker>,
    breaker_idle_timeout: Duration,
    breaker_cooldown: Duration,
}

impl Default for SchedulerState {
    fn default() -> Self {
        Self {
            profiled: false,
            placements: Vec::new(),
            pools: HashMap::new(),
            backends: HashMap::new(),
            last_refresh: None,
            active_leases: HashMap::new(),
            session_kv: HashMap::new(),
            next_lease_id: 0,
            next_waiter_id: 0,
            waiters: VecDeque::new(),
            queued_total: 0,
            queue_wait_ms: VecDeque::new(),
            migration_hysteresis: 0.0,
            migration_cooldown_s: 0,
            migration_horizon_turns: 0,
            lease_ttl: Duration::from_secs_f64(crate::controller::runtime::DEFAULT_LEASE_TTL_S),
            session_ttl: Duration::from_secs_f64(crate::controller::runtime::DEFAULT_SESSION_TTL_S),
            last_sweep: None,
            leases_acquired: 0,
            leases_released: 0,
            breakers: HashMap::new(),
            breaker_idle_timeout: Duration::from_millis(DEFAULT_BREAKER_IDLE_MS),
            breaker_cooldown: Duration::from_millis(DEFAULT_BREAKER_COOLDOWN_MS),
        }
    }
}

struct PlacementSlots {
    active: u64,
    limit: u64,
    free: u64,
    healthy: bool,
    blocked: bool,
    breaker: BreakerState,
}

impl SchedulerState {
    fn host_active(&self, host: &str) -> u64 {
        self.active_leases
            .values()
            .filter(|l| l.key.1 == host)
            .count() as u64
    }

    fn budget_group<'a>(&self, p: &'a PlacementSpec) -> Option<&'a str> {
        p.exclusive_group.as_deref().or(self.profiled.then_some("mode-engine"))
    }

    /// Physical limits stay on the placement. All pools share live leases,
    /// but each request applies its own profile's aggregate host ceiling.
    fn slots(
        &self,
        p: &PlacementSpec,
        pool: Option<&PoolSpec>,
        snap: &TelemetrySnapshot,
    ) -> PlacementSlots {
        let key = (p.model.clone(), p.host.clone(), p.backend.clone());
        let active = self.active_leases.values().filter(|l| l.key == key).count() as u64;
        let backend = self.backends.get(&(p.host.clone(), p.backend.clone()));
        // Explicit groups are hard constraints, even for a backend that
        // reports both models loaded. Never cold-load over another model.
        let blocked = self.budget_group(p).is_some()
            && self.active_leases.values().any(|l| {
                l.key.1 == p.host
                    && l.key.2 == p.backend
                    && l.key.0 != p.model
                    && self.placements.iter().any(|other| {
                        other.host == p.host
                            && other.backend == p.backend
                            && other.model == l.key.0
                            && other.exclusive_group == p.exclusive_group
                            && (p.exclusive_group.is_some()
                                || !p.loaded_on(backend)
                                || !other.loaded_on(backend))
                    })
            });
        let breaker = ClusterScheduler::breaker_state(self, &key);
        let healthy = self.healthy(self.backends.get(&(p.host.clone(), p.backend.clone())))
            && !snap.wedged.contains(&(p.model.clone(), p.host.clone()))
            && breaker != BreakerState::Open;
        let host_limit = pool.map_or(u64::MAX, |pool| pool.host_limit(&p.host));
        let mut limit = p.max_parallel.max(1).min(host_limit);
        if breaker == BreakerState::HalfOpen {
            limit = limit.min(1);
        }
        let free = if healthy && !blocked {
            limit
                .saturating_sub(active)
                .min(host_limit.saturating_sub(self.host_active(&p.host)))
        } else {
            0
        };
        PlacementSlots {
            active,
            limit,
            free,
            healthy,
            blocked,
            breaker,
        }
    }

    // A full /state snapshot is authoritative. Before the first one, allow
    // cold placement through /ensure, but never assume a model is loaded.
    fn healthy(&self, backend: Option<&BackendLiveState>) -> bool {
        match self.last_refresh {
            Some(at) => {
                at.elapsed().as_secs_f64() < HEALTH_UP_WINDOW_S
                    && backend.is_some_and(|b| b.healthy)
            }
            None => backend.is_none_or(|b| b.healthy),
        }
    }
}

impl PlacementSpec {
    fn context_on(&self, backend: Option<&BackendLiveState>) -> u64 {
        let observed = backend.and_then(|b| {
            b.slot_context.get(&self.model_id).or_else(|| b.slot_context.get(&self.model))
        });
        match observed {
            Some(&limit) if self.context == 0 => limit,
            Some(&limit) => limit.min(self.context),
            None => self.context,
        }
    }

    fn loaded_on(&self, backend: Option<&BackendLiveState>) -> bool {
        backend.is_some_and(|b| {
            b.loaded_models.contains(&self.model_id) || b.loaded_models.contains(&self.model)
        })
    }
}

pub struct LeaseGuard {
    scheduler: Arc<ClusterScheduler>,
    lease_id: u64,
    session_key: Option<String>,
    placement: PlacementKey,
    kv_tokens: u64,
}

impl LeaseGuard {
    pub fn placement_key(&self) -> PlacementKey {
        self.placement.clone()
    }

    pub fn scheduler_arc(&self) -> Arc<ClusterScheduler> {
        Arc::clone(&self.scheduler)
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.scheduler.release_lease(
            self.lease_id,
            self.session_key.as_deref(),
            &self.placement,
            self.kv_tokens,
        );
    }
}

pub struct ClusterScheduler {
    inner: Mutex<SchedulerState>,
}

impl ClusterScheduler {
    pub fn from_router_config(cfg_json: &Value) -> Self {
        let mut st = SchedulerState::default();
        Self::apply_config_to_state(&mut st, cfg_json);
        Self {
            inner: Mutex::new(st),
        }
    }

    pub fn reload(&self, cfg_json: &Value) {
        let mut st = self.inner.lock().unwrap();
        // An edited backend may now point at a different server.
        for backend in st.backends.values_mut() {
            backend.slot_context.clear();
        }
        Self::apply_config_to_state(&mut st, cfg_json);
    }

    fn apply_config_to_state(st: &mut SchedulerState, cfg_json: &Value) {
        let mut placements = Vec::new();
        if let Some(arr) = cfg_json.get("placements").and_then(|v| v.as_array()) {
            for item in arr {
                if let Ok(p) = serde_json::from_value::<PlacementSpec>(item.clone()) {
                    placements.push(p);
                }
            }
        }
        let mut pools = HashMap::new();
        if let Some(obj) = cfg_json.get("pools").and_then(|v| v.as_object()) {
            for (name, val) in obj {
                let models: Vec<String> = val
                    .get("models")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(ToString::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let thinking_budget = val.get("thinking_budget").and_then(|v| v.as_u64());
                let reasoning_effort = val
                    .get("reasoning_effort")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                if !models.is_empty() {
                    pools.insert(
                        name.clone(),
                        PoolSpec {
                            limits: serde_json::from_value(val["limits"].clone()).unwrap_or_default(),
                            hosts: serde_json::from_value(val["hosts"].clone()).unwrap_or_default(),
                            name: name.clone(),
                            models,
                            thinking_budget,
                            reasoning_effort,
                        },
                    );
                }
            }
        }
        st.profiled = matches!(cfg_json["active_mode"].as_str(), Some("speed" | "intelligence" | "auto"));
        st.placements = placements;
        st.pools = pools;
        st.migration_hysteresis = cfg_json
            .get("migration_hysteresis")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.85)
            .clamp(0.1, 1.0);
        st.migration_cooldown_s = cfg_json
            .get("migration_cooldown_s")
            .and_then(|v| v.as_u64())
            .unwrap_or(60);
        st.migration_horizon_turns = cfg_json
            .get("migration_horizon_turns")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .max(1);
        // Issue #126: lease TTL safety net. Explicit `lease_ttl_ms` wins;
        // otherwise derive from the overall forward budget so a lease can
        // only outlive three full request timeouts.
        st.lease_ttl = Duration::from_millis(
            cfg_json
                .get("lease_ttl_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or_else(|| {
                    cfg_json
                        .get("upstream_request_timeout_ms")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(300_000)
                        .saturating_mul(3)
                }),
        )
        .max(Duration::from_secs_f64(LEASE_TTL_FLOOR_S));
        // Issue #134: session-record TTL for the same sweep. Explicit
        // `session_ttl_ms` wins; floored so a misconfigured value can never
        // prune fresh session state.
        st.session_ttl = Duration::from_millis(
            cfg_json
                .get("session_ttl_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or((DEFAULT_SESSION_TTL_S * 1000.0) as u64),
        )
        .max(Duration::from_secs_f64(SESSION_TTL_FLOOR_S));
        // Issue #129: admit-never-serve circuit breaker windows.
        st.breaker_idle_timeout = Duration::from_millis(
            cfg_json
                .get("breaker_idle_timeout_ms")
                .and_then(Value::as_u64)
                .or_else(|| cfg_json.get("upstream_idle_timeout_ms").and_then(Value::as_u64))
                .unwrap_or(DEFAULT_BREAKER_IDLE_MS)
                .max(1),
        );
        st.breaker_cooldown = Duration::from_millis(
            cfg_json
                .get("breaker_cooldown_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_BREAKER_COOLDOWN_MS)
                .max(1),
        );
    }

    pub fn update_cluster_state(&self, state_json: &Value) {
        let Some(backends_obj) = state_json.get("backends").and_then(|v| v.as_object()) else {
            return;
        };
        let mut next_backends = HashMap::new();
        let now = now_ts();
        for (_bk_key, bv) in backends_obj {
            let host = bv.get("host").and_then(|v| v.as_str()).unwrap_or("");
            let backend = bv.get("backend").and_then(|v| v.as_str()).unwrap_or("");
            if host.is_empty() || backend.is_empty() {
                continue;
            }
            let healthy = bv.get("error").is_none_or(|e| e.is_null())
                && !bv.get("models").is_some_and(Value::is_null)
                && bv
                    .get("probed_at")
                    .and_then(Value::as_f64)
                    .is_none_or(|ts| now - ts < HEALTH_UP_WINDOW_S)
                && state_json["nodes"][host]["health"] != "down";
            let pressure_stressed = bv
                .get("pressure")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p != "ok");
            let mut loaded_models = HashSet::new();
            let mut slot_context = HashMap::new();
            if let Some(models) = bv.get("models").and_then(|v| v.as_array()) {
                for m in models {
                    if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                        let is_loaded = m.get("loaded").and_then(|v| v.as_bool()).unwrap_or(true);
                        if is_loaded {
                            loaded_models.insert(id.to_string());
                            if let Some(limit) = m["slot_context"].as_u64().filter(|&n| n > 0) {
                                slot_context.insert(id.to_string(), limit);
                            }
                        }
                    }
                }
            }
            let mut prefill_tps_by_model = HashMap::new();
            if let Some(usage) = bv.get("usage_by_model").and_then(|v| v.as_object()) {
                for (mid, mv) in usage {
                    if let Some(ptps) = mv.get("prefill_tps").and_then(|v| v.as_f64()) {
                        if ptps > 0.0 {
                            prefill_tps_by_model.insert(mid.clone(), ptps);
                        }
                    }
                }
            }
            next_backends.insert(
                (host.to_string(), backend.to_string()),
                BackendLiveState {
                    loaded_models,
                    slot_context,
                    healthy,
                    pressure_stressed,
                    prefill_tps_by_model,
                },
            );
        }
        let mut st = self.inner.lock().unwrap();
        // An idle unload or a missing slot probe is not evidence of a larger
        // window. Carry forward only configured model IDs on that same engine.
        for p in &st.placements {
            let key = (p.host.clone(), p.backend.clone());
            if let (Some(prev), Some(next)) = (st.backends.get(&key), next_backends.get_mut(&key)) {
                if let Some(&limit) = prev.slot_context.get(&p.model_id) {
                    next.slot_context.entry(p.model_id.clone()).or_insert(limit);
                }
            }
        }
        // A returning worker creates slots even if no active lease ends.
        let changed = st.placements.iter().any(|p| {
            let key = (p.host.clone(), p.backend.clone());
            st.healthy(st.backends.get(&key)) != next_backends.get(&key).is_some_and(|b| b.healthy)
                || p.loaded_on(st.backends.get(&key)) != p.loaded_on(next_backends.get(&key))
                || p.context_on(st.backends.get(&key)) != p.context_on(next_backends.get(&key))
        });
        st.backends = next_backends;
        st.last_refresh = Some(Instant::now());
        // Issue #126: periodic sweep — controller refreshes arrive on a
        // timer, so wedged leases are reclaimed even without new traffic.
        Self::reap_stale_locked(&mut st);
        if changed {
            for waiter in &st.waiters {
                waiter.woken.notify_one();
            }
        }
    }

    /// Issue #134: run a stale-reaper sweep now. Also piggybacked on the
    /// router's periodic controller-refresh loop (throttled by `sweep_if_due`).
    pub fn reap_stale(&self) -> (usize, usize) {
        let mut st = self.inner.lock().unwrap();
        st.last_sweep = Some(Instant::now());
        Self::reap_stale_locked(&mut st)
    }

    /// Issue #134: throttled piggyback sweep — at most once per `SWEEP_INTERVAL`,
    /// so a 2s refresh loop pays only a timestamp check between real sweeps.
    fn sweep_if_due(&self) {
        let due = {
            let st = self.inner.lock().unwrap();
            st.last_sweep.is_none_or(|t| t.elapsed() >= SWEEP_INTERVAL)
        };
        if due {
            self.reap_stale();
        }
    }

    pub async fn refresh_from_controller(
        &self,
        client: &reqwest::Client,
        controller_url: &str,
    ) {
        // Issue #134: piggyback the stale reaper on the periodic refresh so
        // pinned leases are reclaimed even while the controller is unreachable.
        self.sweep_if_due();
        let url = format!("{}/state", controller_url.trim_end_matches('/'));
        // /state may wait for both a sleeping engine and remote vitals probes.
        if let Ok(resp) = client
            .get(&url)
            .timeout(Duration::from_secs(12))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(json) = resp.json::<Value>().await {
                    self.update_cluster_state(&json);
                }
            }
        }
    }

    pub fn has_pool(&self, name: &str) -> bool {
        self.inner.lock().unwrap().pools.contains_key(name)
    }

    pub fn has_placements_for(&self, model: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .placements
            .iter()
            .any(|p| p.model == model)
    }

    pub fn queue_stats(&self) -> (usize, u64, f64, f64) {
        let st = self.inner.lock().unwrap();
        let mut samples: Vec<u64> = st.queue_wait_ms.iter().copied().collect();
        samples.sort_unstable();
        let p50 = if samples.is_empty() {
            0.0
        } else {
            samples[samples.len() / 2] as f64
        };
        let p95 = if samples.is_empty() {
            0.0
        } else {
            samples[((samples.len() as f64 * 0.95).floor() as usize).min(samples.len() - 1)] as f64
        };
        (st.waiters.len(), st.queued_total, p50, p95)
    }

    fn release_lease(
        &self,
        lease_id: u64,
        session_key: Option<&str>,
        placement: &PlacementKey,
        kv_tokens: u64,
    ) {
        let mut st = self.inner.lock().unwrap();
        Self::release_locked(&mut st, lease_id, session_key, placement, kv_tokens);
    }

    fn release_locked(
        st: &mut SchedulerState,
        lease_id: u64,
        session_key: Option<&str>,
        placement: &PlacementKey,
        kv_tokens: u64,
    ) {
        let removed = st.active_leases.remove(&lease_id).is_some();
        if removed {
            st.leases_released += 1;
            if let Some(sk) = session_key {
                let prev_migrated = st.session_kv.get(sk).and_then(|kv| kv.last_migrated_at);
                st.session_kv.insert(
                    sk.to_string(),
                    SessionKv {
                        key: placement.clone(),
                        kv_tokens,
                        last_seen: Instant::now(),
                        last_migrated_at: prev_migrated,
                    },
                );
                if st.session_kv.len() > SESSION_KV_CAP {
                    let session_ttl = st.session_ttl;
                    let now = Instant::now();
                    st.session_kv.retain(|_, v| {
                        now.saturating_duration_since(v.last_seen) <= session_ttl
                    });
                    if st.session_kv.len() > SESSION_KV_CAP {
                        if let Some(oldest) = st
                            .session_kv
                            .iter()
                            .min_by_key(|(_, v)| v.last_seen)
                            .map(|(k, _)| k.clone())
                        {
                            st.session_kv.remove(&oldest);
                        }
                    }
                }
            }
            // Wake highest-priority waiter, breaking ties by KV-warm match on the
            // newly freed placement, then FIFO.
            Self::wake_next_waiter_locked(st, Some(placement));
        }
        let still_active = st.active_leases.values().any(|l| &l.key == placement);
        if !still_active {
            if let Some(b) = st.breakers.get_mut(placement) {
                b.half_open_in_flight = false;
                if b.opened_at.is_none() {
                    b.zero_progress_since = None;
                    b.admitted_without_progress = 0;
                }
            }
        }
    }

    fn breaker_state(st: &SchedulerState, key: &PlacementKey) -> BreakerState {
        match st.breakers.get(key).and_then(|b| b.opened_at) {
            None => BreakerState::Closed,
            Some(opened) if opened.elapsed() < st.breaker_cooldown => BreakerState::Open,
            Some(_) => BreakerState::HalfOpen,
        }
    }

    fn evaluate_breakers_locked(st: &mut SchedulerState) {
        let active_keys: HashSet<PlacementKey> =
            st.active_leases.values().map(|l| l.key.clone()).collect();
        let now = Instant::now();
        let idle = st.breaker_idle_timeout;
        let mut tripped = false;
        for (key, b) in &mut st.breakers {
            let stalled = active_keys.contains(key)
                && b.admitted_without_progress > 0
                && b.zero_progress_since
                    .is_some_and(|t| now.saturating_duration_since(t) >= idle);
            if stalled && (b.opened_at.is_none() || b.half_open_in_flight) {
                b.opened_at = Some(now);
                b.half_open_in_flight = false;
                tripped = true;
            }
        }
        if tripped {
            for waiter in &st.waiters {
                waiter.woken.notify_one();
            }
        }
    }

    /// Only a half-open probe can close a tripped breaker. Other live
    /// streams can keep serving while new admissions are blocked.
    pub fn record_placement_progress(&self, key: &PlacementKey, tokens: u64) {
        let mut st = self.inner.lock().unwrap();
        let b = st.breakers.entry(key.clone()).or_default();
        let was_tripped = b.opened_at.is_some();
        b.tokens_served = b.tokens_served.saturating_add(tokens.max(1));
        if was_tripped && !b.half_open_in_flight {
            return;
        }
        b.admitted_without_progress = 0;
        b.zero_progress_since = None;
        b.opened_at = None;
        b.half_open_in_flight = false;
        if was_tripped {
            for w in &st.waiters {
                w.woken.notify_one();
            }
        }
    }

    /// The failing attempt releases its own lease through its guard.
    pub fn record_placement_stall(&self, key: &PlacementKey) {
        let mut st = self.inner.lock().unwrap();
        let b = st.breakers.entry(key.clone()).or_default();
        b.admitted_without_progress = b.admitted_without_progress.max(1);
        b.opened_at = Some(Instant::now());
        b.half_open_in_flight = false;
        for w in &st.waiters {
            w.woken.notify_one();
        }
    }

    fn breaker_snapshot_locked(st: &SchedulerState) -> Vec<Value> {
        let mut entries: Vec<(&PlacementKey, &PlacementBreaker, BreakerState)> = st
            .breakers
            .iter()
            .filter_map(|(key, b)| {
                let state = Self::breaker_state(st, key);
                (state != BreakerState::Closed).then_some((key, b, state))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        entries
            .into_iter()
            .map(|(key, b, state)| {
                let opened_for_s = b
                    .opened_at
                    .map(|t| (t.elapsed().as_secs_f64() * 10.0).round() / 10.0);
                json!({
                    "model": key.0,
                    "host": key.1,
                    "backend": key.2,
                    "state": state.as_str(),
                    "admitted_without_progress": b.admitted_without_progress,
                    "tokens_served": b.tokens_served,
                    "opened_for_s": opened_for_s,
                })
            })
            .collect()
    }

    pub fn breaker_snapshot(&self) -> Vec<Value> {
        let mut st = self.inner.lock().unwrap();
        Self::evaluate_breakers_locked(&mut st);
        Self::breaker_snapshot_locked(&st)
    }

    /// Wake the highest-priority waiter, breaking ties by KV-warm match on a
    /// just-freed placement (when known), then FIFO.
    fn wake_next_waiter_locked(st: &mut SchedulerState, freed: Option<&PlacementKey>) {
        let next = st
            .waiters
            .iter()
            .filter(|w| {
                let snap = TelemetrySnapshot {
                    wedged: w.wedged.clone(),
                    ..Default::default()
                };
                Self::score_candidates(st, &w.request, &snap)
                    .iter()
                    .any(|(_, p, _, k, _)| *k < p.max_parallel)
            })
            .max_by(|a, b| {
                a.request
                    .priority
                    .cmp(&b.request.priority)
                    .then_with(|| {
                        let a_warm = freed.is_some() && a.session_kv_key.as_ref() == freed;
                        let b_warm = freed.is_some() && b.session_kv_key.as_ref() == freed;
                        a_warm.cmp(&b_warm)
                    })
                    .then_with(|| b.enqueued_at.cmp(&a.enqueued_at))
            });
        if let Some(waiter) = next {
            waiter.woken.notify_one();
        }
    }

    /// Issue #126/#134 (merged): release leases held past `lease_ttl` —
    /// a crashed or wedged worker whose `LeaseGuard` never ran — with the
    /// same bookkeeping as a normal drop, and prune session-KV records
    /// whose last sight is past `session_ttl`. Idempotent and cheap: only
    /// expired entries are removed; freed slots immediately re-admit
    /// waiters; healthy leases and fresh records are never touched.
    /// Returns `(leases_reaped, sessions_pruned)`.
    fn reap_stale_locked(st: &mut SchedulerState) -> (usize, usize) {
        let now = Instant::now();
        let lease_ttl = st.lease_ttl;
        let reaped: Vec<u64> = st
            .active_leases
            .iter()
            .filter(|(_, l)| now.saturating_duration_since(l.acquired_at) > lease_ttl)
            .map(|(id, _)| *id)
            .collect();
        let count = reaped.len();
        for id in reaped {
            let Some(l) = st.active_leases.get(&id) else {
                continue;
            };
            let key = l.key.clone();
            let session_key = l.session_key.clone();
            let kv_tokens = l.kv_tokens;
            Self::release_locked(st, id, session_key.as_deref(), &key, kv_tokens);
        }
        let session_ttl = st.session_ttl;
        let before_sessions = st.session_kv.len();
        st.session_kv
            .retain(|_, kv| now.saturating_duration_since(kv.last_seen) <= session_ttl);
        Self::evaluate_breakers_locked(st);
        (count, before_sessions - st.session_kv.len())
    }

    fn score_candidates(
        st: &SchedulerState,
        req: &ScheduleRequest,
        snap: &TelemetrySnapshot,
    ) -> Vec<(u64, PlacementSpec, bool, u64, bool)> {
        let pool_models: Option<&PoolSpec> = if !req.pool.is_empty() {
            let Some(pool) = st.pools.get(&req.pool) else {
                return Vec::new();
            };
            Some(pool)
        } else {
            None
        };

        let session_ttl = st.session_ttl;
        let prev_kv = req.session_key.as_deref().and_then(|sk| {
            st.session_kv
                .get(sk)
                .filter(|kv| kv.last_seen.elapsed() <= session_ttl)
        });

        let mut live_sessions_by_key: HashMap<PlacementKey, u64> = HashMap::new();
        for (sk, kv) in &st.session_kv {
            if kv.last_seen.elapsed() < LIVE_SESSION_WINDOW
                && req.session_key.as_deref() != Some(sk.as_str())
            {
                *live_sessions_by_key.entry(kv.key.clone()).or_insert(0) += 1;
            }
        }

        let h = if req.has_tools {
            st.migration_horizon_turns.max(1) as f64
        } else {
            1.0
        };

        let mut scored = Vec::new();
        for p in &st.placements {
            if req.required_host.as_ref().is_some_and(|host| {
                host != &p.host || p.gateway_url.is_empty() || !crate::render::host_is_local(&p.gateway_url)
            })
                || (pool_models.is_none() && req.explicit_model.is_none())
                || pool_models.is_some_and(|pool| !pool.accepts(p))
                || req
                    .explicit_model
                    .as_ref()
                    .is_some_and(|model| model != &p.model)
            {
                continue;
            }
            let b_state = st.backends.get(&(p.host.clone(), p.backend.clone()));
            let context = p.context_on(b_state);
            if context > 0 && req.need_tokens > context {
                continue;
            }
            if req.requires_vision && !p.supports_vision {
                continue;
            }
            if req
                .exclude_families
                .iter()
                .any(|ex| ex.eq_ignore_ascii_case(&p.family))
            {
                continue;
            }
            let loaded = p.loaded_on(b_state);
            if (req.warm_only && !loaded)
                || req.approved.as_ref().is_some_and(|(model, host, backend)| {
                    model != &p.model || (!loaded && (host != &p.host || backend != &p.backend))
                })
            {
                continue;
            }
            let slots = st.slots(p, pool_models, snap);
            if !slots.healthy
                || slots.blocked
                || (slots.breaker == BreakerState::HalfOpen && slots.active > 0)
            {
                continue;
            }
            let key = (p.model.clone(), p.host.clone(), p.backend.clone());
            let bstate = slots.breaker;
            let t_half_open = if bstate == BreakerState::HalfOpen {
                HALF_OPEN_PENALTY_MS
            } else {
                0.0
            };
            let k = slots.active;
            let m = k + slots.free;

            let t_load = if loaded { 0.0 } else { COLD_LOAD_PENALTY_MS };
            let t_queue = if k < m {
                0.0
            } else {
                ((k - m + 1) as f64) * QUEUE_SLOT_PENALTY_MS
            };
            let t_stress = if b_state.is_some_and(|bs| bs.pressure_stressed) {
                STRESSED_PENALTY_MS
            } else {
                0.0
            };

            let (kv_hit, prev_kv_tokens) = match prev_kv {
                Some(kv) if kv.key == key => (true, kv.kv_tokens),
                _ => (false, 0),
            };

            let prefill_tps = b_state
                .and_then(|bs| bs.prefill_tps_by_model.get(&p.model_id).copied())
                .filter(|v| *v > 0.0)
                .or_else(|| {
                    snap.measured_prefill_tps
                        .get(&(p.model.clone(), p.host.clone()))
                        .copied()
                        .filter(|v| *v > 0.0)
                })
                .unwrap_or_else(|| default_prefill_tps(&p.backend));

            let duty = if snap.observed_duty_cycle > 0.0 {
                snap.observed_duty_cycle.clamp(0.25, 0.90)
            } else {
                0.50
            };
            let parked = if kv_hit {
                0
            } else {
                live_sessions_by_key
                    .get(&key)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(k)
            };
            let eff_k = (k as f64) + (parked as f64) * duty;
            let eff_k_idx = if parked > 0 {
                eff_k.round() as u64
            } else {
                k
            };

            let eff_decode_tps = snap
                .measured_tps_by_k
                .get(&(p.model.clone(), p.host.clone(), eff_k_idx.min(16)))
                .copied()
                .filter(|v| *v > 0.0)
                .unwrap_or_else(|| {
                    let base = snap
                        .measured_tps
                        .get(&(p.model.clone(), p.host.clone()))
                        .copied()
                        .filter(|v| *v > 0.0)
                        .unwrap_or_else(|| default_decode_tps(&p.backend));
                    (base / (1.0 + default_decay(&p.backend) * eff_k)).max(1.0)
                });

            let eff_prefill_tps =
                (prefill_tps / (1.0 + default_decay(&p.backend) * eff_k)).max(50.0);

            let expected_out = {
                let model_samples: Vec<f64> = snap
                    .avg_out_tokens
                    .iter()
                    .filter(|((m, _), _)| m == &p.model)
                    .map(|(_, v)| *v)
                    .collect();
                let raw = if !model_samples.is_empty() {
                    model_samples.iter().sum::<f64>() / model_samples.len() as f64
                } else if !snap.avg_out_tokens.is_empty() {
                    snap.avg_out_tokens.values().sum::<f64>() / snap.avg_out_tokens.len() as f64
                } else {
                    DEFAULT_EXPECTED_OUT_TOKENS
                };
                raw.clamp(512.0, 4096.0)
            };

            let etc_h = if kv_hit {
                let delta_tokens = req.need_tokens.saturating_sub(prev_kv_tokens).max(512);
                let t_turn = ((delta_tokens as f64 / eff_prefill_tps)
                    + (expected_out / eff_decode_tps))
                    * 1000.0;
                t_load + t_queue + t_stress + t_half_open + h * t_turn
            } else {
                let t_cold_first = (req.need_tokens.max(512) as f64 / eff_prefill_tps) * 1000.0;
                let t_inc_rest = (((h - 1.0) * 1024.0) / eff_prefill_tps) * 1000.0;
                let t_dec_all = ((h * expected_out) / eff_decode_tps) * 1000.0;
                t_load + t_queue + t_stress + t_half_open + t_cold_first + t_inc_rest + t_dec_all
            };

            let mut placement = p.clone();
            placement.max_parallel = m;
            scored.push((etc_h.round() as u64, placement, loaded, k, kv_hit));
        }

        // Concurrent cold requests may all have previewed the same slot.
        // Honor the approved placement first. Only a full, still-eligible
        // placement may overflow to an already warm copy of the same model.
        if let Some((_, host, backend)) = &req.approved {
            let exact = |p: &PlacementSpec| p.host == *host && p.backend == *backend;
            if !scored.iter().any(|(_, p, _, k, _)| exact(p) && *k >= p.max_parallel) {
                scored.retain(|(_, p, _, _, _)| exact(p));
            }
        }

        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.host.cmp(&b.1.host))
                .then_with(|| a.1.backend.cmp(&b.1.backend))
                .then_with(|| a.1.model.cmp(&b.1.model))
        });

        // Apply straggler-migration hysteresis & cooldown when prev_kv is still eligible.
        if let Some(kv) = prev_kv {
            if let Some(cur_idx) = scored.iter().position(|(_, p, _, _, _)| {
                (p.model.as_str(), p.host.as_str(), p.backend.as_str())
                    == (kv.key.0.as_str(), kv.key.1.as_str(), kv.key.2.as_str())
            }) {
                let cur_etc = scored[cur_idx].0;
                let cur_k = scored[cur_idx].3;
                let cur_m = scored[cur_idx].1.max_parallel;
                let in_cooldown = kv
                    .last_migrated_at
                    .is_some_and(|t| t.elapsed().as_secs() < st.migration_cooldown_s);
                if cur_idx > 0 && cur_k < cur_m {
                    let best_etc = scored[0].0;
                    let threshold = ((cur_etc as f64) * st.migration_hysteresis).round() as u64;
                    if in_cooldown || best_etc > threshold {
                        let cur_entry = scored.remove(cur_idx);
                        scored.insert(0, cur_entry);
                    }
                }
            }
        }

        scored
    }

    pub(super) fn available_host(
        &self,
        req: &ScheduleRequest,
        snap: &TelemetrySnapshot,
        host: Option<&str>,
    ) -> Option<String> {
        let st = self.inner.lock().unwrap();
        Self::score_candidates(&st, req, snap)
            .into_iter()
            .find(|(_, p, _, k, _)| host.is_none_or(|h| h == p.host) && *k < p.max_parallel)
            .map(|(_, p, _, _, _)| p.host)
    }

    /// Reserve exactly the placement approved by /ensure, subject to the
    /// same health, compatibility and slot checks as the original request.
    pub(super) fn reserve_approved(
        self: &Arc<Self>,
        req: &ScheduleRequest,
        snap: &TelemetrySnapshot,
        host: Option<&str>,
        backend: Option<&str>,
        queued_ms: u64,
    ) -> Option<(LeaseDecision, LeaseGuard)> {
        let mut st = self.inner.lock().unwrap();
        let mut scored = Self::score_candidates(&st, req, snap);
        scored.retain(|(_, p, _, _, _)| {
            host.is_none_or(|h| h == p.host) && backend.is_none_or(|b| b == p.backend)
        });
        self.reserve_locked(&mut st, req, scored, true, queued_ms)
            .ok()
    }

    fn try_acquire_locked(
        self: &Arc<Self>,
        st: &mut SchedulerState,
        req: &ScheduleRequest,
        snap: &TelemetrySnapshot,
        strict_capacity: bool,
        queued_ms: u64,
    ) -> Result<(LeaseDecision, LeaseGuard), bool> {
        // Issue #126: reclaim wedged leases before scoring so a stale guard
        // can never keep a placement at capacity forever.
        Self::reap_stale_locked(st);
        let scored = Self::score_candidates(st, req, snap);
        self.reserve_locked(st, req, scored, strict_capacity, queued_ms)
    }

    fn reserve_locked(
        self: &Arc<Self>,
        st: &mut SchedulerState,
        req: &ScheduleRequest,
        scored: Vec<(u64, PlacementSpec, bool, u64, bool)>,
        strict_capacity: bool,
        queued_ms: u64,
    ) -> Result<(LeaseDecision, LeaseGuard), bool> {
        if scored.is_empty() {
            return Err(false);
        }
        let picked = if strict_capacity {
            scored
                .into_iter()
                .find(|(_, p, _, k, _)| *k < p.max_parallel)
        } else {
            scored.into_iter().next()
        };
        let Some((etc_ms, winner, loaded, active_before, kv_hit)) = picked else {
            return Err(true);
        };

        st.next_lease_id += 1;
        let lease_id = st.next_lease_id;
        let key = (
            winner.model.clone(),
            winner.host.clone(),
            winner.backend.clone(),
        );
        st.active_leases.insert(
            lease_id,
            ActiveLease {
                key: key.clone(),
                acquired_at: Instant::now(),
                session_key: req.session_key.clone(),
                kv_tokens: req.need_tokens,
            },
        );
        let bstate = Self::breaker_state(st, &key);
        let b = st.breakers.entry(key.clone()).or_default();
        b.admitted_without_progress = b.admitted_without_progress.saturating_add(1);
        if b.zero_progress_since.is_none() {
            b.zero_progress_since = Some(Instant::now());
        }
        if bstate == BreakerState::HalfOpen {
            b.half_open_in_flight = true;
        }
        st.leases_acquired += 1;
        let prev_kv = req.session_key.as_deref().and_then(|sk| st.session_kv.get(sk));
        let migrated_from = match prev_kv {
            Some(kv) if kv.key != key => Some(kv.key.1.clone()),
            _ => None,
        };
        let last_migrated_at = if migrated_from.is_some() {
            Some(Instant::now())
        } else {
            prev_kv.and_then(|kv| kv.last_migrated_at)
        };
        if let Some(sk) = req.session_key.as_deref() {
            st.session_kv.insert(
                sk.to_string(),
                SessionKv {
                    key: key.clone(),
                    kv_tokens: req.need_tokens,
                    last_seen: Instant::now(),
                    last_migrated_at,
                },
            );
        }

        let (thinking_budget, reasoning_effort) = st
            .pools
            .get(&req.pool)
            .map(|p| (p.thinking_budget, p.reasoning_effort.clone()))
            .unwrap_or((None, None));

        let decision = LeaseDecision {
            lease_id,
            pool: req.pool.clone(),
            model: winner.model,
            model_id: winner.model_id,
            host: winner.host,
            backend: winner.backend,
            gateway_url: winner.gateway_url,
            api_key: winner.api_key,
            loaded,
            etc_ms,
            active_before,
            kv_hit,
            migrated_from,
            queued_ms,
            thinking_budget,
            reasoning_effort,
        };
        let guard = LeaseGuard {
            scheduler: Arc::clone(self),
            lease_id,
            session_key: req.session_key.clone(),
            placement: key,
            kv_tokens: req.need_tokens,
        };
        Ok((decision, guard))
    }

    pub fn acquire_lease(
        self: &Arc<Self>,
        req: &ScheduleRequest,
        measured_tps: &HashMap<(String, String), f64>,
        wedged: &HashSet<(String, String)>,
    ) -> Option<(LeaseDecision, LeaseGuard)> {
        let snap = TelemetrySnapshot {
            measured_tps: measured_tps.clone(),
            wedged: wedged.clone(),
            ..Default::default()
        };
        let mut st = self.inner.lock().unwrap();
        self.try_acquire_locked(&mut st, req, &snap, true, 0).ok()
    }

    pub async fn acquire_lease_queued(
        self: &Arc<Self>,
        req: &ScheduleRequest,
        snap: &TelemetrySnapshot,
        queue_timeout: Duration,
    ) -> Result<(LeaseDecision, LeaseGuard), AcquireError> {
        let start = Instant::now();
        let notify = {
            let mut st = self.inner.lock().unwrap();
            match self.try_acquire_locked(&mut st, req, snap, true, 0) {
                Ok(res) => return Ok(res),
                Err(false) => return Err(AcquireError::NoEligiblePlacement),
                Err(true) => {
                    st.next_waiter_id += 1;
                    let wid = st.next_waiter_id;
                    let session_kv_key = req
                        .session_key
                        .as_deref()
                        .and_then(|sk| st.session_kv.get(sk))
                        .map(|kv| kv.key.clone());
                    let woken = Arc::new(Notify::new());
                    st.queued_total += 1;
                    st.waiters.push_back(QueuedWaiter {
                        id: wid,
                        request: req.clone(),
                        wedged: snap.wedged.clone(),
                        session_kv_key,
                        enqueued_at: start,
                        woken: Arc::clone(&woken),
                    });
                    (wid, woken)
                }
            }
        };

        let (wid, woken) = notify;
        let _waiter = WaiterGuard {
            scheduler: self,
            id: wid,
        };
        loop {
            let remaining = queue_timeout.saturating_sub(start.elapsed());
            if remaining.is_zero()
                || tokio::time::timeout(remaining, woken.notified())
                    .await
                    .is_err()
            {
                return Err(AcquireError::QueueTimeout);
            }
            let mut st = self.inner.lock().unwrap();
            let waited_ms = start.elapsed().as_millis() as u64;
            match self.try_acquire_locked(&mut st, req, snap, true, waited_ms) {
                Ok(res) => {
                    st.queue_wait_ms.push_back(waited_ms);
                    while st.queue_wait_ms.len() > 100 {
                        st.queue_wait_ms.pop_front();
                    }
                    return Ok(res);
                }
                Err(false) => return Err(AcquireError::NoEligiblePlacement),
                Err(true) => continue,
            }
        }
    }

    pub fn preview_pool(
        &self,
        req: &ScheduleRequest,
        measured_tps: &HashMap<(String, String), f64>,
        wedged: &HashSet<(String, String)>,
    ) -> Option<LeaseDecision> {
        let snap = TelemetrySnapshot {
            measured_tps: measured_tps.clone(),
            wedged: wedged.clone(),
            ..Default::default()
        };
        self.preview_admission(req, &snap)
    }

    /// Issue #137: non-mutating preview of the placement this request would
    /// get, so preflight/exhaustion guards can run BEFORE any lease is
    /// acquired. Never inserts a lease; `lease_id` is 0.
    pub fn preview_admission(
        &self,
        req: &ScheduleRequest,
        snap: &TelemetrySnapshot,
    ) -> Option<LeaseDecision> {
        let st = self.inner.lock().unwrap();
        let scored = Self::score_candidates(&st, req, snap);
        let index = scored
            .iter()
            .position(|(_, p, _, k, _)| *k < p.max_parallel)
            .unwrap_or(0);
        let (etc_ms, winner, loaded, active_before, kv_hit) = scored.into_iter().nth(index)?;
        let (thinking_budget, reasoning_effort) = st
            .pools
            .get(&req.pool)
            .map(|p| (p.thinking_budget, p.reasoning_effort.clone()))
            .unwrap_or((None, None));
        Some(LeaseDecision {
            lease_id: 0,
            pool: req.pool.clone(),
            model: winner.model,
            model_id: winner.model_id,
            host: winner.host,
            backend: winner.backend,
            gateway_url: winner.gateway_url,
            api_key: winner.api_key,
            loaded,
            etc_ms,
            active_before,
            kv_hit,
            migrated_from: None,
            queued_ms: 0,
            thinking_budget,
            reasoning_effort,
        })
    }

    pub fn warm_candidates_for_pool(&self, pool_name: &str) -> Vec<(String, String)> {
        let st = self.inner.lock().unwrap();
        let Some(pool) = st.pools.get(pool_name) else {
            return Vec::new();
        };
        let mut seen_excl: HashSet<(String, String, String)> = HashSet::new();
        let mut out = Vec::new();
        for p in &st.placements {
            if !pool.accepts(p) {
                continue;
            }
            let b_state = st.backends.get(&(p.host.clone(), p.backend.clone()));
            if !st.healthy(b_state) {
                continue;
            }
            if let Some(grp) = st.budget_group(p) {
                if !seen_excl.insert((p.host.clone(), p.backend.clone(), grp.to_string())) {
                    continue;
                }
            }
            out.push((p.model.clone(), p.host.clone()));
        }
        out
    }

    pub fn capacity_snapshot(&self, snap: &TelemetrySnapshot) -> Value {
        let mut st = self.inner.lock().unwrap();
        // Issue #126: report honest counts — wedged leases past the TTL are
        // not real capacity consumers.
        Self::reap_stale_locked(&mut st);
        let mut samples: Vec<u64> = st.queue_wait_ms.iter().copied().collect();
        samples.sort_unstable();
        let q_p50 = if samples.is_empty() {
            0.0
        } else {
            samples[samples.len() / 2] as f64
        };
        let q_p95 = if samples.is_empty() {
            0.0
        } else {
            samples[((samples.len() as f64 * 0.95).floor() as usize).min(samples.len() - 1)] as f64
        };
        let duty = if snap.observed_duty_cycle > 0.0 {
            snap.observed_duty_cycle
        } else {
            0.60
        };

        // A lease can be visible in multiple pools. Count it once per host,
        // including any draining placement removed by a configuration reload.
        let mut host_active = std::collections::BTreeMap::<&str, u64>::new();
        for p in &st.placements {
            host_active.entry(&p.host).or_default();
        }
        for lease in st.active_leases.values() {
            *host_active.entry(&lease.key.1).or_default() += 1;
        }
        let mut pools_out = serde_json::Map::new();
        let mut pool_names: Vec<&String> = st.pools.keys().collect();
        pool_names.sort();
        for name in pool_names {
            let pool = &st.pools[name];
            // A group can run only one of its models. Count the best eligible
            // option once, then apply each host ceiling across engines.
            let mut engines = HashMap::<(&str, &str, Option<&str>, &str), (u64, u64)>::new();
            let mut pool_active: u64 = 0;
            let mut placements_json = Vec::new();
            for p in &st.placements {
                if !pool.accepts(p) {
                    continue;
                }
                let b_state = st.backends.get(&(p.host.clone(), p.backend.clone()));
                let slots = st.slots(p, Some(pool), snap);
                let loaded = slots.healthy && p.loaded_on(b_state);
                pool_active += slots.active;
                if slots.healthy {
                    let group = st.budget_group(p);
                    let model = if group.is_some() { "" } else { &p.model };
                    let engine = engines
                        .entry((&p.host, &p.backend, group, model))
                        .or_default();
                    engine.0 = engine.0.max(slots.limit);
                    engine.1 = engine.1.max(slots.free);
                }
                placements_json.push(json!({
                    "model": p.model,
                    "host": p.host,
                    "backend": p.backend,
                    "loaded": loaded,
                    "healthy": slots.healthy,
                    "circuit_breaker": slots.breaker.as_str(),
                    "active": slots.active,
                    "max_parallel": slots.limit,
                    "physical_max_parallel": p.max_parallel,
                    "context": p.context_on(b_state),
                    "free_slots": slots.free,
                    "exclusive_group": p.exclusive_group,
                    "supports_vision": p.supports_vision,
                    "measured_tps": snap.measured_tps.get(&(p.model.clone(), p.host.clone())).copied(),
                    "prefill_tps": snap.measured_prefill_tps.get(&(p.model.clone(), p.host.clone())).copied(),
                }));
            }
            let mut hosts = HashMap::<&str, (u64, u64)>::new();
            for ((host, _, _, _), (limit, free)) in engines {
                let sum = hosts.entry(host).or_default();
                sum.0 += limit;
                sum.1 += free;
            }
            let (mut hardware_slots, mut free_slots) = (0, 0);
            let mut by_host = serde_json::Map::new();
            for (host, (limit, free)) in hosts {
                let ceiling = pool.host_limit(host);
                let limit = limit.min(ceiling);
                let free = free.min(ceiling.saturating_sub(host_active[host]));
                hardware_slots += limit;
                free_slots += free;
                by_host.insert(host.into(), json!({"hardware_slots": limit, "free_slots": free}));
            }
            let rec_workers = ((hardware_slots as f64) / duty).ceil() as u64;
            // Issue #132: never recommend more workers than physical slots.
            // The duty-cycle correction may inflate the raw count, but extra
            // workers beyond hardware_slots only queue on hosts that cannot
            // run them in parallel.
            let recommended_workers = rec_workers.min(hardware_slots);
            pools_out.insert(
                name.clone(),
                json!({
                    "hardware_slots": hardware_slots,
                    "hosts": by_host,
                    "active_leases": pool_active,
                    "occupied_slots": hardware_slots.saturating_sub(free_slots),
                    "free_slots": free_slots,
                    "queued_requests": st.waiters.iter().filter(|w| &w.request.pool == name).count(),
                    "queue_wait_p50_ms": q_p50,
                    "queue_wait_p95_ms": q_p95,
                    "observed_duty_cycle": (duty * 100.0).round() / 100.0,
                    "recommended_workers": recommended_workers,
                    "placements": placements_json,
                }),
            );
        }

        json!({
            "active_leases": st.active_leases.len(),
            "queued_requests": st.waiters.len(),
            "queued_total": st.queued_total,
            "queue_wait_p50_ms": q_p50,
            "queue_wait_p95_ms": q_p95,
            "observed_duty_cycle": (duty * 100.0).round() / 100.0,
            "circuit_breakers": Self::breaker_snapshot_locked(&st),
            "host_active": host_active,
            "pools": Value::Object(pools_out),
        })
    }

    pub fn debug_snapshot(
        &self,
        measured_tps: &HashMap<(String, String), f64>,
        wedged: &HashSet<(String, String)>,
    ) -> Value {
        let snap = TelemetrySnapshot {
            measured_tps: measured_tps.clone(),
            wedged: wedged.clone(),
            ..Default::default()
        };
        let st = self.inner.lock().unwrap();
        let mut active_by_placement: HashMap<String, u64> = HashMap::new();
        for l in st.active_leases.values() {
            let k = format!("{}/{}:{}", l.key.1, l.key.2, l.key.0);
            *active_by_placement.entry(k).or_insert(0) += 1;
        }
        let mut pools_preview = serde_json::Map::new();
        let mut pool_names: Vec<&String> = st.pools.keys().collect();
        pool_names.sort();
        for name in pool_names {
            let req = ScheduleRequest {
                pool: name.clone(),
                session_key: None,
                need_tokens: 8000,
                exclude_families: Vec::new(),
                ..Default::default()
            };
            let candidates: Vec<Value> = Self::score_candidates(&st, &req, &snap)
                .into_iter()
                .map(|(etc_ms, p, loaded, active, kv_hit)| {
                    json!({
                        "model": p.model,
                        "host": p.host,
                        "backend": p.backend,
                        "etc_ms": etc_ms,
                        "loaded": loaded,
                        "active": active,
                        "max_parallel": p.max_parallel,
                        "kv_hit": kv_hit,
                    })
                })
                .collect();
            pools_preview.insert(
                name.clone(),
                json!({
                    "models": st.pools[name].models,
                    "candidates": candidates,
                }),
            );
        }
        json!({
            "active_leases": st.active_leases.len(),
            "leases_acquired_total": st.leases_acquired,
            "leases_released_total": st.leases_released,
            "queued_requests": st.waiters.len(),
            "active_by_placement": active_by_placement,
            "session_kv_count": st.session_kv.len(),
            "circuit_breakers": Self::breaker_snapshot_locked(&st),
            "pools": Value::Object(pools_preview),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scheduler() -> Arc<ClusterScheduler> {
        let cfg = json!({
            "placements": [
                {
                    "model": "qwen4-35b",
                    "host": "studio",
                    "backend": "omlx",
                    "model_id": "Qwen4-35B-A3B-oQ4e-mtp",
                    "max_parallel": 6,
                    "context": 262144,
                    "memory_gb": 34.0,
                    "family": "qwen"
                },
                {
                    "model": "qwen4-35b",
                    "host": "framework",
                    "backend": "llama_swap",
                    "model_id": "qwen4-35b",
                    "max_parallel": 1,
                    "context": 131072,
                    "memory_gb": 34.0,
                    "family": "qwen"
                },
                {
                    "model": "inkling-2-mini",
                    "host": "studio",
                    "backend": "mtplx",
                    "model_id": "mtplx-inkling-2-mini-optimized-quality",
                    "max_parallel": 1,
                    "context": 262144,
                    "memory_gb": 21.3,
                    "family": "inkling"
                }
            ],
            "pools": {
                "local-coder": {
                    "models": ["qwen4-35b", "inkling-2-mini"],
                    "local_only": true
                }
            }
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        sched.update_cluster_state(&json!({
            "backends": {
                "studio/omlx": {
                    "host": "studio",
                    "backend": "omlx",
                    "error": null,
                    "pressure": "ok",
                    "models": [{"id": "Qwen4-35B-A3B-oQ4e-mtp", "loaded": true}],
                    "usage_by_model": {"Qwen4-35B-A3B-oQ4e-mtp": {"prefill_tps": 2900.0}}
                },
                "framework/llama_swap": {
                    "host": "framework",
                    "backend": "llama_swap",
                    "error": null,
                    "models": [{"id": "qwen4-35b", "loaded": true}]
                },
                "studio/mtplx": {
                    "host": "studio",
                    "backend": "mtplx",
                    "error": null,
                    "models": [{"id": "mtplx-inkling-2-mini-optimized-quality", "loaded": true}]
                }
            }
        }));
        sched
    }

    #[test]
    fn six_parallel_workers_spread_deterministically_across_all_three_engines() {
        let sched = test_scheduler();
        let measured = HashMap::from([
            (("qwen4-35b".into(), "studio".into()), 85.0),
            (("qwen4-35b".into(), "framework".into()), 44.0),
            (("inkling-2-mini".into(), "studio".into()), 66.0),
        ]);
        let wedged = HashSet::new();

        let mut guards = Vec::new();
        let mut picks = Vec::new();
        for i in 0..6 {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some(format!("worker-{i}")),
                need_tokens: 8000,
                exclude_families: Vec::new(),
                ..Default::default()
            };
            let (dec, guard) = sched.acquire_lease(&req, &measured, &wedged).unwrap();
            picks.push((dec.host, dec.backend, dec.model));
            guards.push(guard);
        }

        let studio_omlx = picks
            .iter()
            .filter(|(h, b, _)| h == "studio" && b == "omlx")
            .count();
        let studio_mtplx = picks
            .iter()
            .filter(|(h, b, _)| h == "studio" && b == "mtplx")
            .count();
        let fw_swap = picks
            .iter()
            .filter(|(h, b, _)| h == "framework" && b == "llama_swap")
            .count();
        assert_eq!(studio_omlx, 4, "{picks:?}");
        assert_eq!(studio_mtplx, 1, "{picks:?}");
        assert_eq!(fw_swap, 1, "{picks:?}");
        // 7th & 8th workers overflow onto framework/llama_swap.
        for i in 6..8 {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some(format!("worker-{i}")),
                need_tokens: 8000,
                exclude_families: Vec::new(),
                ..Default::default()
            };
            let (dec, guard) = sched.acquire_lease(&req, &measured, &wedged).unwrap();
            picks.push((dec.host, dec.backend, dec.model));
            guards.push(guard);
        }
        assert!(picks.iter().any(|(h, b, _)| h == "framework" && b == "llama_swap"), "{picks:?}");
    }

    #[test]
    fn warm_kv_session_stays_pinned_when_migration_prefill_exceeds_contention() {
        let sched = test_scheduler();
        let measured = HashMap::from([
            (("qwen4-35b".into(), "studio".into()), 85.0),
            (("qwen4-35b".into(), "framework".into()), 44.0),
        ]);
        let wedged = HashSet::new();

        // Seed warm 60K KV cache on studio/omlx for sess-deep.
        {
            let mut st = sched.inner.lock().unwrap();
            st.session_kv.insert(
                "sess-deep".into(),
                SessionKv {
                    key: ("qwen4-35b".into(), "studio".into(), "omlx".into()),
                    kv_tokens: 60_000,
                    last_seen: Instant::now(),
                    last_migrated_at: None,
                },
            );
        }

        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("sess-deep".into()),
            need_tokens: 61_000,
            exclude_families: Vec::new(),
            ..Default::default()
        };
        let (dec, _g) = sched.acquire_lease(&req, &measured, &wedged).unwrap();
        assert_eq!(dec.host, "studio");
        assert_eq!(dec.backend, "omlx");
        assert!(dec.kv_hit);
    }

    #[test]
    fn exclude_family_routes_cross_family_deterministically() {
        let sched = test_scheduler();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: None,
            need_tokens: 8000,
            exclude_families: vec!["qwen".into()],
            ..Default::default()
        };
        let (dec, _g) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(dec.model, "inkling-2-mini");
        assert_eq!(dec.backend, "mtplx");
    }

    #[test]
    fn unhealthy_or_wedged_placement_fails_over_deterministically() {
        let sched = test_scheduler();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("s1".into()),
            need_tokens: 8000,
            exclude_families: Vec::new(),
            ..Default::default()
        };
        let wedged = HashSet::from([
            ("qwen4-35b".into(), "studio".into()),
            ("inkling-2-mini".into(), "studio".into()),
        ]);
        let (dec, _g) = sched.acquire_lease(&req, &HashMap::new(), &wedged).unwrap();
        assert_eq!(dec.host, "framework");
        assert_eq!(dec.backend, "llama_swap");
    }

    #[test]
    fn missing_stale_and_down_workers_do_not_count_as_warm_capacity() {
        let sched = test_scheduler();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            ..Default::default()
        };
        let snapshot = || sched.capacity_snapshot(&TelemetrySnapshot::default());
        let mut state = json!({
            "backends": {
                "studio/omlx": {"host":"studio","backend":"omlx","probed_at":1.0,
                    "models":[{"id":"Qwen4-35B-A3B-oQ4e-mtp"}]},
                "framework/llama_swap": {"host":"framework","backend":"llama_swap",
                    "models":[{"id":"qwen4-35b"}]}
            }
        });
        sched.update_cluster_state(&state);
        assert_eq!(snapshot()["pools"]["local-coder"]["hardware_slots"], 1);
        let choice = sched
            .preview_pool(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(choice.host, "framework");
        assert!(choice.loaded);

        // A failed refresh must not preserve a warm route indefinitely.
        sched.inner.lock().unwrap().last_refresh = Some(Instant::now() - Duration::from_secs(31));
        assert_eq!(snapshot()["pools"]["local-coder"]["hardware_slots"], 0);
        sched.update_cluster_state(&state);
        assert_eq!(snapshot()["pools"]["local-coder"]["hardware_slots"], 1);

        state["nodes"] = json!({"framework":{"health":"down"}});
        sched.update_cluster_state(&state);
        assert!(sched
            .preview_pool(&req, &HashMap::new(), &HashSet::new())
            .is_none());
        assert!(sched.warm_candidates_for_pool("local-coder").is_empty());
        let cap = snapshot();
        let pool = &cap["pools"]["local-coder"];
        assert_eq!(pool["hardware_slots"], 0);
        assert_eq!(pool["recommended_workers"], 0);
        for placement in pool["placements"].as_array().unwrap() {
            assert_eq!(placement["loaded"], false);
            assert_eq!(placement["healthy"], false);
        }
    }

    #[tokio::test]
    async fn worker_recovery_wakes_queued_work_without_waiting_for_a_release() {
        let sched = test_scheduler();
        let mut state = json!({
            "backends": {
                "studio/omlx": {"host":"studio","backend":"omlx","error":"offline","models":null},
                "studio/mtplx": {"host":"studio","backend":"mtplx","error":"offline","models":null},
                "framework/llama_swap": {"host":"framework","backend":"llama_swap","models":[]}
            }
        });
        sched.update_cluster_state(&state);
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            ..Default::default()
        };
        let snap = TelemetrySnapshot::default();
        let (first, _held) = sched
            .acquire_lease_queued(&req, &snap, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(first.host, "framework");
        let next = sched.acquire_lease_queued(&req, &snap, Duration::from_secs(5));
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        assert_eq!(sched.queue_stats().0, 1);
        state["backends"]["studio/omlx"] = json!({
            "host":"studio","backend":"omlx","error":null,"models":[]
        });
        sched.update_cluster_state(&state);
        let (second, _returned) = tokio::time::timeout(Duration::from_millis(250), next)
            .await
            .expect("new capacity must wake a waiting request")
            .unwrap();
        assert_eq!(second.host, "studio");
        assert!(!second.loaded);
        assert_eq!(
            sched.capacity_snapshot(&snap)["pools"]["local-coder"]["hardware_slots"],
            7
        );
    }

    #[test]
    fn lease_counters_record_acquires_and_releases() {
        // Issue #137: the counters must let a test prove a refused request
        // caused zero acquire/release churn.
        let sched = test_scheduler();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            need_tokens: 4000,
            ..Default::default()
        };
        let before = sched.debug_snapshot(&HashMap::new(), &HashSet::new());
        assert_eq!(before["leases_acquired_total"], json!(0));
        assert_eq!(before["leases_released_total"], json!(0));
        let (_dec, guard) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        let held = sched.debug_snapshot(&HashMap::new(), &HashSet::new());
        assert_eq!(held["leases_acquired_total"], json!(1));
        assert_eq!(held["leases_released_total"], json!(0));
        drop(guard);
        let after = sched.debug_snapshot(&HashMap::new(), &HashSet::new());
        assert_eq!(after["leases_acquired_total"], json!(1));
        assert_eq!(after["leases_released_total"], json!(1));
    }

    #[test]
    fn preview_admission_never_takes_a_lease() {
        // Issue #137: the pre-acquire guard preview is read-only.
        let sched = test_scheduler();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            need_tokens: 4000,
            ..Default::default()
        };
        let pv = sched
            .preview_admission(&req, &TelemetrySnapshot::default())
            .expect("local-coder has eligible placements");
        assert_eq!(pv.lease_id, 0);
        let snap = sched.debug_snapshot(&HashMap::new(), &HashSet::new());
        assert_eq!(snap["leases_acquired_total"], json!(0));
        assert_eq!(snap["leases_released_total"], json!(0));
    }

    #[test]
    fn lease_guard_drop_releases_slot_immediately() {
        let sched = test_scheduler();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("s-drop".into()),
            need_tokens: 4000,
            exclude_families: Vec::new(),
            ..Default::default()
        };
        let (_dec, guard) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(sched.inner.lock().unwrap().active_leases.len(), 1);
        drop(guard);
        assert_eq!(sched.inner.lock().unwrap().active_leases.len(), 0);
    }

    #[tokio::test]
    async fn oversubscribed_workers_queue_and_wake_kv_warm_first() {
        let sched = test_scheduler();
        let snap = TelemetrySnapshot::default();
        // Fill all 8 slots (6 studio/omlx + 1 studio/mtplx + 1 framework/llama_swap).
        let mut guards = Vec::new();
        for i in 0..8 {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some(format!("fill-{i}")),
                need_tokens: 4000,
                ..Default::default()
            };
            let (_d, g) = sched
                .acquire_lease_queued(&req, &snap, Duration::from_secs(2))
                .await
                .unwrap();
            guards.push(g);
        }
        assert_eq!(sched.inner.lock().unwrap().active_leases.len(), 8);

        // Seed warm KV on studio/omlx for waiter-warm.
        {
            let mut st = sched.inner.lock().unwrap();
            st.session_kv.insert(
                "waiter-warm".into(),
                SessionKv {
                    key: ("qwen4-35b".into(), "studio".into(), "omlx".into()),
                    kv_tokens: 20_000,
                    last_seen: Instant::now(),
                    last_migrated_at: None,
                },
            );
        }

        let s_cold = Arc::clone(&sched);
        let snap_c = snap.clone();
        let h_cold = tokio::spawn(async move {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some("waiter-cold".into()),
                need_tokens: 4000,
                priority: Priority::Normal,
                ..Default::default()
            };
            s_cold
                .acquire_lease_queued(&req, &snap_c, Duration::from_secs(5))
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let s_warm = Arc::clone(&sched);
        let snap_w = snap.clone();
        let h_warm = tokio::spawn(async move {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some("waiter-warm".into()),
                need_tokens: 21_000,
                priority: Priority::Normal,
                ..Default::default()
            };
            s_warm
                .acquire_lease_queued(&req, &snap_w, Duration::from_secs(5))
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Drop a studio/omlx guard -> waiter-warm should wake first and get studio/omlx!
        let omlx_idx = guards
            .iter()
            .position(|g| g.placement == ("qwen4-35b".into(), "studio".into(), "omlx".into()))
            .unwrap();
        drop(guards.remove(omlx_idx));

        let (dec_w, _gw) = h_warm.await.unwrap();
        assert_eq!(dec_w.host, "studio");
        assert_eq!(dec_w.backend, "omlx");
        assert!(dec_w.kv_hit);

        drop(guards.pop());
        let (_dec_c, _gc) = h_cold.await.unwrap();
    }

    #[test]
    fn straggler_migrates_to_idle_faster_node_over_multi_turn_horizon() {
        let sched = test_scheduler();
        let snap = TelemetrySnapshot {
            measured_tps: HashMap::from([
                (("qwen4-35b".into(), "studio".into()), 85.0),
                (("qwen4-35b".into(), "framework".into()), 30.0),
            ]),
            measured_prefill_tps: HashMap::from([
                (("qwen4-35b".into(), "studio".into()), 3500.0),
                (("qwen4-35b".into(), "framework".into()), 500.0),
            ]),
            avg_out_tokens: HashMap::from([
                (("qwen4-35b".into(), "studio".into()), 2000.0),
                (("qwen4-35b".into(), "framework".into()), 2000.0),
            ]),
            ..Default::default()
        };
        {
            let mut st = sched.inner.lock().unwrap();
            st.session_kv.insert(
                "straggler".into(),
                SessionKv {
                    key: ("qwen4-35b".into(), "framework".into(), "llama_swap".into()),
                    kv_tokens: 20_000,
                    last_seen: Instant::now(),
                    last_migrated_at: None,
                },
            );
        }
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("straggler".into()),
            need_tokens: 21_000,
            has_tools: true,
            ..Default::default()
        };
        let (dec, _g) = {
            let mut st = sched.inner.lock().unwrap();
            sched.try_acquire_locked(&mut st, &req, &snap, true, 0).unwrap()
        };
        assert_eq!(dec.host, "studio");
        assert_eq!(dec.migrated_from.as_deref(), Some("framework"));
    }

    #[test]
    fn straggler_stays_put_when_hysteresis_or_cooldown_blocks() {
        let sched = test_scheduler();
        let snap = TelemetrySnapshot {
            measured_tps: HashMap::from([
                (("qwen4-35b".into(), "studio".into()), 50.0),
                (("qwen4-35b".into(), "framework".into()), 45.0),
            ]),
            ..Default::default()
        };
        {
            let mut st = sched.inner.lock().unwrap();
            st.session_kv.insert(
                "straggler-stay".into(),
                SessionKv {
                    key: ("qwen4-35b".into(), "framework".into(), "llama_swap".into()),
                    kv_tokens: 60_000,
                    last_seen: Instant::now(),
                    last_migrated_at: Some(Instant::now()),
                },
            );
        }
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("straggler-stay".into()),
            need_tokens: 61_000,
            has_tools: true,
            ..Default::default()
        };
        let (dec, _g) = {
            let mut st = sched.inner.lock().unwrap();
            sched.try_acquire_locked(&mut st, &req, &snap, true, 0).unwrap()
        };
        assert_eq!(dec.host, "framework");
        assert!(dec.migrated_from.is_none());
    }

    #[test]
    fn exclusive_group_prevents_swap_thrash() {
        let cfg = json!({
            "placements": [
                {
                    "model": "qwen4-35b",
                    "host": "framework",
                    "backend": "llama_swap",
                    "model_id": "qwen4-35b",
                    "max_parallel": 2,
                    "context": 131072,
                    "memory_gb": 34.0,
                    "family": "qwen",
                    "exclusive_group": "chat"
                },
                {
                    "model": "inkling-2-mini",
                    "host": "framework",
                    "backend": "llama_swap",
                    "model_id": "inkling-2-mini",
                    "max_parallel": 2,
                    "context": 131072,
                    "memory_gb": 21.3,
                    "family": "inkling",
                    "exclusive_group": "chat"
                }
            ],
            "pools": {
                "local-coder": {
                    "models": ["qwen4-35b", "inkling-2-mini"],
                    "local_only": true
                }
            }
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let req1 = ScheduleRequest {
            pool: "local-coder".into(),
            ..Default::default()
        };
        let (dec1, _g1) = sched.acquire_lease(&req1, &HashMap::new(), &HashSet::new()).unwrap();
        let cap = sched.capacity_snapshot(&Default::default());
        assert_eq!(cap["pools"]["local-coder"]["hardware_slots"], 2);
        assert_eq!(cap["pools"]["local-coder"]["active_leases"], 1);
        assert_eq!(cap["pools"]["local-coder"]["free_slots"], 1);
        // Second request excluding qwen4-35b cannot schedule inkling-2-mini on occupied exclusive_group!
        let req2 = ScheduleRequest {
            pool: "local-coder".into(),
            exclude_families: vec![dec1.model.split('-').next().unwrap().to_string()],
            ..Default::default()
        };
        assert!(sched.acquire_lease(&req2, &HashMap::new(), &HashSet::new()).is_none());
    }

    #[test]
    fn vision_request_skips_non_vision_placement() {
        let cfg = json!({
            "placements": [
                {
                    "model": "qwen4-35b",
                    "host": "framework",
                    "backend": "llama_swap",
                    "model_id": "qwen4-35b",
                    "max_parallel": 1,
                    "context": 131072,
                    "memory_gb": 34.0,
                    "family": "qwen",
                    "supports_vision": false
                },
                {
                    "model": "qwen4-35b",
                    "host": "studio",
                    "backend": "omlx",
                    "model_id": "Qwen4-35B-A3B-oQ4e-mtp",
                    "max_parallel": 6,
                    "context": 262144,
                    "memory_gb": 34.0,
                    "family": "qwen",
                    "supports_vision": true
                }
            ],
            "pools": {
                "local-coder": { "models": ["qwen4-35b"], "local_only": true }
            }
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            requires_vision: true,
            ..Default::default()
        };
        let snap = TelemetrySnapshot::default();
        let (dec, _g) = {
            let mut st = sched.inner.lock().unwrap();
            sched.try_acquire_locked(&mut st, &req, &snap, true, 0).unwrap()
        };
        assert_eq!(dec.host, "studio");
    }

    #[test]
    fn capacity_endpoint_computes_slots_and_recommended_workers() {
        let sched = test_scheduler();
        let snap = TelemetrySnapshot {
            observed_duty_cycle: 0.50,
            ..Default::default()
        };
        let cap = sched.capacity_snapshot(&snap);
        assert_eq!(cap["pools"]["local-coder"]["hardware_slots"], 8);
        // Issue #132: a 50% duty cycle used to recommend 2x slots (16); the
        // recommendation is now capped at hardware_slots.
        assert_eq!(cap["pools"]["local-coder"]["recommended_workers"], 8);
    }

    fn heterogeneous_scheduler() -> Arc<ClusterScheduler> {
        let cfg = json!({
            "placements": [
                {
                    "model": "qwen4-35b",
                    "host": "studio",
                    "backend": "omlx",
                    "model_id": "Qwen4-35B",
                    "max_parallel": 8,
                    "context": 131072,
                    "memory_gb": 34.0,
                    "family": "qwen"
                },
                {
                    "model": "qwen4-35b",
                    "host": "framework",
                    "backend": "llama_swap",
                    "model_id": "qwen4-35b",
                    "max_parallel": 3,
                    "context": 131072,
                    "memory_gb": 34.0,
                    "family": "qwen"
                }
            ],
            "pools": {
                "local-coder": { "models": ["qwen4-35b"], "local_only": true }
            }
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let mut loaded = HashSet::new();
        loaded.insert("Qwen4-35B".to_string());
        loaded.insert("qwen4-35b".to_string());
        {
            let mut st = sched.inner.lock().unwrap();
            st.backends.insert(
                ("studio".into(), "omlx".into()),
                BackendLiveState {
                    loaded_models: loaded.clone(),
                    slot_context: HashMap::new(),
                    healthy: true,
                    pressure_stressed: false,
                    prefill_tps_by_model: HashMap::new(),
                },
            );
            st.backends.insert(
                ("framework".into(), "llama_swap".into()),
                BackendLiveState {
                    loaded_models: loaded,
                    slot_context: HashMap::new(),
                    healthy: true,
                    pressure_stressed: false,
                    prefill_tps_by_model: HashMap::new(),
                },
            );
        }
        sched
    }

    #[test]
    fn scheduler_spreads_across_heterogeneous_nodes() {
        let sched = heterogeneous_scheduler();
        let snap = TelemetrySnapshot {
            measured_tps: HashMap::from([
                (("qwen4-35b".into(), "studio".into()), 75.8),
                (("qwen4-35b".into(), "framework".into()), 44.1),
            ]),
            measured_prefill_tps: HashMap::from([(("qwen4-35b".into(), "studio".into()), 1372.4)]),
            ..Default::default()
        };

        let mut guards = Vec::new();
        let mut hosts = Vec::new();
        for i in 0..7 {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some(format!("worker-{i}")),
                need_tokens: 8000,
                has_tools: true,
                ..Default::default()
            };
            let (dec, guard) = {
                let mut st = sched.inner.lock().unwrap();
                sched.try_acquire_locked(&mut st, &req, &snap, true, 0).unwrap()
            };
            hosts.push(dec.host);
            guards.push(guard);
        }
        let framework_count = hosts.iter().filter(|h| h.as_str() == "framework").count();
        assert!(
            framework_count >= 2,
            "expected >=2 of 7 concurrent leases on framework, got hosts={hosts:?}"
        );
    }

    #[test]
    fn scheduler_does_not_starve_idle_node_on_cold_restart() {
        let sched = heterogeneous_scheduler();
        let snap = TelemetrySnapshot {
            measured_tps: HashMap::from([(("qwen4-35b".into(), "studio".into()), 75.8)]),
            measured_prefill_tps: HashMap::from([(("qwen4-35b".into(), "studio".into()), 1372.4)]),
            ..Default::default()
        };

        let mut guards = Vec::new();
        let mut hosts = Vec::new();
        for i in 0..4 {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some(format!("cold-worker-{i}")),
                need_tokens: 8000,
                has_tools: true,
                ..Default::default()
            };
            let (dec, guard) = {
                let mut st = sched.inner.lock().unwrap();
                sched.try_acquire_locked(&mut st, &req, &snap, true, 0).unwrap()
            };
            hosts.push(dec.host);
            guards.push(guard);
        }
        assert!(
            hosts.iter().any(|h| h == "framework"),
            "expected idle framework node to receive traffic by 4th lease, got hosts={hosts:?}"
        );
    }

    #[test]
    fn staggered_fresh_sessions_spill_to_secondary_node_without_hurting_small_runs() {
        let sched = heterogeneous_scheduler();
        let snap = TelemetrySnapshot {
            measured_tps: HashMap::from([
                (("qwen4-35b".into(), "studio".into()), 75.8),
                (("qwen4-35b".into(), "framework".into()), 44.1),
            ]),
            measured_prefill_tps: HashMap::from([(("qwen4-35b".into(), "studio".into()), 1372.4)]),
            observed_duty_cycle: 0.50,
            ..Default::default()
        };

        // Acquire and drop 3 staggered sessions (active_leases == 0, 3 parked on studio).
        for i in 0..3 {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some(format!("s-{i}")),
                need_tokens: 8000,
                has_tools: true,
                ..Default::default()
            };
            let (dec, guard) = {
                let mut st = sched.inner.lock().unwrap();
                sched.try_acquire_locked(&mut st, &req, &snap, true, 0).unwrap()
            };
            assert_eq!(dec.host, "studio", "small run s-{i} should stay on studio");
            drop(guard);
        }

        // 4th staggered session (3 parked on studio) spills to framework.
        let req3 = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("s-3".into()),
            need_tokens: 8000,
            has_tools: true,
            ..Default::default()
        };
        let (dec3, _guard3) = {
            let mut st = sched.inner.lock().unwrap();
            sched.try_acquire_locked(&mut st, &req3, &snap, true, 0).unwrap()
        };
        assert_eq!(dec3.host, "framework", "4th staggered session should spill to framework");
    }

    #[test]
    fn scheduler_scores_idle_host_with_same_expected_out_as_warm_host() {
        let sched = heterogeneous_scheduler();
        let snap = TelemetrySnapshot {
            measured_tps: HashMap::from([
                (("qwen4-35b".into(), "studio".into()), 75.8),
                (("qwen4-35b".into(), "framework".into()), 44.1),
            ]),
            measured_prefill_tps: HashMap::from([(("qwen4-35b".into(), "studio".into()), 2157.0)]),
            avg_out_tokens: HashMap::from([(("qwen4-35b".into(), "studio".into()), 512.0)]),
            ..Default::default()
        };

        let mut guards = Vec::new();
        let mut hosts = Vec::new();
        for i in 0..6 {
            let req = ScheduleRequest {
                pool: "local-coder".into(),
                session_key: Some(format!("realistic-{i}")),
                need_tokens: 10_000,
                has_tools: true,
                ..Default::default()
            };
            let (dec, guard) = {
                let mut st = sched.inner.lock().unwrap();
                sched.try_acquire_locked(&mut st, &req, &snap, true, 0).unwrap()
            };
            hosts.push(dec.host);
            guards.push(guard);
        }
        let framework_count = hosts.iter().filter(|h| h.as_str() == "framework").count();
        assert!(
            framework_count >= 2,
            "expected >=2 of 6 concurrent 10K tool-call leases on framework, got hosts={hosts:?}"
        );
    }

    #[test]
    fn wedged_lease_past_ttl_is_reaped_before_scoring() {
        // Issue #126: a guard whose forward wedged (never dropped) must not
        // pin the slot forever. With the TTL expired the next acquire reaps
        // it first, so a max_parallel:1 placement takes the new request.
        let cfg = json!({
            "placements": [
                {
                    "model": "qwen4-35b",
                    "host": "studio",
                    "backend": "omlx",
                    "model_id": "Qwen4-35B-A3B-oQ4e-mtp",
                    "max_parallel": 1,
                    "context": 262144,
                    "memory_gb": 34.0,
                    "family": "qwen"
                }
            ],
            "lease_ttl_ms": 60_000
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let req = ScheduleRequest {
            explicit_model: Some("qwen4-35b".into()),
            need_tokens: 8000,
            ..Default::default()
        };
        let measured = HashMap::new();
        let wedged = HashSet::new();
        let (_dec, guard) = sched.acquire_lease(&req, &measured, &wedged).unwrap();
        // Simulate the wedged forward: the guard is never dropped, and the
        // lease has outlived the (floored) TTL.
        std::mem::forget(guard);
        sched
            .inner
            .lock()
            .unwrap()
            .active_leases
            .values_mut()
            .for_each(|l| l.acquired_at = Instant::now() - Duration::from_secs(120));
        let (dec2, _g2) = sched
            .acquire_lease(&req, &measured, &wedged)
            .expect("stale lease must be reaped, freeing the single slot");
        assert_eq!(dec2.active_before, 0);
    }

    #[test]
    fn lease_ttl_defaults_track_the_request_budget() {
        // Issue #126: absent lease_ttl_ms, the TTL derives from
        // upstream_request_timeout_ms (3x, floored at the default 900s);
        // an explicit lease_ttl_ms wins.
        let sched = ClusterScheduler::from_router_config(
            &json!({"upstream_request_timeout_ms": 300_000}),
        );
        assert_eq!(sched.inner.lock().unwrap().lease_ttl, LEASE_TTL_DEFAULT);
        let sched = ClusterScheduler::from_router_config(
            &json!({"upstream_request_timeout_ms": 600_000}),
        );
        assert_eq!(
            sched.inner.lock().unwrap().lease_ttl,
            Duration::from_secs(1800)
        );
        // Issue #134: an explicit value is honored above the floor and
        // clamped up to it below (a too-small TTL would reap live work).
        let sched =
            ClusterScheduler::from_router_config(&json!({"lease_ttl_ms": 42_000}));
        assert_eq!(
            sched.inner.lock().unwrap().lease_ttl,
            Duration::from_secs(60)
        );
        let sched =
            ClusterScheduler::from_router_config(&json!({"lease_ttl_ms": 120_000}));
        assert_eq!(
            sched.inner.lock().unwrap().lease_ttl,
            Duration::from_secs(120)
        );
    }

fn solo_scheduler(ttl_cfg: Value) -> Arc<ClusterScheduler> {
        let mut cfg = json!({
            "placements": [
                {
                    "model": "qwen4-35b",
                    "host": "framework",
                    "backend": "llama_swap",
                    "model_id": "qwen4-35b",
                    "max_parallel": 1,
                    "context": 131072,
                    "memory_gb": 34.0,
                    "family": "qwen"
                }
            ],
            "pools": { "solo": { "models": ["qwen4-35b"] } }
        });
        if let (Some(map), Some(extra)) = (cfg.as_object_mut(), ttl_cfg.as_object()) {
            for (k, v) in extra {
                map.insert(k.clone(), v.clone());
            }
        }
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        sched.update_cluster_state(&json!({
            "backends": {
                "framework/llama_swap": {
                    "host": "framework",
                    "backend": "llama_swap",
                    "error": null,
                    "models": [{"id": "qwen4-35b", "loaded": true}]
                }
            }
        }));
        sched
    }

    fn solo_request(session_key: &str) -> ScheduleRequest {
        ScheduleRequest {
            pool: "solo".into(),
            session_key: Some(session_key.into()),
            need_tokens: 4000,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn reliability_cancellation_removes_front_and_middle_waiters() {
        let sched = solo_scheduler(json!({}));
        let snap = TelemetrySnapshot::default();
        let timeout = Duration::from_secs(2);
        let (_, held) = sched
            .acquire_lease_queued(&solo_request("held"), &snap, timeout)
            .await
            .unwrap();
        let requests = ["first", "middle", "last"].map(solo_request);
        let mut waiters = Vec::new();
        for req in &requests {
            let mut wait = Box::pin(sched.acquire_lease_queued(req, &snap, timeout));
            assert!(futures_util::poll!(&mut wait).is_pending());
            waiters.push(wait);
        }
        assert_eq!(sched.queue_stats().0, 3);
        drop(waiters.remove(1));
        assert_eq!(sched.queue_stats().0, 2);
        drop(held);
        drop(waiters.remove(0)); // cancelled after notification, before admission
        let mut last = waiters.pop().unwrap();
        assert!(futures_util::poll!(&mut last).is_ready());
        assert_eq!(sched.queue_stats().0, 0);
        assert_eq!(sched.capacity_snapshot(&snap)["active_leases"], 0);
    }

    #[test]
    fn reliability_stalled_sibling_keeps_live_leases() {
        let sched = two_host_breaker_scheduler(json!({}));
        let snap = TelemetrySnapshot::default();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            ..Default::default()
        };
        let (_, live) = sched
            .reserve_approved(&req, &snap, Some("a"), None, 0)
            .unwrap();
        let (_, stalled) = sched
            .reserve_approved(&req, &snap, Some("a"), None, 0)
            .unwrap();
        sched.record_placement_stall(&stalled.placement_key());
        drop(stalled);
        sched.record_placement_progress(&live.placement_key(), 1);
        assert_eq!(sched.capacity_snapshot(&snap)["active_leases"], 1);
        assert!(sched
            .reserve_approved(&req, &snap, Some("a"), None, 0)
            .is_none());
        drop(live);
        assert_eq!(sched.capacity_snapshot(&snap)["active_leases"], 0);
    }

    #[test]
    fn live_slot_context_caps_only_the_matching_placement() {
        let cfg = json!({
            "placements": (["one", "two"].map(|host| json!({
                "host":host,"model":"worker","model_id":"native",
                "backend":"engine","max_parallel":2,"context":8192,"memory_gb":1,"family":"example"
            }))),
            "pools":{"workers":{"models":["worker"]}}
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let state = |limit: u64| json!({"backends":{
            "one/engine":{"host":"one","backend":"engine","models":[{"id":"native","slot_context":limit}]},
            "two/engine":{"host":"two","backend":"engine","models":[
                {"id":"different","slot_context":512},{"id":"native","slot_context":16384}
            ]}
        }});
        sched.update_cluster_state(&state(2048));
        let snap = TelemetrySnapshot::default();
        let capacity = || sched.capacity_snapshot(&snap)["pools"]["workers"]["placements"].clone();
        let hosts = |need_tokens| {
            let req = ScheduleRequest { pool:"workers".into(), need_tokens, ..Default::default() };
            ClusterScheduler::score_candidates(&sched.inner.lock().unwrap(), &req, &snap)
                .into_iter().map(|(_, p, ..)| p.host.clone()).collect::<Vec<_>>()
        };
        assert_eq!(capacity()[0]["context"], 2048);
        assert_eq!(capacity()[1]["context"], 8192);
        assert_eq!(hosts(2048).len(), 2);
        assert_eq!(hosts(2049), ["two"]);
        assert!(hosts(8193).is_empty());
        let mut cold = state(0);
        cold["backends"]["one/engine"]["models"] = json!([]);
        sched.update_cluster_state(&cold);
        assert_eq!(capacity()[0]["loaded"], false);
        assert_eq!(hosts(4096), ["two"], "idle unload must not expand the measured slot");
        sched.update_cluster_state(&state(0));
        assert_eq!(hosts(4096), ["two"], "missing slot metrics are not a larger measurement");
        sched.update_cluster_state(&state(6144));
        assert_eq!(hosts(4096).len(), 2);
        sched.reload(&cfg);
        sched.update_cluster_state(&cold);
        assert_eq!(capacity()[0]["context"], 8192);
    }

    #[tokio::test]
    async fn concurrent_cold_approvals_overflow_only_to_a_warm_copy_of_the_same_model() {
        let cfg = json!({
            "placements": ([("one","m"),("two","m"),("three","other")].map(|(host,model)| json!({
                "host":host,"model":model,"model_id":format!("{model}-native"),
                "backend":"engine","max_parallel":1,"context":8192,"memory_gb":1,"family":"example"
            }))),
            "pools":{"workers":{"models":["m","other"]}}
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let state = |loaded| json!({"backends":{
            "one/engine":{"host":"one","backend":"engine","models":[]},
            "two/engine":{"host":"two","backend":"engine","models":[{"id":"m-native","loaded":loaded}]},
            "three/engine":{"host":"three","backend":"engine","models":[{"id":"other-native","loaded":true}]}
        }});
        sched.update_cluster_state(&state(false));
        let req = ScheduleRequest {
            pool: "workers".into(),
            approved: Some(("m".into(),"one".into(),"engine".into())),
            ..Default::default()
        };
        let snap = TelemetrySnapshot::default();
        let (first, _held) = sched.acquire_lease(&req, &Default::default(), &Default::default()).unwrap();
        assert_eq!(first.host,"one");
        let waiting = sched.acquire_lease_queued(&req, &snap, Duration::from_secs(1));
        tokio::pin!(waiting);
        // A second approval for a now-occupied slot cannot authorize a cold peer or another model.
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut waiting).await.is_err());
        sched.update_cluster_state(&state(true));
        let (second, _peer) = tokio::time::timeout(Duration::from_millis(300), waiting)
            .await.expect("a newly warm peer must wake queued work").unwrap();
        assert_eq!(second.host, "two");
        assert!(second.loaded);
        assert_eq!(second.model, "m");
    }

    #[test]
    fn reliability_approval_pins_model_even_on_shared_engine() {
        let cfg = json!({
            "placements": (["a", "b"].map(|model| json!({
                "host":"one", "model":model, "model_id":model, "family":"x",
                "backend":"engine", "max_parallel":4, "memory_gb":1, "context":8192,
                "exclusive_group":"shared"
            }))),
            "pools":{"workers":{"models":["a","b"]}}
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let snap = TelemetrySnapshot::default();
        let mut req = ScheduleRequest {
            pool: "workers".into(),
            approved: Some(("b".into(), "one".into(), "engine".into())),
            ..Default::default()
        };
        let (chosen, guard) = sched
            .reserve_approved(&req, &snap, Some("one"), Some("engine"), 0)
            .unwrap();
        assert_eq!(chosen.model, "b");
        drop(guard);
        req.explicit_model = Some("a".into());
        assert!(sched
            .reserve_approved(&req, &snap, Some("one"), Some("engine"), 0)
            .is_none());
    }

    #[test]
    fn reliability_host_limit_spans_engines_and_pools() {
        let cfg = json!({
            "placements": (["first", "second"].map(|backend| json!({
                "host":"one", "model":"m", "model_id":"m", "family":"x",
                "backend":backend, "max_parallel":4, "memory_gb":1, "context":8192
            }))),
            "pools":{"limited":{"models":["m"],"limits":{"one":1}}, "other":{"models":["m"]}}
        });
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        let snap = TelemetrySnapshot::default();
        let req = ScheduleRequest {
            pool: "limited".into(),
            ..Default::default()
        };
        let other = ScheduleRequest {
            pool: "other".into(),
            ..Default::default()
        };
        let (_, held) = sched
            .reserve_approved(&other, &snap, None, Some("first"), 0)
            .unwrap();
        let cap = sched.capacity_snapshot(&snap);
        assert_eq!(cap["pools"]["limited"]["hardware_slots"], 1);
        assert_eq!(cap["pools"]["limited"]["free_slots"], 0);
        assert_eq!(cap["pools"]["other"]["free_slots"], 7);
        assert_eq!(cap["host_active"], json!({"one": 1}));
        assert_eq!(
            cap["pools"]["limited"]["hosts"]["one"],
            json!({"hardware_slots": 1, "free_slots": 0})
        );
        assert_eq!(
            cap["pools"]["other"]["hosts"]["one"],
            json!({"hardware_slots": 8, "free_slots": 7})
        );
        assert!(sched
            .reserve_approved(&req, &snap, None, Some("second"), 0)
            .is_none());
        drop(held);
        assert!(sched
            .reserve_approved(&req, &snap, None, Some("second"), 0)
            .is_some());
    }

    #[tokio::test]
    async fn stale_lease_past_ttl_is_reaped_and_slot_re_admitted() {
        let sched = solo_scheduler(json!({ "lease_ttl_ms": 60_000 }));
        let snap = TelemetrySnapshot::default();
        let (_dec, _held) = sched
            .acquire_lease(&solo_request("s-pinned"), &HashMap::new(), &HashSet::new())
            .unwrap();
        // The slot is pinned while the lease is fresh: a queued request must
        // not be admitted.
        let blocked = sched
            .acquire_lease_queued(&solo_request("s-new"), &snap, Duration::from_millis(100))
            .await;
        assert!(matches!(blocked, Err(AcquireError::QueueTimeout)));

        // Age the pinned lease past its 60s TTL (simulates a crashed worker
        // whose LeaseGuard never ran).
        let aged = Instant::now() - Duration::from_secs(120);
        sched
            .inner
            .lock()
            .unwrap()
            .active_leases
            .values_mut()
            .for_each(|l| l.acquired_at = aged);

        assert_eq!(sched.reap_stale().0, 1);
        assert!(sched.inner.lock().unwrap().active_leases.is_empty());

        // The slot is re-admittable, and reaping again is a no-op.
        let (_dec2, _held2) = sched
            .acquire_lease_queued(&solo_request("s-new"), &snap, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(sched.reap_stale(), (0, 0));
    }

    #[test]
    fn session_record_past_ttl_is_pruned_and_fresh_records_survive() {
        let sched = solo_scheduler(json!({}));
        let key: PlacementKey = ("qwen4-35b".into(), "framework".into(), "llama_swap".into());
        let ttl = Duration::from_secs(DEFAULT_SESSION_TTL_S as u64);
        {
            let mut st = sched.inner.lock().unwrap();
            st.session_kv.insert(
                "sess-old".into(),
                SessionKv {
                    key: key.clone(),
                    kv_tokens: 1000,
                    last_seen: Instant::now() - ttl - Duration::from_secs(5),
                    last_migrated_at: None,
                },
            );
            st.session_kv.insert(
                "sess-fresh".into(),
                SessionKv {
                    key,
                    kv_tokens: 2000,
                    last_seen: Instant::now(),
                    last_migrated_at: None,
                },
            );
        }
        assert_eq!(sched.reap_stale(), (0, 1));
        let st = sched.inner.lock().unwrap();
        assert!(st.session_kv.contains_key("sess-fresh"));
        assert!(!st.session_kv.contains_key("sess-old"));
    }

    #[test]
    fn nothing_is_reaped_before_ttl() {
        let sched = solo_scheduler(json!({}));
        let (_dec, _held) = sched
            .acquire_lease(&solo_request("s-young"), &HashMap::new(), &HashSet::new())
            .unwrap();
        // Both entries sit just inside the default TTLs.
        let near = Instant::now()
            - Duration::from_secs(crate::controller::runtime::DEFAULT_LEASE_TTL_S as u64)
            + Duration::from_secs(10);
        {
            let mut st = sched.inner.lock().unwrap();
            st.active_leases
                .values_mut()
                .for_each(|l| l.acquired_at = near);
            st.session_kv.insert(
                "sess-young".into(),
                SessionKv {
                    key: ("qwen4-35b".into(), "framework".into(), "llama_swap".into()),
                    kv_tokens: 0,
                    last_seen: near,
                    last_migrated_at: None,
                },
            );
        }
        assert_eq!(sched.reap_stale(), (0, 0));
        assert_eq!(sched.inner.lock().unwrap().active_leases.len(), 1);
        assert_eq!(sched.inner.lock().unwrap().session_kv.len(), 2);
    }

    #[test]
    fn reaper_ttl_is_configurable_and_floored() {
        let tight = ClusterScheduler::from_router_config(&json!({ "lease_ttl_ms": 5_000 }));
        {
            let st = tight.inner.lock().unwrap();
            assert_eq!(st.lease_ttl, Duration::from_secs(60));
            assert_eq!(st.session_ttl, Duration::from_secs(1800));
        }
        let tuned = ClusterScheduler::from_router_config(
            &json!({ "lease_ttl_ms": 120_000, "session_ttl_ms": 600_000 }),
        );
        {
            let st = tuned.inner.lock().unwrap();
            assert_eq!(st.lease_ttl, Duration::from_secs(120));
            assert_eq!(st.session_ttl, Duration::from_secs(600));
        }
    }

    fn two_host_breaker_scheduler(cfg_extra: Value) -> Arc<ClusterScheduler> {
        let mut cfg = json!({
            "placements": [
                {
                    "model": "qwen4-35b",
                    "host": "a",
                    "backend": "omlx",
                    "model_id": "qwen4-a",
                    "max_parallel": 2,
                    "context": 131072,
                    "memory_gb": 20.0,
                    "family": "qwen"
                },
                {
                    "model": "qwen4-35b",
                    "host": "b",
                    "backend": "omlx",
                    "model_id": "qwen4-b",
                    "max_parallel": 2,
                    "context": 131072,
                    "memory_gb": 20.0,
                    "family": "qwen"
                }
            ],
            "pools": {
                "local-coder": {
                    "models": ["qwen4-35b"]
                }
            }
        });
        if let Some(obj) = cfg_extra.as_object() {
            for (k, v) in obj {
                cfg[k] = v.clone();
            }
        }
        let sched = Arc::new(ClusterScheduler::from_router_config(&cfg));
        sched.update_cluster_state(&json!({
            "backends": {
                "a/omlx": {"host": "a", "backend": "omlx", "error": null, "models": [{"id": "qwen4-a"}]},
                "b/omlx": {"host": "b", "backend": "omlx", "error": null, "models": [{"id": "qwen4-b"}]}
            }
        }));
        sched
    }

    #[test]
    fn admit_never_serve_trips_breaker_preserves_leases_and_routes_to_sibling() {
        let sched = two_host_breaker_scheduler(json!({
            "breaker_idle_timeout_ms": 30,
            "breaker_cooldown_ms": 5000
        }));
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            need_tokens: 1000,
            ..Default::default()
        };
        let (dec_a, _held_a) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(dec_a.host, "a");

        std::thread::sleep(Duration::from_millis(45));
        sched.reap_stale();

        let cap = sched.capacity_snapshot(&Default::default());
        let placements = cap["pools"]["local-coder"]["placements"].as_array().unwrap();
        let pa = placements.iter().find(|p| p["host"] == "a").unwrap();
        assert_eq!(pa["active"], 1);
        assert_eq!(pa["healthy"], false);
        assert_eq!(pa["circuit_breaker"], "open");
        let breakers = cap["circuit_breakers"].as_array().unwrap();
        assert_eq!(breakers.len(), 1);
        assert_eq!(breakers[0]["host"], "a");
        assert_eq!(breakers[0]["state"], "open");

        let (dec_b, _held_b) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(dec_b.host, "b");
    }

    #[test]
    fn breaker_auto_recovers_after_cooldown_when_placement_serves() {
        let sched = two_host_breaker_scheduler(json!({
            "breaker_idle_timeout_ms": 5000,
            "breaker_cooldown_ms": 30
        }));
        let key_a: PlacementKey = ("qwen4-35b".into(), "a".into(), "omlx".into());
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            need_tokens: 1000,
            ..Default::default()
        };

        sched.record_placement_stall(&key_a);
        let (dec_during, _g_during) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(dec_during.host, "b");
        drop(_g_during);

        std::thread::sleep(Duration::from_millis(45));
        let cap = sched.capacity_snapshot(&Default::default());
        let placements = cap["pools"]["local-coder"]["placements"].as_array().unwrap();
        let pa = placements.iter().find(|p| p["host"] == "a").unwrap();
        assert_eq!(pa["circuit_breaker"], "half_open");

        // Mark sibling b down so the half-open probe targets a.
        sched.update_cluster_state(&json!({
            "backends": {
                "a/omlx": {"host": "a", "backend": "omlx", "error": null, "models": [{"id": "qwen4-a"}]},
                "b/omlx": {"host": "b", "backend": "omlx", "error": "down", "models": []}
            }
        }));
        let (probe, _g_probe) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(probe.host, "a");
        // Only one half-open probe allowed concurrently.
        assert!(sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .is_none());

        sched.record_placement_progress(&key_a, 4);
        let cap = sched.capacity_snapshot(&Default::default());
        let placements = cap["pools"]["local-coder"]["placements"].as_array().unwrap();
        let pa = placements.iter().find(|p| p["host"] == "a").unwrap();
        assert_eq!(pa["circuit_breaker"], "closed");
        assert_eq!(pa["healthy"], true);
        assert!(cap["circuit_breakers"].as_array().unwrap().is_empty());
    }
}

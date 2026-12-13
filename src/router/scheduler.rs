use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EXPECTED_OUT_TOKENS: f64 = 800.0;
const CONCURRENCY_DECAY: f64 = 0.85;
const COLD_LOAD_PENALTY_MS: f64 = 25_000.0;
const QUEUE_SLOT_PENALTY_MS: f64 = 35_000.0;
const STRESSED_PENALTY_MS: f64 = 60_000.0;
const SESSION_KV_TTL: Duration = Duration::from_secs(30 * 60);
const SESSION_KV_CAP: usize = 512;

fn default_prefill_tps(backend: &str) -> f64 {
    match backend {
        "omlx" => 2500.0,
        "mtplx" => 2000.0,
        "lmstudio" => 1200.0,
        "llama_swap" | "llama_cpp" => 550.0,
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
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PoolSpec {
    pub name: String,
    pub models: Vec<String>,
    pub local_only: bool,
}

pub type PlacementKey = (String, String, String);

#[derive(Debug, Clone, Default)]
pub struct BackendLiveState {
    pub loaded_models: HashSet<String>,
    pub healthy: bool,
    pub pressure_stressed: bool,
    pub prefill_tps_by_model: HashMap<String, f64>,
}

#[derive(Debug, Clone)]
pub struct SessionKv {
    pub key: PlacementKey,
    pub kv_tokens: u64,
    pub last_seen: Instant,
}

#[derive(Debug, Clone)]
pub struct ScheduleRequest {
    pub pool: String,
    pub session_key: Option<String>,
    pub need_tokens: u64,
    pub exclude_families: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LeaseDecision {
    pub lease_id: u64,
    pub pool: String,
    pub model: String,
    pub host: String,
    pub backend: String,
    pub loaded: bool,
    pub etc_ms: u64,
    pub active_before: u64,
    pub kv_hit: bool,
}

#[derive(Debug, Clone)]
struct ActiveLease {
    key: PlacementKey,
}

#[derive(Default)]
struct SchedulerState {
    placements: Vec<PlacementSpec>,
    pools: HashMap<String, PoolSpec>,
    backends: HashMap<(String, String), BackendLiveState>,
    active_leases: HashMap<u64, ActiveLease>,
    session_kv: HashMap<String, SessionKv>,
    next_lease_id: u64,
}

pub struct LeaseGuard {
    scheduler: Arc<ClusterScheduler>,
    lease_id: u64,
    session_key: Option<String>,
    placement: PlacementKey,
    kv_tokens: u64,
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
                let local_only = val
                    .get("local_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if !models.is_empty() {
                    pools.insert(
                        name.clone(),
                        PoolSpec {
                            name: name.clone(),
                            models,
                            local_only,
                        },
                    );
                }
            }
        }
        st.placements = placements;
        st.pools = pools;
    }

    pub fn update_cluster_state(&self, state_json: &Value) {
        let Some(backends_obj) = state_json.get("backends").and_then(|v| v.as_object()) else {
            return;
        };
        let mut next_backends = HashMap::new();
        for (_bk_key, bv) in backends_obj {
            let host = bv.get("host").and_then(|v| v.as_str()).unwrap_or("");
            let backend = bv.get("backend").and_then(|v| v.as_str()).unwrap_or("");
            if host.is_empty() || backend.is_empty() {
                continue;
            }
            let healthy = bv.get("error").is_none_or(|e| e.is_null());
            let pressure_stressed = bv
                .get("pressure")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p != "ok");
            let mut loaded_models = HashSet::new();
            if let Some(models) = bv.get("models").and_then(|v| v.as_array()) {
                for m in models {
                    if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                        let is_loaded = m.get("loaded").and_then(|v| v.as_bool()).unwrap_or(true);
                        if is_loaded {
                            loaded_models.insert(id.to_string());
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
                    healthy,
                    pressure_stressed,
                    prefill_tps_by_model,
                },
            );
        }
        let mut st = self.inner.lock().unwrap();
        st.backends = next_backends;
    }

    pub async fn refresh_from_controller(
        &self,
        client: &reqwest::Client,
        controller_url: &str,
    ) {
        let url = format!("{}/state", controller_url.trim_end_matches('/'));
        if let Ok(resp) = client.get(&url).timeout(Duration::from_secs(2)).send().await {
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

    fn release_lease(
        &self,
        lease_id: u64,
        session_key: Option<&str>,
        placement: &PlacementKey,
        kv_tokens: u64,
    ) {
        let mut st = self.inner.lock().unwrap();
        st.active_leases.remove(&lease_id);
        if let Some(sk) = session_key {
            st.session_kv.insert(
                sk.to_string(),
                SessionKv {
                    key: placement.clone(),
                    kv_tokens,
                    last_seen: Instant::now(),
                },
            );
            if st.session_kv.len() > SESSION_KV_CAP {
                st.session_kv
                    .retain(|_, v| v.last_seen.elapsed() < SESSION_KV_TTL);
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
    }

    fn score_candidates(
        st: &SchedulerState,
        req: &ScheduleRequest,
        measured_tps: &HashMap<(String, String), f64>,
        wedged: &HashSet<(String, String)>,
    ) -> Vec<(u64, PlacementSpec, bool, u64, bool)> {
        let Some(pool) = st.pools.get(&req.pool) else {
            return Vec::new();
        };

        let mut active_counts: HashMap<PlacementKey, u64> = HashMap::new();
        for lease in st.active_leases.values() {
            *active_counts.entry(lease.key.clone()).or_insert(0) += 1;
        }

        let prev_kv = req.session_key.as_deref().and_then(|sk| {
            st.session_kv
                .get(sk)
                .filter(|kv| kv.last_seen.elapsed() < SESSION_KV_TTL)
        });

        let mut scored = Vec::new();
        for p in &st.placements {
            if !pool.models.iter().any(|m| m == &p.model) {
                continue;
            }
            if p.context > 0 && req.need_tokens > p.context {
                continue;
            }
            if req
                .exclude_families
                .iter()
                .any(|ex| ex.eq_ignore_ascii_case(&p.family))
            {
                continue;
            }
            if wedged.contains(&(p.model.clone(), p.host.clone())) {
                continue;
            }
            let b_state = st.backends.get(&(p.host.clone(), p.backend.clone()));
            if let Some(bs) = b_state {
                if !bs.healthy {
                    continue;
                }
            }

            let key = (p.model.clone(), p.host.clone(), p.backend.clone());
            let k = active_counts.get(&key).copied().unwrap_or(0);
            let m = p.max_parallel.max(1);

            let loaded = match b_state {
                Some(bs) => {
                    bs.loaded_models.contains(&p.model_id) || bs.loaded_models.contains(&p.model)
                }
                None => true,
            };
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
            let uncached_tokens = if kv_hit {
                req.need_tokens.saturating_sub(prev_kv_tokens).max(512)
            } else {
                req.need_tokens.max(512)
            };

            let prefill_tps = b_state
                .and_then(|bs| bs.prefill_tps_by_model.get(&p.model_id).copied())
                .filter(|v| *v > 0.0)
                .unwrap_or_else(|| default_prefill_tps(&p.backend));
            let t_prefill = (uncached_tokens as f64 / prefill_tps) * 1000.0;

            let base_decode_tps = measured_tps
                .get(&(p.model.clone(), p.host.clone()))
                .copied()
                .filter(|v| *v > 0.0)
                .unwrap_or_else(|| default_decode_tps(&p.backend));
            let eff_decode_tps = (base_decode_tps / (1.0 + CONCURRENCY_DECAY * (k as f64))).max(1.0);
            let t_decode = (EXPECTED_OUT_TOKENS / eff_decode_tps) * 1000.0;

            let etc_ms = (t_load + t_queue + t_stress + t_prefill + t_decode).round() as u64;
            scored.push((etc_ms, p.clone(), loaded, k, kv_hit));
        }

        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.host.cmp(&b.1.host))
                .then_with(|| a.1.backend.cmp(&b.1.backend))
                .then_with(|| a.1.model.cmp(&b.1.model))
        });
        scored
    }

    pub fn acquire_lease(
        self: &Arc<Self>,
        req: &ScheduleRequest,
        measured_tps: &HashMap<(String, String), f64>,
        wedged: &HashSet<(String, String)>,
    ) -> Option<(LeaseDecision, LeaseGuard)> {
        let mut st = self.inner.lock().unwrap();
        let scored = Self::score_candidates(&st, req, measured_tps, wedged);
        let (etc_ms, winner, loaded, active_before, kv_hit) = scored.into_iter().next()?;

        st.next_lease_id += 1;
        let lease_id = st.next_lease_id;
        let key = (
            winner.model.clone(),
            winner.host.clone(),
            winner.backend.clone(),
        );
        st.active_leases.insert(
            lease_id,
            ActiveLease { key: key.clone() },
        );
        if let Some(sk) = req.session_key.as_deref() {
            st.session_kv.insert(
                sk.to_string(),
                SessionKv {
                    key: key.clone(),
                    kv_tokens: req.need_tokens,
                    last_seen: Instant::now(),
                },
            );
        }

        let decision = LeaseDecision {
            lease_id,
            pool: req.pool.clone(),
            model: winner.model,
            host: winner.host,
            backend: winner.backend,
            loaded,
            etc_ms,
            active_before,
            kv_hit,
        };
        let guard = LeaseGuard {
            scheduler: Arc::clone(self),
            lease_id,
            session_key: req.session_key.clone(),
            placement: key,
            kv_tokens: req.need_tokens,
        };
        Some((decision, guard))
    }

    pub fn preview_pool(
        &self,
        req: &ScheduleRequest,
        measured_tps: &HashMap<(String, String), f64>,
        wedged: &HashSet<(String, String)>,
    ) -> Option<LeaseDecision> {
        let st = self.inner.lock().unwrap();
        let scored = Self::score_candidates(&st, req, measured_tps, wedged);
        let (etc_ms, winner, loaded, active_before, kv_hit) = scored.into_iter().next()?;
        Some(LeaseDecision {
            lease_id: 0,
            pool: req.pool.clone(),
            model: winner.model,
            host: winner.host,
            backend: winner.backend,
            loaded,
            etc_ms,
            active_before,
            kv_hit,
        })
    }

    pub fn debug_snapshot(
        &self,
        measured_tps: &HashMap<(String, String), f64>,
        wedged: &HashSet<(String, String)>,
    ) -> Value {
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
            };
            let candidates: Vec<Value> = Self::score_candidates(&st, &req, measured_tps, wedged)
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
                    "local_only": st.pools[name].local_only,
                    "candidates": candidates,
                }),
            );
        }
        json!({
            "active_leases": st.active_leases.len(),
            "active_by_placement": active_by_placement,
            "session_kv_count": st.session_kv.len(),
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
                },
            );
        }

        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("sess-deep".into()),
            need_tokens: 61_000,
            exclude_families: Vec::new(),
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
    fn lease_guard_drop_releases_slot_immediately() {
        let sched = test_scheduler();
        let req = ScheduleRequest {
            pool: "local-coder".into(),
            session_key: Some("s-drop".into()),
            need_tokens: 4000,
            exclude_families: Vec::new(),
        };
        let (_dec, guard) = sched
            .acquire_lease(&req, &HashMap::new(), &HashSet::new())
            .unwrap();
        assert_eq!(sched.inner.lock().unwrap().active_leases.len(), 1);
        drop(guard);
        assert_eq!(sched.inner.lock().unwrap().active_leases.len(), 0);
    }
}

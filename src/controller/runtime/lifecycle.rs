//! Lifecycle operations on the model controller: unload (single and fleet),
//! the idle sweep, warm-standby restore, wedged-engine recovery, quota watch,
//! and unload-all. Split out of `runtime.rs` (issue #63); pure move, logic
//! unchanged.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::controller::adapters::{adapter_for, get_json, BackendModel};
use crate::proc;
use crate::vitals::NodeVitals;

use super::{Controller, ControllerConfig};
use super::{
    active_model_ids, append_pressure_preempt_decision, append_wedged_recovery_decision,
    build_id_map, host_memory_assessment, inflight_busy_refusal, is_supervised,
    litellm_restart_env, host_ram_memory_signal, now_ts, parse_ts, supervised_name,
    LITELLM_CHILD_NAME, PRESSURE_PREEMPT_SOFT_RATIO, WedgedRecoveryLimits,
};

impl Controller {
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

            // #63: one unload path for every unload-capable engine — verify
            // with models(), refuse on router in-flight, then run the
            // fail-closed busy check when the adapter reports activity. An
            // engine that cannot report (Ok(None)) leans on the in-flight
            // guard above; no busy signal is ever fabricated.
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
            match adapter.activity(&self.client, base).await {
                Ok(Some(act)) => {
                    let per_model = act
                        .raw
                        .get("models")
                        .and_then(|v| v.as_array())
                        .and_then(|arr| {
                            arr.iter().find(|am| am.get("id").and_then(|v| v.as_str()) == Some(model_id))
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
                }
                Ok(None) => {}
                Err(e) => {
                    errors.push(json!({
                        "host": host,
                        "backend": backend,
                        "error": format!("cannot verify model is idle ({e})"),
                    }));
                    continue;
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
                    // #101: fetch activity once per (backend, base) so the
                    // per-model loop can skip models with live requests.
                    // An engine that cannot report degrades to empty busy_ids;
                    // empty does NOT mean safe — first-seen protection below
                    // still guards models with no touch history.
                    let act = adapter.activity(&self.client, base).await.ok().flatten();
                    let busy_ids = act.as_ref().map(active_model_ids).unwrap_or_default();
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
                                if busy_ids.iter().any(|b| b == &m.id) {
                                    // #101: actively serving — never idle-unloaded.
                                    continue;
                                }
                                let key = (
                                    backend.to_string(),
                                    base.to_string(),
                                    m.id.clone(),
                                );
                                match touched.get(&key) {
                                    Some(last)
                                        if idle_secs > 0.0
                                            && last.elapsed().as_secs_f64() < idle_secs =>
                                    {
                                        continue;
                                    }
                                    None => {
                                        // #101: first sighting of this model —
                                        // record a fresh touch now so it earns
                                        // one full idle window before it is ever
                                        // sweepable. A brand-new or never-touched
                                        // model is never unloaded mid-flight.
                                        self.last_touched
                                            .lock()
                                            .await
                                            .insert(key, Instant::now());
                                        continue;
                                    }
                                    _ => {}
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

                // #63: the managed-engine sweep runs for every adapter, not a
                // single engine name. An engine that cannot report activity
                // (Ok(None)) carries no busy ids and no pressure data, so its
                // sweep is inert — nothing is fabricated for it.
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
                    Ok(Some(a)) => Some(a),
                    Ok(None) => None,
                    Err(e) => {
                        unloaded.push(json!({ "backend": base, "error": e.to_string() }));
                        continue;
                    }
                };
                let busy_ids = act.as_ref().map(active_model_ids).unwrap_or_default();

                // Issue #17: pressure-aware preemption — beat the engine to
                // the victim pick. When used memory is above the soft
                // ceiling ratio, unload the largest idle model on this host
                // (never one with active streams, never pinned) and skip
                // the regular idle sweep: one victim per sweep per host.
                // Engines without pressure data (None, or soft_bytes == 0)
                // take no action.
                if let Some(act) = &act {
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

    /// Test seam (#101): backdate the touch record for one
    /// (backend, control_url, model_id) so the next sweep treats it as
    /// idle-expired. Hidden from docs; production code never ages touches.
    #[doc(hidden)]
    pub async fn age_last_touched(
        &self,
        backend: &str,
        control_url: &str,
        model_id: &str,
        age: Duration,
    ) {
        let key = (
            backend.to_string(),
            control_url.to_string(),
            model_id.to_string(),
        );
        if let Some(last) = self.last_touched.lock().await.get_mut(&key) {
            *last = Instant::now()
                .checked_sub(age)
                .unwrap_or_else(Instant::now);
        }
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
                let fits_ceiling = host_ram_memory_signal(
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
                // #63: the per-model busy map comes from whichever adapter
                // reports it; engines that cannot report simply have no busy
                // entries (nothing fabricated).
                match adapter.activity(&self.client, base).await {
                    Ok(Some(act)) => {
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
                    Ok(None) => {}
                    Err(e) => {
                        errors.push(json!({ "backend": base, "error": e.to_string() }));
                        continue;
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
                    // pinned/default is whatever the engine itself reports in
                    // models(); adapters that cannot report those flags leave
                    // them false, so only engines with the concept are skipped.
                    if m.pinned || m.is_default {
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

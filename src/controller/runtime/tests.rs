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

#[tokio::test]
async fn managed_workers_recover_and_respect_router_inflight_before_engine_stats_catch_up() {
    let online = Arc::new(AtomicBool::new(false));
    let engine = |up: Arc<AtomicBool>| {
        Router::new()
            .route(
                "/admin/api/models",
                any(move || {
                    let up = up.load(Ordering::SeqCst);
                    async move {
                        if !up {
                            return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                        }
                        Ok(axum::Json(
                            json!({"models":[{"id":"m","loaded":true,"actual_size":gib(1)}]}),
                        ))
                    }
                }),
            )
            .route(
                "/admin/api/activity",
                any(|| async {
                    axum::Json(json!({"active_models": {
                        "model_memory_used": gib(1),
                        "model_memory_max": gib(32),
                        "total_active_requests": 0,
                        "models": []
                    }}))
                }),
            )
    };
    let a = start_mock(engine(online.clone())).await;
    let b = start_mock(engine(Arc::new(AtomicBool::new(true)))).await;
    let ctl = Controller::new(json!({"models":{"m":{"placements":[
        {"host":"a","backend":"omlx","model_id":"m","control_url":a,"max_parallel":1},
        {"host":"b","backend":"omlx","model_id":"m","control_url":b,"max_parallel":1}
    ]}}}));
    for (up, active, expected) in [
        (false, 0, "b"),
        (true, 0, "a"),
        (true, 1, "b"),
        (false, 0, "b"),
    ] {
        online.store(up, Ordering::SeqCst);
        let inflight = HashMap::from([("a".into(), active)]);
        let (status, decision) = ctl
            .ensure_with_affinity("m", None, true, true, &inflight, Some("a"))
            .await;
        assert_eq!(status, 200, "{decision}");
        assert_eq!(decision["host"], expected, "online={up} inflight={active}");
        let (status, strict) = ctl
            .ensure_placement("m", None, true, true, &inflight, HostChoice::Require("a"))
            .await;
        if up {
            assert_eq!(status, 200);
            assert_eq!(strict["host"], "a");
        } else {
            assert_ne!(status, 200, "must not load a peer: {strict}");
            assert_ne!(strict["host"], "b");
        }
    }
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
        .route("/upstream/{id}/slots", any(|| async { axum::Json(json!([{"task":[]}])) }))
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
// idle-unloaded, while a non-standby model on the same host is. #101: a
// first-seen model is never unloaded by the sweep that first sees it —
// prime the touch records, then age the cold model past the window.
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
    // Prime touch records via first-seen protection (#101).
    let primed = ctl.sweep(None).await;
    assert!(primed["unloaded"].as_array().unwrap().is_empty(), "{primed}");
    ctl.age_last_touched("llama_swap", &base, "cold", Duration::from_secs(960)).await;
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

// #63: scoring must take a non-oMLX engine's in-flight load through the
// adapter's activity() trait method. A llama_swap host whose running
// model's `/upstream/<id>/slots` endpoint reports a busy slot must score
// below an otherwise identical idle host — the engine name is not
// special-cased in the scoring path, and the figure comes from the adapter,
// not a hardcoded omlx client (#99 probe shape).
#[tokio::test]
async fn llama_swap_busy_slots_score_below_idle_via_adapter_activity() {
    let idle_base = start_mock(llama_swap_mock()).await;
    let busy_base = start_mock(
        Router::new()
            .route(
                "/v1/models",
                any(|| async { axum::Json(json!({"data": [{"id": "m"}]})) }),
            )
            .route(
                "/running",
                any(|| async { axum::Json(json!({"running": [{"model": "m", "state": "ready"}]})) }),
            )
            .route(
                "/upstream/m/slots",
                any(|| async { axum::Json(json!([{"id": 0, "task": [{"id": 0, "question": "hi"}]}])) }),
            ),
    )
    .await;
    let busy_p = json!({"host": "busy", "backend": "llama_swap", "model_id": "m", "control_url": busy_base});
    let idle_p = json!({"host": "idle", "backend": "llama_swap", "model_id": "m", "control_url": idle_base});
    let controllable: Vec<&Value> = vec![&busy_p, &idle_p];
    let mut node_vitals = HashMap::new();
    node_vitals.extend(vitals("busy", 10.0, 64.0));
    node_vitals.extend(vitals("idle", 10.0, 64.0));
    let ctl = Controller::new(json!({}));
    let (ranked, _errors, excluded) = ctl
        .score_placements(
            &controllable,
            5.0,
            10.0,
            &node_vitals,
            85.0,
            &HashMap::new(),
            &HashMap::new(),
            None,
        )
        .await;
    assert!(excluded.is_empty(), "{excluded:?}");
    let score_of = |host: &str| {
        ranked
            .iter()
            .find(|(_, p, _)| p["host"] == host)
            .map(|(s, _, _)| *s)
            .unwrap_or_else(|| panic!("missing ranked placement for {host}"))
    };
    assert!(
        score_of("busy") < score_of("idle"),
        "busy {} must score below idle {} via adapter-reported slot load",
        score_of("busy"),
        score_of("idle")
    );
}

#[test]
fn format_probe_error_preserves_os_cause_chain() {
    for (kind, needle) in [
        (std::io::ErrorKind::ConnectionRefused, "refused"),
        (std::io::ErrorKind::TimedOut, "timed out"),
        (std::io::ErrorKind::PermissionDenied, "permission"),
    ] {
        let io_err = std::io::Error::new(kind, format!("mock {needle}"));
        let err = anyhow::Error::new(io_err)
            .context("error sending request for url (http://10.0.0.50:1235/api/v0/models)");
        let formatted = format_probe_error(&err);
        assert!(
            formatted.contains("error sending request for url"),
            "missing outer context: {formatted}"
        );
        assert!(
            formatted.to_ascii_lowercase().contains(needle),
            "missing inner OS cause '{needle}': {formatted}"
        );
    }
}

#[test]
fn strip_disproven_lan_privacy_hints_removes_hint_when_same_ip_is_reachable() {
    let mut map = Map::new();
    map.insert(
        "framework/llama_swap".into(),
        json!({
            "control_url": "http://10.0.0.50:8080",
            "error": null,
        }),
    );
    map.insert(
        "framework/lmstudio".into(),
        json!({
            "control_url": "http://10.0.0.50:1235",
            "error": "error sending request for url (http://10.0.0.50:1235/api/v0/models): operation timed out",
            "hint": "possible macOS Local Network Privacy block",
        }),
    );
    strip_disproven_lan_privacy_hints(&mut map);
    assert!(
        map["framework/lmstudio"].get("hint").is_none(),
        "hint must be stripped when another port on 10.0.0.50 succeeded"
    );

    // When all backends on that IP failed, keep the hint.
    let mut all_down = Map::new();
    all_down.insert(
        "framework/lmstudio".into(),
        json!({
            "control_url": "http://10.0.0.50:1235",
            "error": "error sending request for url (http://10.0.0.50:1235/api/v0/models): operation timed out",
            "hint": "possible macOS Local Network Privacy block",
        }),
    );
    strip_disproven_lan_privacy_hints(&mut all_down);
    assert!(
        all_down["framework/lmstudio"].get("hint").is_some(),
        "hint must remain when no backend on 10.0.0.50 succeeded"
    );
}

// ---- issue #142: probe backoff + time-bounded degraded→down ----

#[test]
fn failing_but_stamping_probes_go_down_from_last_success_not_stamp_age() {
    let now = 1_000_000.0;
    // A dead host whose probe keeps failing but keeps stamping `probed_at`
    // fresh: stamp age must never hold it degraded past the down window.
    let mut backends = Map::new();
    backends.insert(
        "h/omlx".into(),
        json!({"host": "h", "error": "connection refused", "probed_at": now}),
    );

    // 200s since the last successful ok → degraded (within the cap).
    let mut health = HashMap::from([(
        "h".to_string(),
        HostHealthState {
            last_ok_ts: Some(now - 200.0),
            down_since_ts: None,
        },
    )]);
    let hh = derive_host_health(&backends, &mut health, now);
    assert_eq!(hh["h"].state, "degraded");
    assert_eq!(hh["h"].down_since, None);

    // > HEALTH_DOWN_AFTER_S since the last successful ok → down, even though
    // the newest probe stamp is fresh (failing-but-stamping probes).
    let mut health = HashMap::from([(
        "h".to_string(),
        HostHealthState {
            last_ok_ts: Some(now - HEALTH_DOWN_AFTER_S - 1.0),
            down_since_ts: None,
        },
    )]);
    let hh = derive_host_health(&backends, &mut health, now);
    assert_eq!(hh["h"].state, "down");
    assert_eq!(
        hh["h"].down_since,
        Some(now - HEALTH_DOWN_AFTER_S - 1.0),
        "down_since must be the last known-good instant"
    );

    // Up-window semantics unchanged: a fresh successful probe is up; an ok
    // probe older than the up window degrades (while inside the down cap).
    let mut ok_backends = Map::new();
    ok_backends.insert(
        "h/omlx".into(),
        json!({"host": "h", "error": null, "probed_at": now}),
    );
    let mut health = HashMap::new();
    let hh = derive_host_health(&ok_backends, &mut health, now);
    assert_eq!(hh["h"].state, "up");

    let mut stale_ok = Map::new();
    stale_ok.insert(
        "h/omlx".into(),
        json!({
            "host": "h",
            "error": null,
            "probed_at": now - HEALTH_UP_WINDOW_S - 1.0,
        }),
    );
    let mut health = HashMap::new();
    let hh = derive_host_health(&stale_ok, &mut health, now);
    assert_eq!(hh["h"].state, "degraded");

    // Never-ok host: stamp age remains the only signal (unchanged fallback).
    let mut health = HashMap::new();
    let later = now + 29.0; // stale_ok stamp is 60s old here: > up window, < down cap
    let hh = derive_host_health(&stale_ok, &mut health, later);
    assert_eq!(hh["h"].state, "degraded");
    let hh = derive_host_health(&stale_ok, &mut health, now + 331.0 + 30.0);
    assert_eq!(hh["h"].state, "down", "never-ok host goes down on stamp age");
}

#[test]
fn probe_backoff_delay_is_exponential_and_capped() {
    assert_eq!(probe_backoff_delay_s(1), 4.0);
    assert_eq!(probe_backoff_delay_s(2), 8.0);
    assert_eq!(probe_backoff_delay_s(3), 16.0);
    assert_eq!(probe_backoff_delay_s(4), 32.0);
    assert_eq!(probe_backoff_delay_s(5), 60.0, "must cap at PROBE_BACKOFF_MAX_S");
    assert_eq!(probe_backoff_delay_s(50), 60.0);
}

#[tokio::test]
async fn dead_backend_probe_frequency_backs_off() {
    // Claim a free port and release it: probes hit connection-refused fast.
    let port = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let url = format!("http://127.0.0.1:{port}");
    let ctl = Controller::new(json!({"models":{"m":{"placements":[
        {"host":"dead","backend":"omlx","model_id":"m","control_url":url}
    ]}}}));

    // First pass: the probe fails and records a backoff deadline in the future.
    let s1 = ctl.state().await;
    let err1 = s1["backends"]["dead/omlx"]["error"]
        .as_str()
        .expect("dead endpoint must fail the probe")
        .to_string();
    let first_deadline;
    {
        let bo = ctl.probe_backoff.lock().await;
        let b = bo.get("dead/omlx").expect("failure must be recorded");
        assert_eq!(b.fails, 1);
        assert!(b.next_probe_ts > now_ts(), "backoff window must be in the future");
        first_deadline = b.next_probe_ts;
    }

    // Immediate second pass: inside the backoff window the cached failure is
    // re-served WITHOUT re-probing (fails stays 1, deadline unchanged).
    let s2 = ctl.state().await;
    assert_eq!(
        s2["backends"]["dead/omlx"]["error"].as_str(),
        Some(err1.as_str()),
        "cached failure entry must be re-served during backoff"
    );
    assert!(s2["backends"]["dead/omlx"]["probed_at"]
        .as_f64()
        .is_some_and(|t| t >= now_ts() - 1.0));
    {
        let bo = ctl.probe_backoff.lock().await;
        let b = bo.get("dead/omlx").unwrap();
        assert_eq!(b.fails, 1, "skipped probe must not count as a probe");
        assert_eq!(b.next_probe_ts, first_deadline);
    }

    // After the window elapses the backend is probed again; a second failure
    // doubles the delay (backoff actually backs off).
    ctl.probe_backoff.lock().await
        .get_mut("dead/omlx")
        .unwrap()
        .next_probe_ts = 0.0;
    let _s3 = ctl.state().await;
    let bo = ctl.probe_backoff.lock().await;
    let b = bo.get("dead/omlx").unwrap();
    assert_eq!(b.fails, 2, "expired window must re-probe");
    let delay = b.next_probe_ts - now_ts();
    assert!(
        delay > probe_backoff_delay_s(1),
        "second failure must extend the window: delay={delay}"
    );
}

#[tokio::test]
async fn recovered_backend_clears_backoff_and_probes_every_pass() {
    let online = Arc::new(AtomicBool::new(false));
    let online_probe = online.clone();
    let engine = Router::new()
        .route(
            "/admin/api/models",
            any(move || {
                let up = online_probe.load(Ordering::SeqCst);
                async move {
                    if !up {
                        return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                    }
                    Ok(axum::Json(json!({"models":[]}) ))
                }
            }),
        )
        .route(
            "/admin/api/activity",
            any(|| async {
                axum::Json(json!({"active_models": {
                    "model_memory_used": gib(1),
                    "model_memory_max": gib(32),
                    "total_active_requests": 0,
                    "models": []
                }}))
            }),
        );
    let url = start_mock(engine).await;
    let ctl = Controller::new(json!({"models":{"m":{"placements":[
        {"host":"h","backend":"omlx","model_id":"m","control_url":url,"max_parallel":1}
    ]}}}));

    // Failure records backoff.
    let _ = ctl.state().await;
    assert!(ctl.probe_backoff.lock().await.contains_key("h/omlx"));

    // Recovery: expire the window, probe succeeds, backoff entry is cleared.
    online.store(true, Ordering::SeqCst);
    ctl.probe_backoff.lock().await
        .get_mut("h/omlx")
        .unwrap()
        .next_probe_ts = 0.0;
    let s = ctl.state().await;
    assert!(s["backends"]["h/omlx"]["error"].is_null());
    assert!(
        !ctl.probe_backoff.lock().await.contains_key("h/omlx"),
        "a successful probe must clear the backoff"
    );

    // Host reads up on the health payload.
    let s = ctl.state().await;
    let health = s["nodes"]["h"]["health"].as_str().unwrap_or("");
    assert_eq!(health, "up");
}

#[tokio::test]
async fn reliability_reload_reprobes_replaced_backend_without_falsifying_freshness() {
    let failed = start_mock(Router::new()).await;
    let repaired = start_mock(llama_swap_mock()).await;
    let config = |url: &str| json!({"models":{"m":{"placements":[
        {"host":"h","backend":"llama_swap","model_id":"m","control_url":url}
    ]}}});
    let ctl = Controller::new(config(&failed));
    let first = ctl.state().await;
    assert!(first["backends"]["h/llama_swap"]["error"].is_string());
    let cached = ctl.state().await;
    assert_eq!(first["backends"]["h/llama_swap"]["probed_at"], cached["backends"]["h/llama_swap"]["probed_at"]);
    assert!(cached["ts"].as_f64().unwrap() >= first["ts"].as_f64().unwrap());
    ctl.reload(config(&repaired)).await;
    let next = ctl.state().await;
    assert!(next["backends"]["h/llama_swap"]["error"].is_null(), "{next}");
}

#[test]
fn reconnect_never_seen_host_ages_out_and_recovers() {
    let mut health = HashMap::new();
    let probe = |at, error: Option<&str>| Map::from_iter([(
        "peer/engine".into(),
        json!({"host":"peer", "probed_at":at, "error":error}),
    )]);
    for now in [100.0, 240.0, 400.0, 401.0, 600.0] {
        let state = derive_host_health(&probe(now, Some("no route")), &mut health, now);
        let expected = if now <= 400.0 { "degraded" } else { "down" };
        assert_eq!(state["peer"].state, expected, "at {now}");
        assert_eq!(health["peer"].last_ok_ts, None);
        assert_eq!(state["peer"].down_since, None);
    }
    let recovered = derive_host_health(&probe(601.0, None), &mut health, 601.0);
    assert_eq!(recovered["peer"].state, "up");
    assert_eq!(health["peer"].down_since_ts, None);
    let lost = derive_host_health(&probe(603.0, Some("offline")), &mut health, 603.0);
    assert_eq!(lost["peer"].state, "degraded");
    let down = derive_host_health(&probe(902.0, Some("offline")), &mut health, 902.0);
    assert_eq!(down["peer"].down_since, Some(601.0));
}

#[test]
fn reconnect_failed_sibling_cannot_refresh_a_stale_success() {
    let mut health = HashMap::new();
    let mut backends = Map::from_iter([
        ("peer/one".into(), json!({"host":"peer","probed_at":100.0,"error":null})),
        ("peer/two".into(), json!({"host":"peer","probed_at":110.0,"error":"no route"})),
    ]);
    assert_eq!(derive_host_health(&backends, &mut health, 110.0)["peer"].state, "up");
    assert_eq!(health["peer"].last_ok_ts, Some(100.0));
    for (now, expected) in [(141.0, "degraded"), (401.0, "down")] {
        backends.get_mut("peer/two").unwrap()["probed_at"] = json!(now);
        assert_eq!(derive_host_health(&backends, &mut health, now)["peer"].state, expected);
    }
    backends.get_mut("peer/one").unwrap()["probed_at"] = json!(402.0);
    assert_eq!(derive_host_health(&backends, &mut health, 402.0)["peer"].state, "up");
}

#[tokio::test]
async fn reconnect_diagnostics_probe_all_engines_without_host_vitals_or_ssh() {
    let engine = start_mock(llama_swap_mock()).await;
    let ctl = Arc::new(Controller::new(json!({"models":{"m":{"placements":[
        {"host":"a","backend":"llama_swap","model_id":"m","control_url":engine},
        {"host":"b","backend":"llama_swap","model_id":"m","control_url":engine}
    ]}}})));
    let base = start_mock(crate::controller::make_router(ctl.clone(), None)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let state: Value = client.get(format!("{base}/state?backends_only=true"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(state["backends"].as_object().unwrap().len(), 2);
    assert!(state.get("nodes").is_none());
    assert!(ctl.vitals_cache.lock().await.is_none());
    assert!(ctl.host_health.lock().await.is_empty());
}

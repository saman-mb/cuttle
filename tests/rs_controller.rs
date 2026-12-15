use axum::{
    extract::State,
    http::{Method, StatusCode, Uri},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use cuttle::controller::{make_router, Controller};
use cuttle::controller::runtime::{derive_host_health, HostHealthState};
use cuttle::status::{
    render_status_human, render_status_json, DecisioningStatus, HostSummary, StatusSnapshot,
};
use cuttle::proc;
use cuttle::render::render_controller;
use cuttle::schema::load_and_validate;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[derive(Default)]
struct MockEngine {
    routes: HashMap<(String, String), (StatusCode, Value)>,
    unloads: Vec<String>,
    loads: Vec<String>,
}

async fn start_mock(state: Arc<Mutex<MockEngine>>) -> String {
    async fn handler(
        State(st): State<Arc<Mutex<MockEngine>>>,
        method: Method,
        uri: Uri,
    ) -> impl IntoResponse {
        let path = uri.path().to_string();
        let mut g = st.lock().unwrap();
        if method == Method::POST {
            if let Some(id) = path.strip_prefix("/api/models/unload/") {
                g.unloads.push(id.to_string());
                return (StatusCode::OK, "ok").into_response();
            }
            if let Some(rest) = path.strip_prefix("/admin/api/models/") {
                if let Some(id) = rest.strip_suffix("/unload") {
                    g.unloads.push(id.to_string());
                    return (StatusCode::OK, Json(json!({"ok": true}))).into_response();
                }
                if let Some(id) = rest.strip_suffix("/load") {
                    g.loads.push(id.to_string());
                    return (StatusCode::OK, Json(json!({"ok": true}))).into_response();
                }
            }
        }
        if method == Method::GET && path == "/admin/api/models" && !g.loads.is_empty() {
            return (
                StatusCode::OK,
                Json(json!({
                    "models": [
                        {"id": "small", "loaded": false, "actual_size": 10 * 1024u64.pow(3)},
                        {"id": "solo", "loaded": false, "is_loading": true, "actual_size": 180 * 1024u64.pow(3)}
                    ]
                })),
            )
                .into_response();
        }
        if let Some((code, body)) = g.routes.get(&(method.to_string(), path)) {
            (*code, Json(body.clone())).into_response()
        } else {
            (StatusCode::NOT_FOUND, Json(json!({}))).into_response()
        }
    }
    let app = Router::new()
        .route("/{*rest}", any(handler))
        .with_state(state);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://127.0.0.1:{port}")
}

fn single_mac_controller() -> Controller {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("single-mac")
        .join("cluster.yaml");
    let site = load_and_validate(path).unwrap();
    Controller::new(render_controller(&site).unwrap())
}

#[tokio::test]
async fn unknown_model_resilient_state_and_cloud_skip() {
    let ctl = single_mac_controller();
    let (code, _) = ctl.ensure("does-not-exist", None, false).await;
    assert_eq!(code, 404);

    let st = ctl.state().await;
    assert!(st["backends"].is_object());

    let (code2, body2) = ctl.ensure("cloud-glm-5.3", None, false).await;
    assert_eq!(code2, 200);
    assert_eq!(body2["status"], "cloud_or_unmanaged");
}

#[tokio::test]
async fn llama_swap_unload_sweep_and_generic_ensure() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/running".into()),
        (StatusCode::OK, json!({"running": [{"model": "m", "state": "ready"}]})),
    );
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/v1/models".into()),
        (StatusCode::OK, json!({"data": [{"id": "m"}]})),
    );
    let base = start_mock(st.clone()).await;

    let make = |backend: &str, manual: bool| {
        Controller::new(json!({
            "models": {
                "m": {
                    "memory_gb": 1,
                    "placements": [{
                        "host": "h",
                        "backend": backend,
                        "model_id": "m",
                        "control_url": base,
                        "manual": manual,
                    }]
                }
            },
            "idle_minutes": 15,
            "headroom_gb": 8,
            "wait_ms": {"normal": 1000},
        }))
    };

    let (code, body) = make("llama_swap", false).unload("m").await;
    assert_eq!(code, 200);
    assert_eq!(body["status"], "unloaded");
    assert_eq!(st.lock().unwrap().unloads, vec!["m"]);

    // Idempotent when not loaded
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/running".into()),
        (StatusCode::OK, json!({"running": []})),
    );
    let (code, body) = make("llama_swap", false).unload("m").await;
    assert_eq!(code, 200);
    assert_eq!(body["status"], "not_loaded");

    // Manual backend refuses
    let (code, body) = make("mtplx", true).unload("m").await;
    assert_eq!(code, 409);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("no controllable placement"));

    // State exposes capabilities
    let state = make("llama_swap", false).state().await;
    assert_eq!(
        state["backends"]["h/llama_swap"]["capabilities"],
        json!({"load": false, "unload": true, "supervise": false})
    );

    // ensure accepts available on llama_swap, generic, unknown
    for b in ["llama_swap", "generic", "some-unknown-engine"] {
        let (c, p) = make(b, false).ensure("m", None, false).await;
        assert_eq!(c, 200);
        assert_eq!(p["status"], "available");
    }

    // sweep skips recently-ensured llama_swap models (respects idle_minutes)
    st.lock().unwrap().unloads.clear();
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/running".into()),
        (StatusCode::OK, json!({"running": [{"model": "m", "state": "ready"}]})),
    );
    let ctl_active = make("llama_swap", false);
    let (c, _) = ctl_active.ensure("m", None, false).await;
    assert_eq!(c, 200);
    let sw_skip = ctl_active.sweep(None).await;
    assert!(sw_skip["unloaded"].as_array().unwrap().is_empty(), "must not unload active llama_swap: {sw_skip}");

    // sweep evicts swappable models once their touch record has aged past
    // the idle window (#101: a first-seen model is no longer evicted on the
    // first sweep — it must earn one full idle window first).
    st.lock().unwrap().unloads.clear();
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/running".into()),
        (StatusCode::OK, json!({"running": [{"model": "m", "state": "ready"}]})),
    );
    let ctl_aged = make("llama_swap", false);
    let (c, _) = ctl_aged.ensure("m", None, false).await;
    assert_eq!(c, 200);
    ctl_aged
        .age_last_touched("llama_swap", &base, "m", Duration::from_secs(960))
        .await;
    let sw = ctl_aged.sweep(None).await;
    assert_eq!(sw["unloaded"][0]["model"], "m");
    assert_eq!(st.lock().unwrap().unloads, vec!["m"]);
}

/// #101: a first-seen loaded llama_swap model — one this controller has never
/// touched — is never unloaded by the first sweep; it becomes sweepable only
/// after its touch record ages past the idle window.
#[tokio::test]
async fn llama_swap_sweep_protects_first_seen_model_until_idle_window_elapses() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": [{"model": "m", "state": "ready"}]})),
        );
    }
    let base = start_mock(st.clone()).await;
    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_swap",
                    "model_id": "m",
                    "control_url": base,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    // First sweep: no touch history exists yet — the model must survive and
    // gain a fresh touch record instead of being unloaded mid-flight.
    let sw1 = ctl.sweep(None).await;
    assert!(
        sw1["unloaded"].as_array().unwrap().is_empty(),
        "first-seen model must never be unloaded by the first sweep: {sw1}"
    );
    assert!(st.lock().unwrap().unloads.is_empty());

    // Second sweep: the touch recorded moments ago is still inside the idle
    // window — still protected.
    let sw2 = ctl.sweep(None).await;
    assert!(
        sw2["unloaded"].as_array().unwrap().is_empty(),
        "freshly touched model must stay hot inside the idle window: {sw2}"
    );
    assert!(st.lock().unwrap().unloads.is_empty());

    // Age the touch past the 15-minute idle window: now legitimately sweepable.
    ctl.age_last_touched("llama_swap", &base, "m", Duration::from_secs(960))
        .await;
    let sw3 = ctl.sweep(None).await;
    assert_eq!(sw3["unloaded"][0]["model"], "m", "{sw3}");
    assert_eq!(st.lock().unwrap().unloads, vec!["m"]);
}

/// #101: a model with live in-flight requests — reported through the
/// adapter's activity (raw["models"] from /running + /upstream/<id>/slots,
/// the #99 probe shape) — is never idle-unloaded, even when its touch record
/// has aged past the idle window.
#[tokio::test]
async fn llama_swap_sweep_never_unloads_a_busy_model_even_when_idle_expired() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": [{"model": "m", "state": "ready"}]})),
        );
        g.routes.insert(
            ("GET".into(), "/upstream/m/slots".into()),
            (StatusCode::OK, json!([{"id": 0, "task": []}])),
        );
    }
    let base = start_mock(st.clone()).await;
    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_swap",
                    "model_id": "m",
                    "control_url": base,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    // Prime a touch record via first-seen protection (idle upstream: the
    // first sweep records the touch instead of unloading), then backdate it
    // past the 15-minute idle window.
    let sw1 = ctl.sweep(None).await;
    assert!(sw1["unloaded"].as_array().unwrap().is_empty(), "{sw1}");
    ctl.age_last_touched("llama_swap", &base, "m", Duration::from_secs(960))
        .await;

    // The model is idle-expired on paper but now has a live in-flight
    // request — without the #101 busy guard the aged touch would unload it.
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/upstream/m/slots".into()),
        (StatusCode::OK, json!([{"id": 0, "task": [{"id": 0}]}])),
    );
    let sw2 = ctl.sweep(None).await;
    assert!(
        sw2["unloaded"].as_array().unwrap().is_empty(),
        "busy model must never be unloaded even when idle-expired: {sw2}"
    );
    assert!(st.lock().unwrap().unloads.is_empty());

    // Sanity: with no in-flight work (busy slot gone) the aged model IS
    // sweepable — the guard is the activity signal, not the fixture.
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/upstream/m/slots".into()),
        (StatusCode::OK, json!([{"id": 0, "task": []}])),
    );
    let sw3 = ctl.sweep(None).await;
    assert_eq!(sw3["unloaded"][0]["model"], "m", "{sw3}");
    assert_eq!(st.lock().unwrap().unloads, vec!["m"]);
}


#[tokio::test]
async fn omlx_unload_all_and_fail_closed_busy_and_sweep() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    let old_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        - 3600.0;
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/admin/api/models".into()),
        (
            StatusCode::OK,
            json!({
                "models": [
                    {"id": "A", "loaded": true, "actual_size": 10 * 1024u64.pow(3)},
                    {"id": "B", "loaded": true, "actual_size": 10 * 1024u64.pow(3), "last_access": old_ts},
                    {"id": "C", "loaded": true, "pinned": true},
                    {"id": "D", "loaded": true, "is_default": true}
                ]
            }),
        ),
    );
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/admin/api/activity".into()),
        (
            StatusCode::OK,
            json!({
                "active_models": {
                    "total_active_requests": 2,
                    "models": [{"id": "A", "active_requests": 2}]
                }
            }),
        ),
    );
    let base = start_mock(st.clone()).await;

    let make_m = |mid: &str| {
        json!({
            "memory_gb": 10,
            "placements": [{
                "host": "h",
                "backend": "omlx",
                "model_id": mid,
                "control_url": base,
            }]
        })
    };
    let ctl = Controller::new(json!({
        "models": {"a": make_m("A"), "b": make_m("B"), "c": make_m("C"), "d": make_m("D")},
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    // Busy model A refuses unload with 409
    let (code, _) = ctl.unload("a").await;
    assert_eq!(code, 409);

    // unload_all skips A (busy) and C/D (pinned/default), unloads B
    let res = ctl.unload_all().await;
    assert_eq!(st.lock().unwrap().unloads, vec!["B"]);
    assert_eq!(res["freed_gb"], 10.0);
    assert_eq!(res["busy"][0]["id"], "A");
    assert_eq!(res["skipped"].as_array().unwrap().len(), 2);

    // When zero active requests, sweep evicts B (idle > 15m)
    st.lock().unwrap().unloads.clear();
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/admin/api/activity".into()),
        (
            StatusCode::OK,
            json!({"active_models": {"total_active_requests": 0, "models": []}}),
        ),
    );
    let sw = ctl.sweep(None).await;
    assert_eq!(sw["unloaded"][0]["id"], "B");
}

// Issue #17: pressure-aware preemption. Mock oMLX host with a big idle model
// and a small model with active streams; `soft_bytes` drives the pressure
// verdict (None = backend reports no pressure data at all).
async fn pressure_sweep_env(used_gib: u64, soft_bytes: Option<u64>) -> (Arc<Mutex<MockEngine>>, String) {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [
                    {"id": "big", "loaded": true, "actual_size": 90 * 1024u64.pow(3)},
                    {"id": "small", "loaded": true, "actual_size": 10 * 1024u64.pow(3)}
                ]}),
            ),
        );
        let mut active = json!({
            "model_memory_used": used_gib * 1024u64.pow(3),
            "model_memory_max": 200 * 1024u64.pow(3),
            "total_active_requests": 1,
            "models": [{"id": "small", "active_requests": 1}]
        });
        if let Some(soft) = soft_bytes {
            active["memory_pressure"] =
                json!({"soft_bytes": soft, "pressure_level": "warning"});
        }
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (StatusCode::OK, json!({"active_models": active})),
        );
    }
    let base = start_mock(st.clone()).await;
    (st, base)
}

fn pressure_sweep_controller(base: &str) -> Controller {
    let make = |mid: &str, gb: u64| {
        json!({
            "memory_gb": gb,
            "placements": [{"host": "h", "backend": "omlx", "model_id": mid, "control_url": base}]
        })
    };
    Controller::new(json!({
        "models": {"big-model": make("big", 90), "small-model": make("small", 10)},
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }))
}

#[tokio::test]
async fn pressure_preempt_unloads_largest_idle_model_and_logs_decision() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let decisions = dir.path().join("decisions.jsonl");
    std::env::set_var("CUTTLE_DECISION_LOG", &decisions);

    // 90 GiB used of a 100 GiB soft ceiling: above the 85% preempt ratio.
    let (st, base) = pressure_sweep_env(90, Some(100 * 1024u64.pow(3))).await;
    let ctl = pressure_sweep_controller(&base);
    let res = ctl.sweep(None).await;

    // The big IDLE model is the victim; the active small model is untouched.
    assert_eq!(st.lock().unwrap().unloads, vec!["big".to_string()], "{res}");
    assert_eq!(res["unloaded"][0]["id"], "big");
    assert_eq!(res["unloaded"][0]["reason"], "pressure_preempt");
    assert_eq!(res["unloaded"][0]["model"], "big-model");

    // One decision-log line: {event, host, model, pressure}.
    let log = std::fs::read_to_string(&decisions).unwrap();
    let line: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(line["event"], "pressure_preempt");
    assert_eq!(line["host"], "h");
    assert_eq!(line["model"], "big-model");
    assert_eq!(line["pressure"], "warning");
}

#[tokio::test]
async fn pressure_preempt_silent_below_soft_threshold() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let decisions = dir.path().join("decisions.jsonl");
    std::env::set_var("CUTTLE_DECISION_LOG", &decisions);

    // 90 GiB used of a 200 GiB soft ceiling: below the ratio, no action.
    let (st, base) = pressure_sweep_env(90, Some(200 * 1024u64.pow(3))).await;
    let ctl = pressure_sweep_controller(&base);
    let res = ctl.sweep(None).await;

    assert!(st.lock().unwrap().unloads.is_empty(), "{res}");
    assert!(res["unloaded"].as_array().unwrap().is_empty(), "{res}");
    assert!(!decisions.exists(), "no decision line below the soft threshold");
}

#[tokio::test]
async fn pressure_preempt_silent_without_pressure_data() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let decisions = dir.path().join("decisions.jsonl");
    std::env::set_var("CUTTLE_DECISION_LOG", &decisions);

    // Backend reports no memory_pressure at all: never guess.
    let (st, base) = pressure_sweep_env(90, None).await;
    let ctl = pressure_sweep_controller(&base);
    let res = ctl.sweep(None).await;

    assert!(st.lock().unwrap().unloads.is_empty(), "{res}");
    assert!(res["unloaded"].as_array().unwrap().is_empty(), "{res}");
    assert!(!decisions.exists(), "no decision line without pressure data");
}

#[tokio::test]
async fn omlx_ensure_solo_model_evicts_and_loads() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "small", "loaded": true, "actual_size": 10 * 1024u64.pow(3)},
                        {"id": "solo", "loaded": false, "actual_size": 180 * 1024u64.pow(3)}
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": 10 * 1024u64.pow(3),
                        "model_memory_max": 200 * 1024u64.pow(3),
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let base = start_mock(st.clone()).await;
    let ctl = Controller::new(json!({
        "models": {
            "solo": {
                "memory_gb": 180,
                "placements": [{"host": "h", "backend": "omlx", "model_id": "solo", "control_url": base}]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 500},
    }));

    let (code, body) = ctl.ensure("solo", Some(100), false).await;
    assert_eq!(code, 202);
    assert_eq!(body["solo"], true);
    assert_eq!(body["evicted"], json!(["small"]));
    assert_eq!(st.lock().unwrap().loads, vec!["solo"]);
}

#[tokio::test]
async fn supervised_ensure_busy_guard_unload_and_http_routes() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));

    let srv = dir.path().join("srv");
    std::fs::create_dir_all(srv.join("v1")).unwrap();
    std::fs::write(
        srv.join("v1/models"),
        serde_json::to_string(&json!({"data": [{"id": "test-model"}]})).unwrap(),
    )
    .unwrap();
    let port = free_port();
    let command = format!(
        "python3 -m http.server {{port}} --bind 127.0.0.1 --directory {:?}",
        srv.to_string_lossy()
    );

    let ctl = Arc::new(Controller::new(json!({
        "models": {
            "sup-model": {
                "memory_gb": 1,
                "placements": [{
                    "host": "studio",
                    "backend": "llama_cpp",
                    "kind": "supervised",
                    "model_id": "test-model",
                    "control_url": format!("http://127.0.0.1:{port}/v1"),
                    "gateway_url": format!("http://127.0.0.1:{port}/v1"),
                    "manual": false,
                    "command": command,
                    "port": port,
                    "readiness_path": "/v1/models",
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 6000},
    })));

    // Exercise HTTP router too
    let app = make_router(ctl.clone(), None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctl_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    // Cold python startup on a loaded CI runner can outlast one ensure wait;
    // 202 is the contract for that, so poll like a real client until loaded.
    let mut body = Value::Null;
    for _ in 0..40 {
        let resp = client
            .post(format!(
                "http://127.0.0.1:{ctl_port}/ensure?model=sup-model&wait_ms=15000"
            ))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        body = resp.json().await.unwrap();
        if status == reqwest::StatusCode::OK {
            break;
        }
        assert_eq!(status, reqwest::StatusCode::ACCEPTED, "{body}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(body["status"], "loaded", "{body}");
    assert!(proc::alive("studio-llama_cpp"));

    // Open a live TCP connection -> unload refuses with 409
    let conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (code, body) = ctl.unload("sup-model").await;
    assert_eq!(code, 409, "{body}");
    drop(conn);

    tokio::time::sleep(Duration::from_millis(300)).await;
    let (code, body) = ctl.unload("sup-model").await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["status"], "unloaded");
    assert!(!proc::alive("studio-llama_cpp"));
}

/// A blocking listener that accepts connections and never writes a byte: the
/// shape of a machine that is asleep or blackholed (ARP resolves, no RST, no RST
/// means no fast failure). Regression guard for probe timeouts: the adapter
/// layer must keep passing a short per-request timeout to get_json/post_text,
/// because the controller's own reqwest client has none.
fn start_stall_server() -> String {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept() {
            held.push(sock);
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn state_probe_does_not_hang_on_stalled_backend() {
    let base = start_stall_server();
    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_swap",
                    "model_id": "m",
                    "control_url": base,
                    "manual": false,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 50},
    }));

    let started = std::time::Instant::now();
    let state = tokio::time::timeout(Duration::from_secs(8), ctl.state())
        .await
        .expect("state() hung on a stalled backend - probe client needs a timeout");
    let elapsed = started.elapsed();

    let err = &state["backends"]["h/llama_swap"]["error"];
    assert!(!err.is_null(), "expected a probe error, got {state}");
    assert!(
        elapsed < Duration::from_secs(5),
        "probe against a stalled backend took {elapsed:?} - adapters must pass a \
         short per-request timeout to get_json/post_text"
    );
}

fn gib(n: u64) -> u64 {
    n * 1024 * 1024 * 1024
}

fn omlx_controller(base: &str, mid: &str, headroom: f64) -> Controller {
    Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 34,
                "placements": [{
                    "host": "h",
                    "backend": "omlx",
                    "model_id": mid,
                    "control_url": base,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": headroom,
        "wait_ms": {"normal": 1500},
    }))
}

fn two_host_controller(first: &str, second: &str, headroom: f64) -> Controller {
    Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 34,
                "placements": [
                    {"host": "h1", "backend": "omlx", "model_id": "qwen", "control_url": first},
                    {"host": "h2", "backend": "omlx", "model_id": "qwen", "control_url": second},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": headroom,
        "wait_ms": {"normal": 1500},
    }))
}

#[tokio::test]
async fn omlx_ensure_refuses_when_the_soft_limit_leaves_no_room() {
    // The exact live incident: GLM loaded at 190 GiB, oMLX soft limit 201 GiB,
    // qwen4-35b is 34 GiB. The old code used model_memory_max (240) and
    // green-lit the load; oMLX then evicted the serving model mid-stream.
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "qwen", "loaded": false, "actual_size": gib(34)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(190),
                        "model_memory_max": gib(240),
                        "memory_pressure": {"soft_bytes": gib(201), "hard_bytes": gib(217)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let base = start_mock(st.clone()).await;
    let ctl = omlx_controller(&base, "qwen", 8.0);

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(
        code, 409,
        "190+34+8 = 232 GiB must exceed the 201 GiB soft limit, got {body}"
    );
    let err = body["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("memory"),
        "refusal must name memory: {err}"
    );
    assert!(
        err.contains("free"),
        "refusal must state the free memory: {err}"
    );
    assert!(
        st.lock().unwrap().loads.is_empty(),
        "a refused load must never reach the engine"
    );
}

#[tokio::test]
async fn omlx_ensure_ceiling_is_the_soft_limit() {
    // used 190 + size 8 + headroom 8 = 206: above the soft limit (201) but
    // below model_memory_max (240). The ceiling must be the soft limit, so
    // this load is refused; without a soft limit the max applies and it loads.
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "qwen", "loaded": false, "actual_size": gib(8)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(190),
                        "model_memory_max": gib(240),
                        "memory_pressure": {"soft_bytes": gib(201), "hard_bytes": gib(217)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let base = start_mock(st.clone()).await;
    let ctl = omlx_controller(&base, "qwen", 8.0);

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(
        code, 409,
        "206 GiB needed must exceed the 201 GiB soft limit even though it fits the max, got {body}"
    );

    // Same engine without a reported soft limit: the max is the ceiling, load proceeds.
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/admin/api/activity".into()),
        (
            StatusCode::OK,
            json!({
                "active_models": {
                    "model_memory_used": gib(190),
                    "model_memory_max": gib(240),
                    "total_active_requests": 0,
                    "models": []
                }
            }),
        ),
    );
    let (code, body) = ctl.ensure("m", None, false).await;
    assert_ne!(code, 409, "without a soft limit the max applies: {body}");
    assert_eq!(
        st.lock().unwrap().loads,
        vec!["qwen".to_string()],
        "the load must reach the engine when the (absent) soft limit falls back to the max"
    );
}

#[tokio::test]
async fn omlx_ensure_serves_from_the_host_with_room() {
    // h1 is nearly full (soft 201, used 190), h2 has room. The placement
    // choice must score live free memory, not take the first placement.
    let st1 = Arc::new(Mutex::new(MockEngine::default()));
    let st2 = Arc::new(Mutex::new(MockEngine::default()));
    for (st, used) in [&st1, &st2].into_iter().zip([190u64, 10]) {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "qwen", "loaded": false, "actual_size": gib(34)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(used),
                        "model_memory_max": gib(240),
                        "memory_pressure": {"soft_bytes": gib(201), "hard_bytes": gib(217)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let first = start_mock(st1.clone()).await;
    let second = start_mock(st2.clone()).await;
    let ctl = two_host_controller(&first, &second, 8.0);

    let (code, body) = ctl.ensure("m", None, false).await;
    assert!(
        code == 200 || code == 202,
        "the load proceeds on the host with room: {code} {body}"
    );
    assert_eq!(
        body["host"], "h2",
        "the host with room must serve: {body}"
    );
    assert!(
        st1.lock().unwrap().loads.is_empty(),
        "the full host must not be touched"
    );
    assert_eq!(st2.lock().unwrap().loads, vec!["qwen".to_string()]);
}

#[tokio::test]
async fn omlx_ensure_loaded_anywhere_is_a_fast_no_op() {
    // The model is already loaded on h1: serve from there, zero memory churn,
    // even though h2 has more free memory.
    let st1 = Arc::new(Mutex::new(MockEngine::default()));
    let st2 = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st1.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "qwen", "loaded": true, "actual_size": gib(34)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(34),
                        "model_memory_max": gib(240),
                        "memory_pressure": {"soft_bytes": gib(201), "hard_bytes": gib(217)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    {
        let mut g2 = st2.lock().unwrap();
        g2.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [{"id": "qwen", "loaded": false, "actual_size": gib(34)}]}),
            ),
        );
    }
    let first = start_mock(st1.clone()).await;
    let second = start_mock(st2.clone()).await;
    let ctl = two_host_controller(&first, &second, 8.0);

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["status"], "loaded", "{body}");
    assert_eq!(body["host"], "h1", "{body}");
    assert!(st1.lock().unwrap().loads.is_empty(), "already loaded");
    assert!(st2.lock().unwrap().loads.is_empty(), "no churn elsewhere");
}

#[tokio::test]
async fn ensure_prefers_idle_placement_over_loaded_busy_omlx() {
    // Mock omlx: model loaded, 90% used (soft 95, max 100) → busy.
    // Mock llama_swap: model available, not loaded → idle.
    // ensure("m", None, false) must return the llama_swap host, not omlx.
    let busy = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = busy.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "m", "loaded": true, "actual_size": gib(100)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(90),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let busy_base = start_mock(busy.clone()).await;

    let idle = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = idle.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let idle_base = start_mock(idle.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 100,
                "placements": [
                    {"host": "busy", "backend": "omlx", "model_id": "m", "control_url": busy_base},
                    {"host": "idle", "backend": "llama_swap", "model_id": "m", "control_url": idle_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "idle", "{body}");
}

#[tokio::test]
async fn ensure_prefers_idle_placement_over_healthy_busy_omlx() {
    // The loaded-busy-omlx fixture above exercises the eviction-exclusion path;
    // this one exercises the score comparison: a healthy-ish omlx host with real
    // headroom (80 used, 95 soft ceiling, model 10 GiB fits → score 15 GiB,
    // NOT eviction-excluded) must still lose to an idle llama_swap placement.
    let busy = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = busy.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "m", "loaded": false, "actual_size": gib(10)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(80),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let busy_base = start_mock(busy.clone()).await;

    let idle = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = idle.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let idle_base = start_mock(idle.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 10,
                "placements": [
                    {"host": "busy", "backend": "omlx", "model_id": "m", "control_url": busy_base},
                    {"host": "idle", "backend": "llama_swap", "model_id": "m", "control_url": idle_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 5,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "idle", "{body}");
}

#[tokio::test]
async fn ensure_busy_unobservable_loses_to_idle_omlx_with_headroom() {
    // llama_swap reports one in-flight request. Idle oMLX still has positive
    // headroom (10 used, 95 soft, model 10 + 5 headroom fits → 85 GiB). The
    // busy unobservable placement must lose.
    let omlx = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = omlx.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [{"id": "m", "loaded": false, "actual_size": gib(10)}]}),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(10),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let omlx_base = start_mock(omlx).await;

    let swap = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = swap.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (
                StatusCode::OK,
                json!({"running": [{"model": "m", "state": "ready", "active_requests": 1}]}),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let swap_base = start_mock(swap).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 10,
                "placements": [
                    {"host": "swap", "backend": "llama_swap", "model_id": "m", "control_url": swap_base},
                    {"host": "omlx", "backend": "omlx", "model_id": "m", "control_url": omlx_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 5,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, true).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "omlx", "{body}");
}

#[tokio::test]
async fn ensure_idle_unobservable_beats_request_busy_omlx() {
    // Same headroom as above, but oMLX has an in-flight request and llama_swap
    // is idle. Spread still prefers the idle unobservable placement.
    let omlx = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = omlx.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [{"id": "m", "loaded": true, "actual_size": gib(10)}]}),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(10),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 1,
                        "models": [{"id": "m", "active_requests": 1}]
                    }
                }),
            ),
        );
    }
    let omlx_base = start_mock(omlx).await;

    let swap = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = swap.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let swap_base = start_mock(swap).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 10,
                "placements": [
                    {"host": "omlx", "backend": "omlx", "model_id": "m", "control_url": omlx_base},
                    {"host": "swap", "backend": "llama_swap", "model_id": "m", "control_url": swap_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 5,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, true).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "swap", "{body}");
}

#[tokio::test]
async fn ensure_idle_omlx_with_headroom_beats_idle_unobservable() {
    // Both placements idle: oMLX with 85 GiB of real headroom must beat the
    // flat idle term of an unobservable llama_swap placement. (The 2 TB idle
    // term this replaces made idle llama_swap win every fresh session,
    // pinning sequential load on the slower host while oMLX sat idle.)
    let omlx = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = omlx.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [{"id": "m", "loaded": false, "actual_size": gib(10)}]}),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(10),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let omlx_base = start_mock(omlx).await;

    let swap = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = swap.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let swap_base = start_mock(swap).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 10,
                "placements": [
                    {"host": "swap", "backend": "llama_swap", "model_id": "m", "control_url": swap_base},
                    {"host": "omlx", "backend": "omlx", "model_id": "m", "control_url": omlx_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 5,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, true).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "omlx", "{body}");
}

#[tokio::test]
async fn ensure_router_inflight_makes_idle_looking_swap_lose_to_omlx() {
    // Engine reports nothing in flight. The router still has a live stream on
    // the llama_swap host, so that host must lose to idle oMLX headroom.
    let omlx = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = omlx.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [{"id": "m", "loaded": false, "actual_size": gib(10)}]}),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(10),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let omlx_base = start_mock(omlx).await;

    let swap = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = swap.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let swap_base = start_mock(swap).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 10,
                "placements": [
                    {"host": "swap", "backend": "llama_swap", "model_id": "m", "control_url": swap_base},
                    {"host": "omlx", "backend": "omlx", "model_id": "m", "control_url": omlx_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 5,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl
        .ensure_with_options(
            "m",
            None,
            true,
            false,
            &HashMap::from([("swap".to_string(), 1)]),
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "omlx", "{body}");
}

#[tokio::test]
async fn ensure_excludes_omlx_placement_that_would_evict() {
    // Busy omlx (loaded, 90 used / 95 soft, model 100 GiB + 8 GiB headroom =
    // 198 > 95) cannot fit: it must be skipped entirely, not merely outscored.
    let busy = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = busy.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "m", "loaded": true, "actual_size": gib(100)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(90),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let busy_base = start_mock(busy.clone()).await;

    let idle = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = idle.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let idle_base = start_mock(idle.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 100,
                "placements": [
                    {"host": "busy", "backend": "omlx", "model_id": "m", "control_url": busy_base},
                    {"host": "idle", "backend": "llama_swap", "model_id": "m", "control_url": idle_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "idle", "{body}");
    assert_eq!(body["status"], "available", "{body}");
    assert!(
        busy.lock().unwrap().loads.is_empty(),
        "eviction-risk placement must never be loaded, loads={:?}",
        busy.lock().unwrap().loads
    );
}

#[tokio::test]
async fn ensure_check_only_returns_same_winner() {
    // Same fixture shape as the eviction-exclusion test: busy omlx + idle
    // llama_swap. check_only must return the same winner without loading.
    let busy = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = busy.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "m", "loaded": true, "actual_size": gib(100)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(90),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let busy_base = start_mock(busy.clone()).await;

    let idle = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = idle.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let idle_base = start_mock(idle.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 100,
                "placements": [
                    {"host": "busy", "backend": "omlx", "model_id": "m", "control_url": busy_base},
                    {"host": "idle", "backend": "llama_swap", "model_id": "m", "control_url": idle_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, true).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "idle", "{body}");
    assert_eq!(body["status"], "available", "{body}");
    assert!(
        busy.lock().unwrap().loads.is_empty(),
        "check_only must never attempt a load, loads={:?}",
        busy.lock().unwrap().loads
    );
}

#[tokio::test]
async fn ensure_single_placement_unavailable_still_409() {
    // One llama_swap placement whose available() misses the model: Pass 3
    // fallback must still produce the 409 refusal (documents untouched Pass 3).
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": []})),
        );
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "some-other-model"}]})),
        );
    }
    let base = start_mock(st.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_swap",
                    "model_id": "m",
                    "control_url": base,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["model"], "m", "{body}");
    assert_eq!(body["backend"], "llama_swap", "{body}");
    assert_eq!(body["status"], "unavailable", "{body}");
    let err = body["error"].as_str().unwrap_or_default();
    assert!(err.contains("does not list model m"), "{err}");
}

#[tokio::test]
async fn omlx_two_hosts_eviction_exclusion_picks_healthy_host() {
    // Two omlx placements. Placement A is busy (used 90 GiB, soft 95 GiB, model
    // 10 GiB + 5 GiB headroom = 90+15 = 105 > 95 → excluded entirely). Placement
    // B is healthy (used 10 GiB, soft 95 GiB → 10+15 = 25 ≤ 95, score 85 GiB).
    // The winner must be B; A is skipped, not merely outscored.
    let busy = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = busy.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "m", "loaded": false, "actual_size": gib(10)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(90),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let busy_base = start_mock(busy.clone()).await;

    let healthy = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = healthy.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [
                        {"id": "m", "loaded": false, "actual_size": gib(10)},
                    ]
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(10),
                        "model_memory_max": gib(100),
                        "memory_pressure": {"soft_bytes": gib(95)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
    }
    let healthy_base = start_mock(healthy.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 10,
                "placements": [
                    {"host": "busy", "backend": "omlx", "model_id": "m", "control_url": busy_base},
                    {"host": "healthy", "backend": "omlx", "model_id": "m", "control_url": healthy_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 5,
        "wait_ms": {"normal": 1000},
    }));

    let (code, body) = ctl.ensure("m", None, false).await;
    assert!(
        code == 200 || code == 202,
        "the healthy host must serve: {code} {body}"
    );
    assert_eq!(body["host"], "healthy", "{body}");
    assert!(
        busy.lock().unwrap().loads.is_empty(),
        "eviction-excluded placement must never be loaded, loads={:?}",
        busy.lock().unwrap().loads
    );
    assert_eq!(
        healthy.lock().unwrap().loads,
        vec!["m".to_string()],
        "the healthy host must perform the load"
    );
}

#[tokio::test]
async fn check_only_supervised_only_model_returns_loaded_not_409() {
    // Supervised placements are excluded from the scored loop; with no scored
    // winner, check_only must probe the first supervised placement (never start
    // a process) and answer 200 when available() lists the model — the
    // pre-change supervised check_only behavior.
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let base = start_mock(st.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_cpp",
                    "kind": "supervised",
                    "model_id": "m",
                    "control_url": base,
                    "gateway_url": base,
                    "port": 0,
                    "command": "true",
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 500},
    }));

    let (code, body) = ctl.ensure("m", None, true).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["backend"], "supervised", "{body}");
    assert_eq!(body["host"], "h", "{body}");
    assert_eq!(body["status"], "loaded", "{body}");
    assert_eq!(body["reason"], "loaded_best_fit", "{body}");
    assert!(
        st.lock().unwrap().loads.is_empty(),
        "check_only must never start a load"
    );
}

#[tokio::test]
async fn pass3_reaches_supervised_when_first_controllable_is_omlx() {
    // Omlx placement first (unreachable → no scored winner), supervised
    // placement second (available lists the model): pass3_fallback must call
    // ensure_supervised on the supervised placement, not refuse on the omlx.
    let omlx_st = Arc::new(Mutex::new(MockEngine::default()));
    let omlx_base = start_mock(omlx_st.clone()).await;
    let sup_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = sup_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let sup_base = start_mock(sup_st.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [
                    {"host": "omlx-host", "backend": "omlx", "model_id": "m", "control_url": omlx_base},
                    {"host": "h", "backend": "llama_cpp", "kind": "supervised", "model_id": "m", "control_url": sup_base, "gateway_url": sup_base, "port": 0, "command": "true"},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 500},
    }));

    let (code, body) = ctl.ensure("m", None, false).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["status"], "loaded", "{body}");
    assert!(
        omlx_st.lock().unwrap().loads.is_empty(),
        "the unreachable omlx must never be touched"
    );
}

#[tokio::test]
async fn idle_host_beats_busy_host_with_more_free_ram() {
    let busy_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = busy_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (StatusCode::OK, json!({"models": [{"id": "m", "loaded": true, "size_bytes": 1000}]})),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "memory_pressure": {"soft_bytes": 250_000_000_000u64, "used_bytes": 50_000_000_000u64},
                    "active_models": {"total_active_requests": 1, "models": [{"id": "m", "active_requests": 1}]}
                }),
            ),
        );
    }
    let busy_base = start_mock(busy_st.clone()).await;

    let idle_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = idle_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (StatusCode::OK, json!({"models": [{"id": "m", "loaded": true, "size_bytes": 1000}]})),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "memory_pressure": {"soft_bytes": 120_000_000_000u64, "used_bytes": 70_000_000_000u64},
                    "active_models": {"total_active_requests": 0, "models": []}
                }),
            ),
        );
    }
    let idle_base = start_mock(idle_st.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [
                    {"host": "busy-host", "backend": "omlx", "model_id": "m", "control_url": busy_base},
                    {"host": "idle-host", "backend": "omlx", "model_id": "m", "control_url": idle_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 500},
    }));

    let (code, body) = ctl.ensure("m", None, true).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "idle-host", "{body}");
}

#[tokio::test]
async fn host_memory_cap_prefers_cool_host_and_sweep_relieves_stressed_default() {
    use cuttle::vitals::NodeVitals;
    use std::collections::HashMap;

    let busy_ram_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = busy_ram_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let stressed_base = start_mock(busy_ram_st.clone()).await;

    let cool_ram_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = cool_ram_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/v1/models".into()),
            (StatusCode::OK, json!({"data": [{"id": "m"}]})),
        );
    }
    let cool_base = start_mock(cool_ram_st.clone()).await;

    let ctl = Controller::new(json!({
        "max_host_memory_pct": 85.0,
        "models": {
            "m": {
                "memory_gb": 34.0,
                "placements": [
                    {"host": "studio", "backend": "lmstudio", "model_id": "m", "control_url": stressed_base},
                    {"host": "framework", "backend": "llama_swap", "model_id": "m", "control_url": cool_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 500},
    }));

    let mut vitals = HashMap::new();
    vitals.insert(
        "studio".to_string(),
        NodeVitals {
            host: "studio".into(),
            mem_used_gb: Some(230.0),
            mem_total_gb: Some(256.0),
            mem_pressure: Some("ok".into()),
            ..NodeVitals::default()
        },
    );
    vitals.insert(
        "framework".to_string(),
        NodeVitals {
            host: "framework".into(),
            mem_used_gb: Some(8.0),
            mem_total_gb: Some(124.6),
            mem_pressure: Some("ok".into()),
            ..NodeVitals::default()
        },
    );
    ctl.set_vitals_cache(vitals.clone()).await;

    // Studio at 89.8% OS RAM (> 85% cap) MUST be skipped in favor of cool Framework (6.4% OS RAM)
    let (code, body) = ctl.ensure("m", None, true).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "framework", "{body}");

    // Now test idle sweep relieving an idle is_default model when studio is stressed >= 85% OS RAM
    let omlx_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = omlx_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "memory_pressure": {"soft_bytes": 200_000_000_000u64, "used_bytes": 180_000_000_000u64},
                    "active_models": {"total_active_requests": 0, "models": []}
                }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({
                    "models": [{
                        "id": "GLM-5.3",
                        "loaded": true,
                        "pinned": false,
                        "is_default": true,
                        "last_access": 100.0,
                        "size_bytes": 180_000_000_000u64
                    }]
                }),
            ),
        );
        g.routes.insert(
            ("POST".into(), "/admin/api/models/unload".into()),
            (StatusCode::OK, json!({"ok": true})),
        );
    }
    let omlx_base = start_mock(omlx_st.clone()).await;
    let ctl2 = Controller::new(json!({
        "max_host_memory_pct": 85.0,
        "models": {
            "glm-5.3": {
                "memory_gb": 180.0,
                "placements": [
                    {"host": "studio", "backend": "omlx", "model_id": "GLM-5.3", "control_url": omlx_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
    }));
    ctl2.set_vitals_cache(vitals).await;
    let swept = ctl2.sweep(None).await;
    let unloaded = swept["unloaded"].as_array().unwrap();
    assert_eq!(unloaded.len(), 1, "stressed host should sweep idle is_default model: {swept}");
}

#[tokio::test]
async fn ensure_respect_host_cap_blocks_auto_load_over_85_pct_and_force_unload_bypasses_port_busy() {
    use cuttle::vitals::NodeVitals;
    use std::collections::HashMap;

    let omlx_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = omlx_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (StatusCode::OK, json!({"models": [{"id": "GLM-5.3", "loaded": false, "size_bytes": 181_000_000_000u64}]})),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (StatusCode::OK, json!({"memory_pressure": {"soft_bytes": 215_000_000_000u64, "used_bytes": 0}, "active_models": {"total_active_requests": 0, "models": []}})),
        );
    }
    let omlx_base = start_mock(omlx_st.clone()).await;

    // port_busy always true to verify unload() refuses while unload_with_options(..., true) succeeds
    let ctl = Controller::with_port_busy(
        json!({
            "max_host_memory_pct": 85.0,
            "models": {
                "glm-5.3": {
                    "memory_gb": 181.0,
                    "placements": [
                        {"host": "studio", "backend": "omlx", "model_id": "GLM-5.3", "control_url": omlx_base},
                    ]
                },
                "sup": {
                    "memory_gb": 10.0,
                    "placements": [
                        {"host": "studio", "backend": "mtplx", "kind": "supervised", "model_id": "sup", "port": 8004, "command": "true"},
                    ]
                }
            },
            "idle_minutes": 15,
            "headroom_gb": 8,
        }),
        Arc::new(|_| true),
    );
    let mut vitals = HashMap::new();
    vitals.insert(
        "studio".to_string(),
        NodeVitals {
            host: "studio".into(),
            mem_used_gb: Some(59.0),
            mem_total_gb: Some(256.0),
            mem_pressure: Some("ok".into()),
            ..NodeVitals::default()
        },
    );
    ctl.set_vitals_cache(vitals).await;

    // 59 + 181 = 240 / 256 = 93.75% > 85%: with respect_host_cap=true, must refuse (409), NOT force load in pass3_fallback!
    let (code, body) = ctl
        .ensure_with_options("glm-5.3", Some(5000), false, true, &HashMap::new())
        .await;
    assert_eq!(code, 409, "must block auto-load exceeding 85% OS RAM cap: {body}");
    assert!(omlx_st.lock().unwrap().loads.is_empty(), "must not trigger omlx load");

    // force unload bypasses active_requests on omlx or port_busy without error
    let (ucode, ubody) = ctl.unload_with_options("glm-5.3", true).await;
    assert_eq!(ucode, 200, "force unload should succeed: {ubody}");
}

#[tokio::test]
async fn unload_reaches_later_placement_when_first_is_not_loaded() {
    // Regression: a model with two placements (studio/omlx first, framework/llama_swap
    // second) reported `not_loaded` and left the second engine running whenever the
    // first placement happened to be empty. Unload must walk every placement.
    let omlx_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = omlx_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [{"id": "Qwen4-35B-A3B-oQ4e-mtp", "loaded": false, "size_bytes": 34_000_000_000u64}]}),
            ),
        );
    }
    let omlx_base = start_mock(omlx_st.clone()).await;

    let ls_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = ls_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": [{"model": "qwen4-35b", "state": "ready"}]})),
        );
    }
    let ls_base = start_mock(ls_st.clone()).await;

    let ctl = Controller::new(json!({
        "max_host_memory_pct": 85.0,
        "models": {
            "qwen4-35b": {
                "memory_gb": 34.0,
                "placements": [
                    {"host": "studio", "backend": "omlx", "model_id": "Qwen4-35B-A3B-oQ4e-mtp", "control_url": omlx_base},
                    {"host": "framework", "backend": "llama_swap", "model_id": "qwen4-35b", "control_url": ls_base},
                ]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
    }));

    let (code, body) = ctl.unload_with_options("qwen4-35b", false).await;
    assert_eq!(code, 200, "unload should succeed: {body}");
    assert_eq!(
        body.get("status").and_then(|v| v.as_str()),
        Some("unloaded"),
        "must report unloaded when any placement was running: {body}"
    );
    assert!(
        ls_st.lock().unwrap().unloads.contains(&"qwen4-35b".to_string()),
        "llama_swap placement must actually be unloaded: {body}"
    );
}

#[tokio::test]
async fn state_flags_local_network_privacy_for_blocked_lan_backend() {
    // Issue #78: launchd context + LAN backend connect failure must carry the
    // Local Network Privacy hint, not just a bare transport error.
    //
    // Issue #116: some routers answer the probe to 10.255.255.1:9 with an
    // instant TCP RST (`Connection refused`) instead of silently dropping it.
    // `lan_privacy_hint` deliberately returns None for refused errors (a RST
    // proves LAN packets reached the host, so it is not an LNP block), so on
    // such networks no hint can ever appear and the old unconditional hint
    // assertion was environment-dependent (~1 in 3 gate runs). We now accept
    // the refusal class: a non-null probe error is still asserted, but the
    // hint check only applies to timeout/unreachable-style failures.
    std::env::set_var("CUTTLE_LAUNCH_CONTEXT", "launchd");
    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_swap",
                    "model_id": "m",
                    "control_url": "http://10.255.255.1:9",
                    "manual": false,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 50},
    }));
    let state = tokio::time::timeout(Duration::from_secs(8), ctl.state())
        .await
        .expect("state() hung");
    std::env::remove_var("CUTTLE_LAUNCH_CONTEXT");
    let entry = &state["backends"]["h/llama_swap"];
    assert!(!entry["error"].is_null(), "expected probe error: {state}");
    let error = entry["error"].as_str().unwrap_or("").to_ascii_lowercase();
    if error.contains("refused") {
        // #116: instant refusal — router answered with a RST; LNP hint cannot
        // and must not trigger. The probe-error assertion above is the check.
        return;
    }
    let hint = entry["hint"].as_str().unwrap_or("");
    assert!(
        hint.contains("Local Network"),
        "expected Local Network Privacy hint, got entry: {entry}"
    );
}

#[tokio::test]
async fn start_supervised_backends_launches_stopped_engine() {
    // Issue #38: cuttle up must start local supervised engines, not leave the
    // cluster half-up after a reboot.
    let dir = TempDir::new().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let marker = dir.path().join("started");
    let cmd = format!("touch {}", marker.display());
    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "mtplx",
                    "model_id": "m",
                    "kind": "supervised",
                    "command": cmd,
                    "port": port,
                    "control_url": format!("http://127.0.0.1:{port}"),
                    "manual": false,
                }]
            }
        },
        "hosts": {
            "h": {
                "backends": {
                    "mtplx": {
                        "kind": "supervised",
                        "command": cmd,
                        "port": port,
                        "control_url": format!("http://127.0.0.1:{port}"),
                    }
                }
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 50},
    }));
    let started = ctl.start_supervised_backends().await;
    // spawn() returns before the child executes `touch`; poll boundedly
    // instead of racing the process scheduler.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        marker.exists(),
        "stopped supervised engine must be launched; report: {started:?}"
    );
    assert!(
        started.iter().any(|s| s.contains("mtplx")),
        "report must name the started backend: {started:?}"
    );
}

#[tokio::test]
async fn mutating_controller_routes_require_master_key() {
    // Issue #57: the controller binds 0.0.0.0; anyone on the LAN must not be
    // able to unload models or reload config without the gateway key.
    let dir = TempDir::new().unwrap();
    let site = dir.path().join("cluster.yaml");
    std::fs::write(
        &site,
        r#"
version: 2
gateway:
  port: 4000
  master_key: sk-secret
hosts:
  h:
    os: linux
    memory_gb: 64
    backend:
      omlx:
        control_url: "http://127.0.0.1:8000"
        gateway_url: "http://127.0.0.1:8000/v1"
models:
  m:
    memory_gb: 1
    placements:
      - host: h
        backend: omlx
        model_id: m
routing:
  tiers:
    normal: [m]
"#,
    )
    .unwrap();
    let ctl = Controller::new(json!({ "models": {}, "idle_minutes": 15, "headroom_gb": 8, "wait_ms": {"normal": 50} }));
    let app = cuttle::controller::make_router(std::sync::Arc::new(ctl), Some(site))
        // Pretend the request arrives from another LAN machine so the
        // non-loopback branch of the gate is exercised over real HTTP.
        .layer(axum::middleware::from_fn(|mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([10, 0, 0, 99], 5555)),
            ));
            next.run(req).await
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let no_key = client.post(format!("{base}/unload-all")).send().await.unwrap();
    assert_eq!(no_key.status(), reqwest::StatusCode::UNAUTHORIZED, "no key must be refused");

    let wrong = client
        .post(format!("{base}/unload-all"))
        .bearer_auth("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED, "wrong key must be refused");

    let read_only = client.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(read_only.status(), reqwest::StatusCode::OK, "health stays open");

    let with_key = client
        .post(format!("{base}/unload-all"))
        .bearer_auth("sk-secret")
        .send()
        .await
        .unwrap();
    assert_ne!(with_key.status(), reqwest::StatusCode::UNAUTHORIZED, "valid key must pass the gate");
}

// ---------------------------------------------------------------------------
// Issue #68: never unload, swap, or restart a model while a request is
// streaming to it. The router tracks live streams per host; the controller
// receives those counts as `host=count` pairs (parse_host_inflight) and must
// refuse lifecycle ops that would kill a stream.
// ---------------------------------------------------------------------------

fn inflight_unload_fixture(ctl_base: &str) -> Controller {
    Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_swap",
                    "model_id": "m",
                    "control_url": ctl_base,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }))
}

async fn start_loaded_llama_swap_mock() -> (Arc<Mutex<MockEngine>>, String) {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/running".into()),
        (StatusCode::OK, json!({"running": [{"model": "m", "state": "ready"}]})),
    );
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/v1/models".into()),
        (StatusCode::OK, json!({"data": [{"id": "m"}]})),
    );
    let base = start_mock(st.clone()).await;
    (st, base)
}

#[tokio::test]
async fn unload_with_inflight_refuses_while_router_streams_are_live() {
    let (st, base) = start_loaded_llama_swap_mock().await;
    let ctl = inflight_unload_fixture(&base);

    // (a) The router is streaming on the placement's host: force=false must
    // refuse with 409 naming the model and the in-flight count, and the
    // engine must not be touched.
    let inflight = HashMap::from([("h".to_string(), 2u64)]);
    let (code, body) = ctl.unload_with_inflight("m", false, &inflight).await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["model"], "m", "{body}");
    assert_eq!(body["active_requests"], 2, "{body}");
    let err = body["error"].as_str().unwrap_or_default();
    assert!(err.contains("in-flight") && err.contains('2'), "{err}");
    assert!(
        st.lock().unwrap().unloads.is_empty(),
        "a refused unload must never reach the engine: {:?}",
        st.lock().unwrap().unloads
    );

    // (b) force=true proceeds despite the live streams.
    let (code, body) = ctl.unload_with_inflight("m", true, &inflight).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["status"], "unloaded", "{body}");
    assert_eq!(st.lock().unwrap().unloads, vec!["m".to_string()]);

    // (d) Zero in-flight: plain unload still succeeds (no regression).
    st.lock().unwrap().unloads.clear();
    let (code, body) = ctl.unload_with_inflight("m", false, &HashMap::new()).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["status"], "unloaded", "{body}");
    assert_eq!(st.lock().unwrap().unloads, vec!["m".to_string()]);
}

#[tokio::test]
async fn unload_with_options_shim_carries_no_inflight_signal_yet() {
    // Documents the pending HTTP wiring: the back-compat shim passes an empty
    // map, so a host the router is streaming to is NOT protected through
    // `unload_with_options`. Once /unload carries the inflight param, callers
    // move to `unload_with_inflight`.
    let (st, base) = start_loaded_llama_swap_mock().await;
    let ctl = inflight_unload_fixture(&base);

    let (code, body) = ctl.unload_with_options("m", false).await;
    assert_eq!(code, 200, "shim has no in-flight signal, so it proceeds: {body}");
    assert!(
        st.lock().unwrap().unloads.contains(&"m".to_string()),
        "the shim must reach the engine (no signal to consult): {body}"
    );
}

#[tokio::test]
async fn supervised_swap_refuses_while_host_has_inflight_streams() {
    // (c) The swap path — ensure() that would stop/restart a running
    // supervised engine — must refuse with 409 while the router has live
    // streams on that engine's host, instead of killing the stream.
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));

    let srv = dir.path().join("srv");
    std::fs::create_dir_all(srv.join("v1")).unwrap();
    std::fs::write(
        srv.join("v1/models"),
        serde_json::to_string(&json!({"data": [{"id": "old-model"}]})).unwrap(),
    )
    .unwrap();
    let port = free_port();
    let command = format!(
        "python3 -m http.server {{port}} --bind 127.0.0.1 --directory {:?}",
        srv.to_string_lossy()
    );

    let name = "studio-llama_cpp";
    let _ = proc::stop(name, Duration::from_secs(1));
    let ctl = Controller::new(json!({
        "models": {
            "new-model": {
                "memory_gb": 1,
                "placements": [{
                    "host": "studio",
                    "backend": "llama_cpp",
                    "kind": "supervised",
                    "model_id": "new-model",
                    "control_url": format!("http://127.0.0.1:{port}/v1"),
                    "manual": false,
                    "command": command,
                    "port": port,
                }]
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 6000},
    }));

    let started = ctl.start_supervised_backends().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut ready = false;
    for _ in 0..50 {
        if proc::alive(name)
            && client
                .get(format!("http://127.0.0.1:{port}/v1/models"))
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false)
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "supervised engine never became ready: {started:?}");

    // The running engine lists old-model, so ensuring new-model lands on the
    // supervised swap branch (stop + restart). With a router stream on the
    // host, that must be refused — the stream must survive.
    let inflight = HashMap::from([("studio".to_string(), 1u64)]);
    let (code, body) = ctl
        .ensure_with_options("new-model", Some(1500), false, false, &inflight)
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["model"], "new-model", "{body}");
    assert_eq!(body["active_requests"], 1, "{body}");
    let err = body["error"].as_str().unwrap_or_default();
    assert!(err.contains("in-flight") && err.contains("swap"), "{err}");
    assert!(
        proc::alive(name),
        "the supervised engine must survive a refused swap: {body}"
    );

    proc::stop(name, Duration::from_secs(5));
}

fn stale_vitals(host: &str) -> HashMap<String, cuttle::vitals::NodeVitals> {
    let mut map = HashMap::new();
    map.insert(
        host.to_string(),
        cuttle::vitals::NodeVitals {
            host: host.to_string(),
            os: String::new(),
            chip: None,
            online: true,
            source: "test".to_string(),
            cpu_pct: None,
            cpu_cores: None,
            load_1m: None,
            mem_used_gb: Some(999.0),
            mem_total_gb: Some(888.0),
            swap_used_gb: None,
            swap_total_gb: None,
            mem_pressure: None,
            gpu_name: None,
            gpu_util_pct: None,
            gpu_mem_used_gb: None,
            gpu_mem_total_gb: None,
            gpu_temp_c: None,
            gpu_power_w: None,
            uptime_s: None,
            ts: 0.0,
        },
    );
    map
}

/// Issue #92: `state()` must report the backend's live probe, never a
/// pre-seeded (stale) vitals snapshot. The vitals cache feeds `nodes` only;
/// `backends` figures come from the adapters' current models()/activity().
#[tokio::test]
async fn state_reports_live_backend_figures_not_stale_vitals_cache() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({"models": [
                    {"id": "qwen", "loaded": true, "actual_size": 36 * 1024u64.pow(3)}
                ]}),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({"active_models": {
                    "model_memory_used": 36 * 1024u64.pow(3),
                    "model_memory_max": 48 * 1024u64.pow(3),
                    "total_active_requests": 0,
                    "models": []
                }}),
            ),
        );
    }
    let base = start_mock(st.clone()).await;

    let ctl = Controller::new(json!({
        "models": {"q": {
            "memory_gb": 36,
            "placements": [{"host": "h", "backend": "omlx", "model_id": "qwen", "control_url": base}]
        }},
        "idle_minutes": 15,
        "headroom_gb": 8,
    }));
    // Pre-restart style stale snapshot in the cache: must not leak into backends.
    ctl.set_vitals_cache(stale_vitals("h")).await;

    let state = ctl.state().await;
    let b = &state["backends"]["h/omlx"];
    assert_eq!(b["used_gb"].as_f64().unwrap(), 36.0, "{b}");
    assert_eq!(b["max_gb"].as_f64().unwrap(), 48.0, "{b}");
    assert_eq!(b["models"][0]["id"].as_str().unwrap(), "qwen", "{b}");
    assert!(b["probed_at"].as_f64().is_some(), "entry lacks probed_at: {b}");
    // The vitals cache TTL behaviour is unchanged: nodes still serve the cache.
    assert_eq!(state["nodes"]["h"]["mem_used_gb"].as_f64().unwrap(), 999.0);
}

/// #63: the state probe takes activity from the placement's adapter for
/// every engine, not just oMLX. A llama_swap backend whose running model
/// reports a busy upstream slot (`/upstream/<id>/slots`, #99 probe shape)
/// must carry active_requests in its state entry — through the adapter
/// trait, with the engine name as data.
#[tokio::test]
async fn state_reports_adapter_activity_for_non_omlx_engines() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/running".into()),
            (StatusCode::OK, json!({"running": [{"model": "qwen", "state": "ready"}]})),
        );
        g.routes.insert(
            ("GET".into(), "/upstream/qwen/slots".into()),
            (
                StatusCode::OK,
                json!([{"id": 0, "task": [{"id": 0}]}, {"id": 1, "task": []}]),
            ),
        );
    }
    let base = start_mock(st.clone()).await;
    let ctl = Controller::new(json!({
        "models": {"q": {
            "memory_gb": 36,
            "placements": [{"host": "h", "backend": "llama_swap", "model_id": "qwen", "control_url": base}]
        }},
        "idle_minutes": 15,
        "headroom_gb": 8,
    }));
    ctl.set_vitals_cache(stale_vitals("h")).await;

    let state = ctl.state().await;
    let b = &state["backends"]["h/llama_swap"];
    assert_eq!(
        b["active_requests"].as_u64(),
        Some(1),
        "llama_swap slot load must reach state via the adapter: {b}"
    );
    assert_eq!(b["error"].as_str().map(|e| e.to_string()), None, "{b}");
}

/// Issue #92: a backend whose probes fail must carry honest markers —
/// explicit nulls and errors — never figures that read as current.
#[tokio::test]
async fn state_marks_unprobeable_backend_with_honest_markers() {
    let dead = free_port();
    let ctl = Controller::new(json!({
        "models": {"q": {
            "memory_gb": 36,
            "placements": [{"host": "h", "backend": "omlx", "model_id": "qwen",
                "control_url": format!("http://127.0.0.1:{dead}")}]
        }},
        "idle_minutes": 15,
        "headroom_gb": 8,
    }));
    // Seed the vitals cache so state() does not shell out to real host probing.
    ctl.set_vitals_cache(stale_vitals("h")).await;

    let state = ctl.state().await;
    let b = &state["backends"]["h/omlx"];
    assert!(b["models"].is_null(), "failed models probe must not read as []: {b}");
    assert!(b["error"].as_str().is_some(), "failed models probe needs an error: {b}");
    assert!(b["used_gb"].is_null(), "failed activity probe must be explicit null: {b}");
    assert!(b["max_gb"].is_null(), "failed activity probe must be explicit null: {b}");
    assert!(
        b["activity_error"].as_str().is_some(),
        "failed activity probe needs activity_error: {b}"
    );
    assert!(b["probed_at"].as_f64().is_some(), "entry lacks probed_at: {b}");
}

/// Issue #92: three states, three shapes — a healthy idle backend shows
/// `models: []`, while a failed models probe shows `models: null`.
#[tokio::test]
async fn state_distinguishes_idle_backend_from_failed_models_probe() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/admin/api/models".into()),
        (StatusCode::OK, json!({"models": []})),
    );
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/admin/api/activity".into()),
        (
            StatusCode::OK,
            json!({"active_models": {
                "model_memory_used": 0,
                "model_memory_max": 48 * 1024u64.pow(3),
                "total_active_requests": 0,
                "models": []
            }}),
        ),
    );
    let base = start_mock(st.clone()).await;
    let dead = free_port();

    let placement = |host: &str, url: String| {
        json!({"host": host, "backend": "omlx", "model_id": "qwen", "control_url": url})
    };
    let ctl = Controller::new(json!({
        "models": {"q": {
            "memory_gb": 36,
            "placements": [placement("live", base.clone()), placement("dead", format!("http://127.0.0.1:{dead}"))]
        }},
        "idle_minutes": 15,
        "headroom_gb": 8,
    }));
    ctl.set_vitals_cache(stale_vitals("live")).await;

    let state = ctl.state().await;
    let live = &state["backends"]["live/omlx"];
    let dead_entry = &state["backends"]["dead/omlx"];
    assert!(live["models"].is_array(), "idle backend keeps models: []: {live}");
    assert_eq!(live["models"].as_array().unwrap().len(), 0, "{live}");
    assert!(live["error"].is_null(), "{live}");
    assert_eq!(live["used_gb"].as_f64().unwrap(), 0.0, "{live}");
    assert!(dead_entry["models"].is_null(), "{dead_entry}");
    assert!(dead_entry["error"].as_str().is_some(), "{dead_entry}");
}

// ---- Host health: up / degraded / down on the state() nodes payload ----

#[test]
fn host_health_down_when_newest_probe_is_400s_old() {
    let backends = serde_json::Map::from_iter(vec![(
        "h/omlx".to_string(),
        json!({"host": "h", "error": "connection refused", "probed_at": 600.0}),
    )]);
    // Host was healthy at t=500, so the up→down transition pins down_since there.
    let mut health = HashMap::new();
    health.insert(
        "h".to_string(),
        HostHealthState {
            last_ok_ts: Some(500.0),
            down_since_ts: None,
        },
    );
    let out = derive_host_health(&backends, &mut health, 1000.0);
    let hh = out.get("h").expect("host h missing from health output");
    assert_eq!(hh.state, "down");
    assert_eq!(hh.down_since, Some(500.0));
    // The transition is remembered: a second derivation keeps the same stamp.
    let out2 = derive_host_health(&backends, &mut health, 1100.0);
    assert_eq!(out2["h"].down_since, Some(500.0));
}

#[test]
fn host_health_degraded_not_down_when_probes_failing_but_60s_old() {
    let backends = serde_json::Map::from_iter(vec![(
        "h/omlx".to_string(),
        json!({"host": "h", "error": "connection refused", "probed_at": 940.0}),
    )]);
    let mut health = HashMap::new();
    let out = derive_host_health(&backends, &mut health, 1000.0);
    let hh = out.get("h").expect("host h missing from health output");
    assert_eq!(hh.state, "degraded");
    assert_eq!(hh.down_since, None);
}

#[tokio::test]
async fn state_publishes_up_health_and_no_down_since_on_fresh_probe() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    st.lock().unwrap().routes.insert(
        ("GET".into(), "/admin/api/models".into()),
        (StatusCode::OK, json!({"models": []})),
    );
    let base = start_mock(st.clone()).await;
    let ctl = Controller::new(json!({
        "models": {"q": {
            "memory_gb": 36,
            "placements": [{"host": "h", "backend": "omlx", "model_id": "qwen", "control_url": base}]
        }},
        "idle_minutes": 15,
        "headroom_gb": 8,
    }));
    // Seed the vitals cache so state() does not shell out to real host probing.
    ctl.set_vitals_cache(stale_vitals("h")).await;

    let state = ctl.state().await;
    let node = &state["nodes"]["h"];
    assert_eq!(node["health"].as_str(), Some("up"), "{node}");
    assert!(node.get("down_since").is_none(), "up host must omit down_since: {node}");
}

#[test]
fn status_render_passes_host_health_through() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let snap = StatusSnapshot {
        cluster: "home".to_string(),
        cluster_name: None,
        coordinator: None,
        children: Default::default(),
        hosts: vec![
            HostSummary {
                name: "framework".to_string(),
                os: Some("linux".to_string()),
                chip: None,
                memory_gb: None,
                online: Some(true),
                health: Some("degraded".to_string()),
                health_down_since: None,
                backends: vec!["ollama".to_string()],
            },
            HostSummary {
                name: "mini".to_string(),
                os: Some("macos".to_string()),
                chip: None,
                memory_gb: None,
                online: Some(true),
                health: Some("down".to_string()),
                health_down_since: Some(now - 42.0),
                backends: vec![],
            },
            HostSummary {
                // Older controller payload without health: renders as today.
                name: "studio".to_string(),
                os: Some("macos".to_string()),
                chip: None,
                memory_gb: None,
                online: Some(true),
                health: None,
                health_down_since: None,
                backends: vec!["omlx".to_string()],
            },
        ],
        controller: None,
        local_only: false,
        decisioning: DecisioningStatus::default(),
        source: None,
        wedged: Vec::new(),
    };

    let human = render_status_human(&snap);
    assert!(human.contains("framework") && human.contains("degraded"), "{human}");
    assert!(human.contains("down (since 42s ago)"), "{human}");
    assert!(human.contains("online"), "healthless host keeps the old render: {human}");

    let js = render_status_json(&snap);
    assert_eq!(js["hosts"][0]["health"], json!("degraded"));
    assert!(js["hosts"][0].get("health_down_since").is_none());
    assert_eq!(js["hosts"][1]["health"], json!("down"));
    assert!(js["hosts"][1]["health_down_since"].as_f64().is_some());
    assert!(js["hosts"][2].get("health").is_none());
}

// ---- Issue #26: quota-aware auto local-only flip ----

fn single_mac_with_cloud_budget(dir: &std::path::Path, router: u16, controller: u16, litellm: u16) -> PathBuf {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/single-mac/cluster.yaml");
    let text = std::fs::read_to_string(src).unwrap();
    let text = text.replacen(
        "gateway:\n  port: 4000\n",
        &format!(
            "gateway:\n  port: {router}\n  controller_port: {controller}\n  litellm_port: {litellm}\n  cloud_budget:\n    warn_at_pct: 20\n    flip_at_pct: 5\n"
        ),
        1,
    );
    let path = dir.join("cluster.yaml");
    std::fs::write(&path, text).unwrap();
    path
}

async fn reload_sink(label: &'static str, hits: Arc<Mutex<Vec<String>>>) -> u16 {
    let app = Router::new().route(
        "/reload",
        axum::routing::post(move || {
            let hits = hits.clone();
            let label = label.to_string();
            async move {
                hits.lock().unwrap().push(label);
                Json(json!({ "ok": true }))
            }
        }),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    port
}

fn cloud_only_controller() -> Controller {
    // No placements: the sweep's unload loop has nothing to probe, so the
    // quota decision is the only thing this test exercises.
    Controller::new(json!({
        "models": {
            "cloud-glm-5.3": { "memory_gb": 0, "cloud": true, "placements": [] },
            "glm-4.7-flash": { "memory_gb": 16.5, "placements": [] },
        },
        "hosts": {},
    }))
}

fn write_quota_events(path: &std::path::Path, lines: &[Value]) {
    let text: String = lines
        .iter()
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(path, text).unwrap();
}

#[tokio::test]
async fn quota_402_flips_local_only_through_the_sweep() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let run = dir.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    let hits = Arc::new(Mutex::new(Vec::new()));
    let router_port = reload_sink("router", hits.clone()).await;
    let controller_port = reload_sink("controller", hits.clone()).await;
    let cluster = single_mac_with_cloud_budget(dir.path(), router_port, controller_port, free_port());
    let events = run.join("quota-events.jsonl");
    let decisions = dir.path().join("decisions.jsonl");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    write_quota_events(
        &events,
        &[json!({"ts": now - 1.0, "model": "cloud-glm-5.3", "provider": "litellm", "status": 402})],
    );
    std::env::set_var("CUTTLE_RUN_DIR", &run);
    std::env::set_var("CUTTLE_CLUSTER", &cluster);
    std::env::set_var("CUTTLE_DECISION_LOG", &decisions);

    let ctl = cloud_only_controller();
    let res = ctl.sweep(None).await;
    let quota = res.get("quota").expect("sweep reports the quota decision");
    assert_eq!(quota["local_only_auto_flipped"], json!(true));
    assert_eq!(quota["models"], json!(["cloud-glm-5.3"]));
    assert!(quota["apply_error"].is_null(), "apply failed: {quota}");

    // The flip went through the `cuttle local on` edit path.
    let written = std::fs::read_to_string(&cluster).unwrap();
    assert!(written.contains("local_only: true"), "{written}");
    // One decision-log line names the event and the model.
    let log = std::fs::read_to_string(&decisions).unwrap();
    let line: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(line["event"], "local_only_flipped");
    assert_eq!(line["reason"], "cloud quota exhausted");
    assert_eq!(line["models"], json!(["cloud-glm-5.3"]));
    // Router and controller were reloaded with the rendered cluster.
    {
        let mut h = hits.lock().unwrap();
        h.sort();
        assert_eq!(*h, vec!["controller".to_string(), "router".to_string()]);
    }

    // state() surfaces the sticky marker for status/TUI.
    let st = ctl.state().await;
    assert_eq!(st["local_only_auto"], json!(true));
    assert_eq!(st["local_only_auto_models"], json!(["cloud-glm-5.3"]));

    // Sticky: a second sweep with the same events never re-flips.
    let res2 = ctl.sweep(None).await;
    assert!(res2.get("quota").is_none(), "{res2}");

    // `cuttle local off` is the only way back — the next sweep after it
    // clears the marker instead of flipping again.
    let text = written.replacen("local_only: true", "local_only: false", 1);
    std::fs::write(&cluster, text).unwrap();
    let res3 = ctl.sweep(None).await;
    assert_eq!(res3["quota"]["local_only_auto_cleared"], json!(true));
    assert!(!run.join("local_only_auto.json").exists());
    let st2 = ctl.state().await;
    assert_eq!(st2["local_only_auto"], json!(false));
}

#[tokio::test]
async fn quota_watch_stays_inert_without_signal() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let run = dir.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    let hits = Arc::new(Mutex::new(Vec::new()));
    let router_port = reload_sink("router", hits.clone()).await;
    let controller_port = reload_sink("controller", hits.clone()).await;
    let cluster = single_mac_with_cloud_budget(dir.path(), router_port, controller_port, free_port());
    let events = run.join("quota-events.jsonl");
    let decisions = dir.path().join("decisions.jsonl");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    std::env::set_var("CUTTLE_RUN_DIR", &run);
    std::env::set_var("CUTTLE_CLUSTER", &cluster);
    std::env::set_var("CUTTLE_DECISION_LOG", &decisions);

    // No events file at all: inert, cluster untouched.
    let ctl = cloud_only_controller();
    assert!(ctl.quota_watch().await.is_none());
    assert!(!std::fs::read_to_string(&cluster).unwrap().contains("local_only: true"));

    // One 429 alone is rate limiting, not quota death.
    write_quota_events(
        &events,
        &[json!({"ts": now - 1.0, "model": "cloud-glm-5.3", "provider": "litellm", "status": 429})],
    );
    assert!(ctl.quota_watch().await.is_none());

    // No cloud models configured: a fresh 402 must not flip anything.
    let local_only_ctl = Controller::new(json!({
        "models": { "glm-4.7-flash": { "memory_gb": 16.5, "placements": [] } },
        "hosts": {},
    }));
    write_quota_events(
        &events,
        &[json!({"ts": now - 1.0, "model": "cloud-glm-5.3", "provider": "litellm", "status": 402})],
    );
    assert!(local_only_ctl.quota_watch().await.is_none());
    assert!(!std::fs::read_to_string(&cluster).unwrap().contains("local_only: true"));
    assert!(!decisions.exists());

    // A stale 402 outside the window does not flip either.
    write_quota_events(
        &events,
        &[json!({"ts": now - 3600.0, "model": "cloud-glm-5.3", "provider": "litellm", "status": 402})],
    );
    assert!(ctl.quota_watch().await.is_none());
    assert!(hits.lock().unwrap().is_empty());
    // No flip, no marker, no decision line anywhere.
    assert!(!run.join("local_only_auto.json").exists());
}

/// A backend that accepts TCP and never answers must not stall `/state`.
/// The dashboard polls `/state` every 2s with an 8s budget: one unreachable
/// host with an unbounded probe makes the whole cluster read as
/// "reconnecting" with empty tables, even though every other host is fine.
#[tokio::test]
async fn state_bounds_a_hanging_backend_probe() {
    use tokio::io::AsyncReadExt;
    let port = free_port();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while sock.read(&mut buf).await.unwrap_or(0) > 0 {}
            });
        }
    });
    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 1,
                "placements": [{
                    "host": "h",
                    "backend": "llama_swap",
                    "model_id": "m",
                    "control_url": format!("http://127.0.0.1:{port}"),
                }],
            }
        },
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000},
    }));

    let state = tokio::time::timeout(Duration::from_secs(4), ctl.state())
        .await
        .expect("state() must not block on a hanging backend probe");
    let entry = &state["backends"]["h/llama_swap"];
    assert!(
        entry["error"].is_string(),
        "a timed-out probe must surface as an error, got {entry}"
    );
}

#[tokio::test]
async fn ensure_omlx_applies_thinking_budget_before_load() {
    let st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (
                StatusCode::OK,
                json!({ "models": [{"id": "qwen4", "loaded": false, "estimated_size": gib(34)}] }),
            ),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": 0,
                        "model_memory_max": gib(200),
                        "memory_pressure": {"soft_bytes": gib(180)},
                        "total_active_requests": 0,
                        "models": []
                    }
                }),
            ),
        );
        g.routes.insert(
            ("PUT".into(), "/admin/api/models/qwen4/settings".into()),
            (StatusCode::OK, json!({"ok": true})),
        );
        g.routes.insert(
            ("POST".into(), "/admin/api/models/qwen4/load".into()),
            (StatusCode::OK, json!({"ok": true})),
        );
    }
    let base = start_mock(st.clone()).await;
    let ctl = Controller::new(json!({
        "models": {
            "qwen4": {
                "memory_gb": 34,
                "placements": [{
                    "host": "studio",
                    "backend": "omlx",
                    "model_id": "qwen4",
                    "control_url": base,
                    "thinking_budget": 4096
                }]
            }
        },
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000}
    }));
    let (code, body) = ctl.ensure("qwen4", None, false).await;
    assert!(code == 200 || code == 202, "expected 200 or 202, got {code}: {body}");
    assert_eq!(body["host"], "studio", "{body}");
}

#[tokio::test]
async fn preferred_host_stays_sticky_under_utilization_and_overflows_when_saturated() {
    let fw_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = fw_st.lock().unwrap();
        g.routes.insert(("GET".into(), "/running".into()), (StatusCode::OK, json!({"running": []})));
        g.routes.insert(("GET".into(), "/v1/models".into()), (StatusCode::OK, json!({"data": [{"id": "m"}]})));
    }
    let fw_base = start_mock(fw_st).await;

    let studio_st = Arc::new(Mutex::new(MockEngine::default()));
    {
        let mut g = studio_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/models".into()),
            (StatusCode::OK, json!({ "models": [{"id": "m", "loaded": true, "actual_size": gib(34)}] })),
        );
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(34),
                        "model_memory_max": gib(220),
                        "memory_pressure": {"soft_bytes": gib(200)},
                        "total_active_requests": 2,
                        "models": []
                    }
                }),
            ),
        );
    }
    let studio_base = start_mock(studio_st.clone()).await;

    let ctl = Controller::new(json!({
        "models": {
            "m": {
                "memory_gb": 34,
                "placements": [
                    {"host": "studio", "backend": "omlx", "model_id": "m", "control_url": studio_base, "max_parallel": 6},
                    {"host": "framework", "backend": "llama_swap", "model_id": "m", "control_url": fw_base, "max_parallel": 1}
                ]
            }
        },
        "headroom_gb": 8,
        "wait_ms": {"normal": 1000}
    }));

    let (code, body) = ctl
        .ensure_with_affinity("m", None, false, false, &HashMap::new(), Some("studio"))
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["host"], "studio", "warm session at 2/6 must stay on studio: {body}");

    // Now saturate studio (6/6): must overflow to framework.
    {
        let mut g = studio_st.lock().unwrap();
        g.routes.insert(
            ("GET".into(), "/admin/api/activity".into()),
            (
                StatusCode::OK,
                json!({
                    "active_models": {
                        "model_memory_used": gib(34),
                        "model_memory_max": gib(220),
                        "memory_pressure": {"soft_bytes": gib(200)},
                        "total_active_requests": 6,
                        "models": []
                    }
                }),
            ),
        );
    }
    let (code2, body2) = ctl
        .ensure_with_affinity("m", None, false, false, &HashMap::new(), Some("studio"))
        .await;
    assert_eq!(code2, 200, "{body2}");
    assert_eq!(body2["host"], "framework", "saturated studio (6/6) must overflow: {body2}");
}
/// Issue #52: scripted MTPLX engine stub. Records its argv, publishes the
/// model it was started with on `/v1/models`, and serves
/// `/v1/mtplx/flight` — seeded with zero active requests on first start so
/// tests can rewrite it afterwards to simulate in-flight work.
fn mtplx_stub_script(dir: &std::path::Path, port: u16) -> PathBuf {
    let script = dir.join("mtplx-stub.sh");
    let log = dir.join("argv.log");
    let srv = dir.join("srv");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
model=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--model" ]; then model="$a"; fi
  prev="$a"
done
srv="{srv}/$model"
mkdir -p "$srv/v1/mtplx"
printf '{{"data":[{{"id":"%s"}}]}}' "$model" > "$srv/v1/models"
if [ ! -f "$srv/v1/mtplx/flight" ]; then
  printf '{{"active":[]}}' > "$srv/v1/mtplx/flight"
fi
exec python3 -m http.server {port} --bind 127.0.0.1 --directory "$srv"
"#,
            log = log.display(),
            srv = srv.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

fn start_mtplx_stub(name: &str, script: &std::path::Path, port: u16, model: &str) {
    let _ = proc::stop(name, Duration::from_secs(1));
    let argv = vec![
        script.display().to_string(),
        "--model".to_string(),
        model.to_string(),
        "--port".to_string(),
        port.to_string(),
    ];
    proc::spawn(name, &argv, None).expect("spawn mtplx stub");
}

async fn wait_mtplx_ready(port: u16, model: &str) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for _ in 0..50 {
        if let Ok(resp) = client
            .get(format!("http://127.0.0.1:{port}/v1/models"))
            .send()
            .await
        {
            if let Ok(v) = resp.json::<Value>().await {
                if v["data"][0]["id"] == model {
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("mtplx stub never became ready for {model}");
}

fn mtplx_stub_ctl(port: u16, script: &std::path::Path, host: &str, model_id: &str) -> Controller {
    Controller::with_port_busy(
        json!({
            "models": { model_id: { "memory_gb": 1, "placements": [{
                "host": host,
                "backend": "mtplx",
                "kind": "supervised",
                "model_id": model_id,
                "control_url": format!("http://127.0.0.1:{port}"),
                "manual": false,
                "command": format!("{} --model {{model_id}} --port {{port}}", script.display()),
                "port": port,
            }]}},
            "idle_minutes": 15,
            "headroom_gb": 8,
            "wait_ms": {"normal": 6000},
        }),
        Arc::new(|_| false),
    )
}

// Issue #52: an idle MTPLX engine serving a different model must be stopped
// and relaunched with `--model <requested>` — the NeedsSwap verdict rides the
// existing supervised stop/start path.
#[tokio::test]
async fn mtplx_needs_swap_restarts_engine_with_requested_model() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let port = free_port();
    let script = mtplx_stub_script(dir.path(), port);
    let name = "mtplxsweep-a-mtplx";
    start_mtplx_stub(name, &script, port, "modelA");
    wait_mtplx_ready(port, "modelA").await;

    let ctl = mtplx_stub_ctl(port, &script, "mtplxsweep-a", "modelB");
    // Cold python startup on a loaded CI runner can outlast one ensure wait;
    // 202 is the contract for that, so poll like a real client until loaded.
    let (mut code, mut body) = (0u16, Value::Null);
    for _ in 0..40 {
        (code, body) = ctl.ensure("modelB", Some(6000), false).await;
        if code == 200 {
            break;
        }
        assert_eq!(code, 202, "{body}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["status"], "loaded", "{body}");

    let log = std::fs::read_to_string(dir.path().join("argv.log")).unwrap();
    let lines: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines.len(),
        2,
        "swap must stop then start exactly once: {lines:?}"
    );
    assert!(lines[0].contains("--model modelA"), "{lines:?}");
    assert!(lines[1].contains("--model modelB"), "{lines:?}");
    proc::stop(name, Duration::from_secs(5));
}

// Issue #52: the engine's own flight report is authoritative — a swap while
// requests are in flight must be refused with 409 and the engine must NOT be
// stopped (the #68 router-stream guard only sees host streams).
#[tokio::test]
async fn mtplx_busy_refuses_swap_and_keeps_engine_running() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let port = free_port();
    let script = mtplx_stub_script(dir.path(), port);
    let name = "mtplxsweep-b-mtplx";
    start_mtplx_stub(name, &script, port, "modelA");
    wait_mtplx_ready(port, "modelA").await;

    // One in-flight request reported by the engine's flight endpoint.
    std::fs::write(
        dir.path().join("srv/modelA/v1/mtplx/flight"),
        r#"{"active":[{"id":"r1"}]}"#,
    )
    .unwrap();

    let ctl = mtplx_stub_ctl(port, &script, "mtplxsweep-b", "modelB");
    let (code, body) = ctl.ensure("modelB", Some(1500), false).await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["status"], "busy", "{body}");
    assert_eq!(body["active_requests"], 1, "{body}");
    let err = body["error"].as_str().unwrap_or_default();
    assert!(err.contains("busy") && err.contains("refusing to swap"), "{err}");
    assert!(
        proc::alive(name),
        "Busy must never stop the engine: {body}"
    );
    let log = std::fs::read_to_string(dir.path().join("argv.log")).unwrap();
    assert_eq!(
        log.lines().count(),
        1,
        "Busy must not restart the engine: {log}"
    );
    proc::stop(name, Duration::from_secs(5));
}

// Issue #52: loaded == requested is Serve — route to the running engine,
// never restart it.
#[tokio::test]
async fn mtplx_serve_on_loaded_model_does_not_restart() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let port = free_port();
    let script = mtplx_stub_script(dir.path(), port);
    let name = "mtplxsweep-c-mtplx";
    start_mtplx_stub(name, &script, port, "modelA");
    wait_mtplx_ready(port, "modelA").await;
    let pid_before = proc::adopt(name).map(|i| i.pid);

    let ctl = mtplx_stub_ctl(port, &script, "mtplxsweep-c", "modelA");
    let (code, body) = ctl.ensure("modelA", Some(1500), false).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["status"], "loaded", "{body}");
    assert_eq!(
        proc::adopt(name).map(|i| i.pid),
        pid_before,
        "Serve must not restart the engine"
    );
    let log = std::fs::read_to_string(dir.path().join("argv.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "Serve must not relaunch: {log}");
    proc::stop(name, Duration::from_secs(5));
}

// ---- Issue #89: wedged-deployment auto-recovery in the controller sweep ----

/// Stub supervised litellm child: a tracked shell process that stays alive.
/// Returns the pid recorded for `cuttle-litellm`.
fn spawn_stub_litellm(dir: &std::path::Path) -> u32 {
    let script = dir.join("litellm-stub.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nsleep 300\n",
    )
    .unwrap();
    let argv: Vec<String> = vec!["/bin/sh".into(), script.to_string_lossy().into_owned()];
    let info = proc::spawn("cuttle-litellm", &argv, None).unwrap();
    info.pid
}

/// Mock router `/telemetry`: the wedged list plus cluster-wide active_count,
/// the two fields the controller's recovery pass reads.
async fn start_telemetry_server(active_count: u64, wedged: Vec<Value>) -> String {
    type TelemetryState = Arc<Mutex<(u64, Vec<Value>)>>;
    let state: TelemetryState = Arc::new(Mutex::new((active_count, wedged)));
    async fn handler(State(st): State<TelemetryState>) -> impl IntoResponse {
        let g = st.lock().unwrap();
        Json(json!({ "active_count": g.0, "wedged": g.1.clone() }))
    }
    let app = Router::new()
        .route("/telemetry", axum::routing::get(handler))
        .with_state(state);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://127.0.0.1:{port}/telemetry")
}

fn wedged_entry(deployment: &str) -> Value {
    let (model, host) = deployment.split_once('@').unwrap();
    json!({
        "model": model,
        "host": host,
        "deployment": deployment,
        "slots_exhausted_errors": 3,
        "seconds_since_last_error": 1.0,
    })
}

fn wedged_recovery_limits() -> cuttle::controller::runtime::WedgedRecoveryLimits {
    cuttle::controller::runtime::WedgedRecoveryLimits {
        sustained_secs: 0.0,
        cooldown_secs: 900.0,
    }
}

fn decision_lines(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect()
}

#[tokio::test]
async fn wedged_recovery_restarts_stub_litellm_once_and_logs_decision() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let log_path = dir.path().join("decisions.jsonl");
    let ctl = Controller::new(json!({}));
    let old_pid = spawn_stub_litellm(dir.path());
    let url = start_telemetry_server(0, vec![wedged_entry("qwen4-35b@framework")]).await;
    let limits = wedged_recovery_limits();

    // First observation seeds the tracker; a single sighting never acts.
    let first = ctl
        .wedged_recovery(&url, &log_path, limits)
        .await;
    assert!(first.is_empty(), "one sighting must not act: {first:?}");

    // Second consecutive sighting past the sustained window: ONE restart.
    let second = ctl
        .wedged_recovery(&url, &log_path, limits)
        .await;
    assert_eq!(second.len(), 1, "{second:?}");
    assert_eq!(second[0]["deployment"], json!("qwen4-35b@framework"));
    assert_eq!(second[0]["outcome"], json!("restarted"));

    // The stub litellm child was really restarted: new pid, still alive.
    let new_pid = proc::recorded_pid("cuttle-litellm").expect("child must be tracked");
    assert_ne!(new_pid, old_pid, "litellm child must have a new pid");
    assert!(proc::running_pid(new_pid));

    // Every attempt lands in the decision log.
    let lines = decision_lines(&log_path);
    let recs: Vec<&Value> = lines
        .iter()
        .filter(|l| l["event"] == json!("wedged_recovery"))
        .collect();
    assert_eq!(recs.len(), 1, "{lines:?}");
    assert_eq!(recs[0]["deployment"], json!("qwen4-35b@framework"));
    assert_eq!(recs[0]["outcome"], json!("restarted"));

    proc::stop("cuttle-litellm", Duration::from_secs(5));
}

#[tokio::test]
async fn wedged_recovery_does_not_retry_within_cooldown() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let log_path = dir.path().join("decisions.jsonl");
    let ctl = Controller::new(json!({}));
    let _old_pid = spawn_stub_litellm(dir.path());
    let url = start_telemetry_server(0, vec![wedged_entry("qwen4-35b@framework")]).await;
    let limits = wedged_recovery_limits();

    ctl.wedged_recovery(&url, &log_path, limits).await;
    let acted = ctl.wedged_recovery(&url, &log_path, limits).await;
    assert_eq!(acted[0]["outcome"], json!("restarted"));
    let pid_after_restart = proc::recorded_pid("cuttle-litellm").unwrap();

    // The deployment is still wedged: further sweeps inside the 15-minute
    // cooldown must be inert, and no extra restart may happen.
    let third = ctl.wedged_recovery(&url, &log_path, limits).await;
    let fourth = ctl.wedged_recovery(&url, &log_path, limits).await;
    assert!(third.is_empty(), "{third:?}");
    assert!(fourth.is_empty(), "{fourth:?}");
    assert_eq!(proc::recorded_pid("cuttle-litellm"), Some(pid_after_restart));
    assert_eq!(
        decision_lines(&log_path)
            .iter()
            .filter(|l| l["event"] == json!("wedged_recovery"))
            .count(),
        1,
        "exactly one attempt in the log"
    );

    proc::stop("cuttle-litellm", Duration::from_secs(5));
}

#[tokio::test]
async fn wedged_recovery_never_acts_with_inflight_streams() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let log_path = dir.path().join("decisions.jsonl");
    let ctl = Controller::new(json!({}));
    let pid = spawn_stub_litellm(dir.path());
    // active_count > 0: live streams exist cluster-wide (#68 rule) — the
    // restart would kill them, so no action even past the sustained window.
    let url = start_telemetry_server(2, vec![wedged_entry("qwen4-35b@framework")]).await;
    let limits = wedged_recovery_limits();

    for _ in 0..3 {
        let res = ctl.wedged_recovery(&url, &log_path, limits).await;
        assert!(res.is_empty(), "in-flight streams must block recovery: {res:?}");
    }
    assert_eq!(proc::recorded_pid("cuttle-litellm"), Some(pid));
    assert!(!log_path.exists(), "no attempt, no decision-log line");

    proc::stop("cuttle-litellm", Duration::from_secs(5));
}

#[tokio::test]
async fn wedged_recovery_with_unreachable_router_is_inert() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let log_path = dir.path().join("decisions.jsonl");
    let ctl = Controller::new(json!({}));
    let url = format!("http://127.0.0.1:{}/telemetry", free_port());

    for _ in 0..3 {
        let res = ctl
            .wedged_recovery(&url, &log_path, wedged_recovery_limits())
            .await;
        assert!(res.is_empty());
    }
    assert!(!log_path.exists());
}

#[tokio::test]
async fn wedged_recovery_untracked_litellm_flags_manual_restart() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("CUTTLE_RUN_DIR", dir.path().join("run"));
    let log_path = dir.path().join("decisions.jsonl");
    let ctl = Controller::new(json!({}));
    // No tracked cuttle-litellm child: recovery cannot restart anything.
    let url = start_telemetry_server(0, vec![wedged_entry("qwen4-35b@framework")]).await;
    let limits = wedged_recovery_limits();

    ctl.wedged_recovery(&url, &log_path, limits).await;
    let acted = ctl.wedged_recovery(&url, &log_path, limits).await;
    assert_eq!(acted[0]["outcome"], json!("manual_restart_needed"), "{acted:?}");

    let lines = decision_lines(&log_path);
    assert!(
        lines.iter().any(|l| l["event"] == json!("wedged_recovery")
            && l["outcome"] == json!("manual_restart_needed")),
        "{lines:?}"
    );

    // `cuttle status` reads the controller state: the manual-restart flag
    // must be surfaced instead of reporting green.
    let state = ctl.state().await;
    assert_eq!(state["wedged_manual_restart"], json!(true));
    let deps = state["wedged_manual_deployments"].as_array().unwrap();
    assert!(deps.iter().any(|d| d["deployment"] == json!("qwen4-35b@framework")));
}

// ---- Controller download cancel (#61) ----

fn cancel_stub_plan() -> cuttle::tui::browser::InstallPlan {
    let hub = cuttle::model_get::InstallPlan {
        model_name: "stub-model".into(),
        model_id: "stub/repo".into(),
        format: cuttle::model_get::ModelFormat::Gguf,
        quant: None,
        target_host: "studio".into(),
        target_host_is_local: true,
        engine: cuttle::model_get::TargetEngine::LlamaCpp,
        backend_key: "llama_cpp".into(),
        download_bytes: 100,
        estimated_memory_gb: 1.0,
        context: 4096,
        available_disk_bytes: None,
        host_memory_gb: None,
        host_ceiling_gb: None,
        missing_engine: None,
        existing_engine_path: None,
        dest_path: std::path::PathBuf::from("/tmp/stub.gguf"),
        files: vec![],
        source: cuttle::model_get::ModelSource::HuggingFace {
            repo_id: "stub/repo".into(),
            revision: "main".into(),
            files: vec![],
            primary_file: "model.gguf".into(),
        },
        tier: None,
        parameters_raw: None,
        is_embedding: false,
        warnings: vec![],
    };
    cuttle::tui::browser::InstallPlan {
        model_alias: "stub-model".into(),
        model_id: "stub/repo".into(),
        target_host: "studio".into(),
        engine: "llama_cpp".into(),
        quant: "Q4_K_M".into(),
        format: "gguf".into(),
        dest_path: None,
        download_bytes: 100,
        disk_free_bytes: None,
        estimated_memory_gb: 1.0,
        context: 4096,
        tiers: vec![],
        missing_engine: false,
        bandwidth_refused: false,
        cluster_path: None,
        controller_port: 8099,
        router_port: 8090,
        gateway_key: None,
        hub_plan: hub,
        hub_config: Some(cuttle::model_get::HubConfig {
            offline: true,
            ..Default::default()
        }),
    }
}

async fn spawn_cancel_app(store: Arc<cuttle::controller::downloads::DownloadStore>) -> u16 {
    let ctl = Arc::new(Controller::new(json!({
        "models": {},
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 50},
    })));
    let app = cuttle::controller::make_router_with_store(ctl, None, store, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

#[tokio::test]
async fn download_cancel_stops_child_and_marks_cancelled() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The executor ticks forever; only a cancel can end it. The tick counter
    // proves the child task actually stopped after the cancel.
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticks2 = ticks.clone();
    let store = cuttle::controller::downloads::DownloadStore::new(Arc::new(
        move |_plan, _tx| {
            let ticks = ticks2.clone();
            Box::pin(async move {
                loop {
                    ticks.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        },
    ));
    let port = spawn_cancel_app(store).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let resp = client
        .post(format!("http://127.0.0.1:{port}/downloads"))
        .json(&cancel_stub_plan())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let job_id: String = resp.json::<Value>().await.unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let resp = client
        .post(format!("http://127.0.0.1:{port}/downloads/{job_id}/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let job: Value = client
        .get(format!("http://127.0.0.1:{port}/downloads/{job_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(job["status"], json!("cancelled"));

    // The aborted task must not keep ticking.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let after = ticks.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        ticks.load(Ordering::SeqCst),
        after,
        "executor task kept running after cancel"
    );
}

#[tokio::test]
async fn download_cancel_unknown_id_is_404() {
    let store = cuttle::controller::downloads::DownloadStore::new(Arc::new(
        |_plan, _tx| {
            Box::pin(async { Ok(cuttle::tui::browser::BrowserOutcome {
                ok: true,
                model_alias: "stub-model".into(),
                target_host: "studio".into(),
                engine: "llama_cpp".into(),
                message: String::new(),
                litellm_pending: false,
                litellm_restart_failed: false,
                verified: true,
                sample_reply: None,
                measured_tps: None,
                backup_path: None,
            }) })
        },
    ));
    let port = spawn_cancel_app(store).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let resp = client
        .post(format!("http://127.0.0.1:{port}/downloads/no-such-job/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// Issue #104 part 1: coordinator-served /bootstrap.sh install script.
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_script_pins_release_and_guards_platform() {
    let script = cuttle::controller::server::render_bootstrap_sh("http://10.0.0.9:8099");
    let version = cuttle::upgrade::VERSION;
    // Pinned to the coordinator's own version and the repo's release asset
    // naming (src/upgrade.rs).
    assert!(script.contains(&format!("VERSION=\"{version}\"")), "{script}");
    assert!(
        script.contains(&format!(
            "https://github.com/{}/releases/download/v{version}",
            cuttle::upgrade::DEFAULT_REPO
        )),
        "{script}"
    );
    assert!(script.contains("cuttle-${VERSION}-${TRIPLE}.tar.gz"), "{script}");
    // Checksum path mirrors the release SHA256SUMS the upgrade flow verifies.
    assert!(script.contains("SHA256SUMS"), "{script}");
    // OS/arch guard: the exact release triples upgrade::target_triple uses.
    assert!(script.contains("aarch64-apple-darwin"), "{script}");
    assert!(script.contains("x86_64-unknown-linux-gnu"), "{script}");
    assert!(script.contains("aarch64-unknown-linux-gnu"), "{script}");
    assert!(script.contains("unsupported platform"), "{script}");
    // Install location + PATH note, never destructive.
    assert!(script.contains(".local/bin"), "{script}");
    assert!(script.contains("PATH"), "{script}");
    // Non-interactive join invocation with the positional pairing code.
    assert!(
        script.contains("\"$INSTALL_DIR/cuttle\" join \"$1\" --coordinator \"$COORDINATOR_URL\" --no-prompt"),
        "{script}"
    );
    // COORDINATOR_URL env override with the request-host default.
    assert!(script.contains("http://10.0.0.9:8099"), "{script}");

    // The generated script must be valid POSIX sh.
    let tmp = std::env::temp_dir().join(format!("cuttle-bootstrap-{}.sh", std::process::id()));
    std::fs::write(&tmp, &script).unwrap();
    let out = std::process::Command::new("sh")
        .arg("-n")
        .arg(&tmp)
        .output()
        .expect("sh available for syntax check");
    let _ = std::fs::remove_file(&tmp);
    assert!(
        out.status.success(),
        "sh -n failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn bootstrap_sh_endpoint_serves_script_without_master_key() {
    // Issue #104: the endpoint is unauthenticated (like /node/join) even
    // when the gateway master key gate is active — enrollment still needs
    // the pairing code, checked at join time.
    let dir = TempDir::new().unwrap();
    let site = dir.path().join("cluster.yaml");
    std::fs::write(
        &site,
        r#"
version: 2
gateway:
  port: 4000
  master_key: sk-secret
hosts:
  h:
    os: linux
    memory_gb: 64
    backend:
      omlx:
        control_url: "http://127.0.0.1:8000"
        gateway_url: "http://127.0.0.1:8000/v1"
models:
  m:
    memory_gb: 1
    placements:
      - host: h
        backend: omlx
        model_id: m
routing:
  tiers:
    normal: [m]
"#,
    )
    .unwrap();
    let ctl = Controller::new(json!({ "models": {}, "idle_minutes": 15, "headroom_gb": 8, "wait_ms": {"normal": 50} }));
    let app = make_router(std::sync::Arc::new(ctl), Some(site))
        .layer(axum::middleware::from_fn(|mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([10, 0, 0, 99], 5555)),
            ));
            next.run(req).await
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = client.get(format!("{base}/bootstrap.sh")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(reqwest::header::CONTENT_TYPE).unwrap(),
        "text/x-shellscript; charset=utf-8"
    );
    let body = resp.text().await.unwrap();
    assert!(
        body.contains(&format!("VERSION=\"{}\"", cuttle::upgrade::VERSION)),
        "script must pin the coordinator version: {body}"
    );
    assert!(body.contains("/releases/download/v"), "{body}");
    assert!(body.contains(r#"join "$1" --coordinator"#), "{body}");
    assert!(body.contains("unsupported platform"), "{body}");
    // Default coordinator comes from the request Host header.
    assert!(body.contains(&base), "{body}");
}

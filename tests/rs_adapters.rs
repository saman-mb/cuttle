use axum::{
    extract::State,
    http::{Method, StatusCode, Uri},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use cuttle::controller::adapters::{adapter_for, Capabilities};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

#[derive(Default)]
struct MockState {
    routes: HashMap<(String, String), (StatusCode, Value)>,
    paths: Vec<(String, String)>,
    bodies: HashMap<String, Value>,
}

async fn mock_handler(
    State(state): State<Arc<Mutex<MockState>>>,
    method: Method,
    uri: Uri,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let path = uri.path().to_string();
    let mut guard = state.lock().unwrap();
    guard.paths.push((method.to_string(), path.clone()));
    if let Some(Json(b)) = body {
        guard.bodies.insert(path.clone(), b);
    }
    if let Some((status, payload)) = guard.routes.get(&(method.to_string(), path)) {
        (*status, Json(payload.clone())).into_response()
    } else {
        (StatusCode::NOT_FOUND, "").into_response()
    }
}

async fn start_mock(
    routes: Vec<(&str, &str, StatusCode, Value)>,
) -> (String, Arc<Mutex<MockState>>) {
    let mut map = HashMap::new();
    for (m, p, s, v) in routes {
        map.insert((m.to_string(), p.to_string()), (s, v));
    }
    let state = Arc::new(Mutex::new(MockState {
        routes: map,
        ..Default::default()
    }));
    let app = Router::new()
        .route("/{*rest}", any(mock_handler))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn ollama_routes() -> Vec<(&'static str, &'static str, StatusCode, Value)> {
    vec![
        (
            "GET",
            "/api/tags",
            StatusCode::OK,
            json!({
                "models": [
                    {"name": "llama3.2:latest", "size": 2_000_000_000u64},
                    {"name": "b:latest", "size": 5}
                ]
            }),
        ),
        (
            "GET",
            "/api/ps",
            StatusCode::OK,
            json!({"models": [{"model": "llama3.2:latest", "size_vram": 1_500_000_000u64}]}),
        ),
        ("POST", "/api/generate", StatusCode::OK, json!({"done": true})),
    ]
}

#[tokio::test]
async fn ollama_registry_models_unload_and_v1_strip() {
    let adapter = adapter_for("ollama");
    assert_eq!(
        adapter.capabilities(),
        Capabilities {
            supports_ensure: false,
            supports_unload: true,
            supervise: false
        }
    );

    let (base, state) = start_mock(ollama_routes()).await;
    let c = client();
    let models = adapter.models(&c, &base).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["llama3.2:latest", "b:latest"]);
    assert!(models[0].loaded);
    assert_eq!(models[0].size_bytes, 2_000_000_000);
    assert!(!models[1].loaded);
    assert_eq!(
        adapter.available(&c, &base).await.unwrap(),
        vec!["llama3.2:latest", "b:latest"]
    );

    // /v1 suffix stripped internally
    assert!(!adapter.models(&c, &format!("{base}/v1")).await.unwrap().is_empty());

    // unload sends keep_alive: 0
    adapter.unload(&c, &base, "llama3.2:latest").await.unwrap();
    let guard = state.lock().unwrap();
    assert_eq!(
        guard.bodies.get("/api/generate").unwrap(),
        &json!({"model": "llama3.2:latest", "keep_alive": 0})
    );
}

#[tokio::test]
async fn lmstudio_registry_state_legacy_and_unload() {
    let adapter = adapter_for("lmstudio");
    assert_eq!(
        adapter.capabilities(),
        Capabilities {
            supports_ensure: false,
            supports_unload: true,
            supervise: false
        }
    );

    let (base, state) = start_mock(vec![
        (
            "GET",
            "/api/v0/models",
            StatusCode::OK,
            json!({
                "data": [
                    {"id": "qwen4-14b", "state": {"loaded": [{"context_length": 8192}], "not_loaded": []}},
                    {"id": "gemma-9b", "state": {"loaded": [], "not_loaded": [{"context_length": 4096}]}}
                ]
            }),
        ),
        (
            "POST",
            "/api/v0/models/qwen4-14b/unload",
            StatusCode::OK,
            json!({"id": "qwen4-14b", "status": "unloaded"}),
        ),
    ])
    .await;
    let c = client();
    let models = adapter.models(&c, &base).await.unwrap();
    assert_eq!(models[0].id, "qwen4-14b");
    assert!(models[0].loaded);
    assert_eq!(models[1].id, "gemma-9b");
    assert!(!models[1].loaded);

    adapter.unload(&c, &base, "qwen4-14b").await.unwrap();
    assert!(state
        .lock()
        .unwrap()
        .paths
        .contains(&("POST".into(), "/api/v0/models/qwen4-14b/unload".into())));

    // Legacy loaded_instances
    let (base2, _) = start_mock(vec![(
        "GET",
        "/api/v0/models",
        StatusCode::OK,
        json!({"data": [{"id": "m1", "loaded_instances": [{"context_length": 4096}]}]}),
    )])
    .await;
    assert!(adapter.models(&c, &base2).await.unwrap()[0].loaded);
}

#[tokio::test]
async fn vllm_mtplx_llama_swap_omlx_generic_capabilities_and_models() {
    let c = client();

    // vllm
    let vllm = adapter_for("vllm");
    assert!(!vllm.capabilities().supports_ensure && !vllm.capabilities().supports_unload);
    let (v_base, _) = start_mock(vec![(
        "GET",
        "/v1/models",
        StatusCode::OK,
        json!({"data": [{"id": "meta-llama/Llama-3.1-8B"}]}),
    )])
    .await;
    let vm = vllm.models(&c, &format!("{v_base}/v1")).await.unwrap();
    assert_eq!(vm[0].id, "meta-llama/Llama-3.1-8B");
    assert!(vm[0].loaded);

    // generic returns loaded = false
    let gen = adapter_for("unknown-backend");
    assert!(!gen.models(&c, &v_base).await.unwrap()[0].loaded);

    // llama_swap
    let ls = adapter_for("llama_swap");
    let (ls_base, ls_state) = start_mock(vec![
        (
            "GET",
            "/running",
            StatusCode::OK,
            json!({"running": [{"model": "qwen4-35b", "state": "ready"}]}),
        ),
        (
            "GET",
            "/v1/models",
            StatusCode::OK,
            json!({"data": [{"id": "qwen4-35b"}]}),
        ),
        (
            "POST",
            "/api/models/unload/qwen4-35b",
            StatusCode::OK,
            json!("ok"),
        ),
    ])
    .await;
    assert!(ls.models(&c, &ls_base).await.unwrap()[0].loaded);
    assert_eq!(ls.available(&c, &ls_base).await.unwrap(), vec!["qwen4-35b"]);
    ls.unload(&c, &ls_base, "qwen4-35b").await.unwrap();
    assert!(ls_state
        .lock()
        .unwrap()
        .paths
        .contains(&("POST".into(), "/api/models/unload/qwen4-35b".into())));

    // omlx
    let omlx = adapter_for("omlx");
    assert!(omlx.capabilities().supports_ensure && omlx.capabilities().supports_unload);
    let (o_base, _) = start_mock(vec![
        (
            "GET",
            "/admin/api/models",
            StatusCode::OK,
            json!({"models": [{"id": "glm", "loaded": true, "actual_size": 1000, "pinned": true}]}),
        ),
        (
            "GET",
            "/admin/api/activity",
            StatusCode::OK,
            json!({"active_models": {"model_memory_used": 1000, "model_memory_max": 2000, "total_active_requests": 2, "memory_pressure": {"pressure_level": "warn"}}}),
        ),
    ])
    .await;
    let om = omlx.models(&c, &o_base).await.unwrap();
    assert!(om[0].loaded && om[0].pinned);
    let act = omlx.activity(&c, &o_base).await.unwrap().expect("omlx always reports activity");
    assert_eq!(act.used_bytes, 1000);
    assert_eq!(act.max_bytes, 2000);
    assert_eq!(act.active_requests, 2);
    assert_eq!(act.pressure, "warn");
}

// ---- #63: activity() per engine — Some(loaded/total) when the engine
// reports, None when it cannot. No live servers; fake HTTP bodies only.

#[tokio::test]
async fn llama_swap_activity_reports_slot_load_from_upstream_slots() {
    // llama-swap has no /slots route (#99); per-model slots live under
    // /upstream/<model_id>/slots. The second running model's upstream probe
    // 404s and must be skipped, not counted.
    let (base, _state) = start_mock(vec![
        (
            "GET",
            "/running",
            StatusCode::OK,
            json!({"running": [
                {"model": "qwen4-35b", "state": "ready"},
                {"model": "ghost-7b", "state": "ready"},
            ]}),
        ),
        (
            "GET",
            "/upstream/qwen4-35b/slots",
            StatusCode::OK,
            json!([
                {"id": 0, "task": [{"id": 0, "question": "hi"}]},
                {"id": 1, "task": []},
                {"id": 2, "is_processing": true},
            ]),
        ),
        // /upstream/ghost-7b/slots intentionally absent -> 404 -> skipped.
    ])
    .await;
    let act = adapter_for("llama_swap")
        .activity(&client(), &base)
        .await
        .unwrap()
        .expect("upstream slots reported — must not degrade to None");
    assert_eq!(act.active_requests, 2);
    assert_eq!(act.raw["slots_busy"], 2);
    assert_eq!(
        act.raw["models"],
        json!([{"id": "qwen4-35b", "active_requests": 2}])
    );
}

#[tokio::test]
async fn llama_swap_activity_is_none_when_engine_cannot_report() {
    // No /running route -> mock answers 404. llama_swap decisions never
    // depend on this figure, so it must degrade to None, never error or
    // fabricate.
    let (base, _state) = start_mock(vec![]).await;
    let act = adapter_for("llama_swap")
        .activity(&client(), &base)
        .await
        .unwrap();
    assert!(act.is_none());
}

#[tokio::test]
async fn lmstudio_activity_is_none_even_when_models_report() {
    // LM Studio has no request counters or memory pressure (#100): even a
    // healthy /api/v0/models response must not fabricate an idle-healthy
    // activity signal.
    let (base, _state) = start_mock(vec![(
        "GET",
        "/api/v0/models",
        StatusCode::OK,
        json!({"data": [
            {"id": "a", "state": {"loaded": true}},
            {"id": "b", "state": {"loaded": false}},
        ]}),
    )])
    .await;
    let act = adapter_for("lmstudio")
        .activity(&client(), &base)
        .await
        .unwrap();
    assert!(act.is_none(), "lmstudio must report no activity");
}

#[tokio::test]
async fn lmstudio_activity_is_none_when_models_unavailable() {
    let (base, _state) = start_mock(vec![]).await;
    let act = adapter_for("lmstudio")
        .activity(&client(), &base)
        .await
        .unwrap();
    assert!(act.is_none());
}

#[tokio::test]
async fn engines_without_an_activity_signal_return_none() {
    // ollama/vllm/generic carry no request counters or memory figures —
    // activity must be None (no signal), never a fabricated zero.
    let (base, _state) = start_mock(vec![]).await;
    let c = client();
    for name in ["ollama", "vllm", "generic"] {
        let act = adapter_for(name).activity(&c, &base).await.unwrap();
        assert!(act.is_none(), "{name} must report no activity");
    }
}

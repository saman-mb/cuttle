use super::*;
use tokio::net::TcpStream;
use axum::extract::Query;
use axum::routing::get;

async fn serve(app: AxumRouter) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn engine() -> String {
    serve(AxumRouter::new().route(
        "/v1/chat/completions",
        post(|Json(input): Json<Value>| async move {
            (
                [("content-type", "text/event-stream")],
                format!("data: {}\n\n", input["model"]),
            )
        }),
    ))
    .await
}

fn config(controller: &str, gateway: &str) -> Value {
    let placement = |host| {
        json!({
            "model":"mid", "host":host, "backend":"omlx", "model_id":format!("mid-{host}"),
            "max_parallel":1, "context":4096, "memory_gb":1, "family":"mid",
            "gateway_url":gateway, "api_key":"local"
        })
    };
    json!({
        "controller_url":controller, "tier_order":["normal"], "tiers":{"normal":["mid"]},
        "default_tier":"normal", "criteria":{"normal":"General"}, "direct_local_proxy":true,
        "model_hosts":{"mid":["a","b"]}, "placements":[placement("a"),placement("b")],
        "pools":{"home":{"models":["mid"]}}, "wait_ms":{"default":0}
    })
}

#[tokio::test]
async fn oversized_explicit_scheduled_model_returns_context_error_instead_of_retryable_503() {
    let mut cfg = config("http://127.0.0.1:1", "http://127.0.0.1:1");
    cfg["contexts"] = json!({"mid": 10});
    for placement in cfg["placements"].as_array_mut().unwrap() {
        placement["context"] = json!(10);
    }
    let router = Arc::new(RouterService::new(cfg, "http://127.0.0.1:1", 0));
    let response = chat(&router, "mid").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"], "context_length_error");
    assert_eq!(body["error"]["context_window"], 10);
}

async fn chat(router: &Arc<RouterService>, model: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert("x-cuttle-tier", HeaderValue::from_static("normal"));
    handle_model_request(
        AppState {
            router: router.clone(),
            site_path: None,
        },
        headers,
        json!({"model":model,"messages":[{"role":"user","content":"hello"}]}),
        "/v1/chat/completions",
        "hello".into(),
    )
    .await
}

async fn assert_target(resp: Response, host: &str, expected: &str) {
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-cuttle-host"], host);
    let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
    assert_eq!(bytes, format!("data: \"{expected}\"\n\n"));
}

#[tokio::test]
async fn automatic_and_explicit_requests_follow_worker_health_across_refreshes() {
    let state = Arc::new(Mutex::new(Value::Null));
    let mock = state.clone();
    let app = AxumRouter::new().route(
        "/state",
        get(move || {
            let body = mock.lock().unwrap().clone();
            async move { Json(body) }
        }),
    );
    let ctl = serve(app.route(
        "/ensure",
        post(|Query(query): Query<HashMap<String, String>>| async move {
            Json(json!({"host":query.get("preferred_host"),"backend":"omlx","status":"loaded"}))
        }),
    ))
    .await;
    let gateway = engine().await;
    let tmp = tempfile::tempdir().unwrap();
    let mut service = RouterService::with_telemetry(
        config(&ctl, &gateway),
        &gateway,
        0,
        Arc::new(TelemetryStore::with_stats_path(None)),
    );
    service.decision_log_path = tmp.path().join("decisions.jsonl");
    let router = Arc::new(service);
    for host in ["a", "b", "a"] {
        let backend = |id| {
            json!({
                "host":id, "backend":"omlx", "error":(id != host).then_some("asleep"),
                "models":[{"id":format!("mid-{id}")}]
            })
        };
        *state.lock().unwrap() = json!({"backends":{"a/omlx":backend("a"),"b/omlx":backend("b")}});
        router
            .scheduler
            .refresh_from_controller(&router.api_client, &ctl)
            .await;
        let capacity = router.scheduler.capacity_snapshot(&Default::default());
        assert_eq!(capacity["pools"]["home"]["hardware_slots"], 1);
        let alias = if host == "a" { "mid" } else { "mid@b" };
        assert_target(chat(&router, "auto").await, host, alias).await;
        assert_target(chat(&router, "mid").await, host, &format!("mid-{host}")).await;
        assert_eq!(router.route("hello").await["host"], host);
    }
    // While a stream is held on a, the returning b can take new work.
    let held = chat(&router, "auto").await;
    state.lock().unwrap()["backends"]["b/omlx"]["error"] = Value::Null;
    router
        .scheduler
        .refresh_from_controller(&router.api_client, &ctl)
        .await;
    let capacity = router.scheduler.capacity_snapshot(&Default::default());
    assert_eq!(capacity["pools"]["home"]["hardware_slots"], 2);
    assert_eq!(capacity["pools"]["home"]["free_slots"], 1);
    assert_target(chat(&router, "auto").await, "b", "mid@b").await;
    assert_target(chat(&router, "mid").await, "b", "mid-b").await;
    *state.lock().unwrap() = json!({"backends":{}});
    router
        .scheduler
        .refresh_from_controller(&router.api_client, &ctl)
        .await;
    for model in ["auto", "mid", "pool/home"] {
        assert_eq!(
            chat(&router, model).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(router.route("hello").await["preflight"], "unavailable");
    assert_target(held, "a", "mid").await;
}

#[tokio::test]
async fn cold_lease_follows_controller_approval_only_on_a_compatible_host() {
    let ctl = serve(AxumRouter::new().route(
        "/ensure",
        post(|| async { Json(json!({"host":"b","backend":"omlx","status":"available"})) }),
    ))
    .await;
    let gateway = engine().await;
    let mut cfg = config(&ctl, &gateway);
    cfg["wait_ms"]["default"] = json!(500);
    let router = Arc::new(RouterService::with_telemetry(
        cfg.clone(),
        &gateway,
        0,
        Arc::new(TelemetryStore::with_stats_path(None)),
    ));
    router.scheduler.update_cluster_state(&json!({"backends":{
        "a/omlx":{"host":"a","backend":"omlx","models":[]},
        "b/omlx":{"host":"b","backend":"omlx","models":[]}
    }}));
    let resp = chat(&router, "mid").await;
    let cap = router.scheduler.capacity_snapshot(&Default::default());
    let placements = &cap["pools"]["home"]["placements"];
    assert_eq!(placements[0]["active"], 0);
    assert_eq!(placements[1]["active"], 1);
    assert_target(resp, "b", "mid-b").await;
    cfg["placements"][1]["context"] = json!(1);
    router.apply_config(cfg).await;
    assert_eq!(
        chat(&router, "pool/home").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn native_choice_is_validated_and_drives_workers() {
    let endpoint = serve(AxumRouter::new().route("/v1/decisions", post(|Json(req): Json<Value>| async move {
        assert_eq!(req["questions"][0]["type"], "choice");
        assert_eq!(req["input"], "test");
        Json(json!({"answers":[{"name":"tier","choice":"heavy","confidence":0.95}]}))
    }))).await;
    let cfg = json!({"decision_method":"decisions","decisioning_url":format!("{endpoint}/v1"),
        "placements":[{"host":"local","backend":"test","model":"small","model_id":"small","gateway_url":endpoint}],
        "decisioning_model":"small","tier_order":["normal","heavy"],"criteria":{"normal":"routine","heavy":"difficult"},
        "tiers":{"normal":["small"],"heavy":["large"]}});
    let r = RouterService::new(cfg, "http://localhost", 0);
    let cfg = r.config.read().await.clone();
    let (tier,confidence) = r.classify_structured(&cfg,"test").await.unwrap();
    assert_eq!(confidence,0.95);
    assert_eq!(crate::modes::worker_pool("speed",&tier),"local-review");
}

#[tokio::test]
async fn mode_pool_excludes_unselected_hosts() {
    let mut cfg = config("http://localhost", "http://localhost");
    cfg["pools"]["home"]["hosts"] = json!({"mid":["b"]});
    let scheduler = crate::router::ClusterScheduler::from_router_config(&cfg);
    let cap = scheduler.capacity_snapshot(&Default::default());
    let placements = cap["pools"]["home"]["placements"].as_array().unwrap();
    assert_eq!(placements.len(),1);
    assert_eq!(placements[0]["host"],"b");
}

#[tokio::test]
async fn unregistered_model_is_refused_before_forwarding() {
    let router = Arc::new(RouterService::new(config("http://127.0.0.1:1","http://127.0.0.1:1"),"http://127.0.0.1:1",0));
    assert_eq!(chat(&router, "unregistered").await.status(),StatusCode::NOT_FOUND);
    assert!(super::handlers::provider_override(&json!({"api_base":"https://provider.example"})));
}

// ---- Issue #126: request and stream idle timeouts; lease release ----

fn active_total(router: &RouterService) -> u64 {
    let cap = router.scheduler.capacity_snapshot(&Default::default());
    cap["pools"]["home"]["placements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["active"].as_u64().unwrap())
        .sum()
}

async fn ensure_controller() -> String {
    serve(AxumRouter::new().route(
        "/ensure",
        post(|| async { Json(json!({"host":"a","backend":"omlx","status":"loaded"})) }),
    ))
    .await
}

fn healthy_backends(router: &RouterService) {
    router.scheduler.update_cluster_state(&json!({"backends":{
        "a/omlx":{"host":"a","backend":"omlx","error":null,"models":[{"id":"mid-a"}]},
        "b/omlx":{"host":"b","backend":"omlx","error":null,"models":[{"id":"mid-b"}]}
    }}));
}

#[tokio::test]
async fn identical_briefs_keep_separate_worker_sessions() {
    let gateway = engine().await;
    let router = Arc::new(RouterService::with_telemetry(
        config(&ensure_controller().await, &gateway),
        &gateway,
        0,
        Arc::new(TelemetryStore::with_stats_path(None)),
    ));
    healthy_backends(&router);
    let a = "ac000000-0000-0000-0000-000000000001";
    let b = "ac000000-0000-0000-0000-000000000002";
    let brief = "Read the local rules and edit the assigned file.";
    for (id, text, count) in [
        (a, brief, 1),
        (b, brief, 2),
        (a, "Continue with the next check.", 2),
        ("invalid", brief, 3),
        ("also invalid", brief, 3),
    ] {
        let response = handle_model_request(
            AppState { router: router.clone(), site_path: None },
            HeaderMap::new(),
            json!({"model":"pool/home", "metadata":{"cuttle_worker":id},
                   "messages":[{"role":"user","content":text}]}),
            "/v1/chat/completions",
            text.into(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let snapshot = router.scheduler.debug_snapshot(&Default::default(), &Default::default());
        assert_eq!(snapshot["session_kv_count"], count);
    }
}

/// Upstream that accepts the request, sends SSE headers, and then never
/// yields a chunk — the exact wedge from the issue #126 audit.
async fn stalled_sse_engine() -> String {
    serve(AxumRouter::new().route(
        "/v1/chat/completions",
        post(|| async {
            let pending =
                futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                axum::body::Body::from_stream(pending),
            )
        }),
    ))
    .await
}

/// Upstream that accepts and starts a buffered JSON response but never
/// completes the body.
async fn stalled_json_engine() -> String {
    serve(AxumRouter::new().route(
        "/v1/chat/completions",
        post(|| async {
            let pending =
                futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
            (
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                axum::body::Body::from_stream(pending),
            )
        }),
    ))
    .await
}

/// Raw listener that accepts connections and never answers: the send/header
/// phase itself wedges.
async fn silent_listener() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held: Vec<TcpStream> = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn stalled_sse_forward_times_out_and_releases_the_lease() {
    let gateway = stalled_sse_engine().await;
    let ctl = ensure_controller().await;
    let mut cfg = config(&ctl, &gateway);
    cfg["upstream_idle_timeout_ms"] = json!(250);
    let router = Arc::new(RouterService::new(cfg, &gateway, 0));
    healthy_backends(&router);
    assert_eq!(active_total(&router), 0);

    let resp = chat(&router, "auto").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        active_total(&router),
        1,
        "the stalled stream must pin the placement lease"
    );

    let bytes = tokio::time::timeout(Duration::from_secs(10), axum::body::to_bytes(resp.into_body(), 64 * 1024))
        .await
        .expect("stream must terminate on the idle timeout, not hang")
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    assert!(
        text.contains("upstream_timeout") && text.contains("data:"),
        "client must see a clear terminal error frame: {text}"
    );

    assert_eq!(
        active_total(&router),
        0,
        "the placement's active lease count must return to baseline"
    );
}

#[tokio::test]
async fn stalled_buffered_forward_returns_gateway_timeout_json() {
    let gateway = stalled_json_engine().await;
    let ctl = ensure_controller().await;
    let mut cfg = config(&ctl, &gateway);
    cfg["upstream_idle_timeout_ms"] = json!(250);
    let router = Arc::new(RouterService::new(cfg, &gateway, 0));
    healthy_backends(&router);

    let resp = chat(&router, "auto").await;
    assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"], "upstream_timeout");
    assert_eq!(
        active_total(&router),
        0,
        "the lease must be released when the buffered forward times out"
    );
}

#[tokio::test]
async fn upstream_that_never_answers_hits_the_overall_request_timeout() {
    let gateway = silent_listener().await;
    let ctl = ensure_controller().await;
    let mut cfg = config(&ctl, &gateway);
    cfg["upstream_request_timeout_ms"] = json!(250);
    cfg["upstream_idle_timeout_ms"] = json!(60_000);
    let router = Arc::new(RouterService::new(cfg, &gateway, 0));
    healthy_backends(&router);

    let resp = chat(&router, "auto").await;
    assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"], "upstream_timeout");
    assert_eq!(body["error"]["phase"], "upstream_request_timeout");
    assert_eq!(active_total(&router), 0);
}

#[test]
fn router_config_parses_issue_126_timeout_fields() {
    let cfg = RouterConfig::from_value(&json!({}));
    assert_eq!(cfg.upstream_request_timeout_ms, 300_000);
    assert_eq!(cfg.upstream_idle_timeout_ms, 60_000);
    let cfg = RouterConfig::from_value(&json!({
        "upstream_request_timeout_ms": 1500,
        "upstream_idle_timeout_ms": 300
    }));
    assert_eq!(cfg.upstream_request_timeout_ms, 1500);
    assert_eq!(cfg.upstream_idle_timeout_ms, 300);
}

#[tokio::test]
async fn stalled_placement_is_circuit_broken_routes_to_healthy_sibling_and_recovers() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let stall_a = Arc::new(AtomicBool::new(true));
    let stall_flag = Arc::clone(&stall_a);
    let gw_a = serve(AxumRouter::new().route(
        "/v1/chat/completions",
        post(move |Json(input): Json<Value>| {
            let stall = stall_flag.load(Ordering::SeqCst) && input["model"] == "mid";
            async move {
                if stall {
                    let pending =
                        futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        axum::body::Body::from_stream(pending),
                    )
                } else {
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        axum::body::Body::from(format!("data: {}\n\n", input["model"])),
                    )
                }
            }
        }),
    ))
    .await;
    let ctl = ensure_controller().await;
    let mut cfg = config(&ctl, &gw_a);
    cfg["upstream_idle_timeout_ms"] = json!(150);
    cfg["breaker_cooldown_ms"] = json!(80);
    let router = Arc::new(RouterService::new(cfg, &gw_a, 0));
    healthy_backends(&router);

    // 1. Request 1 routes to a, stalls headers-only, times out, and opens the breaker.
    let resp1 = chat(&router, "auto").await;
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(resp1.headers()["x-cuttle-host"], "a");
    let bytes1 = tokio::time::timeout(
        Duration::from_secs(10),
        axum::body::to_bytes(resp1.into_body(), 64 * 1024),
    )
    .await
    .expect("stalled stream must time out")
    .unwrap();
    assert!(String::from_utf8_lossy(&bytes1).contains("upstream_timeout"));

    let cap = router.scheduler.capacity_snapshot(&Default::default());
    let placements = cap["pools"]["home"]["placements"].as_array().unwrap();
    let pa = placements.iter().find(|p| p["host"] == "a").unwrap();
    assert_eq!(pa["active"], 0);
    assert_eq!(pa["healthy"], false);
    assert_eq!(pa["circuit_breaker"], "open");
    assert_eq!(router.scheduler.breaker_snapshot().len(), 1);

    // 2. Request 2 automatically routes to healthy sibling b.
    assert_target(chat(&router, "auto").await, "b", "mid@b").await;

    // 3. Recovery: a serves again after cooldown; mark b errored so probe targets a.
    stall_a.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    router.scheduler.update_cluster_state(&json!({"backends":{
        "a/omlx":{"host":"a","backend":"omlx","error":null,"models":[{"id":"mid-a"}]},
        "b/omlx":{"host":"b","backend":"omlx","error":"down","models":[]}
    }}));
    let resp3 = chat(&router, "auto").await;
    assert_target(resp3, "a", "mid").await;

    let cap = router.scheduler.capacity_snapshot(&Default::default());
    let placements = cap["pools"]["home"]["placements"].as_array().unwrap();
    let pa = placements.iter().find(|p| p["host"] == "a").unwrap();
    assert_eq!(pa["circuit_breaker"], "closed");
    assert_eq!(pa["healthy"], true);
    assert!(cap["circuit_breakers"].as_array().unwrap().is_empty());
}

use super::*;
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

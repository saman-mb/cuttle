use axum::{
    body::Body,
    http::{header, StatusCode},
    response::IntoResponse,
    routing::post,
    Router,
};
use cuttle::router::{create_app, TelemetryStore};

/// Issue #127: the API-key gate reads `ConnectInfo` and fails closed when no
/// peer address is recorded; pin a loopback peer like run_router does.
fn with_loopback_peer(app: axum::Router) -> axum::Router {
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    app.layer(axum::Extension(axum::extract::ConnectInfo(addr)))
}

use cuttle::router::telemetry::is_wedged;
use futures_util::stream;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

#[test]
fn sse_stream_lifecycle_and_drop_cleanup() {
    let store = Arc::new(TelemetryStore::with_stats_path(None));
    let mut tracker = store.begin_stream("qwen4-35b", "studio", Some("normal".into()));
    tracker.set_sse(true);

    let snap_prefill = store.snapshot();
    assert_eq!(snap_prefill["active_count"], 1);
    assert_eq!(snap_prefill["active_streams"][0]["phase"], "prefill");

    std::thread::sleep(Duration::from_millis(20));
    tracker.on_chunk(
        b"data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n",
    );
    std::thread::sleep(Duration::from_millis(65));
    tracker.on_chunk(
        b"data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\n",
    );

    let snap_streaming = store.snapshot();
    assert_eq!(snap_streaming["active_streams"][0]["phase"], "streaming");
    assert_eq!(snap_streaming["active_streams"][0]["completion_tokens"], 2);
    assert!(snap_streaming["models"]["qwen4-35b"]["live_tps"].as_f64().is_some());

    tracker.finish(200);
    let snap_done = store.snapshot();
    assert_eq!(snap_done["active_count"], 0);
    assert_eq!(snap_done["recent_requests"].as_array().unwrap().len(), 1);
    assert_eq!(snap_done["models"]["qwen4-35b"]["requests"], 1);

    // Abrupt drop removes stream immediately without leaking active_count
    {
        let mut aborted = store.begin_stream("qwen4-35b", "studio", None);
        aborted.set_sse(true);
        aborted.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
        assert_eq!(store.snapshot()["active_count"], 1);
    }
    let after_drop = store.snapshot();
    assert_eq!(after_drop["active_count"], 0);
    assert_eq!(after_drop["recent_requests"][0]["status"], 499);
}

#[test]
fn multi_node_historic_avg_max_and_persistence() {
    let tmp = TempDir::new().unwrap();
    let stats_path = tmp.path().join("stats.json");

    {
        let store = Arc::new(TelemetryStore::with_stats_path(Some(stats_path.clone())));

        // Fast studio run (>= 8 tokens to qualify for peak)
        let mut t1 = store.begin_stream("qwen4-35b", "studio", Some("normal".into()));
        t1.set_sse(true);
        t1.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n");
        std::thread::sleep(Duration::from_millis(70));
        for _ in 0..15 {
            t1.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n");
        }
        t1.finish(200);

        // Slower framework run
        let mut t2 = store.begin_stream("qwen4-35b", "framework", Some("normal".into()));
        t2.set_sse(true);
        t2.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n");
        std::thread::sleep(Duration::from_millis(160));
        for _ in 0..9 {
            t2.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"y\"}}]}\n\n");
        }
        t2.finish(200);

        let snap = store.snapshot();
        let m = &snap["models"]["qwen4-35b"];
        assert_eq!(m["requests"], 2);
        assert_eq!(m["max_tps_node"], "studio");
        assert!(m["nodes"]["studio"]["avg_tps"].as_f64().unwrap() > m["nodes"]["framework"]["avg_tps"].as_f64().unwrap());
        assert!(m["nodes"]["studio"]["max_tps"].as_f64().unwrap() > m["nodes"]["framework"]["max_tps"].as_f64().unwrap());
    }

    assert!(stats_path.exists());
    let reloaded = TelemetryStore::with_stats_path(Some(stats_path));
    let snap2 = reloaded.snapshot();
    let m2 = &snap2["models"]["qwen4-35b"];
    assert_eq!(m2["requests"], 2);
    assert_eq!(m2["max_tps_node"], "studio");
    assert!(m2["nodes"]["framework"]["max_tps"].as_f64().is_some());
}

#[tokio::test]
async fn http_router_streams_sse_and_exposes_telemetry() {
    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let chunks = vec![
                Ok::<_, Infallible>(axum::body::Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"one\"}}]}\n\n",
                )),
                Ok::<_, Infallible>(axum::body::Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"two\"}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":80}}}\n\ndata: [DONE]\n\n",
                )),
            ];
            let body = Body::from_stream(stream::iter(chunks));
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/event-stream")],
                body,
            )
                .into_response()
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    std::env::set_var("CUTTLE_STATS_PATH", "none");
    let cfg = json!({
        "controller_url": "http://127.0.0.1:8099",
        "decisioning_url": "",
        "decisioning_model": "",
        "tier_order": ["normal"],
        "tiers": {"normal": ["test-model"]},
        "criteria": {"normal": "routine"},
        "default_tier": "normal",
        "wait_ms": {"default": 0},
        "model_nodes": {"test-model": "studio"},
    });
    let (app, _) = create_app(cfg, format!("http://127.0.0.1:{up_port}"), 0, None);
    let app = with_loopback_peer(app);
    let r_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let r_port = r_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(r_listener, app).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let chat_resp = client
        .post(format!("http://127.0.0.1:{r_port}/v1/chat/completions"))
        .json(&json!({
            "model": "test-model",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    let _body_text = chat_resp.text().await.unwrap();

    // Small settle so stream drop finishes on server
    tokio::time::sleep(Duration::from_millis(30)).await;
    let tel: Value = client
        .get(format!("http://127.0.0.1:{r_port}/telemetry"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(tel["active_count"], 0);
    assert_eq!(tel["models"]["test-model"]["requests"], 1);
    assert_eq!(tel["models"]["test-model"]["cache_hit_pct"], 80.0);
    assert!(tel["models"]["test-model"]["nodes"]["studio"].is_object());
}

#[test]
fn is_wedged_requires_recent_slot_exhaustion_with_zero_inflight() {
    // (a) exhausted errors + zero in-flight + recent => wedged
    assert!(is_wedged(2, 0, 5.0));
    // (b) a normal rate-limit error while requests are genuinely in flight
    // is not wedged
    assert!(!is_wedged(2, 1, 5.0));
    // (c) zero errors => never wedged
    assert!(!is_wedged(0, 0, 5.0));
    // errors older than the detection window have likely recovered
    assert!(!is_wedged(2, 0, 301.0));
    assert!(is_wedged(2, 0, 300.0));
}

#[test]
fn slot_exhaustion_with_zero_inflight_surfaces_wedged_deployment() {
    let store = Arc::new(TelemetryStore::with_stats_path(None));
    store.record_slot_exhausted("qwen4-35b", "framework");

    let snap = store.snapshot();
    let wedged = snap["wedged"].as_array().unwrap();
    assert_eq!(wedged.len(), 1, "wedged entry missing: {snap}");
    assert_eq!(wedged[0]["model"], "qwen4-35b");
    assert_eq!(wedged[0]["host"], "framework");
    assert_eq!(wedged[0]["deployment"], "qwen4-35b@framework");
    assert_eq!(wedged[0]["slots_exhausted_errors"], 1);

    // A live stream on that host means the slots are legitimately busy:
    // the deployment must not be reported wedged.
    let live = store.begin_stream("qwen4-35b", "framework", None);
    let snap_busy = store.snapshot();
    assert_eq!(snap_busy["wedged"].as_array().unwrap().len(), 0);
    drop(live);
}

#[tokio::test]
async fn upstream_429_slot_exhaustion_marks_deployment_wedged_in_telemetry() {
    let mock_upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":{"message":"litellm.RateLimitError: Deployment has all max_parallel_requests slots in use.","type":"rate_limit_error"}}"#,
            )
                .into_response()
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    std::env::set_var("CUTTLE_STATS_PATH", "none");
    let cfg = json!({
        "controller_url": "http://127.0.0.1:8099",
        "decisioning_url": "",
        "decisioning_model": "",
        "tier_order": ["normal"],
        "tiers": {"normal": ["test-model"]},
        "criteria": {"normal": "routine"},
        "default_tier": "normal",
        "wait_ms": {"default": 0},
        "model_nodes": {"test-model": "studio"},
    });
    let (app, _) = create_app(cfg, format!("http://127.0.0.1:{up_port}"), 0, None);
    let app = with_loopback_peer(app);
    let r_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let r_port = r_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(r_listener, app).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let chat_resp = client
        .post(format!("http://127.0.0.1:{r_port}/v1/chat/completions"))
        .json(&json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    // Issue #131: a slot-exhaustion 429 no longer echoes the raw upstream
    // response — the client gets the definitive capacity error, and the
    // deployment still surfaces as wedged in /telemetry below.
    assert_eq!(chat_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = chat_resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "capacity_exhausted");

    let tel: Value = client
        .get(format!("http://127.0.0.1:{r_port}/telemetry"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let wedged = tel["wedged"].as_array().unwrap();
    assert_eq!(wedged.len(), 1, "expected wedged entry in /telemetry: {tel}");
    assert_eq!(wedged[0]["model"], "test-model");
    assert_eq!(wedged[0]["host"], "studio");
    assert_eq!(wedged[0]["deployment"], "test-model@studio");
}

#[test]
fn prefill_tps_uses_uncached_prompt_tokens() {
    use cuttle::router::telemetry::prefill_tps;
    assert_eq!(prefill_tps(Some(1000), Some(800), Some(100.0)), Some(2000.0));
    assert_eq!(prefill_tps(Some(1000), None, Some(100.0)), Some(10_000.0));
    assert_eq!(prefill_tps(Some(1000), Some(1000), Some(100.0)), None);
    assert_eq!(prefill_tps(Some(1000), Some(0), Some(1.0)), None);
}

#[test]
fn five_min_waveform_prefill_and_live_prompt_tokens_exposed() {
    let store = Arc::new(TelemetryStore::with_stats_path(None));
    let mut tracker = store.begin_stream("qwen4-35b", "studio", Some("heavy".into()));
    tracker.set_sse(true);

    // Wait >= 15ms so TTFT >= 5ms for prefill calculation
    std::thread::sleep(Duration::from_millis(20));
    tracker.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
    std::thread::sleep(Duration::from_millis(65));
    tracker.on_chunk(
        b"data: {\"choices\":[{\"delta\":{\"content\":\" there\"}}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":60}}}\n\n",
    );

    let live_snap = store.snapshot();
    assert_eq!(live_snap["active_streams"][0]["prompt_tokens"], 120);
    assert_eq!(live_snap["active_streams"][0]["cached_tokens"], 60);

    tracker.finish(200);
    let done_snap = store.snapshot();
    assert_eq!(
        done_snap["cluster_tps_history_5m"]
            .as_array()
            .unwrap()
            .len(),
        150
    );
    assert!(done_snap["cluster_5m_min_tps"].as_f64().is_some());
    assert!(done_snap["cluster_5m_max_tps"].as_f64().is_some());
    assert!(done_snap["cluster_avg_prefill_tps"].as_f64().unwrap() > 0.0);
    assert_eq!(done_snap["total_tokens_served"], 8);
}

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use cuttle::router::{create_app, RouterService};
use futures_util::stream;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn router_config_fixture(dec_url: &str, dec_model: &str) -> Value {
    json!({
        "controller_url": "http://127.0.0.1:8099",
        "decisioning_url": dec_url,
        "decisioning_model": dec_model,
        "tier_order": ["trivial", "normal", "heavy"],
        "tiers": {
            "trivial": ["small"],
            "normal": ["mid", "big"],
            "heavy": ["cloud-x"],
        },
        "criteria": {
            "trivial": "small fast answers",
            "normal": "routine coding",
            "heavy": "frontier judgment",
        },
        "default_tier": "normal",
        "wait_ms": {"default": 5000, "trivial": 2000, "normal": 6000, "big": 60000, "cloud-x": 0},
        "fail_open": true,
    })
}

fn make_router(dec_url: &str, dec_model: &str) -> RouterService {
    RouterService::new(
        router_config_fixture(dec_url, dec_model),
        "http://127.0.0.1:4001",
        4000,
    )
}

async fn start_decider<F, Fut>(handler: F) -> String
where
    F: Fn(HeaderMap, Value) -> Fut + Send + Sync + Clone + 'static,
    Fut: std::future::Future<Output = Value> + Send + 'static,
{
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let h = handler.clone();
            async move { (StatusCode::OK, Json(h(headers, body).await)) }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{port}/v1")
}

#[tokio::test]
async fn wait_budget_resolution_matches_python_contract() {
    let r = make_router("", "");
    assert_eq!(r.wait_for("small").await, 2000);
    assert_eq!(r.wait_for("mid").await, 6000);
    assert_eq!(r.wait_for("big").await, 60000);
    assert_eq!(r.wait_for("cloud-x").await, 0);
    assert_eq!(r.wait_for("not-in-any-tier").await, 5000);
}

#[tokio::test]
async fn heuristic_classification_and_health_state() {
    let r = make_router("", "");
    assert_eq!(r.health().await["decisioning"], "heuristic");
    assert_eq!(r.classify("say hi").await.0, "trivial");
    assert_eq!(
        r.classify("refactor the architecture of the entire system and design a strategy")
            .await
            .0,
        "heavy"
    );
    assert_eq!(
        r.classify("add a login test and run the suite").await.0,
        "normal"
    );

    let r_configured = make_router("http://127.0.0.1:9000/v1", "decider");
    assert_eq!(r_configured.health().await["decisioning"], "up");

    // Unreachable decisioning degrades honestly
    let r_dead = make_router("http://127.0.0.1:1/v1", "decider");
    let (tier, _) = r_dead.classify("say hi").await;
    assert_eq!(tier, "trivial");
    assert_eq!(
        r_dead.health().await["decisioning"],
        "down (heuristic fallback)"
    );
}

#[tokio::test]
async fn structured_decisioning_sends_auth_and_parses_tier() {
    let url = start_decider(|headers, body| async move {
        assert_eq!(
            headers.get("Authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer sk-decider")
        );
        assert_eq!(body["model"], "decider");
        assert_eq!(body["response_format"], json!({"type": "json_object"}));
        json!({
            "choices": [{
                "message": { "content": serde_json::to_string(&json!({"tier": "heavy", "confidence": 0.9})).unwrap() }
            }]
        })
    })
    .await;

    let r = make_router(&url, "decider");
    r.set_decisioning_credentials("sk-decider".into(), "".into())
        .await;
    let (tier, conf) = r.classify("design a distributed database").await;
    assert_eq!(tier, "heavy");
    assert!((conf - 0.9).abs() < 1e-6);

    {
        let _g = ENV_LOCK.lock().await;
        std::env::set_var("DECIDER_KEY", "sk-from-env");
        r.set_decisioning_credentials("".into(), "DECIDER_KEY".into())
            .await;
    }
    assert_eq!(r.decisioning_key().await, "sk-from-env");
}

#[tokio::test]
async fn auto_route_sse_streaming_injects_x_served_model() {
    let dir = TempDir::new().unwrap();
    let log_path = dir.path().join("decisions.jsonl");

    // Mock upstream LiteLLM SSE server
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["model"], "small");
            let chunks = vec![
                Ok::<_, Infallible>(axum::body::Bytes::from("data: {\"id\":\"1\"}\n\n")),
                Ok(axum::body::Bytes::from("data: [DONE]\n\n")),
            ];
            let resp_body = Body::from_stream(stream::iter(chunks));
            (
                StatusCode::OK,
                [("content-type", "text/event-stream")],
                resp_body,
            )
                .into_response()
        }),
    );
    let ul = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uport = ul.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ul, upstream).await;
    });

    // Mock controller returning 200 on /ensure
    let ctl = Router::new().route(
        "/ensure",
        post(|| async { (StatusCode::OK, Json(json!({"status": "loaded"}))) }),
    );
    let cl = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cport = cl.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(cl, ctl).await;
    });

    let mut cfg = router_config_fixture("", "");
    cfg["controller_url"] = json!(format!("http://127.0.0.1:{cport}"));

    {
        let _g = ENV_LOCK.lock().await;
        std::env::set_var("CUTTLE_DECISION_LOG", &log_path);
        std::env::set_var("CUTTLE_STATS_PATH", "none");
    }

    let (app, _) = create_app(cfg, format!("http://127.0.0.1:{uport}"), 0, None);

    let rl = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rport = rl.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(rl, app).await;
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let resp = client
        .post(format!("http://127.0.0.1:{rport}/v1/chat/completions"))
        .json(&json!({
            "model": "auto",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-served-model")
            .and_then(|v| v.to_str().ok()),
        Some("small")
    );
    let body_text = resp.text().await.unwrap();
    assert!(body_text.contains("data: [DONE]"));
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(log_text.contains("\"model\":\"small\"") || log_text.contains("\"model\": \"small\""));
}

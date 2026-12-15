use axum::{
    body::Body,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use cuttle::router::{create_app, RouterService};
use cuttle::router::server::{estimate_tokens, model_fits, RouterConfig};
use futures_util::stream;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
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
        assert_eq!(
            body["chat_template_kwargs"],
            json!({"enable_thinking": false})
        );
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

    // Hold the env lock for the whole body: CUTTLE_DECISION_LOG is process
    // global and captured at create_app, so a sibling test's set_var between
    // ours and create_app would steal the log path.
    let _g = ENV_LOCK.lock().await;
    std::env::set_var("CUTTLE_DECISION_LOG", &log_path);
    std::env::set_var("CUTTLE_STATS_PATH", "none");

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

#[tokio::test]
async fn structured_decisioning_handles_fenced_json_and_auto_recovers_via_models_probe() {
    let fail_classify = Arc::new(AtomicBool::new(false));
    let models_ready = Arc::new(AtomicBool::new(false));

    let fc = Arc::clone(&fail_classify);
    let mr = Arc::clone(&models_ready);

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let fc = Arc::clone(&fc);
                async move {
                    assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
                    if fc.load(Ordering::SeqCst) {
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "choices": [{ "message": { "content": "[ ]" } }]
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{
                                "message": { "content": "```json\n{\"tier\": \"heavy\", \"confidence\": 0.92}\n```" }
                            }]
                        })),
                    )
                }
            }),
        )
        .route(
            "/v1/models",
            get(move || {
                let mr = Arc::clone(&mr);
                async move {
                    if mr.load(Ordering::SeqCst) {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "object": "list",
                                "data": [{"id": "decider", "object": "model"}]
                            })),
                        )
                    } else {
                        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "down"})))
                    }
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let r = make_router(&format!("http://127.0.0.1:{port}/v1"), "decider");

    // 1. Fenced JSON classifies cleanly and stays up
    let (tier, conf) = r.classify("design a new storage engine").await;
    assert_eq!(tier, "heavy");
    assert!((conf - 0.92).abs() < 1e-6);
    assert_eq!(r.health().await["decisioning"], "up");

    // 2. Corrupted classify flips to down (heuristic fallback) when /v1/models isn't ready
    fail_classify.store(true, Ordering::SeqCst);
    let (fallback_tier, _) = r.classify("architect a distributed system").await;
    assert_eq!(fallback_tier, "heavy");
    assert_eq!(
        r.health().await["decisioning"],
        "down (heuristic fallback)"
    );

    // 3. Once backend /v1/models responds 200 with model, reload resets probe cooldown or next due probe recovers
    models_ready.store(true, Ordering::SeqCst);
    r.apply_config(router_config_fixture(
        &format!("http://127.0.0.1:{port}/v1"),
        "decider",
    ))
    .await;
    assert_eq!(r.health().await["decisioning"], "up");

    // Trigger down again with /v1/models ALREADY ready, verify auto-recovery on immediate status check
    fail_classify.store(true, Ordering::SeqCst);
    let _ = r.classify("hello").await;
    // First health() call sees last_probe == None, probes /v1/models, and auto-recovers!
    assert_eq!(r.health().await["decisioning"], "up");
}

#[test]
fn context_fit_uses_declared_windows_only() {
    assert!(estimate_tokens(&"x".repeat(40_000)) > 9_000);
    let contexts = std::collections::HashMap::from([("small".to_string(), 4_096u64)]);
    assert!(!model_fits(&contexts, "small", 9_000));
    assert!(model_fits(&contexts, "small", 4_000));
    // Unknown window: never reject on size.
    assert!(model_fits(&contexts, "unlisted", 1_000_000));
}

#[tokio::test]
async fn oversized_prompt_to_known_model_is_rejected_before_upstream() {
    let mut config = router_config_fixture("", "");
    config["contexts"] = json!({"small": 4096, "mid": 262144});
    let (app, _service) = create_app(config, "http://127.0.0.1:9", 0, None);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let prompt = "x".repeat(40_000);
    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .json(&json!({
            "model": "small",
            "messages": [{"role": "user", "content": prompt}],
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("small"), "{message}");
    assert!(message.contains("mid"), "should name a model that fits: {message}");
}

#[tokio::test]
async fn local_only_refuses_an_explicit_cloud_model() {
    let mut config = router_config_fixture("", "");
    config["local_only"] = json!(true);
    config["cloud_models"] = json!(["cloud-x"]);
    let (app, _service) = create_app(config, "http://127.0.0.1:9", 0, None);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .json(&json!({"model": "cloud-x", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("local-only") && message.contains("cloud-x"),
        "{message}"
    );
}

#[tokio::test]
async fn local_only_degrades_to_the_best_local_model_and_never_to_the_cloud() {
    let mut config = router_config_fixture("", "");
    config["local_only"] = json!(true);
    config["cloud_models"] = json!(["cloud-x", "cloud-y"]);
    config["tiers"] = json!({
        "trivial": ["small"],
        "normal": ["mid", "big"],
        "heavy": ["cloud-x"],
        "extreme": ["cloud-y"],
    });
    let service = RouterService::new(config, "http://127.0.0.1:4001", 4000);
    let cfg = service.config.read().await.clone();

    // A heavy prompt with a cloud-only heavy tier degrades down, not sideways.
    let candidates = cuttle::router::server::tier_candidates(&cfg, "heavy", 10);
    assert_eq!(candidates, vec!["mid", "big", "small"], "{candidates:?}");

    // The fit list never offers cloud models.
    let fits = service.models_that_fit(&cfg, 10);
    assert!(!fits.iter().any(|m| m.starts_with("cloud-")), "{fits:?}");
    assert!(fits.iter().any(|m| m == "mid"));
}

#[tokio::test]
async fn local_only_uses_the_heuristic_when_the_classifier_is_offbox() {
    let mut config = router_config_fixture("", "");
    config["local_only"] = json!(true);
    config["decisioning_url"] = json!("https://api.openai.com/v1");
    config["decisioning_model"] = json!("gpt-4o-mini");
    let service = RouterService::new(config, "http://127.0.0.1:4001", 4000);
    let (tier, _conf) = service.classify("architect a distributed system").await;
    assert_eq!(tier, "heavy", "an off-box classifier must not be called");
}

#[tokio::test]
async fn explicit_model_goes_through_the_memory_guard() {
    // A mid-stream GLM and a second window asking for an explicit model that
    // does not fit: the refusal must come from the controller's memory guard,
    // never a forward that lets oMLX evict the serving model.
    let log_path = std::env::temp_dir().join(format!(
        "cuttle-router-explicit-guard-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&log_path);

    // Mock upstream: any forward here is a bug.
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async { (StatusCode::OK, "forwarded") }),
    );
    let ul = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uport = ul.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ul, upstream).await;
    });

    // Mock controller: the memory guard refuses the first ensure with
    // busy/free detail, then passes once the conflict clears.
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ctl = Router::new().route(
        "/ensure",
        post(move || {
            let calls = calls.clone();
            async move {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "model": "mid",
                        "backend": "omlx",
                        "error": "busy: active requests on other models; cannot evict",
                        "busy_models": ["glm-5.3"],
                    })),
                )
            } else {
                (StatusCode::OK, Json(json!({"status": "loaded"})))
            }
            }
        }),
    );
    let cl = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cport = cl.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(cl, ctl).await;
    });

    let mut cfg = router_config_fixture("", "");
    cfg["controller_url"] = json!(format!("http://127.0.0.1:{cport}"));
    // This test pins the refusal-surfacing contract: with busy_retry_ms off,
    // a busy guard refusal must reach the caller as 409 (the queueing
    // behaviour itself is covered by router::server::busy_retry_tests).
    cfg["busy_retry_ms"] = json!(0);

    let _g = ENV_LOCK.lock().await;
    std::env::set_var("CUTTLE_DECISION_LOG", &log_path);
    std::env::set_var("CUTTLE_STATS_PATH", "none");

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

    // Explicit in-tier model: refused by the guard, never forwarded.
    let resp = client
        .post(format!("http://127.0.0.1:{rport}/v1/chat/completions"))
        .json(&json!({
            "model": "mid",
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::CONFLICT,
        "the controller's refusal must surface to the caller"
    );
    let body: Value = resp.json().await.unwrap();
    assert!(
        body.to_string().contains("busy"),
        "refusal must carry the guard's reason: {body}"
    );

    // Guard passes: the request forwards.
    let resp = client
        .post(format!("http://127.0.0.1:{rport}/v1/chat/completions"))
        .json(&json!({
            "model": "mid",
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn approved_host_pins_the_deployment() {
    // The controller approved a host for the request; litellm must not be free
    // to choose the other deployment. The router forwards `model@host` for
    // non-default hosts, and the plain name for the first host.
    let log_path = std::env::temp_dir().join(format!(
        "cuttle-router-pin-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&log_path);

    // Upstream echoes the model name it received.
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            (StatusCode::OK, Json(json!({"echo_model": body["model"]})))
        }),
    );
    let ul = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uport = ul.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ul, upstream).await;
    });

    // Controller: first call approves the *second* host, later calls the first.
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ctl = Router::new().route(
        "/ensure",
        post(move || {
            let calls = calls.clone();
            async move {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let host = if n == 0 { "h2" } else { "h1" };
                (
                    StatusCode::OK,
                    Json(json!({"status": "loaded", "host": host})),
                )
            }
        }),
    );
    let cl = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cport = cl.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(cl, ctl).await;
    });

    let mut cfg = router_config_fixture("", "");
    cfg["controller_url"] = json!(format!("http://127.0.0.1:{cport}"));
    cfg["model_hosts"] = json!({"mid": ["h1", "h2"]});

    let _g = ENV_LOCK.lock().await;
    std::env::set_var("CUTTLE_DECISION_LOG", &log_path);
    std::env::set_var("CUTTLE_STATS_PATH", "none");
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
    let request = |model: &'static str| {
        let client = client.clone();
        async move {
            client
                .post(format!("http://127.0.0.1:{rport}/v1/chat/completions"))
                .json(&json!({
                    "model": model,
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };

    // Approved host is the second placement → alias.
    let body = request("mid").await;
    assert_eq!(body["echo_model"], "mid@h2", "{body}");

    // Approved host is the first placement → plain name.
    let body = request("mid").await;
    assert_eq!(body["echo_model"], "mid", "{body}");

    // A model with one host is never aliased, even if the controller reports one.
    let body = request("small").await;
    assert_eq!(body["echo_model"], "small", "{body}");
}

#[tokio::test]
async fn router_messages_and_responses_auto_route_and_forward_headers() {
    let dir = TempDir::new().unwrap();
    let log_path = dir.path().join("decisions.jsonl");

    let upstream = Router::new()
        .route(
            "/v1/messages",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                (
                    StatusCode::OK,
                    Json(json!({
                        "endpoint": "messages",
                        "echo_model": body["model"],
                        "anthropic_version": headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
                        "anthropic_beta": headers.get("anthropic-beta").and_then(|v| v.to_str().ok()),
                        "x_api_key": headers.get("x-api-key").and_then(|v| v.to_str().ok()),
                        "authorization": headers.get("authorization").and_then(|v| v.to_str().ok()),
                    })),
                )
            }),
        )
        .route(
            "/v1/responses",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                (
                    StatusCode::OK,
                    Json(json!({
                        "endpoint": "responses",
                        "echo_model": body["model"],
                        "authorization": headers.get("authorization").and_then(|v| v.to_str().ok()),
                    })),
                )
            }),
        );
    let ul = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uport = ul.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ul, upstream).await;
    });

    let mut cfg = router_config_fixture("", "");
    cfg["controller_url"] = json!("http://127.0.0.1:1"); // fail_open = true
    let _g = ENV_LOCK.lock().await;
    std::env::set_var("CUTTLE_DECISION_LOG", &log_path);
    std::env::set_var("CUTTLE_STATS_PATH", "none");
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

    // Claude Code: POST /v1/messages with model="auto" + Anthropic headers.
    let msg_resp = client
        .post(format!("http://127.0.0.1:{rport}/v1/messages"))
        .header("Authorization", "Bearer sk-claude")
        .header("x-api-key", "sk-x")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "prompt-caching-2024-07-31")
        .json(&json!({
            "model": "auto",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "say hi"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(msg_resp.status(), StatusCode::OK);
    assert_eq!(
        msg_resp.headers().get("x-served-model").and_then(|v| v.to_str().ok()),
        Some("small")
    );
    let msg_body: Value = msg_resp.json().await.unwrap();
    assert_eq!(msg_body["endpoint"], "messages");
    assert_eq!(msg_body["echo_model"], "small");
    assert_eq!(msg_body["anthropic_version"], "2023-06-01");
    assert_eq!(msg_body["anthropic_beta"], "prompt-caching-2024-07-31");
    assert_eq!(msg_body["x_api_key"], "sk-x");
    assert_eq!(msg_body["authorization"], "Bearer sk-claude");

    // Codex: POST /v1/responses with model="auto" + Bearer auth.
    let resp = client
        .post(format!("http://127.0.0.1:{rport}/v1/responses"))
        .header("Authorization", "Bearer sk-codex")
        .json(&json!({
            "model": "auto",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "say hi"}]}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("x-served-model").and_then(|v| v.to_str().ok()),
        Some("small")
    );
    let resp_body: Value = resp.json().await.unwrap();
    assert_eq!(resp_body["endpoint"], "responses");
    assert_eq!(resp_body["echo_model"], "small");
    assert_eq!(resp_body["authorization"], "Bearer sk-codex");
}

// --- issue #40: bounded transcript classification -------------------------

#[test]
fn build_classify_context_orders_system_first_user_last_assistant_last_user() {
    let messages = vec![
        json!({"role": "system", "content": "You are a terse assistant."}),
        json!({"role": "user", "content": "refactor the controller"}),
        json!({"role": "assistant", "content": "On it, starting with the schema."}),
        json!({"role": "user", "content": "add tests too"}),
        json!({"role": "assistant", "content": "tests added"}),
        json!({"role": "user", "content": "continue"}),
    ];
    let ctx = cuttle::router::server::build_classify_context(&messages);
    let sys = ctx.find("You are a terse assistant.").expect("system in ctx");
    let first = ctx.find("refactor the controller").expect("first user in ctx");
    let last_user = ctx.rfind("continue").expect("last user in ctx");
    let last_assist = ctx.rfind("tests added").expect("last assistant in ctx");
    assert!(sys < first && first < last_assist && last_assist < last_user,
        "ordering wrong: sys={sys} first={first} last_assist={last_assist} last_user={last_user}\n{ctx}");
    // The interrupted first assistant turn must not appear.
    assert!(ctx.find("starting with the schema").is_none());
}

#[test]
fn build_classify_context_truncates_long_system_prompt() {
    let long = "S".repeat(20_000);
    let messages = vec![
        json!({"role": "system", "content": long}),
        json!({"role": "user", "content": "hello"}),
    ];
    let ctx = cuttle::router::server::build_classify_context(&messages);
    assert!(ctx.chars().count() <= 8_192, "ctx too long: {} chars", ctx.chars().count());
    assert!(ctx.contains("hello"));
}

#[test]
fn build_classify_context_extracts_text_from_multimodal_parts() {
    let messages = vec![json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "look at this diagram"},
            {"type": "image", "source": {"type": "base64", "data": "AAAA"}},
        ],
    })];
    let ctx = cuttle::router::server::build_classify_context(&messages);
    assert!(ctx.contains("look at this diagram"));
    assert!(!ctx.contains("AAAA"));
}

#[test]
fn build_classify_context_empty_input_returns_empty() {
    assert_eq!(cuttle::router::server::build_classify_context(&[]), "");
}

// --- issue #40: sticky session tier ---------------------------------------

#[test]
fn is_stub_message_detects_continuation_stubs() {
    let f = cuttle::router::server::is_stub_message;
    for s in ["continue", "CONTINUE", " go on ", "proceed", "yes", "ok", "do it", "next"] {
        assert!(f(s), "expected stub: {s:?}");
    }
    for s in ["", "refactor the controller", "continue debugging the auth flow", "yes but also add tests"] {
        assert!(!f(s), "expected non-stub: {s:?}");
    }
}

#[test]
fn sticky_key_is_stable_across_trailing_turns() {
    let f = cuttle::router::server::sticky_key;
    let base = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "refactor the controller"}),
    ];
    let grown = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "refactor the controller"}),
        json!({"role": "assistant", "content": "ok"}),
        json!({"role": "user", "content": "continue"}),
    ];
    let k1 = f(&base);
    assert_eq!(k1, f(&grown), "key must survive appended turns");
    let other = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "different task"}),
    ];
    assert_ne!(k1, f(&other));
    assert_eq!(k1.len(), 32, "16 bytes hex");
}

#[test]
fn sticky_store_expires_by_ttl_and_evicts_lru() {
    let store = cuttle::router::server::StickyTiers::with_ttl(
        std::time::Duration::from_secs(60),
        2,
    );
    store.set("k1".into(), "heavy".into());
    store.set("k2".into(), "normal".into());
    assert_eq!(store.get("k1").unwrap().0, "heavy"); // touch: k1 becomes MRU

    store.set("k3".into(), "trivial".into()); // evicts LRU (k2)
    assert!(store.get("k1").is_some());
    assert!(store.get("k3").is_some());
    assert!(store.get("k2").is_none(), "k2 was the LRU and must be evicted");

    // Expiry: a store with a negative-ish ttl is expired immediately on access.
    let expired = cuttle::router::server::StickyTiers::with_ttl(
        std::time::Duration::from_secs(0),
        8,
    );
    expired.set("k".into(), "heavy".into());
    assert!(expired.get("k").is_none(), "zero ttl must expire");
}

#[tokio::test]
async fn stub_continue_reuses_sticky_tier_and_first_set_is_logged() {
    let _guard = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let log_path = dir.path().join("decisions.jsonl");
    let service = make_router("http://127.0.0.1:1/v1", "");
    std::env::set_var("CUTTLE_DECISION_LOG", log_path.display().to_string());
    std::env::set_var("CUTTLE_STATS_PATH", "none");

    let msgs_heavy = json!({
        "model": "auto",
        "messages": [
            {"role": "user", "content": "refactor the controller and add tests for every branch"},
        ],
    });
    let first = service.classify_for(msgs_heavy["messages"].as_array().unwrap()).await;
    assert_eq!(first.tier, "heavy", "heavy first turn");

    let msgs_stub = json!({
        "model": "auto",
        "messages": [
            {"role": "user", "content": "refactor the controller and add tests for every branch"},
            {"role": "assistant", "content": "starting"},
            {"role": "user", "content": "continue"},
        ],
    });
    let second = service.classify_for(msgs_stub["messages"].as_array().unwrap()).await;
    assert_eq!(second.tier, "heavy", "stub must inherit sticky tier");
    assert!(second.reason.starts_with("sticky, first set "), "reason names sticky with first-set time: {}", second.reason);
    std::env::remove_var("CUTTLE_DECISION_LOG");
    std::env::remove_var("CUTTLE_STATS_PATH");
}

#[tokio::test]
async fn stub_without_prior_conversation_classifies_normally() {
    let _guard = ENV_LOCK.lock().await;
    let service = make_router("http://127.0.0.1:1/v1", "");
    let msgs = json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "continue"}],
    });
    let hit = service.classify_for(msgs["messages"].as_array().unwrap()).await;
    assert_eq!(hit.tier, "trivial", "orphan stub classifies on its own");
}

// --- issue #40: floors and explicit tier header ----------------------------

#[tokio::test]
async fn tools_bearing_request_never_routes_below_normal() {
    let _guard = ENV_LOCK.lock().await;
    let service = make_router("http://127.0.0.1:1/v1", "");
    let msgs = json!([
        {"role": "user", "content": "say hi"},
        {"role": "assistant", "content": "hi", "tool_calls": [{"id": "1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "user", "content": "say hi"},
    ]);
    let hit = service.classify_for(msgs.as_array().unwrap()).await;
    assert_eq!(hit.tier, "normal", "tool_calls in history floors to normal");
}

#[tokio::test]
async fn large_conversation_floors_to_at_least_normal() {
    let _guard = ENV_LOCK.lock().await;
    let service = make_router("http://127.0.0.1:1/v1", "");
    let big = "word ".repeat(9_000); // ~36k chars > 24k-token floor even after transcript cap? no: cap is 8k.
    let msgs = json!([
        {"role": "user", "content": format!("{big} please summarize")},
        {"role": "user", "content": "thanks"},
    ]);
    // The transcript is capped at 8k chars, so the floor must consider the
    // REAL payload size, not the capped transcript: classify_for itself only
    // floors on the transcript estimate; the oversized payload case is covered
    // by the context guard tests. Here we assert the transcript-based floor:
    let hit = service.classify_for(msgs.as_array().unwrap()).await;
    assert!(
        hit.tier == "normal" || hit.tier == "heavy",
        "big conversation floors above trivial, got {}",
        hit.tier
    );
}

#[tokio::test]
async fn explicit_tier_header_wins_and_unknown_values_are_ignored() {
    let _guard = ENV_LOCK.lock().await;
    let service = make_router("http://127.0.0.1:1/v1", "");
    let msgs = json!([{"role": "user", "content": "say hi"}]);

    let hit = service
        .classify_for_with_header(msgs.as_array().unwrap(), Some("heavy"))
        .await;
    assert_eq!(hit.tier, "heavy");
    assert!(hit.reason.contains("header"), "reason: {}", hit.reason);

    let ignored = service
        .classify_for_with_header(msgs.as_array().unwrap(), Some("not-a-tier"))
        .await;
    assert_ne!(ignored.tier, "not-a-tier");
    assert!(!ignored.reason.contains("header"));
}

#[tokio::test]
async fn floors_never_lower_a_sticky_tier() {
    let _guard = ENV_LOCK.lock().await;
    let service = make_router("http://127.0.0.1:1/v1", "");
    let base = json!([
        {"role": "user", "content": "refactor the controller architecture and design the migration"},
    ]);
    let first = service.classify_for(base.as_array().unwrap()).await;
    assert_eq!(first.tier, "heavy");

    let stub = json!([
        {"role": "user", "content": "refactor the controller architecture and design the migration"},
        {"role": "assistant", "content": "ok"},
        {"role": "user", "content": "continue"},
    ]);
    let second = service.classify_for(stub.as_array().unwrap()).await;
    assert_eq!(second.tier, "heavy", "sticky heavy survives the stub turn");
}

// --- issue #40: decision-log reasons ---------------------------------------

#[tokio::test]
async fn decision_log_names_the_routing_reason() {
    let _guard = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let log_path = dir.path().join("decisions.jsonl");
    std::env::set_var("CUTTLE_DECISION_LOG", log_path.display().to_string());
    std::env::set_var("CUTTLE_STATS_PATH", "none");

    let service = make_router("http://127.0.0.1:1/v1", "");
    let msgs = json!([
        {"role": "user", "content": "refactor the controller architecture"},
    ]);
    let hit = service.classify_for(msgs.as_array().unwrap()).await;
    assert_eq!(hit.tier, "heavy");
    assert_eq!(hit.reason, "classified");

    service.log_decision_for(
        &hit,
        "refactor the controller architecture",
        "big",
        "ensure",
        &[],
    );
    let line = std::fs::read_to_string(&log_path).unwrap();
    let entry: serde_json::Value = line.lines().last().unwrap().parse().unwrap();
    assert_eq!(entry["tier"], "heavy");
    assert!(
        entry["reason"].as_str().unwrap().contains("classified"),
        "reason logged: {entry}"
    );

    std::env::remove_var("CUTTLE_DECISION_LOG");
    std::env::remove_var("CUTTLE_STATS_PATH");
}

/// Issue #40: the floors/header knobs live under `routing.*` in cluster.yaml,
/// so `routing_config()` must carry them into the router's own config. Without
/// this the renderer silently drops them and only the hardcoded defaults apply.
#[test]
fn routing_knobs_in_cluster_yaml_reach_router_config() {
    use cuttle::router::routing_config;
    use cuttle::router::server::RouterConfig;
    use cuttle::schema::Site;

    let yaml = r#"
version: 2
name: knobs-test
hosts:
  box:
    os: linux
    memory_gb: 64
    backend:
      llama_swap: {gateway_url: "http://127.0.0.1:8080/v1"}
models:
  m1:
    placements: [{host: box}]
    context: 32768
routing:
  agentic_floor: heavy
  context_floor_tokens: 12000
  tier_header: x-my-tier
  tiers:
    trivial: [m1]
    normal: [m1]
    heavy: [m1]
"#;
    let site =
        Site::from_value("site.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
    let rendered = routing_config(&site);
    let cfg = RouterConfig::from_value(&rendered);

    assert_eq!(cfg.agentic_floor.as_deref(), Some("heavy"));
    assert_eq!(cfg.context_floor_tokens, 12000);
    assert_eq!(cfg.tier_header, "x-my-tier");
}

#[tokio::test]
async fn body_tools_triggers_floor_and_persists_across_stub_continuation() {
    let _guard = ENV_LOCK.lock().await;
    let service = make_router("http://127.0.0.1:1/v1", "");
    let turn1 = json!([{"role": "user", "content": "say hi"}]);
    let hit1 = service
        .classify_for_request(turn1.as_array().unwrap(), true, None)
        .await;
    assert_eq!(hit1.tier, "normal", "top-level tools array floors turn 1");
    assert!(hit1.reason.contains("tools floor"), "reason: {}", hit1.reason);

    let turn2 = json!([
        {"role": "user", "content": "say hi"},
        {"role": "assistant", "content": "hi"},
        {"role": "user", "content": "continue"},
    ]);
    let hit2 = service
        .classify_for_request(turn2.as_array().unwrap(), true, None)
        .await;
    assert_eq!(hit2.tier, "normal", "stub continuation preserves floored tier");
    assert!(hit2.reason.starts_with("sticky"), "reason: {}", hit2.reason);
}

#[test]
fn classifier_instruction_includes_live_inventory_and_prefers_free_cloud() {
    use cuttle::router::server::{
        build_classifier_instruction, tier_candidates, RouterConfig,
    };
    let mut cfg = RouterConfig::from_value(&json!({
        "tier_order": ["trivial", "normal", "extreme"],
        "tiers": {
            "trivial": ["nori-0.6b"],
            "normal": ["bonsai-27b"],
            "extreme": ["cloud-grok-paid", "cloud-deepseek-free"]
        },
        "criteria": {
            "trivial": "tiny tasks",
            "normal": "coding",
            "extreme": "frontier"
        },
        "default_tier": "normal",
        "local_only": false,
        "cloud_models": ["cloud-grok-paid", "cloud-deepseek-free"],
        "free_models": ["cloud-deepseek-free"],
        "contexts": {}
    }));
    let instr = build_classifier_instruction(&cfg);
    assert!(instr.contains("nori-0.6b"), "{instr}");
    assert!(instr.contains("bonsai-27b"), "{instr}");
    assert!(instr.contains("cloud-deepseek-free [cloud,free]"), "{instr}");
    assert!(instr.contains("Mode: hybrid"), "{instr}");

    // Free cloud model beats paid cloud model within the same tier
    let cands = tier_candidates(&cfg, "extreme", 100);
    assert_eq!(cands, vec!["cloud-deepseek-free", "cloud-grok-paid"]);

    // In local_only mode, cloud models vanish from both inventory and candidates
    cfg.local_only = true;
    let local_instr = build_classifier_instruction(&cfg);
    assert!(local_instr.contains("Mode: local-only (cloud disabled)"), "{local_instr}");
    assert!(!local_instr.contains("cloud-grok-paid"), "{local_instr}");
    assert!(!local_instr.contains("cloud-deepseek-free"), "{local_instr}");
}

#[tokio::test]
async fn sticky_tier_persists_across_restart_and_dynamic_system_prompt_on_ok() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let sticky_file = dir.path().join("sticky_tiers.json");
    let cfg = router_config_fixture("http://127.0.0.1:1/v1", "");

    // Turn 1 on router instance #1: substantive architecture prompt classifies as heavy.
    let msgs_turn1 = json!([
        {"role": "system", "content": format!("System instructions at 10:00. {}", "X".repeat(2000))},
        {"role": "user", "content": "Design and architect a cross-repo migration strategy for our cluster controller."},
    ]);
    let svc1 = cuttle::router::server::RouterService::with_sticky_path(
        cfg.clone(),
        "http://127.0.0.1:4001",
        4000,
        Some(sticky_file.clone()),
    );
    let hit1 = svc1.classify_for(msgs_turn1.as_array().unwrap()).await;
    assert_eq!(hit1.tier, "heavy", "initial prompt should be heavy: {}", hit1.reason);
    drop(svc1);

    // Turn 2 on a restarted router instance #2 with a mutated system prompt and "ok":
    // sticky tier MUST survive restart and still pick heavy, NOT glm-4.7-flash/trivial.
    let msgs_turn2 = json!([
        {"role": "system", "content": format!("System instructions at 14:30. {}", "X".repeat(2000))},
        {"role": "user", "content": "Design and architect a cross-repo migration strategy for our cluster controller."},
        {"role": "assistant", "content": "Here is the multi-phase migration architecture plan..."},
        {"role": "user", "content": "ok"},
    ]);
    let svc2 = cuttle::router::server::RouterService::with_sticky_path(
        cfg,
        "http://127.0.0.1:4001",
        4000,
        Some(sticky_file),
    );
    let hit2 = svc2.classify_for(msgs_turn2.as_array().unwrap()).await;
    assert_eq!(hit2.tier, "heavy", "restarted session 'ok' must keep heavy: {}", hit2.reason);
}

#[tokio::test]
async fn apply_config_clears_sticky_only_when_routing_hash_changes() {
    let dir = TempDir::new().unwrap();
    let sticky_file = dir.path().join("sticky_tiers.json");
    let base = router_config_fixture("http://127.0.0.1:1/v1", "");
    let service = RouterService::with_sticky_path(
        base.clone(),
        "http://127.0.0.1:4001",
        4000,
        Some(sticky_file.clone()),
    );
    let key = "conv-1";
    service.sticky.set(key.to_string(), "heavy".to_string());

    // Same routing (only an unrelated knob) and a byte-identical reload keep sticky.
    let mut same_routing = base.clone();
    same_routing["wait_ms"]["default"] = json!(42);
    service.apply_config(same_routing).await;
    assert_eq!(
        service.sticky.get(key).map(|hit| hit.0),
        Some("heavy".to_string()),
        "reload that leaves tiers and criteria alone must keep sticky"
    );
    service.apply_config(base.clone()).await;
    assert_eq!(
        service.sticky.get(key).map(|hit| hit.0),
        Some("heavy".to_string()),
        "identical config reload must keep sticky"
    );

    // Object key order is not a routing change.
    let mut reordered = base.clone();
    reordered["tiers"] = json!({
        "heavy": ["cloud-x"],
        "normal": ["mid", "big"],
        "trivial": ["small"],
    });
    reordered["criteria"] = json!({
        "heavy": "frontier judgment",
        "trivial": "small fast answers",
        "normal": "routine coding",
    });
    service.apply_config(reordered).await;
    assert_eq!(
        service.sticky.get(key).map(|hit| hit.0),
        Some("heavy".to_string()),
        "reordered tier and criteria keys must not clear sticky"
    );

    let mut membership = base.clone();
    membership["tiers"]["heavy"] = json!(["other-model"]);
    service.apply_config(membership.clone()).await;
    assert!(
        service.sticky.get(key).is_none(),
        "tier membership change must drop the prior sticky key"
    );

    let restarted = RouterService::with_sticky_path(
        membership.clone(),
        "http://127.0.0.1:4001",
        4000,
        Some(sticky_file),
    );
    assert!(
        restarted.sticky.get(key).is_none(),
        "cleared sticky must not come back from disk"
    );

    service.sticky.set(key.to_string(), "heavy".to_string());
    let mut criteria = membership.clone();
    criteria["criteria"]["heavy"] = json!("a different bar");
    service.apply_config(criteria.clone()).await;
    assert!(
        service.sticky.get(key).is_none(),
        "criteria change must drop the prior sticky key"
    );

    service.sticky.set(key.to_string(), "normal".to_string());
    let mut order = criteria;
    order["tier_order"] = json!(["heavy", "normal", "trivial"]);
    service.apply_config(order).await;
    assert!(
        service.sticky.get(key).is_none(),
        "tier_order change must drop the prior sticky key"
    );
}

#[test]
fn session_context_includes_middle_user_turns_despite_long_system_prompt() {
    let long_sys = "SYS ".repeat(800);
    let messages = vec![
        json!({"role": "system", "content": long_sys}),
        json!({"role": "user", "content": "hi"}),
        json!({"role": "assistant", "content": "hello!"}),
        json!({"role": "user", "content": "architect a lock-free multi-producer ring buffer in Rust"}),
        json!({"role": "assistant", "content": "Sure, here is the design."}),
        json!({"role": "user", "content": "sounds good!"}),
    ];
    let ctx = cuttle::router::server::build_session_classify_context(&messages);
    assert!(ctx.contains("architect a lock-free multi-producer ring buffer in Rust"), "{ctx}");
    assert!(ctx.contains("sounds good!"), "{ctx}");
    assert!(ctx.len() < 6_000, "context bounded cleanly: {}", ctx.len());
    assert!(cuttle::router::server::is_stub_message("sounds good!"));
    assert!(cuttle::router::server::is_stub_message("ok."));
    assert!(cuttle::router::server::is_stub_message("go ahead"));
}

#[tokio::test]
async fn decisioning_skips_when_classifier_would_evict_serving_model_and_calls_when_resident() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let _guard = ENV_LOCK.lock().await;
    let decider_hits = Arc::new(AtomicUsize::new(0));
    let decider_hits_c = decider_hits.clone();
    let dec_url = start_decider(move |_h, _b| {
        let hits = decider_hits_c.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            json!({"choices": [{"message": {"content": "{\"tier\":\"normal\",\"confidence\":0.95}"}}]})
        }
    })
    .await;

    let classifier_loaded = Arc::new(AtomicBool::new(false));
    let cl_flag = classifier_loaded.clone();
    let app = Router::new().route(
        "/state",
        axum::routing::get(move || {
            let loaded = cl_flag.load(Ordering::SeqCst);
            async move {
                let models_arr = if loaded {
                    json!([{"id": "GLM-4.7-Flash-4bit", "size_gb": 16.5}])
                } else {
                    json!([{"id": "GLM-5.3-Flash-oQ4e-mtp", "size_gb": 181.0}])
                };
                (
                    StatusCode::OK,
                    Json(json!({
                        "headroom_gb": 8.0,
                        "models": {
                            "glm-4.7-flash": {
                                "memory_gb": 16.5,
                                "placements": [{
                                    "host": "studio",
                                    "backend": "omlx",
                                    "model_id": "GLM-4.7-Flash-4bit",
                                    "gateway_url": "http://127.0.0.1:19876/v1",
                                    "control_url": "http://127.0.0.1:19876"
                                }]
                            }
                        },
                        "backends": {
                            "studio/omlx": {
                                "used_gb": if loaded { 16.5 } else { 181.0 },
                                "soft_gb": 201.0,
                                "max_gb": 256.0,
                                "active_requests": 0,
                                "models": models_arr
                            }
                        }
                    })),
                )
            }
        }),
    );
    let ctl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctl_port = ctl_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ctl_listener, app).await;
    });

    // Point router controller_url at mock controller and decisioning_url at mock decider;
    // align gateway_url authority by overriding controller_url + matching authority.
    let mut cfg = router_config_fixture(&dec_url, "GLM-4.7-Flash-4bit");
    cfg["controller_url"] = json!(format!("http://127.0.0.1:{ctl_port}"));

    // Wait: dec_url authority is ephemeral port; register that authority on mock state via dec_url.
    let dec_auth = dec_url
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap()
        .to_string();
    let cl_flag2 = classifier_loaded.clone();
    let dec_auth2 = dec_auth.clone();
    let app2 = Router::new().route(
        "/state",
        axum::routing::get(move || {
            let loaded = cl_flag2.load(Ordering::SeqCst);
            let da = dec_auth2.clone();
            async move {
                let models_arr = if loaded {
                    json!([{"id": "GLM-4.7-Flash-4bit", "size_gb": 16.5}])
                } else {
                    json!([{"id": "GLM-5.3-Flash-oQ4e-mtp", "size_gb": 181.0}])
                };
                (
                    StatusCode::OK,
                    Json(json!({
                        "headroom_gb": 8.0,
                        "models": {
                            "glm-4.7-flash": {
                                "memory_gb": 16.5,
                                "placements": [{
                                    "host": "studio",
                                    "backend": "omlx",
                                    "model_id": "GLM-4.7-Flash-4bit",
                                    "gateway_url": format!("http://{da}/v1"),
                                    "control_url": format!("http://{da}")
                                }]
                            }
                        },
                        "backends": {
                            "studio/omlx": {
                                "used_gb": if loaded { 16.5 } else { 181.0 },
                                "soft_gb": 201.0,
                                "max_gb": 256.0,
                                "active_requests": 0,
                                "models": models_arr
                            }
                        }
                    })),
                )
            }
        }),
    );
    let ctl2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctl2_port = ctl2.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(ctl2, app2).await;
    });
    cfg["controller_url"] = json!(format!("http://127.0.0.1:{ctl2_port}"));

    let svc = cuttle::router::server::RouterService::new(cfg, "http://127.0.0.1:4001", 4000);
    // 1. Solo GLM-5.3 serving (181 GB / 201 GB): classifier unloaded -> MUST skip LLM decider
    let (tier_evict_safe, _) = svc.classify("refactor a distributed service").await;
    assert_eq!(decider_hits.load(Ordering::SeqCst), 0, "must not call unloaded classifier over solo model");
    assert_eq!(tier_evict_safe, "heavy");

    // 2. Classifier is resident -> safe to call decider LLM
    classifier_loaded.store(true, Ordering::SeqCst);
    let (tier_res, _) = svc.classify("say hello").await;
    assert_eq!(decider_hits.load(Ordering::SeqCst), 1, "resident classifier should be called");
    assert_eq!(tier_res, "normal");
}

#[tokio::test]
async fn route_payload_honors_messages_and_has_tools() {
    let _guard = ENV_LOCK.lock().await;
    let svc = make_router("http://127.0.0.1:1/v1", "");
    let res = svc
        .route_payload(
            &json!({
                "prompt": "ok",
                "messages": [
                    {"role": "user", "content": "Refactor our authentication pipeline."},
                    {"role": "assistant", "content": "Working on the refactor plan."},
                    {"role": "user", "content": "ok"}
                ],
                "has_tools": true
            }),
            None,
        )
        .await;
    assert_ne!(res["tier"], "trivial", "tools + multi-turn ok must not drop to trivial: {res}");
}

#[test]
fn router_fails_closed_by_default_when_controller_is_unreachable() {
    // Issue #62: fail_open must be opt-in. A controller that cannot be
    // reached means "cannot verify", which is a refusal, not a green light.
    let cfg = RouterConfig::from_value(&serde_json::json!({}));
    assert!(
        !cfg.fail_open,
        "controller-unreachable must fail closed unless the operator opts in"
    );
    let opted_in = RouterConfig::from_value(&serde_json::json!({ "fail_open": true }));
    assert!(opted_in.fail_open, "explicit opt-in still works");
}

// --- issue #105: coordinator /proxy/<host>/<backend>/<tail> consumer -----

fn proxy_site_yaml(gateway_port: u16) -> String {
    format!(
        r#"version: 2
hosts:
  studio:
    os: macos
    memory_gb: 64
    backend:
      llama_swap: {{gateway_url: "http://127.0.0.1:{gateway_port}/v1"}}
models:
  workhorse:
    memory_gb: 20
    placements:
      - host: studio
        backend: llama_swap
        model_id: workhorse
        model_file: /models/w.gguf
routing:
  tiers: {{normal: [workhorse]}}
"#
    )
}

/// Serve `create_app` on a loopback port with HOME pinned to a temp dir (so
/// the enrolled-agent registry under ~/.cuttle is test-controlled). Returns
/// the port; the caller holds ENV_LOCK until done.
async fn spawn_coordinator_proxy_app(
    home: &TempDir,
    site_path: Option<std::path::PathBuf>,
) -> u16 {
    std::env::set_var("CUTTLE_DECISION_LOG", home.path().join("decisions.jsonl"));
    std::env::set_var("CUTTLE_STATS_PATH", "none");
    std::env::set_var("HOME", home.path());
    let (app, _svc) = create_app(router_config_fixture("", ""), "http://127.0.0.1:9", 0, site_path);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

/// A loopback-only "engine": /v1/models lists models, /v1/chat/completions
/// echoes the request body and content-type back, and every hit is counted.
async fn spawn_mock_engine(hits: Arc<std::sync::atomic::AtomicUsize>) -> u16 {
    let get_hits = hits.clone();
    let post_hits = hits.clone();
    let app = axum::Router::new()
        .route(
            "/v1/models",
            axum::routing::get(move || {
                let hits = get_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({ "object": "list", "data": [] }))
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post(move |headers: HeaderMap, body: axum::body::Bytes| {
                let hits = post_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut resp = axum::response::Response::new(axum::body::Body::from(body));
                    *resp.status_mut() = StatusCode::OK;
                    if let Some(ct) = headers.get("content-type") {
                        if let Ok(v) = ct.to_str() {
                            if let Ok(hv) = v.parse() {
                                resp.headers_mut().insert("content-type", hv);
                            }
                        }
                    }
                    resp
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

/// A mock enrolled worker agent: /proxy/{*rest} requires X-Cuttle-Token,
/// records the token and path, and answers /v1/models like the engine.
async fn spawn_mock_agent(token: &str, seen_token: Arc<std::sync::Mutex<Option<String>>>) -> u16 {
    let token = token.to_string();
    let app = axum::Router::new().route(
        "/proxy/{*rest}",
        axum::routing::any(move |headers: HeaderMap, uri: axum::http::Uri| {
            let seen_token = seen_token.clone();
            async move {
                let got = headers
                    .get("x-cuttle-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                *seen_token.lock().unwrap() = Some(got.clone());
                if got != token {
                    return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })))
                        .into_response();
                }
                let path = uri.path().to_string();
                if path.ends_with("/v1/models") {
                    (StatusCode::OK, Json(json!({ "object": "list", "data": [], "via": path })))
                        .into_response()
                } else {
                    (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response()
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

#[tokio::test]
async fn coordinator_proxy_reaches_enrolled_agent_with_its_token() {
    let _g = ENV_LOCK.lock().await;
    let home = TempDir::new().unwrap();
    let seen_token = Arc::new(std::sync::Mutex::new(None));
    let agent_port = spawn_mock_agent("agent-tok", seen_token.clone()).await;
    // Enroll the mock agent under ~/.cuttle/agents.json (registry format).
    let cuttle_dir = home.path().join(".cuttle");
    std::fs::create_dir_all(&cuttle_dir).unwrap();
    std::fs::write(
        cuttle_dir.join("agents.json"),
        json!({ "worker": { "agent_url": format!("http://127.0.0.1:{agent_port}"), "agent_token": "agent-tok" } }).to_string(),
    )
    .unwrap();
    let port = spawn_coordinator_proxy_app(&home, None).await;

    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/proxy/worker/omlx/v1/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "body: {}", resp.text().await.unwrap());
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["object"], json!("list"));
    assert_eq!(
        v["via"], json!("/proxy/worker/omlx/v1/models"),
        "agent must receive the full /proxy path"
    );
    assert_eq!(
        seen_token.lock().unwrap().as_deref(),
        Some("agent-tok"),
        "hop to the worker must carry X-Cuttle-Token"
    );
}

#[tokio::test]
async fn coordinator_proxy_unknown_host_or_backend_is_404_no_open_relay() {
    let _g = ENV_LOCK.lock().await;
    let home = TempDir::new().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let engine_port = spawn_mock_engine(hits.clone()).await;
    let site_path = home.path().join("cluster.yaml");
    std::fs::write(&site_path, proxy_site_yaml(engine_port)).unwrap();
    let port = spawn_coordinator_proxy_app(&home, Some(site_path)).await;
    let client = reqwest::Client::new();

    // Host is neither enrolled nor declared in the site.
    let resp = client
        .get(format!("http://127.0.0.1:{port}/proxy/other/llama_swap/v1/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    // Backend is unknown on the declared local host.
    let resp = client
        .get(format!("http://127.0.0.1:{port}/proxy/studio/nosuch/v1/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn coordinator_proxy_forwards_post_body_and_content_type_to_local_backend() {
    let _g = ENV_LOCK.lock().await;
    let home = TempDir::new().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let engine_port = spawn_mock_engine(hits.clone()).await;
    let site_path = home.path().join("cluster.yaml");
    std::fs::write(&site_path, proxy_site_yaml(engine_port)).unwrap();
    let port = spawn_coordinator_proxy_app(&home, Some(site_path)).await;

    let payload = json!({
        "model": "workhorse",
        "messages": [{ "role": "user", "content": "hi" }]
    });
    let resp = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{port}/proxy/studio/llama_swap/chat/completions"
        ))
        .header("content-type", "application/json")
        .body(payload.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let echoed: Value = resp.json().await.unwrap();
    assert_eq!(echoed, payload, "body must be forwarded verbatim");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn coordinator_proxy_empty_tail_is_404() {
    let _g = ENV_LOCK.lock().await;
    let home = TempDir::new().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let engine_port = spawn_mock_engine(hits.clone()).await;
    let site_path = home.path().join("cluster.yaml");
    std::fs::write(&site_path, proxy_site_yaml(engine_port)).unwrap();
    let port = spawn_coordinator_proxy_app(&home, Some(site_path)).await;

    for path in [
        format!("http://127.0.0.1:{port}/proxy/studio/llama_swap/"),
        format!("http://127.0.0.1:{port}/proxy/studio/llama_swap"),
        format!("http://127.0.0.1:{port}/proxy//llama_swap/v1/models"),
    ] {
        let resp = reqwest::Client::new().get(&path).send().await.unwrap();
        assert_eq!(resp.status(), 404, "path {path} must 404");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// #118: a site-declared host whose gateway_url is NOT on the coordinator's
/// machine/local network must 404 — the coordinator /proxy stays a local
/// resolver, not an open relay to arbitrary declared hosts.
#[tokio::test]
async fn coordinator_proxy_non_local_site_declared_host_is_404() {
    let _g = ENV_LOCK.lock().await;
    let home = TempDir::new().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    spawn_mock_engine(hits.clone()).await;
    let site_path = home.path().join("cluster.yaml");
    std::fs::write(
        &site_path,
        proxy_site_yaml(1)
            .replace(
                r#"llama_swap: {gateway_url: "http://127.0.0.1:1/v1"}"#,
                r#"llama_swap: {gateway_url: "http://203.0.113.10:4000/v1"}"#,
            ),
    )
    .unwrap();
    let port = spawn_coordinator_proxy_app(&home, Some(site_path)).await;

    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/proxy/studio/llama_swap/v1/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "non-local site-declared host must 404");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

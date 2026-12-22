//! Regression corpus for objective resolution, worker policy and placement.
//! Scripted evaluator responses isolate router behavior from model accuracy.
use axum::{
    routing::{get, post},
    Json, Router,
};
use cuttle::router::create_app;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, task::JoinHandle};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    objective: String,
    objective_decision: String,
    worker: String,
    worker_decision: String,
    tools: bool,
    online: String,
    profile: String,
    pool: String,
    host: String,
}

async fn serve(app: Router) -> (String, JoinHandle<()>) {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(
            socket,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (url, handle)
}

fn placement(host: &str, url: &str) -> Value {
    let judge = host == "seed";
    json!({"model":if judge {"judge"} else {"worker"},"host":host,"backend":"stub",
        "model_id": if judge {"judge".to_owned()} else {format!("native-{host}")},
        "gateway_url":url, "max_parallel":1,"context":16384,"family":"unit","memory_gb":1})
}

async fn check(case: &Case, client: &reqwest::Client) {
    let mut script = Vec::new();
    for (prompt, decisions) in [
        (&case.objective, &case.objective_decision),
        (&case.worker, &case.worker_decision),
    ] {
        for (n, tier) in decisions.split('?').enumerate() {
            assert!(matches!(
                tier,
                "invalid" | "trivial" | "normal" | "heavy" | "extreme"
            ));
            let confidence = if n == 0 && decisions.contains('?') {
                0.55
            } else {
                0.95
            };
            script.push((
                prompt,
                json!({"answers":[{"choice":tier,"confidence":confidence}]}),
            ));
        }
    }
    let replies: Vec<_> = script.iter().map(|(_, v)| v.clone()).collect();
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&inputs);
    let stub = Router::new()
        .route(
            "/state",
            get(|| async {
                Json(json!({"backends":{"seed/stub":{
                    "probed_at":SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
                    "models":[{"id":"judge"}]
                }}}))
            }),
        )
        .route(
            "/v1/decisions",
            post(move |Json(req): Json<Value>| {
                let mut calls = seen.lock().unwrap();
                let answer = replies.get(calls.len()).cloned().unwrap_or(Value::Null);
                calls.push(req["input"].as_str().unwrap_or_default().to_owned());
                async move { Json(answer) }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|body: axum::body::Bytes| async move {
                let req: Value = serde_json::from_slice(&body).unwrap();
                Json(json!({"received":req["model"]}))
            }),
        );
    let (url, engine) = serve(stub).await;
    // With both engines healthy, the pool must still exclude the left host.
    let allowed = match case.online.as_str() {
        "both" => vec!["right"],
        "left" | "right" | "none" => vec!["left", "right"],
        other => panic!("unknown placement scenario {other}"),
    };
    let pool = json!({"models":["worker"],"hosts":{"worker":allowed}});
    let config = json!({
        "active_mode":"auto","decision_method":"decisions","decisioning_model":"judge",
        "decisioning_url":format!("{url}/v1"),"controller_url":url,
        "tier_order":["trivial","normal","heavy","extreme"],
        "tiers":{"trivial":["worker"],"normal":["worker"],"heavy":["worker"],"extreme":["worker"]},
        "criteria":{"trivial":"lookup","normal":"task","heavy":"analysis","extreme":"research"},
        "default_tier":"normal","direct_local_proxy":true,
        "placements":[placement("seed",&url),placement("left",&url),placement("right",&url)],
        "pools":{"local-fast-speed":pool,"local-coder-speed":pool,"local-review-speed":pool,
                 "local-fast-intelligence":pool,"local-review-intelligence":pool}
    });
    let (app, router) = create_app(config, &url, 0, None);
    let backend = |host: &str| {
        json!({
            "host":host,"backend":"stub","models":[{"id":format!("native-{host}")}],
            "error":if case.online=="both" || case.online==host {None} else {Some("offline")}
        })
    };
    router.scheduler.update_cluster_state(&json!({"backends":{
        "left/stub":backend("left"),"right/stub":backend("right")
    }}));
    let (gateway, server) = serve(app).await;
    let id = &case.id;
    let resolved: Value = client
        .post(format!("{gateway}/route"))
        .json(&json!({"swarm_context":case.objective}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resolved["worker_mode"], case.profile, "{id}: objective");
    let mut request = json!({"model":format!("pool/local-worker-{}",case.profile),
        "messages":[{"role":"user","content":case.worker}]});
    // A large earlier reply must not crowd the current instruction out of
    // either the first decision or its independent low-confidence review.
    if case.worker_decision.contains('?') {
        request["messages"] = json!([
            {"role":"user","content":case.objective},
            {"role":"assistant","content":"Earlier results. ".repeat(620)},
            {"role":"user","content":case.worker}
        ]);
    }
    if case.tools {
        request["tools"] = json!([{"type":"function","function":{"name":"lookup"}}]);
    }
    let response = client
        .post(format!("{gateway}/v1/chat/completions"))
        .json(&request)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body: Value = response.json().await.unwrap();
    server.abort();
    engine.abort();
    let calls = inputs.lock().unwrap();
    assert_eq!(calls.len(), script.len(), "{id}: evaluator calls {calls:?}");
    for (input, (prompt, _)) in calls.iter().zip(script) {
        assert!(
            input.contains(prompt),
            "{id}: evaluator did not receive {prompt:?}"
        );
    }
    if case.host == "unavailable" {
        assert_eq!(status, 503, "{id}: {body}");
        assert_eq!(body["error"]["type"], "pool_unavailable", "{id}");
        assert_eq!(body["error"]["pool"], case.pool, "{id}");
    } else {
        assert_eq!(status, 200, "{id}: {body}");
        assert_eq!(headers["x-cuttle-pool"], case.pool, "{id}: pool");
        assert_eq!(headers["x-cuttle-host"], case.host, "{id}: host");
        assert_eq!(
            body["received"],
            format!("native-{}", case.host),
            "{id}: actual engine"
        );
    }
}

#[tokio::test]
async fn routing_policy_v1() {
    let cases: Vec<Case> = include_str!("fixtures/routing-v1.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(cases.len(), 100);
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("CUTTLE_STATS_PATH", "none");
    std::env::set_var("CUTTLE_STICKY_PATH", "none");
    std::env::set_var("CUTTLE_DECISION_LOG", home.path().join("decisions.jsonl"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    for (i, case) in cases.iter().enumerate() {
        assert_eq!(case.id, format!("r{:02}", i + 1));
        check(case, &client).await;
    }
}

#[test]
fn long_unicode_transcripts_keep_the_last_request() {
    use cuttle::router::server::{build_classify_context, build_session_classify_context};
    let mut messages = vec![json!({"role":"system","content":"始".repeat(2500)})];
    for _ in 0..5 {
        messages.push(json!({"role":"user","content":"先".repeat(1400)}));
    }
    messages.push(json!({"role":"assistant","content":"結".repeat(9000)}));
    messages.push(json!({"role":"user","content":"Please check the last change ✓"}));
    for (input, limit) in [
        (build_classify_context(&messages), 8000),
        (build_session_classify_context(&messages), 6000),
    ] {
        assert!(input.contains('始'));
        assert!(input.ends_with("Please check the last change ✓"));
        assert!(input.chars().count() <= limit);
    }
    let one = [json!({"role":"user","content":"Just once"})];
    assert_eq!(build_classify_context(&one), "Just once");
}

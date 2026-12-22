//! Prove actual upstream placement even when a sibling is warm or responds first.
use axum::{
    extract::Query,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (base, task)
}

#[tokio::test]
async fn require_host_constrains_approval_and_every_attempt() {
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("CUTTLE_STATS_PATH", "none");
    std::env::set_var("CUTTLE_STICKY_PATH", "none");
    std::env::set_var("CUTTLE_DECISION_LOG", tmp.path().join("decisions.jsonl"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .unwrap();
    for scenario in [
        "warm",
        "cold",
        "wrong-approval",
        "unavailable",
        "exhausted",
        "proxy",
        "no-engine",
    ] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let hits = calls.clone();
        let approvals = calls.clone();
        let ensure = move |Query(params): Query<HashMap<String, String>>| {
            let target = params.get("required_host").cloned().unwrap_or_default();
            approvals.lock().unwrap().push(format!("ensure:{target}"));
            async move {
                let approved = if scenario == "wrong-approval" {
                    "alpha"
                } else {
                    "beta"
                };
                Json(json!({"model":"chat","host":approved,"backend":"engine","status":"loaded"}))
            }
        };
        let complete = move |headers: HeaderMap, bytes: axum::body::Bytes| {
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            hits.lock()
                .unwrap()
                .push(payload["model"].as_str().unwrap().to_owned());
            assert!(!headers.contains_key("x-cuttle-require-host"));
            async move {
                if scenario == "exhausted" {
                    let error = json!({"error":{
                        "message":"litellm.RateLimitError: all max_parallel_requests slots in use",
                        "type":"rate_limit_error"
                    }});
                    (StatusCode::TOO_MANY_REQUESTS, Json(error))
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({"choices":[{"message":{"content":"OK"}}]})),
                    )
                }
            }
        };
        let stub = Router::new()
            .route("/ensure", post(ensure))
            .route("/v1/chat/completions", post(complete));
        let (url, engine) = serve(stub).await;
        let placement = |host: &str| {
            json!({"host":host,"backend":"engine","model":"chat",
            "max_parallel":1,"context":4096,"family":"unit","memory_gb":1,
            "model_id":format!("native-{host}"),"gateway_url":if scenario=="no-engine" {""}else{&url}})
        };
        let cfg = json!({"controller_url":url,"direct_local_proxy":scenario!="proxy",
            "tiers":{"normal":["chat"]},"model_hosts":{"chat":["alpha","beta"]},
            "wait_ms":{"default":1000,"chat":1000},
            "placements":[placement("alpha"),placement("beta")]});
        let (app, router) = cuttle::router::create_app(cfg, &url, 0, None);
        router.scheduler.update_cluster_state(&json!({"backends":{
            "alpha/engine":{"host":"alpha","backend":"engine","models":[{"id":"native-alpha"}]},
            "beta/engine":{"host":"beta","backend":"engine",
                "error":(scenario=="unavailable").then_some("offline"),
                "models":[{"id":"native-beta","loaded":matches!(scenario,"warm"|"exhausted")}]}
        }}));
        let (base, gateway) = serve(app).await;
        let request = |model: &str, host: &str| {
            client
                .post(format!("{base}/v1/chat/completions"))
                .header("x-cuttle-require-host", host)
                .json(&json!({"model":model,"messages":[{"role":"user","content":"Reply OK"}]}))
        };
        if scenario == "warm" {
            for req in [
                request("auto", "beta"),
                request("pool/local-worker", "beta"),
                request("chat", ""),
                request("unknown", "beta"),
                request("chat", "ghost"),
                request("chat", "beta").header("x-cuttle-require-host", "alpha"),
            ] {
                let resp = req.send().await.unwrap();
                assert!(!resp.status().is_success(), "unexpected success {resp:?}");
            }
            assert!(calls.lock().unwrap().is_empty());
        }
        let result = request("chat", "beta").send().await.unwrap();
        let expected: &[&str] = match scenario {
            "warm" | "exhausted" => &["native-beta"],
            "cold" => &["ensure:beta", "native-beta"],
            "wrong-approval" => &["ensure:beta"],
            "unavailable" | "proxy" | "no-engine" => &[],
            _ => unreachable!(),
        };
        assert_eq!(*calls.lock().unwrap(), expected, "{scenario}");
        assert_eq!(
            result.status().is_success(),
            matches!(scenario, "warm" | "cold"),
            "{scenario}: {result:?}"
        );
        if scenario == "exhausted" {
            assert_eq!(result.status(), 503);
            let body: Value = result.json().await.unwrap();
            assert_eq!(body["error"]["type"], "capacity_exhausted");
        } else if result.status().is_success() {
            assert_eq!(result.headers()["x-cuttle-host"], "beta");
            assert_eq!(result.headers()["x-served-model"], "chat");
        }
        gateway.abort();
        engine.abort();
    }
}

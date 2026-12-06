use cuttle::agent::make_agent_app;
use cuttle::nodes::{
    apply_node, handle_join, issue_join_token, match_hosts, remove_node, slice_for_node,
    verify_join_token,
};
use cuttle::schema::load_and_validate;
use serde_json::{json, Value};
use serde_yaml_ng::{Mapping, Value as YamlValue};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CLUSTER: &str = r#"
version: 2
name: nodes-test
hosts:
  bigbox:
    os: linux
    memory_gb: 128
    labels: {gpu: vulkan, role: heavy}
    backend:
      llama_swap: {gateway_url: "http://10.0.0.9:8080/v1"}
  laptop:
    os: macos
    memory_gb: 32
    labels: {gpu: apple, role: light}
    backend:
      ollama: {gateway_url: "http://127.0.0.1:11434/v1"}
models:
  big-model:
    memory_gb: 60
    placements:
      - select: {gpu: vulkan, memory_gb: ">=96"}
        backend: llama_swap
        model_id: big
  small-model:
    memory_gb: 2
    placements:
      - select: {role: light}
        backend: ollama
        model_id: small
routing:
  tiers: {normal: [small-model], heavy: [big-model]}
  fallbacks: {}
  policy: {default_tier: normal}
"#;

#[test]
fn select_matches_labels_and_numeric_comparisons() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, CLUSTER).unwrap();
    let site = load_and_validate(&path).unwrap();

    let mut s1 = Mapping::new();
    s1.insert(YamlValue::from("gpu"), YamlValue::from("vulkan"));
    assert_eq!(match_hosts(&site, &s1), vec!["bigbox"]);

    let mut s2 = Mapping::new();
    s2.insert(YamlValue::from("memory_gb"), YamlValue::from(">=96"));
    assert_eq!(match_hosts(&site, &s2), vec!["bigbox"]);

    let mut s3 = Mapping::new();
    s3.insert(YamlValue::from("memory_gb"), YamlValue::from("<64"));
    assert_eq!(match_hosts(&site, &s3), vec!["laptop"]);

    let mut s4 = Mapping::new();
    s4.insert(YamlValue::from("gpu"), YamlValue::from("vulkan"));
    s4.insert(YamlValue::from("role"), YamlValue::from("light"));
    assert!(match_hosts(&site, &s4).is_empty());
}

#[tokio::test]
async fn join_tokens_roundtrip_single_use_expire_and_garbage() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("HOME", dir.path());

    let t = issue_join_token(600).unwrap();
    assert!(t.starts_with("cuttle-join-"));
    assert!(verify_join_token(&t));
    assert!(!verify_join_token(&t));

    let expired = issue_join_token(-1).unwrap();
    assert!(!verify_join_token(&expired));
    assert!(!verify_join_token("cuttle-join-forged"));
}

#[test]
fn apply_node_slice_and_remove_node() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, CLUSTER).unwrap();

    apply_node(
        &path,
        "framework2",
        &json!({
            "os": "linux",
            "memory_gb": 64,
            "labels": {"gpu": "vulkan"},
            "backend": {"ollama": {"gateway_url": "http://10.0.0.99:11434/v1"}},
        }),
    )
    .unwrap();
    let site = load_and_validate(&path).unwrap();
    assert!(site.hosts_map().unwrap().contains_key(YamlValue::from("framework2")));

    // Idempotent second apply
    apply_node(
        &path,
        "framework2",
        &json!({
            "os": "linux",
            "memory_gb": 64,
            "labels": {"gpu": "vulkan"},
            "backend": {"ollama": {"gateway_url": "http://10.0.0.99:11434/v1"}},
        }),
    )
    .unwrap();
    assert_eq!(load_and_validate(&path).unwrap().hosts_map().unwrap().len(), 3);

    // Slice extraction
    let sl = slice_for_node(&site, "laptop").unwrap();
    assert_eq!(sl["node"], "laptop");
    assert!(sl["backends"].get("ollama").is_some());
    assert!(slice_for_node(&site, "nonexistent").is_none());

    // Removing laptop strands small-model -> error
    let err = remove_node(&path, "laptop").unwrap_err();
    assert!(err.to_string().contains("small-model"));

    // Spare node removes cleanly
    apply_node(
        &path,
        "spare",
        &json!({"os": "linux", "memory_gb": 16, "backend": {"ollama": {"gateway_url": "http://127.0.0.1:11434/v1"}}}),
    )
    .unwrap();
    remove_node(&path, "spare").unwrap();
    assert!(!load_and_validate(&path)
        .unwrap()
        .hosts_map()
        .unwrap()
        .contains_key(YamlValue::from("spare")));
}

#[tokio::test]
async fn agent_server_gates_every_endpoint_with_token() {
    let app = make_agent_app(
        "t-123",
        Some(Arc::new(|| json!({"os": "macos", "memory_gb": 64}))),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(
        c.get(format!("http://127.0.0.1:{port}/fingerprint"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        c.get(format!("http://127.0.0.1:{port}/fingerprint"))
            .header("X-Cuttle-Token", "wrong")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let r = c
        .get(format!("http://127.0.0.1:{port}/fingerprint"))
        .header("X-Cuttle-Token", "t-123")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let data: Value = r.json().await.unwrap();
    assert_eq!(data["os"], "macos");

    assert_eq!(
        c.get(format!("http://127.0.0.1:{port}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
}

#[tokio::test]
async fn handle_join_verifies_token_and_dials_back() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("HOME", dir.path());
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(&cluster, CLUSTER).unwrap();

    let token = issue_join_token(600).unwrap();
    let body = json!({
        "token": token,
        "name": "newnode",
        "advertise_url": "http://10.0.0.99:8100",
        "entry": {
            "os": "linux",
            "memory_gb": 64,
            "backend": {"ollama": {"gateway_url": "http://127.0.0.1:11434/v1"}},
        },
    });
    let (code, payload) = handle_join(&cluster, &body, |_| async { true }).await;
    assert_eq!(code, 200, "{payload}");
    assert_eq!(payload["slice"]["node"], "newnode");
    assert!(load_and_validate(&cluster)
        .unwrap()
        .hosts_map()
        .unwrap()
        .contains_key(YamlValue::from("newnode")));

    // Bad token
    let mut bad = body.clone();
    bad["token"] = json!("cuttle-join-forged");
    bad["name"] = json!("x");
    let (c2, _) = handle_join(&cluster, &bad, |_| async { true }).await;
    assert_eq!(c2, 401);

    // Dial-back failure -> 503 and no half-joined node
    let mut half = body;
    half["token"] = json!(issue_join_token(600).unwrap());
    half["name"] = json!("halfjoined");
    let (c3, p3) = handle_join(&cluster, &half, |_| async { false }).await;
    assert_eq!(c3, 503);
    assert!(p3.to_string().to_lowercase().contains("cannot reach"));
    assert!(!load_and_validate(&cluster)
        .unwrap()
        .hosts_map()
        .unwrap()
        .contains_key(YamlValue::from("halfjoined")));
}

#[tokio::test]
async fn fingerprint_backends_use_the_advertised_host_not_loopback() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("HOME", dir.path());
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(&cluster, CLUSTER).unwrap();

    let body = json!({
        "token": issue_join_token(600).unwrap(),
        "name": "worker",
        "advertise_url": "http://10.0.0.99:8100",
        "entry": {"os": "linux", "memory_gb": 64, "backend": {}},
        "fingerprint": {"backends": {"ollama": {"models": 3}}},
    });
    let (code, payload) = handle_join(&cluster, &body, |_| async { true }).await;
    assert_eq!(code, 200, "{payload}");

    let site = load_and_validate(&cluster).unwrap();
    let backend = site
        .host_backend("worker", "ollama")
        .expect("enrolled backend");
    assert_eq!(
        backend.get(YamlValue::from("gateway_url")).unwrap().as_str(),
        Some("http://10.0.0.99:11434/v1"),
        "a remote node must not be enrolled with loopback engine URLs"
    );
    assert_eq!(
        backend.get(YamlValue::from("control_url")).unwrap().as_str(),
        Some("http://10.0.0.99:11434")
    );
}

use axum::{
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use cuttle::agent::{
    load_enrollment_for_status, load_node_enrollment, make_agent_app, node_state_path,
    save_node_enrollment, save_slice, NodeEnrollment,
};
use cuttle::controller::{make_router, Controller};
use cuttle::daemon::ChildStatus;
use cuttle::render::render_controller;
use cuttle::schema::load_and_validate;
use cuttle::status::{
    build_local_status, render_status_human, render_status_json, DecisioningStatus, HostSummary,
    StatusSnapshot, StatusSource,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::TcpListener as StdTcpListener;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::process::Command;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn cuttle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cuttle")
}

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start_mock_ollama(loaded_models: Vec<&'static str>) -> String {
    let tags_json: Vec<Value> = loaded_models
        .iter()
        .map(|name| json!({ "name": name, "size": 4_294_967_296u64 }))
        .collect();
    let ps_json: Vec<Value> = loaded_models
        .iter()
        .map(|name| json!({ "model": name, "name": name, "size": 4_294_967_296u64 }))
        .collect();
    let app = Router::new()
        .route(
            "/api/tags",
            get(move || {
                let m = tags_json.clone();
                async move { (StatusCode::OK, Json(json!({ "models": m }))) }
            }),
        )
        .route(
            "/api/ps",
            get(move || {
                let m = ps_json.clone();
                async move { (StatusCode::OK, Json(json!({ "models": m }))) }
            }),
        );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://127.0.0.1:{port}")
}

fn write_two_host_cluster(dir: &TempDir, studio_ollama: &str, framework_ollama: &str) -> std::path::PathBuf {
    let gw_port = free_port();
    let cluster_yaml = format!(
        r#"
version: 2
name: home-fleet
gateway:
  port: {gw_port}
  master_key: sk-test-key
hosts:
  studio:
    os: macos
    chip: apple-m5-ultra
    memory_gb: 256
    backend:
      ollama:
        gateway_url: "{studio_ollama}/v1"
        control_url: "{studio_ollama}"
  framework:
    os: linux
    gpu: gfx1151
    memory_gb: 124
    backend:
      ollama:
        gateway_url: "{framework_ollama}/v1"
        control_url: "{framework_ollama}"
models:
  qwen-small:
    memory_gb: 4
    placements:
      - host: studio
        backend: ollama
        model_id: qwen-small
routing:
  tiers:
    normal: [qwen-small]
  fallbacks: {{}}
  policy:
    default_tier: normal
"#
    );
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster_yaml).unwrap();
    path
}

async fn start_real_coordinator(cluster_path: &std::path::Path) -> String {
    let site = load_and_validate(cluster_path).unwrap();
    let cfg = render_controller(&site).unwrap();
    let controller = Arc::new(Controller::new(cfg));
    let app = make_router(controller, Some(cluster_path.to_path_buf()));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://127.0.0.1:{port}")
}

#[test]
fn human_output_is_identical_between_local_and_remote_except_source_marker() {
    let mut children = BTreeMap::new();
    children.insert(
        "cuttle-controller".to_string(),
        ChildStatus {
            alive: true,
            pid: Some(1001),
            port: 8099,
            healthy: true,
            untracked_pid: None,
            stale_binary: false,
        },
    );
    children.insert(
        "cuttle-router".to_string(),
        ChildStatus {
            alive: true,
            pid: Some(1002),
            port: 4000,
            healthy: true,
            untracked_pid: None,
            stale_binary: false,
        },
    );

    let base = StatusSnapshot {
        cluster: "/srv/cuttle/cluster.yaml".to_string(),
        cluster_name: Some("home-fleet".to_string()),
        coordinator: Some("studio".to_string()),
        children,
        hosts: vec![
            HostSummary {
                name: "framework".to_string(),
                os: Some("linux".to_string()),
                chip: Some("gfx1151".to_string()),
                memory_gb: Some(124.0),
                online: Some(true),
                health: None,
                health_down_since: None,
                backends: vec!["ollama".to_string()],
            },
            HostSummary {
                name: "studio".to_string(),
                os: Some("macos".to_string()),
                chip: Some("apple-m5-ultra".to_string()),
                memory_gb: Some(256.0),
                online: Some(true),
                health: None,
                health_down_since: None,
                backends: vec!["omlx".to_string()],
            },
        ],
        controller: Some(json!({
            "backends": {
                "studio/omlx": { "models": [{"id": "qwen4-35b", "size_gb": 34.0}], "error": null },
                "framework/ollama": { "models": [], "error": "connection refused", "capabilities": { "supervise": false } }
            }
        })),
        decisioning: DecisioningStatus::default(),
        source: Some(StatusSource {
            mode: "local".to_string(),
            coordinator: Some("studio".to_string()),
            coordinator_url: None,
            queried_from: None,
            via: None,
        }),
        wedged: Vec::new(),
    };

    let mut remote = base.clone();
    remote.source = Some(StatusSource {
        mode: "remote".to_string(),
        coordinator: Some("studio".to_string()),
        coordinator_url: Some("http://10.0.0.30:8099".to_string()),
        queried_from: Some("framework".to_string()),
        via: Some("agent".to_string()),
    });

    let local_out = render_status_human(&base);
    let remote_out = render_status_human(&remote);

    assert!(!local_out.contains("source:"));
    assert!(remote_out.contains("source: coordinator studio (http://10.0.0.30:8099) — queried from framework"));

    // Removing the single `source:` line from remote output yields the exact coordinator view.
    let remote_without_source: String = remote_out
        .lines()
        .filter(|line| !line.starts_with("source:"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(remote_without_source, local_out);

    let remote_json = render_status_json(&remote);
    assert_eq!(remote_json["source"]["mode"], "remote");
    assert_eq!(remote_json["source"]["coordinator"], "studio");
    assert_eq!(remote_json["source"]["coordinator_url"], "http://10.0.0.30:8099");
    assert_eq!(remote_json["source"]["queried_from"], "framework");
    assert_eq!(remote_json["source"]["via"], "agent");
    assert_eq!(remote_json["hosts"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn enrollment_roundtrip_permissions_and_slice_fallback() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    let prev_home = std::env::var_os("HOME");
    std::env::set_var("HOME", dir.path());

    assert!(load_node_enrollment().is_none());
    assert!(load_enrollment_for_status().is_none());

    // Slice fallback when node.json is absent
    save_slice(&json!({
        "node": "worker-slice",
        "coordinator_url": "http://10.0.0.30:8099"
    }))
    .unwrap();
    let from_slice = load_enrollment_for_status().expect("slice fallback");
    assert_eq!(from_slice.node_name, "worker-slice");
    assert_eq!(from_slice.coordinator_url, "http://10.0.0.30:8099");

    // Canonical node.json takes precedence
    let enrollment = NodeEnrollment {
        coordinator_url: "http://10.0.0.30:8099".to_string(),
        node_name: "framework".to_string(),
        agent_token: "cuttle-agent-secret".to_string(),
        agent_host: "0.0.0.0".to_string(),
        agent_port: 8100,
        advertise_url: Some("http://10.0.0.50:8100".to_string()),
        discovery_method: Some("tailscale".to_string()),
        joined_at: Some("2026-12-07T22:00:00Z".to_string()),
    };
    save_node_enrollment(&enrollment).unwrap();

    let loaded = load_node_enrollment().expect("node.json loaded");
    assert_eq!(loaded, enrollment);
    assert_eq!(load_enrollment_for_status().unwrap().node_name, "framework");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(node_state_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "node.json should be mode 0600");
    }

    if let Some(h) = prev_home {
        std::env::set_var("HOME", h);
    }
}

#[tokio::test]
async fn worker_cuttle_status_fetches_all_hosts_and_backends_from_coordinator() {
    let coord_dir = TempDir::new().unwrap();
    let worker_home = TempDir::new().unwrap();

    let studio_ollama = start_mock_ollama(vec!["qwen-small"]).await;
    // framework/ollama has NO model placement in cluster.yaml — still must appear!
    let framework_ollama = start_mock_ollama(vec!["llama3-8b"]).await;
    let cluster_path = write_two_host_cluster(&coord_dir, &studio_ollama, &framework_ollama);
    let coord_url = start_real_coordinator(&cluster_path).await;

    // Persist worker join state under worker_home/.cuttle/agent/node.json (no cluster.yaml!)
    let agent_dir = worker_home.path().join(".cuttle").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("node.json"),
        serde_json::to_string_pretty(&json!({
            "coordinator_url": coord_url,
            "node_name": "framework",
            "agent_token": "",
            "agent_port": 0
        }))
        .unwrap(),
    )
    .unwrap();

    // Human output on enrolled worker
    let out = Command::new(cuttle_bin())
        .arg("status")
        .env("HOME", worker_home.path())
        .env("CUTTLE_DISABLE_SSH_VITALS", "1")
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(worker_home.path())
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains(&format!(
            "source: coordinator studio ({coord_url}) — queried from framework"
        )),
        "missing origin marker:\n{stdout}"
    );
    assert!(stdout.contains("hosts: 2"), "missing hosts header:\n{stdout}");
    assert!(stdout.contains("studio"), "missing studio host:\n{stdout}");
    assert!(stdout.contains("framework"), "missing framework host:\n{stdout}");
    assert!(
        stdout.contains("backends reporting: 2, models loaded: 2"),
        "expected both placed and unplaced host backends:\n{stdout}"
    );
    assert!(stdout.contains("studio/ollama: 1 loaded"), "{stdout}");
    assert!(stdout.contains("framework/ollama: 1 loaded"), "{stdout}");

    // JSON output on enrolled worker
    let out_json = Command::new(cuttle_bin())
        .args(["status", "--json"])
        .env("HOME", worker_home.path())
        .env("CUTTLE_DISABLE_SSH_VITALS", "1")
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(worker_home.path())
        .output()
        .await
        .unwrap();
    assert!(
        out_json.status.success(),
        "{}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(parsed["cluster_name"], "home-fleet");
    assert_eq!(parsed["coordinator"], "studio");
    assert_eq!(parsed["source"]["mode"], "remote");
    assert_eq!(parsed["source"]["coordinator"], "studio");
    assert_eq!(parsed["source"]["coordinator_url"], coord_url);
    assert_eq!(parsed["source"]["queried_from"], "framework");
    assert_eq!(parsed["source"]["via"], "direct");
    let host_names: Vec<&str> = parsed["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["name"].as_str())
        .collect();
    assert_eq!(host_names, vec!["framework", "studio"]);
    assert!(parsed["controller"]["backends"]["studio/ollama"].is_object());
    assert!(parsed["controller"]["backends"]["framework/ollama"].is_object());
    assert!(parsed.get("local_only").is_none());
    assert_eq!(parsed["decisioning"]["method"], json!("heuristic"));
    assert!(parsed["decisioning"].get("healthy").is_some());
}

#[tokio::test]
async fn worker_cuttle_status_proxies_through_local_agent_when_running() {
    let _g = ENV_LOCK.lock().await;
    let coord_dir = TempDir::new().unwrap();
    let worker_home = TempDir::new().unwrap();

    let prev_home = std::env::var_os("HOME");
    let prev_ssh = std::env::var_os("CUTTLE_DISABLE_SSH_VITALS");
    std::env::set_var("HOME", worker_home.path());
    std::env::set_var("CUTTLE_DISABLE_SSH_VITALS", "1");

    let studio_ollama = start_mock_ollama(vec!["qwen-small"]).await;
    let framework_ollama = start_mock_ollama(vec![]).await;
    let cluster_path = write_two_host_cluster(&coord_dir, &studio_ollama, &framework_ollama);
    let coord_url = start_real_coordinator(&cluster_path).await;

    // Start real agent server on an ephemeral port
    let agent_app = make_agent_app("worker-tok-42", None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, agent_app).await;
    });

    // Save enrollment pointing to both coordinator and local agent
    save_node_enrollment(&NodeEnrollment {
        coordinator_url: coord_url.clone(),
        node_name: "framework".to_string(),
        agent_token: "worker-tok-42".to_string(),
        agent_host: "127.0.0.1".to_string(),
        agent_port,
        advertise_url: Some(format!("http://127.0.0.1:{agent_port}")),
        discovery_method: Some("mdns".to_string()),
        joined_at: Some("2026-12-07T22:00:00Z".to_string()),
    })
    .unwrap();

    // Verify agent /status is token-gated
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let unauth = client
        .get(format!("http://127.0.0.1:{agent_port}/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Run `cuttle status --json` from worker_home — should proxy through local agent!
    let out = Command::new(cuttle_bin())
        .args(["status", "--json"])
        .env("HOME", worker_home.path())
        .env("CUTTLE_DISABLE_SSH_VITALS", "1")
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(worker_home.path())
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");

    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["source"]["mode"], "remote");
    assert_eq!(parsed["source"]["via"], "agent");
    assert_eq!(parsed["source"]["coordinator"], "studio");
    assert_eq!(parsed["source"]["coordinator_url"], coord_url);
    assert_eq!(parsed["source"]["queried_from"], "framework");
    assert_eq!(parsed["hosts"].as_array().unwrap().len(), 2);
    assert!(parsed["controller"]["backends"]["studio/ollama"].is_object());
    assert!(parsed["controller"]["backends"]["framework/ollama"].is_object());

    if let Some(h) = prev_home {
        std::env::set_var("HOME", h);
    }
    match prev_ssh {
        Some(v) => std::env::set_var("CUTTLE_DISABLE_SSH_VITALS", v),
        None => std::env::remove_var("CUTTLE_DISABLE_SSH_VITALS"),
    }
}

#[tokio::test]
async fn worker_falls_back_to_legacy_state_endpoint_when_status_returns_404() {
    async fn legacy_state() -> impl IntoResponse {
        (
            StatusCode::OK,
            Json(json!({
                "ts": 1234.0,
                "backends": {
                    "studio/omlx": {
                        "host": "studio",
                        "backend": "omlx",
                        "models": [{"id": "qwen4-35b", "size_gb": 34.0}],
                        "error": null
                    }
                },
                "nodes": {
                    "studio": {
                        "host": "studio",
                        "os": "macos",
                        "online": true,
                        "mem_total_gb": 256.0
                    }
                }
            })),
        )
    }

    let app = Router::new().route("/state", get(legacy_state));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    let coord_url = format!("http://127.0.0.1:{port}");

    let worker_home = TempDir::new().unwrap();
    let out = Command::new(cuttle_bin())
        .args(["status", "--coordinator", &coord_url, "--json"])
        .env("HOME", worker_home.path())
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(worker_home.path())
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["source"]["mode"], "remote");
    assert_eq!(parsed["source"]["coordinator_url"], coord_url);
    assert_eq!(parsed["hosts"][0]["name"], "studio");
    assert_eq!(parsed["controller"]["backends"]["studio/omlx"]["models"][0]["id"], "qwen4-35b");
}

#[tokio::test]
async fn local_cluster_takes_precedence_unless_remote_flag_is_passed() {
    let coord_dir = TempDir::new().unwrap();
    let studio_ollama = start_mock_ollama(vec!["qwen-small"]).await;
    let framework_ollama = start_mock_ollama(vec![]).await;
    let cluster_path = write_two_host_cluster(&coord_dir, &studio_ollama, &framework_ollama);
    let remote_coord_url = start_real_coordinator(&cluster_path).await;

    // A machine that has BOTH a local cluster.yaml AND an agent node.json
    let both_home = TempDir::new().unwrap();
    let local_cluster = write_two_host_cluster(&both_home, &studio_ollama, &framework_ollama);
    let agent_dir = both_home.path().join(".cuttle").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("node.json"),
        serde_json::to_string_pretty(&json!({
            "coordinator_url": remote_coord_url,
            "node_name": "hybrid-node",
            "agent_token": "",
            "agent_port": 0
        }))
        .unwrap(),
    )
    .unwrap();

    // Default `cuttle status` uses local cluster.yaml
    let local_res = Command::new(cuttle_bin())
        .args(["status", "--json"])
        .env("HOME", both_home.path())
        .env("CUTTLE_RUN_DIR", both_home.path().join("run"))
        .env("CUTTLE_DISABLE_SSH_VITALS", "1")
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(both_home.path())
        .output()
        .await
        .unwrap();
    assert!(local_res.status.success());
    let local_json: Value = serde_json::from_slice(&local_res.stdout).unwrap();
    assert_eq!(local_json["source"]["mode"], "local");
    let reported_cluster = std::fs::canonicalize(local_json["cluster"].as_str().unwrap()).unwrap();
    let expected_cluster = std::fs::canonicalize(&local_cluster).unwrap();
    assert_eq!(reported_cluster, expected_cluster);

    // `cuttle status --remote` explicitly queries the enrolled coordinator
    let remote_res = Command::new(cuttle_bin())
        .args(["status", "--remote", "--json"])
        .env("HOME", both_home.path())
        .env("CUTTLE_DISABLE_SSH_VITALS", "1")
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(both_home.path())
        .output()
        .await
        .unwrap();
    assert!(remote_res.status.success());
    let remote_json: Value = serde_json::from_slice(&remote_res.stdout).unwrap();
    assert_eq!(remote_json["source"]["mode"], "remote");
    assert_eq!(remote_json["source"]["queried_from"], "hybrid-node");
    assert_eq!(remote_json["source"]["coordinator_url"], remote_coord_url);
}

#[tokio::test]
async fn unreachable_coordinator_and_unenrolled_node_return_actionable_errors() {
    let worker_home = TempDir::new().unwrap();
    let dead_port = free_port();
    let agent_dir = worker_home.path().join(".cuttle").join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("node.json"),
        serde_json::to_string_pretty(&json!({
            "coordinator_url": format!("http://127.0.0.1:{dead_port}"),
            "node_name": "framework",
            "agent_token": "",
            "agent_port": 0
        }))
        .unwrap(),
    )
    .unwrap();

    let res = Command::new(cuttle_bin())
        .arg("status")
        .env("HOME", worker_home.path())
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(worker_home.path())
        .output()
        .await
        .unwrap();
    assert!(!res.status.success());
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        stderr.contains("coordinator unreachable"),
        "expected unreachable message, got:\n{stderr}"
    );
    assert!(
        stderr.contains("cuttle netcheck"),
        "expected cuttle netcheck hint, got:\n{stderr}"
    );

    // Completely fresh machine (no cluster.yaml, no node.json)
    let empty_home = TempDir::new().unwrap();
    let res2 = Command::new(cuttle_bin())
        .arg("status")
        .env("HOME", empty_home.path())
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(empty_home.path())
        .output()
        .await
        .unwrap();
    assert!(!res2.status.success());
    let stderr2 = String::from_utf8_lossy(&res2.stderr);
    assert!(stderr2.contains("cuttle up --init"), "{stderr2}");
    assert!(stderr2.contains("cuttle join"), "{stderr2}");

    // Explicit --remote on unenrolled machine
    let res3 = Command::new(cuttle_bin())
        .args(["status", "--remote"])
        .env("HOME", empty_home.path())
        .env_remove("CUTTLE_CLUSTER")
        .current_dir(empty_home.path())
        .output()
        .await
        .unwrap();
    assert!(!res3.status.success());
    let stderr3 = String::from_utf8_lossy(&res3.stderr);
    assert!(stderr3.contains("not enrolled"), "{stderr3}");
    assert!(stderr3.contains("cuttle join"), "{stderr3}");
}

fn write_local_only_cluster(dir: &TempDir, decisioning_base_url: &str) -> std::path::PathBuf {
    let cluster_yaml = format!(
        r#"
version: 2
name: local-only-fleet
gateway:
  port: 4100
  local_only: true
hosts:
  studio:
    os: macos
    memory_gb: 64
    backend:
      ollama:
        gateway_url: "http://127.0.0.1:1235/v1"
models:
  qwen-small:
    memory_gb: 4
    placements:
      - host: studio
        backend: ollama
        model_id: qwen-small
routing:
  tiers:
    normal: [qwen-small]
  fallbacks: {{}}
  policy:
    default_tier: normal
decisioning:
  model: glm-router
  base_url: "{decisioning_base_url}"
"#
    );
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster_yaml).unwrap();
    path
}

#[test]
fn status_json_exposes_local_only_and_decisioning_from_site_config() {
    // Issue #93: agents reading `status --json` must see the same local-only
    // and decisioning state the doctor rows report.
    let dir = TempDir::new().unwrap();
    // Off-box classifier under local-only: the router degrades to heuristic
    // (the doctor "local-only decisioning" line).
    let path = write_local_only_cluster(&dir, "https://api.openai.com/v1");

    let snap = build_local_status(&path, None).unwrap();
    let out = render_status_json(&snap);

    assert_eq!(out["decisioning"]["model"], json!("glm-router"));
    assert_eq!(
        out["decisioning"]["method"],
        json!("heuristic"),
        "public-cloud decisioning under local-only degrades to heuristic (doctor line)"
    );
    assert!(
        out["decisioning"].get("healthy").is_some(),
        "healthy key must be present even when status does not collect router health: {out}"
    );

    // Local classifier stays structured under local-only.
    let local_dir = TempDir::new().unwrap();
    let local_path = write_local_only_cluster(&local_dir, "http://127.0.0.1:8000/v1");
    let local_out = render_status_json(&build_local_status(&local_path, None).unwrap());
    assert_eq!(local_out["decisioning"]["method"], json!("structured"));
}

#[test]
fn build_local_status_fails_closed_on_unreadable_site() {
    // Issue #143: status must surface the real load_site error instead of
    // silently falling back to a default snapshot.
    let dir = TempDir::new().unwrap();
    let bad = dir.path().join("cluster.yaml");
    std::fs::write(&bad, "version: 2\nhosts: [\n").unwrap();
    let err = build_local_status(&bad, None).unwrap_err();
    assert!(err.to_string().contains("YAML parse error"), "{err}");

    let missing = dir.path().join("missing.yaml");
    let err = build_local_status(&missing, None).unwrap_err();
    assert!(err.to_string().contains("site file not found"), "{err}");
}

#[test]
fn status_human_prints_backend_privacy_hint() {
    // Issue #78: a controller-provided hint must reach the human output.
    let snap = StatusSnapshot {
        cluster: "/srv/cuttle/cluster.yaml".to_string(),
        cluster_name: None,
        coordinator: None,
        children: Default::default(),
        hosts: vec![],
        controller: Some(json!({
            "backends": {
                "framework/llama_swap": {
                    "models": [],
                    "error": "error sending request for url (http://10.0.0.50:8080/v1/models)",
                    "hint": "possible macOS Local Network Privacy block: enable cuttle in System Settings",
                    "capabilities": { "supervise": false }
                }
            }
        })),
        decisioning: DecisioningStatus::default(),
        source: None,
        wedged: Vec::new(),
    };
    let out = render_status_human(&snap);
    assert!(
        out.contains("Local Network Privacy"),
        "status must surface the controller hint:\n{out}"
    );
}

#[test]
fn status_human_names_untracked_process_on_child_port() {
    // Issue #36: a dead child whose port is held by an untracked pid must be
    // visible in the human status, not silently absent.
    let mut children = BTreeMap::new();
    children.insert(
        "router".to_string(),
        ChildStatus {
            alive: false,
            pid: None,
            port: 4000,
            healthy: false,
            untracked_pid: Some(4242),
            stale_binary: false,
        },
    );
    let snap = StatusSnapshot {
        cluster: "/srv/cuttle/cluster.yaml".to_string(),
        cluster_name: None,
        coordinator: None,
        children,
        hosts: vec![],
        controller: None,
        decisioning: DecisioningStatus::default(),
        source: None,
        wedged: Vec::new(),
    };
    let out = render_status_human(&snap);
    assert!(
        out.contains("untracked pid 4242"),
        "status must name the untracked pid:\n{out}"
    );
}

#[test]
fn status_human_flags_stale_binary_and_recommends_cuttle_apply() {
    // A child started from an older binary than the one on disk must say so
    // and point at `cuttle apply`.
    let mut children = BTreeMap::new();
    children.insert(
        "router".to_string(),
        ChildStatus {
            alive: true,
            pid: Some(4242),
            port: 4000,
            healthy: true,
            untracked_pid: None,
            stale_binary: true,
        },
    );
    let snap = StatusSnapshot {
        cluster: "/srv/cuttle/cluster.yaml".to_string(),
        cluster_name: None,
        coordinator: None,
        children,
        hosts: vec![],
        controller: None,
        decisioning: DecisioningStatus::default(),
        source: None,
        wedged: Vec::new(),
    };
    let out = render_status_human(&snap);
    let line = out
        .lines()
        .find(|l| l.contains("router"))
        .expect("router line missing");
    assert!(
        line.contains("stale binary") && line.contains("cuttle apply"),
        "stale child must suggest cuttle apply:\n{out}"
    );
    assert!(!line.contains('\n'), "child status stays single-line");
}

#[test]
fn status_human_is_silent_about_fresh_binaries() {
    let mut children = BTreeMap::new();
    children.insert(
        "router".to_string(),
        ChildStatus {
            alive: true,
            pid: Some(4242),
            port: 4000,
            healthy: true,
            untracked_pid: None,
            stale_binary: false,
        },
    );
    let snap = StatusSnapshot {
        cluster: "/srv/cuttle/cluster.yaml".to_string(),
        cluster_name: None,
        coordinator: None,
        children,
        hosts: vec![],
        controller: None,
        decisioning: DecisioningStatus::default(),
        source: None,
        wedged: Vec::new(),
    };
    let out = render_status_human(&snap);
    assert!(
        !out.contains("stale binary"),
        "fresh children must not print stale-binary noise:\n{out}"
    );
}

#[test]
fn child_status_json_omits_stale_binary_when_false() {
    // serde round-trip: the coordinator wire format must not carry `false`
    // noise for the common fresh-binary case.
    let fresh = ChildStatus {
        alive: true,
        pid: Some(4242),
        port: 4000,
        healthy: true,
        untracked_pid: None,
        stale_binary: false,
    };
    let out = serde_json::to_string(&fresh).unwrap();
    assert!(
        !out.contains("stale_binary"),
        "false stale_binary must not appear as JSON noise: {out}"
    );
    let stale = ChildStatus { stale_binary: true, ..fresh.clone() };
    let out = serde_json::to_string(&stale).unwrap();
    assert!(out.contains("stale_binary"), "true must survive the wire: {out}");
}

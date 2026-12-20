use axum::{http::StatusCode, routing::get, Json, Router};
use cuttle::agent::{
    agent_service_paths, agent_service_status, install_agent_service_with_ctl,
    load_node_enrollment, make_agent_app_with_port, node_state_path, render_agent_launchd_plist,
    render_agent_systemd_unit, resolve_agent_run_config, save_node_enrollment,
    uninstall_agent_service_with_ctl, NodeEnrollment, AGENT_SERVICE_ID,
};
use cuttle::controller::{build_config, make_router, Controller};
use cuttle::nodes::{
    agents_registry_path, issue_join_token, load_enrolled_agents, probe_enrolled_nodes,
    rewrite_backend_urls,
};
use cuttle::probe::{
    detect_backends_with_candidates, parse_lsof_listeners, parse_proc_net_tcp, ListeningPort,
};
use cuttle::schema::load_and_validate;
use serde_json::{json, Value};
use serde_yaml_ng::Value as YamlValue;
use std::path::Path;
use std::sync::{Arc, RwLock};
use tempfile::TempDir;
use tokio::net::TcpListener;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn cuttle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cuttle")
}

fn cluster_yaml_with_ports(router_port: u16, controller_port: u16, litellm_port: u16) -> String {
    format!(
        r#"version: 2
name: probe-test
gateway:
  port: {router_port}
  controller_port: {controller_port}
  litellm_port: {litellm_port}
hosts:
  primary:
    os: macos
    memory_gb: 64
    labels: {{role: primary}}
    backend:
      omlx:
        gateway_url: http://127.0.0.1:18000/v1
        control_url: http://127.0.0.1:18000
models:
  base-model:
    memory_gb: 4
    placements:
      - host: primary
        backend: omlx
        model_id: base-model
routing:
  tiers:
    normal: [base-model]
  fallbacks: {{}}
  policy:
    default_tier: normal
"#
    )
}

async fn spawn_axum(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

#[test]
fn parse_lsof_listeners_handles_ipv4_ipv6_wildcard_and_filters_privileged() {
    let sample = "\
p100
csshd
n*:22
p200
clmstudio
n127.0.0.1:1235
n[::1]:1235
p300
collama
n*:11435
p400
cllama-server
n[::]:9931
";
    let parsed = parse_lsof_listeners(sample);
    assert_eq!(
        parsed,
        vec![
            ListeningPort {
                port: 1235,
                process: Some("lmstudio".into()),
            },
            ListeningPort {
                port: 9931,
                process: Some("llama-server".into()),
            },
            ListeningPort {
                port: 11435,
                process: Some("ollama".into()),
            },
        ]
    );
}

#[test]
fn parse_proc_net_tcp_extracts_listening_ports_only() {
    // 04D3 = 1235 (LISTEN 0A), 2CAB = 11435 (LISTEN 0A), 0050 = 80 (privileged),
    // 1F40 = 8000 (ESTABLISHED 01, ignored)
    let sample = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:04D3 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 100
   1: 00000000:2CAB 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 101
   2: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 102
   3: 0100007F:1F40 0100007F:9999 01 00000000:00000000 00:00000000 00000000  1000        0 103
";
    assert_eq!(parse_proc_net_tcp(sample), vec![1235, 11435]);
}

#[test]
fn rewrite_backend_urls_preserves_odd_ports_and_rewrites_loopback() {
    let (ctl, gw) = rewrite_backend_urls("lmstudio", &json!("http://127.0.0.1:1235"), "10.0.0.50");
    assert_eq!(ctl, "http://10.0.0.50:1235");
    assert_eq!(gw, "http://10.0.0.50:1235/v1");

    let (ctl2, gw2) = rewrite_backend_urls(
        "ollama",
        &json!({"control_url": "http://localhost:11435"}),
        "10.0.0.50",
    );
    assert_eq!(ctl2, "http://10.0.0.50:11435");
    assert_eq!(gw2, "http://10.0.0.50:11435/v1");

    // Legacy object without URL falls back to default port hint
    let (ctl3, gw3) = rewrite_backend_urls("ollama", &json!({"models": 2}), "10.0.0.50");
    assert_eq!(ctl3, "http://10.0.0.50:11434");
    assert_eq!(gw3, "http://10.0.0.50:11434/v1");
}

#[tokio::test]
async fn detect_backends_discovers_engines_on_odd_ports_and_ignores_non_engines() {
    let ollama_port_1 = spawn_axum(Router::new().route(
        "/api/tags",
        get(|| async { Json(json!({ "models": [{ "name": "qwen3:8b", "size": 4294967296u64 }] })) }),
    ))
    .await;
    let ollama_port_2 = spawn_axum(Router::new().route(
        "/api/tags",
        get(|| async { Json(json!({ "models": [{ "name": "llama3:8b", "size": 4294967296u64 }] })) }),
    ))
    .await;
    let lmstudio_port = spawn_axum(Router::new().route(
        "/api/v0/models",
        get(|| async { Json(json!({ "data": [{ "id": "gemma-3-12b" }] })) }),
    ))
    .await;
    let llama_cpp_port = spawn_axum(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({ "data": [{ "id": "local.gguf" }] })) }),
            )
            .route(
                "/props",
                get(|| async { Json(json!({ "total_slots": 4, "default_generation_settings": {} })) }),
            ),
    )
    .await;
    let unrelated_port = spawn_axum(Router::new().route(
        "/",
        get(|| async { (StatusCode::OK, "<html>not an engine</html>") }),
    ))
    .await;
    let agent_port = spawn_axum(make_agent_app_with_port("secret-tok", None, None)).await;

    let candidates = vec![
        ListeningPort {
            port: ollama_port_1,
            process: Some("ollama".into()),
        },
        ListeningPort {
            port: ollama_port_2,
            process: Some("ollama".into()),
        },
        ListeningPort {
            port: lmstudio_port,
            process: Some("LM Studio".into()),
        },
        ListeningPort {
            port: llama_cpp_port,
            process: Some("llama-server".into()),
        },
        ListeningPort {
            port: unrelated_port,
            process: Some("nginx".into()),
        },
        ListeningPort {
            port: agent_port,
            process: Some("cuttle".into()),
        },
    ];

    let found = detect_backends_with_candidates(&candidates, &[agent_port]).await;
    let map: std::collections::HashMap<String, String> = found.into_iter().collect();

    let (first_ollama, second_ollama) = if ollama_port_1 < ollama_port_2 {
        (ollama_port_1, ollama_port_2)
    } else {
        (ollama_port_2, ollama_port_1)
    };
    assert_eq!(
        map.get("ollama").map(String::as_str),
        Some(format!("http://127.0.0.1:{first_ollama}").as_str()),
        "got {map:?}"
    );
    assert_eq!(
        map.get(&format!("ollama_{second_ollama}")).map(String::as_str),
        Some(format!("http://127.0.0.1:{second_ollama}").as_str()),
        "got {map:?}"
    );
    assert_eq!(
        map.get("lmstudio").map(String::as_str),
        Some(format!("http://127.0.0.1:{lmstudio_port}").as_str()),
        "got {map:?}"
    );
    assert_eq!(
        map.get("llama_cpp").map(String::as_str),
        Some(format!("http://127.0.0.1:{llama_cpp_port}").as_str()),
        "got {map:?}"
    );
    assert!(
        !map.values().any(|u| u.ends_with(&format!(":{unrelated_port}"))),
        "non-engine port must not be classified: {map:?}"
    );
    assert!(
        !map.values().any(|u| u.ends_with(&format!(":{agent_port}"))),
        "cuttle agent port must not be classified: {map:?}"
    );
}

#[tokio::test]
async fn agent_probe_endpoint_is_token_gated_and_returns_live_fingerprint() {
    let app = make_agent_app_with_port(
        "tok-probe",
        Some(Arc::new(|| {
            json!({
                "os": "linux",
                "memory_gb": 64,
                "backends": { "lmstudio": "http://127.0.0.1:1235" },
                "models": { "lmstudio": [{ "id": "qwen3-8b", "size_gb": 5.0 }] }
            })
        })),
        None,
    );
    let port = spawn_axum(app).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Missing token -> 401
    let r1 = client
        .post(format!("http://127.0.0.1:{port}/probe"))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Valid token -> 200 with odd-port backend
    let r2 = client
        .post(format!("http://127.0.0.1:{port}/probe"))
        .header("X-Cuttle-Token", "tok-probe")
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), reqwest::StatusCode::OK);
    let data: Value = r2.json().await.unwrap();
    assert_eq!(data["backends"]["lmstudio"], "http://127.0.0.1:1235");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_dial_back_probe_and_post_join_engine_appear_in_model_list() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("HOME", dir.path());

    // Start a real controller bound on an ephemeral port and write its port into cluster.yaml
    let ctl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctl_port = ctl_listener.local_addr().unwrap().port();
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(&cluster, cluster_yaml_with_ports(14000, ctl_port, 14001)).unwrap();

    // The fixture has no socket metadata. Require credentials rather than
    // relying on the production loopback exception for inventory writes.
    std::fs::create_dir_all(dir.path().join(".cuttle")).unwrap();
    std::fs::write(dir.path().join(".cuttle/master.key"), "fixture-master").unwrap();
    let cfg = build_config(Some(&cluster), None).unwrap();
    let controller = Arc::new(Controller::new(cfg));
    let app = make_router(controller, Some(cluster.clone()));
    tokio::spawn(async move {
        let _ = axum::serve(ctl_listener, app).await;
    });

    // Dynamic fingerprint for the worker agent: initially NO engines running!
    let live_fp = Arc::new(RwLock::new(json!({
        "os": "linux",
        "chip": "AMD Ryzen AI Max+ 395",
        "memory_gb": 128.0,
        "backends": {},
        "models": {}
    })));
    let fp_reader = live_fp.clone();
    let agent_token = "cuttle-agent-live-test-token";
    let agent_port = spawn_axum(make_agent_app_with_port(
        agent_token,
        Some(Arc::new(move || fp_reader.read().unwrap().clone())),
        None,
    ))
    .await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let join_token = issue_join_token(600).unwrap();

    // 1. Join the worker while NO inference engine is running yet.
    let join_resp = client
        .post(format!("http://127.0.0.1:{ctl_port}/node/join"))
        .json(&json!({
            "token": join_token,
            "agent_token": agent_token,
            "name": "worker-late",
            "advertise_url": format!("http://127.0.0.1:{agent_port}"),
            "entry": { "os": "linux", "memory_gb": 128, "backend": {} },
            "fingerprint": { "backends": {} }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(join_resp.status(), reqwest::StatusCode::OK);

    // Agent credentials are persisted in mode-0600 ~/.cuttle/agents.json, NOT in cluster.yaml.
    let agents = load_enrolled_agents().unwrap();
    assert_eq!(
        agents.get("worker-late").map(|a| a.agent_token.as_str()),
        Some(agent_token)
    );
    let cluster_text = std::fs::read_to_string(&cluster).unwrap();
    assert!(
        !cluster_text.contains(agent_token),
        "agent secret token must never be written into cluster.yaml"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(agents_registry_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 2. AFTER joining, start an Ollama engine on an odd ephemeral port!
    let odd_ollama_port = spawn_axum(Router::new().route(
        "/api/tags",
        get(|| async {
            Json(json!({
                "models": [
                    { "name": "qwen3-after-join:8b", "size": 4294967296u64 }
                ]
            }))
        }),
    ))
    .await;

    // Agent's live fingerprint now sees the newly started odd-port engine
    // (intentionally omit `models` here so coordinator must also probe control_url!).
    *live_fp.write().unwrap() = json!({
        "os": "linux",
        "chip": "AMD Ryzen AI Max+ 395",
        "memory_gb": 128.0,
        "backends": {
            "ollama": format!("http://127.0.0.1:{odd_ollama_port}")
        }
    });

    // 3. Run `cuttle model list` — it must probe the enrolled agent, write the odd-port
    //    backend into cluster.yaml, and show the newly started engine/model!
    let out = tokio::process::Command::new(cuttle_bin())
        .args(["model", "list", "--cluster", cluster.to_str().unwrap()])
        .env("HOME", dir.path())
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("qwen3-after-join:8b"),
        "expected model started after join in `cuttle model list` output:\n{stdout}"
    );
    assert!(
        stdout.contains("worker-late/ollama"),
        "expected host/backend in `cuttle model list` output:\n{stdout}"
    );
    assert!(
        stdout.contains(&odd_ollama_port.to_string()),
        "expected odd port {odd_ollama_port} in `cuttle model list` output:\n{stdout}"
    );

    // Verify cluster.yaml now persists the odd-port backend and created a backup.
    let site = load_and_validate(&cluster).unwrap();
    let ollama = site
        .host_backend("worker-late", "ollama")
        .expect("ollama backend written to cluster.yaml");
    assert_eq!(
        ollama.get(YamlValue::from("control_url")).and_then(|v| v.as_str()),
        Some(format!("http://127.0.0.1:{odd_ollama_port}").as_str())
    );
    assert_eq!(
        ollama.get(YamlValue::from("gateway_url")).and_then(|v| v.as_str()),
        Some(format!("http://127.0.0.1:{odd_ollama_port}/v1").as_str())
    );
    // Issue #80: node writes go through cluster_edit, whose backup is
    // cluster.yaml.bak.<stamp> beside the file (the old backups/ dir is gone).
    assert!(
        std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains("cluster.yaml.bak.")),
        "expected a cluster.yaml.bak.* backup beside the file"
    );

    // Controller /state should also reflect worker-late/ollama after the automatic reload.
    let state_resp: Value = client
        .get(format!("http://127.0.0.1:{ctl_port}/state"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        state_resp["backends"].get("worker-late/ollama").is_some(),
        "controller /state missing worker-late/ollama: {state_resp}"
    );

    // 4. Start a SECOND engine (LM Studio on another odd port, 0 models loaded yet)
    //    and confirm existing backends are preserved and the new backend is added.
    let odd_lms_port = spawn_axum(Router::new().route(
        "/api/v0/models",
        get(|| async { Json(json!({ "data": [] })) }),
    ))
    .await;
    *live_fp.write().unwrap() = json!({
        "os": "linux",
        "chip": "AMD Ryzen AI Max+ 395",
        "memory_gb": 128.0,
        "backends": {
            "ollama": format!("http://127.0.0.1:{odd_ollama_port}"),
            "lmstudio": format!("http://127.0.0.1:{odd_lms_port}")
        },
        "models": {
            "ollama": [{ "id": "qwen3-after-join:8b", "size_gb": 4.0 }],
            "lmstudio": []
        }
    });

    let probe_res = probe_enrolled_nodes(&cluster, Some("worker-late"))
        .await
        .unwrap();
    assert_eq!(probe_res.updated_nodes, vec!["worker-late"]);
    assert_eq!(probe_res.added_backends.len(), 1);
    assert_eq!(probe_res.added_backends[0].backend, "lmstudio");

    let site2 = load_and_validate(&cluster).unwrap();
    assert!(site2.host_backend("worker-late", "ollama").is_some());
    assert_eq!(
        site2
            .host_backend("worker-late", "lmstudio")
            .unwrap()
            .get(YamlValue::from("control_url"))
            .and_then(|v| v.as_str()),
        Some(format!("http://127.0.0.1:{odd_lms_port}").as_str())
    );

    // Verify `cuttle model list --json` includes both discovered model and empty backend.
    let out_json = tokio::process::Command::new(cuttle_bin())
        .args([
            "model",
            "list",
            "--json",
            "--cluster",
            cluster.to_str().unwrap(),
        ])
        .env("HOME", dir.path())
        .output()
        .await
        .unwrap();
    let json_stdout = String::from_utf8_lossy(&out_json.stdout);
    assert!(out_json.status.success(), "{json_stdout}");
    assert!(json_stdout.contains("qwen3-after-join:8b"), "{json_stdout}");
    assert!(json_stdout.contains("worker-late/lmstudio"), "{json_stdout}");
}

#[tokio::test]
async fn post_dial_back_join_writes_odd_port_backends_found_on_agent() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("HOME", dir.path());

    let ctl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctl_port = ctl_listener.local_addr().unwrap().port();
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(&cluster, cluster_yaml_with_ports(14100, ctl_port, 14101)).unwrap();

    let cfg = build_config(Some(&cluster), None).unwrap();
    let controller = Arc::new(Controller::new(cfg));
    let app = make_router(controller, Some(cluster.clone()));
    tokio::spawn(async move {
        let _ = axum::serve(ctl_listener, app).await;
    });

    // Agent already has an engine on odd port 1235, even though the join payload sent empty backends.
    let agent_port = spawn_axum(make_agent_app_with_port(
        "agent-tok-1235",
        Some(Arc::new(|| {
            json!({
                "os": "macos",
                "chip": "Apple M4",
                "memory_gb": 64.0,
                "backends": {
                    "lmstudio": "http://127.0.0.1:1235"
                }
            })
        })),
        None,
    ))
    .await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let join_token = issue_join_token(600).unwrap();
    let resp = client
        .post(format!("http://127.0.0.1:{ctl_port}/node/join"))
        .json(&json!({
            "token": join_token,
            "agent_token": "agent-tok-1235",
            "name": "studio-2",
            "advertise_url": format!("http://127.0.0.1:{agent_port}"),
            "entry": { "os": "macos", "memory_gb": 64, "backend": {} },
            "fingerprint": {}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["backends_found"], json!(["lmstudio"]));

    let site = load_and_validate(&cluster).unwrap();
    let lms = site.host_backend("studio-2", "lmstudio").unwrap();
    assert_eq!(
        lms.get(YamlValue::from("control_url")).and_then(|v| v.as_str()),
        Some("http://127.0.0.1:1235")
    );
    assert_eq!(
        lms.get(YamlValue::from("gateway_url")).and_then(|v| v.as_str()),
        Some("http://127.0.0.1:1235/v1")
    );
}

#[test]
fn agent_service_unit_renderers_produce_valid_login_restart_units_without_secrets() {
    let plist = render_agent_launchd_plist(
        "/usr/local/bin/cuttle",
        Path::new("/Users/tester"),
        Path::new("/Users/tester/.cuttle/logs"),
    );
    assert!(plist.contains(AGENT_SERVICE_ID));
    assert!(plist.contains("<string>/usr/local/bin/cuttle</string>"));
    assert!(plist.contains("<string>agent</string>"));
    assert!(plist.contains("<string>run</string>"));
    assert!(plist.contains("<key>RunAtLoad</key><true/>"));
    assert!(plist.contains("<key>KeepAlive</key><true/>"));
    assert!(plist.contains("cuttle-agent.out"));
    assert!(plist.contains("cuttle-agent.err"));
    assert!(!plist.contains("--token"));
    assert!(!plist.contains("~/"));

    let unit = render_agent_systemd_unit("/usr/local/bin/cuttle");
    assert!(unit.contains("[Unit]"));
    assert!(unit.contains("After=network-online.target"));
    assert!(unit.contains("ExecStart=/usr/local/bin/cuttle agent run"));
    assert!(unit.contains("Restart=always"));
    assert!(unit.contains("WantedBy=default.target"));
    assert!(!unit.contains("--token"));
}

#[tokio::test]
async fn agent_service_install_status_and_uninstall_are_idempotent_and_protect_token() {
    let _g = ENV_LOCK.lock().await;
    let dir = TempDir::new().unwrap();
    std::env::set_var("HOME", dir.path());
    std::env::remove_var("CUTTLE_AGENT_TOKEN");

    // Without token or node.json, install refuses with a clear error.
    let err = install_agent_service_with_ctl(None, None, None, false).unwrap_err();
    assert!(err.to_string().contains("no agent token"), "{err}");

    // Install with explicit token/host/port (no launchctl/systemctl side effects).
    let secret = "cuttle-agent-super-secret-value";
    assert_eq!(
        install_agent_service_with_ctl(Some(secret), Some("0.0.0.0"), Some(8199), false).unwrap(),
        0
    );

    let (unit_path, _) = agent_service_paths();
    assert!(unit_path.exists(), "unit file should be created at {unit_path:?}");
    let unit_text = std::fs::read_to_string(&unit_path).unwrap();
    assert!(unit_text.contains("agent"));
    assert!(unit_text.contains("run"));
    assert!(
        !unit_text.contains(secret),
        "secret token must NEVER be written into launchd plist or systemd unit"
    );

    // Token is persisted safely in mode-0600 ~/.cuttle/agent/node.json.
    let saved = load_node_enrollment().expect("node.json written");
    assert_eq!(saved.agent_token, secret);
    assert_eq!(saved.agent_host, "0.0.0.0");
    assert_eq!(saved.agent_port, 8199);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(node_state_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // `cuttle agent run` config resolves cleanly from node.json with no CLI flags.
    let (tok, host, port) = resolve_agent_run_config(None, None, None).unwrap();
    assert_eq!(tok, secret);
    assert_eq!(host, "0.0.0.0");
    assert_eq!(port, 8199);

    // Status reports installed & token configured without leaking the secret.
    let st = agent_service_status(false);
    assert!(st.installed);
    assert!(st.token_configured);
    assert_eq!(st.port, 8199);
    let st_json = serde_json::to_string(&st).unwrap();
    assert!(!st_json.contains(secret));

    // Preserve existing enrollment metadata (coordinator_url, node_name) on idempotent re-install.
    save_node_enrollment(&NodeEnrollment {
        coordinator_url: "http://10.0.0.30:8099".into(),
        node_name: "framework".into(),
        agent_token: secret.into(),
        agent_host: "0.0.0.0".into(),
        agent_port: 8199,
        advertise_url: Some("http://10.0.0.50:8199".into()),
        discovery_method: Some("mdns".into()),
        joined_at: Some("2026-12-07T22:00:00Z".into()),
    })
    .unwrap();
    assert_eq!(
        install_agent_service_with_ctl(None, None, Some(8201), false).unwrap(),
        0
    );
    let saved2 = load_node_enrollment().unwrap();
    assert_eq!(saved2.coordinator_url, "http://10.0.0.30:8099");
    assert_eq!(saved2.node_name, "framework");
    assert_eq!(saved2.agent_token, secret);
    assert_eq!(saved2.agent_port, 8201);

    // Uninstall is idempotent.
    assert_eq!(uninstall_agent_service_with_ctl(false).unwrap(), 0);
    assert!(!unit_path.exists());
    assert_eq!(uninstall_agent_service_with_ctl(false).unwrap(), 0);
}

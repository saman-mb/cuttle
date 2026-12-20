use axum::{
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use cuttle::agent::{make_agent_app_with_port, save_slice};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use tokio::{net::TcpListener, process::Command};

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn enrolled_worker_verifies_before_coordinator_places_model() {
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", tmp.path());
    let pulls = Arc::new(AtomicUsize::new(0));
    let count = pulls.clone();
    let listed = Arc::new(AtomicBool::new(false));
    let has_model = listed.clone();
    let ready = Arc::new(AtomicBool::new(false));
    let can_reply = ready.clone();
    let engine = serve(
        Router::new()
            .route(
                "/api/pull",
                post(
                    move |headers: HeaderMap, Json(body): Json<Value>| async move {
                        assert!(!headers.contains_key("X-Cuttle-Token"));
                        assert_eq!(body["name"], "qwen3:4b");
                        count.fetch_add(1, Ordering::SeqCst);
                        "{\"status\":\"success\"}\n"
                    },
                ),
            )
            .route(
                "/api/tags",
                get(move || async move {
                    if !has_model.load(Ordering::SeqCst) {
                        return Json(json!({"models":[]}));
                    }
                    Json(json!({"models":[{"name":"qwen3:4b","size":2_147_483_648u64}]}))
                }),
            )
            .route(
                "/api/show",
                post(|| async { Json(json!({"model_info":{"qwen3.context_length":16384}})) }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| async move {
                    assert_eq!(body["model"], "qwen3:4b");
                    if can_reply.load(Ordering::SeqCst) {
                        Json(json!({"choices":[{"message":{"content":"ok"}}]}))
                    } else {
                        Json(json!({"error":"load failed"}))
                    }
                }),
            ),
    )
    .await;
    let advertised = engine.replace("127.0.0.1", "10.0.0.15");
    save_slice(&json!({"node":"worker","backends":{"ollama":{"control_url":advertised}}})).unwrap();
    let agent = serve(make_agent_app_with_port("worker-token", None, None)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = |node: &str, backend: &str, model: &str| {
        client.post(format!("{agent}/models/pull"))
            .json(&json!({"node":node, "backend":backend, "model":model, "embedding":false, "verify":true}))
    };
    let valid = request("worker", "ollama", "qwen3:4b");
    assert_eq!(
        valid.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    for bad in [
        request("other", "ollama", "qwen3:4b"),
        request("worker", "vllm", "qwen3:4b"),
        request("worker", "ollama_9999", "qwen3:4b"),
        request("worker", "ollama", "../bad:latest"),
    ] {
        let response = bad
            .header("X-Cuttle-Token", "worker-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    cuttle::nodes::record_enrolled_agent("worker", &agent, "worker-token").unwrap();
    let cluster = tmp.path().join("cluster.yaml");
    let config = json!({
        "version":2, "name":"worker-delivery",
        "gateway":{"port":0,"controller_port":0,"litellm_port":0},
        "hosts":{"worker":{"os":"linux","memory_gb":32,"agent_url":agent,"backend":{
            "ollama":{"control_url":"http://10.0.0.15:11434","gateway_url":"http://10.0.0.15:11434/v1"}
        }}},
        "models":{"replace-me":{"memory_gb":1,"placements":[
            {"host":"worker","backend":"ollama","model_id":"replace-me"}
        ]}},
        "routing":{"tiers":{"normal":["replace-me"]},"fallbacks":{},"policy":{"default_tier":"normal"}}
    });
    let before = config.to_string();
    std::fs::write(&cluster, &before).unwrap();
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cuttle"));
        cmd.env("PATH", tmp.path())
            .args([
                "model",
                "get",
                "qwen3:4b",
                "--offline",
                "--host",
                "worker",
                "--name",
                "chat",
                "--context",
                "4096",
                "--tier",
                "normal",
                "--cluster",
            ])
            .arg(&cluster)
            .stdin(std::process::Stdio::null());
        cmd
    };
    let dry = command().arg("--dry-run").output().await.unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(!command().output().await.unwrap().status.success());
    assert_eq!(pulls.load(Ordering::SeqCst), 0);
    let missing = command()
        .args(["--yes", "--no-verify"])
        .output()
        .await
        .unwrap();
    assert!(!missing.status.success());
    assert_eq!(std::fs::read_to_string(&cluster).unwrap(), before);
    assert_eq!(
        pulls.load(Ordering::SeqCst),
        1,
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
    listed.store(true, Ordering::SeqCst);
    let failed = command().arg("--yes").output().await.unwrap();
    assert!(!failed.status.success());
    assert_eq!(std::fs::read_to_string(&cluster).unwrap(), before);
    assert_eq!(
        pulls.load(Ordering::SeqCst),
        2,
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );
    ready.store(true, Ordering::SeqCst);
    let installed = command().arg("--yes").output().await.unwrap();
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    assert_eq!(pulls.load(Ordering::SeqCst), 3);
    let mut after: Value =
        serde_yaml_ng::from_str(&std::fs::read_to_string(&cluster).unwrap()).unwrap();
    assert!(after["models"].get("replace-me").is_none());
    let model = &after["models"]["chat"];
    assert!((2.0..3.0).contains(&model["memory_gb"].as_f64().unwrap()));
    assert_eq!(
        model["placements"],
        json!([
            {"host":"worker","backend":"ollama","model_id":"qwen3:4b","context":4096}
        ])
    );
    assert_eq!(after["routing"]["tiers"]["normal"], json!(["chat"]));
    assert!(!tmp.path().join(".cuttle/models").exists());

    // Repeating an approved install must not change the operator's tier order.
    after["models"]["backup"] = config["models"]["replace-me"].clone();
    after["models"]["backup"]["placements"][0]["model_id"] = json!("backup:latest");
    after["routing"]["tiers"]["normal"] = json!(["chat", "backup"]);
    std::fs::write(&cluster, after.to_string()).unwrap();
    let repeat = command().arg("--yes").output().await.unwrap();
    assert!(
        repeat.status.success(),
        "{}",
        String::from_utf8_lossy(&repeat.stderr)
    );
    let repeated: Value =
        serde_yaml_ng::from_str(&std::fs::read_to_string(&cluster).unwrap()).unwrap();
    assert_eq!(repeated["routing"], after["routing"]);
    assert_eq!(
        repeated["models"]["chat"]["placements"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Queue a delivery for a separate cluster and simulate a reconnect.
    let pending_cluster = tmp.path().join("pending.yaml");
    // A verified download is still pending until both services activate it.
    let can_reload = Arc::new(AtomicBool::new(false));
    let available = can_reload.clone();
    let router = serve(Router::new().route("/reload", post(move || async move {
        if available.load(Ordering::SeqCst) {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        }
    }))).await;
    let controller = serve(Router::new().route("/reload", post(|| async { StatusCode::OK }))).await;
    let port = |url: &str| url.rsplit_once(':').unwrap().1.parse::<u16>().unwrap();
    let mut pending = config.clone();
    pending["gateway"]["port"] = json!(port(&router));
    pending["gateway"]["controller_port"] = json!(port(&controller));
    let before = pending.to_string();
    std::fs::write(&pending_cluster, &before).unwrap();
    let queued = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .args([
            "node",
            "plan",
            "worker",
            "--ollama",
            "qwen3:4b",
            "--cluster",
        ])
        .arg(&pending_cluster)
        .output()
        .await
        .unwrap();
    assert!(
        queued.status.success(),
        "{}",
        String::from_utf8_lossy(&queued.stderr)
    );
    let devices = || -> Value {
        serde_json::from_slice(&std::fs::read(tmp.path().join(".cuttle/devices.json")).unwrap())
            .unwrap()
    };
    assert_eq!(devices()["worker"]["pending"]["tag"], "qwen3:4b");
    assert_eq!(std::fs::read_to_string(&pending_cluster).unwrap(), before);
    ready.store(false, Ordering::SeqCst);
    assert!(cuttle::devices::reconcile(&pending_cluster).await.is_err());
    assert_eq!(devices()["worker"]["pending"]["tag"], "qwen3:4b");
    assert_eq!(std::fs::read_to_string(&pending_cluster).unwrap(), before);
    ready.store(true, Ordering::SeqCst);
    let err = cuttle::devices::reconcile(&pending_cluster).await.unwrap_err();
    assert!(err.to_string().contains("reload failed"), "{err}");
    assert_eq!(devices()["worker"]["pending"]["tag"], "qwen3:4b");
    can_reload.store(true, Ordering::SeqCst);
    cuttle::devices::reconcile(&pending_cluster).await.unwrap();
    let saved = cuttle::schema::load_and_validate(&pending_cluster).unwrap();
    assert!(saved
        .models_map()
        .unwrap()
        .keys()
        .filter_map(|key| key.as_str())
        .flat_map(|name| saved.placements(name))
        .any(|p| p["host"] == "worker" && p["backend"] == "ollama" && p["model_id"] == "qwen3:4b"));
    assert!(devices()["worker"]["pending"].is_null());
    let completed_pulls = pulls.load(Ordering::SeqCst);
    cuttle::devices::reconcile(&pending_cluster).await.unwrap();
    assert_eq!(pulls.load(Ordering::SeqCst), completed_pulls);

    // Prefer a usable local installer over a worker that cannot pull GGUF.
    let hf = serve(Router::new().route(
        "/api/models/test/chat-GGUF",
        get(|| async {
            Json(json!({"id":"test/chat-GGUF","tags":["gguf"],"siblings":[
                {"rfilename":"chat-Q4_K_M.gguf","size":1000000}
            ]}))
        }),
    ))
    .await;
    let mut mixed = config;
    mixed["hosts"]["worker"]["backend"]["llama_cpp"] =
        json!({"gateway_url":"http://10.0.0.15:8080/v1"});
    mixed["hosts"]["primary"] = json!({"os":"linux","memory_gb":32,"backend":{
        "ollama":{"gateway_url":"http://127.0.0.1:11434/v1"}
    }});
    std::fs::write(&cluster, mixed.to_string()).unwrap();
    let gguf = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cuttle"));
        cmd.env("CUTTLE_HF_API_BASE", &hf)
            .env("CUTTLE_HF_CDN_BASE", &hf)
            .args(["model", "get", "test/chat-GGUF", "--dry-run", "--cluster"])
            .arg(&cluster);
        cmd
    };
    let pinned = gguf().args(["--host", "worker"]).output().await.unwrap();
    assert!(!pinned.status.success());
    assert!(String::from_utf8_lossy(&pinned.stderr).contains("Ollama"));
    let auto = gguf().output().await.unwrap();
    assert!(
        auto.status.success(),
        "{}",
        String::from_utf8_lossy(&auto.stderr)
    );
    assert!(String::from_utf8_lossy(&auto.stdout).contains("primary"));
}

#[tokio::test]
async fn dry_run_accepts_new_explicit_cluster_without_creating_it() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("first.yaml");
    let result = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .env("HOME", tmp.path())
        .args([
            "model",
            "get",
            "qwen3:4b",
            "--offline",
            "--dry-run",
            "--cluster",
        ])
        .arg(&path)
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!path.exists());
}

#[tokio::test]
async fn first_install_persists_local_hardware() {
    use cuttle::model_get::{
        build_install_plan, hub_http_client, init_minimal_cluster_for_plan, resolve_model,
        ApplyOptions, HubConfig, PlanOptions,
    };

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("first.yaml");
    let mut cfg = HubConfig::with_base_url("http://127.0.0.1:1", tmp.path());
    cfg.offline = true;
    let model = resolve_model(
        &hub_http_client(&cfg).unwrap(),
        &cfg,
        "qwen3:4b",
        None,
        None,
    )
    .await
    .unwrap();
    let plan = build_install_plan(&cfg, &model, None, &PlanOptions::default()).unwrap();
    init_minimal_cluster_for_plan(&cfg, &plan, &path, &ApplyOptions::default()).unwrap();
    let doc: Value = serde_yaml_ng::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(doc["hosts"]["primary"]["unified_memory"].is_boolean());
}

#[tokio::test]
async fn remote_model_add_keeps_worker_path_without_opening_it_locally() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("worker.yaml");
    std::fs::write(&path, json!({
        "version":2,"name":"worker-path",
        "hosts":{"worker":{"os":"linux","memory_gb":32,"backend":{
            "llama_swap":{"gateway_url":"http://10.0.0.15:8080/v1","control_url":"http://10.0.0.15:8080"}
        }}},
        "models":{"base":{"memory_gb":2,"placements":[
            {"host":"worker","backend":"llama_swap","model_id":"base","model_file":"/worker/base.gguf"}
        ]}},
        "routing":{"tiers":{"normal":["base"]},"fallbacks":{},"policy":{"default_tier":"normal"}}
    }).to_string()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .env("HOME", tmp.path())
        .args([
            "model",
            "add",
            "chat",
            "--host",
            "worker",
            "--backend",
            "llama_swap",
            "--memory-gb",
            "4",
            "--model-id",
            "chat",
            "--model-file",
            "/worker/chat.gguf",
            "--cluster",
        ])
        .arg(&path)
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let doc: Value = serde_yaml_ng::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(
        doc["models"]["chat"]["placements"][0]["model_file"],
        "/worker/chat.gguf"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_only_install_forwards_approval_and_reports_incomplete_placement() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let ssh = tmp.path().join("ssh");
    std::fs::write(
        &ssh,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/ssh-args\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = tmp.path().join("cluster.yaml");
    let cluster = json!({
        "version":2,"name":"legacy",
        "hosts":{"worker":{"os":"linux","memory_gb":32,"backend":{
            "ollama":{"gateway_url":"http://10.0.0.15:11434/v1"}
        }}},
        "models":{"base":{"memory_gb":2,"placements":[
            {"host":"worker","backend":"ollama","model_id":"base:latest"}
        ]}},
        "routing":{"tiers":{"normal":["base"]},"fallbacks":{},"policy":{"default_tier":"normal"}}
    })
    .to_string();
    std::fs::write(&path, &cluster).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .env("HOME", tmp.path())
        .env("PATH", tmp.path())
        .args([
            "model",
            "get",
            "qwen3:4b",
            "--host",
            "worker",
            "--offline",
            "--yes",
            "--no-verify",
            "--cluster",
        ])
        .arg(&path)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Coordinator unchanged"));
    let args = std::fs::read_to_string(tmp.path().join("ssh-args")).unwrap();
    for flag in ["--offline", "--yes", "--no-verify"] {
        assert!(args.contains(flag));
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), cluster);
}

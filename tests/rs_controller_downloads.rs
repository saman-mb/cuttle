//! Controller-backed download jobs (#78 follow-on from the TUI download-resume
//! fix): downloads must survive TUI exit, so the controller owns the job and the
//! TUI polls it. These tests cover the job store and the HTTP surface.

use axum::http::StatusCode;
use cuttle::controller::downloads::DownloadStore;
use cuttle::controller::server::{make_router, make_router_with_store};
use cuttle::controller::runtime::Controller;
use cuttle::tui::browser::{BrowserOutcome, DownloadProgress, InstallPlan};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

fn stub_plan() -> InstallPlan {
    let hub = cuttle::model_get::InstallPlan {
        model_name: "stub-model".into(),
        model_id: "stub/repo".into(),
        format: cuttle::model_get::ModelFormat::Gguf,
        quant: None,
        target_host: "studio".into(),
        target_host_is_local: true,
        engine: cuttle::model_get::TargetEngine::LlamaCpp,
        backend_key: "llama_cpp".into(),
        download_bytes: 100,
        estimated_memory_gb: 1.0,
        context: 4096,
        available_disk_bytes: None,
        host_memory_gb: None,
        host_ceiling_gb: None,
        missing_engine: None,
        existing_engine_path: None,
        dest_path: std::path::PathBuf::from("/tmp/stub.gguf"),
        files: vec![],
        source: cuttle::model_get::ModelSource::HuggingFace {
            repo_id: "stub/repo".into(),
            revision: "main".into(),
            files: vec![],
            primary_file: "model.gguf".into(),
        },
        tier: None,
        parameters_raw: None,
        is_embedding: false,
        warnings: vec![],
    };
    InstallPlan {
        model_alias: "stub-model".into(),
        model_id: "stub/repo".into(),
        target_host: "studio".into(),
        engine: "llama_cpp".into(),
        quant: "Q4_K_M".into(),
        format: "gguf".into(),
        dest_path: None,
        download_bytes: 100,
        disk_free_bytes: None,
        estimated_memory_gb: 1.0,
        context: 4096,
        tiers: vec![],
        missing_engine: false,
        bandwidth_refused: false,
        cluster_path: None,
        controller_port: 8099,
        router_port: 8090,
        gateway_key: None,
        hub_plan: hub,
        hub_config: Some(cuttle::model_get::HubConfig {
            offline: true,
            ..Default::default()
        }),
    }
}

fn stub_outcome() -> BrowserOutcome {
    BrowserOutcome {
        stages: Default::default(),
        ok: true,
        model_alias: "stub-model".into(),
        target_host: "studio".into(),
        engine: "llama_cpp".into(),
        message: "Placed, loaded, and verified stub-model".into(),
        litellm_pending: false,
        litellm_restart_failed: false,
        verified: true,
        sample_reply: Some("ok".into()),
        measured_tps: None,
        backup_path: None,
    }
}

async fn spawn_app(store: Arc<DownloadStore>) -> u16 {
    let ctl = Arc::new(Controller::new(json!({
        "models": {},
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 50},
    })));
    let app = make_router_with_store(ctl, None, store, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
    });
    port
}

async fn spawn_default_app() -> u16 {
    let ctl = Arc::new(Controller::new(json!({
        "models": {},
        "idle_minutes": 15,
        "headroom_gb": 8,
        "wait_ms": {"normal": 50},
    })));
    let app = make_router(ctl, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
    });
    port
}

#[tokio::test]
async fn downloads_list_starts_empty_and_unknown_id_404s() {
    let port = spawn_default_app().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let resp = client
        .get(format!("http://127.0.0.1:{port}/downloads"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["jobs"].as_array().unwrap().len(), 0);
    assert!(body["active"].is_null());

    let resp = client
        .get(format!("http://127.0.0.1:{port}/downloads/does-not-exist"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn download_post_rejects_malformed_body() {
    let port = spawn_default_app().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let resp = client
        .post(format!("http://127.0.0.1:{port}/downloads"))
        .header("content-type", "application/json")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn download_job_runs_to_completion_with_progress() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = calls.clone();
    let store = DownloadStore::new(Arc::new(move |_plan, tx| {
        let calls = calls2.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(DownloadProgress {
                downloaded_bytes: 40,
                total_bytes: 100,
                bytes_per_sec: 10.0,
                status: "Downloading model.gguf test".into(),
                phase_step: 0,
            });
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok(stub_outcome())
        })
    }));
    let port = spawn_app(store).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let resp = client
        .post(format!("http://127.0.0.1:{port}/downloads"))
        .json(&stub_plan())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let job_id = body["job_id"].as_str().unwrap().to_string();

    // While running: a second submit is refused with 409.
    let resp = client
        .post(format!("http://127.0.0.1:{port}/downloads"))
        .json(&stub_plan())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // Eventually reaches done with the outcome attached.
    let mut done: Option<Value> = None;
    for _ in 0..40 {
        let resp = client
            .get(format!("http://127.0.0.1:{port}/downloads/{job_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let job: Value = resp.json().await.unwrap();
        if job["status"] == "done" {
            done = Some(job);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let job = done.expect("job never reached done");
    assert_eq!(job["outcome"]["model_alias"], "stub-model");
    assert_eq!(job["outcome"]["verified"], true);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // List shows the finished job and no active job.
    let resp = client
        .get(format!("http://127.0.0.1:{port}/downloads"))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["jobs"].as_array().unwrap().len(), 1);
    assert!(body["active"].is_null());
}

#[tokio::test]
async fn failed_download_reports_error() {
    let store = DownloadStore::new(Arc::new(move |_plan, _tx| {
        Box::pin(async { Err(anyhow::anyhow!("engine missing: install llama.cpp")) })
    }));
    let port = spawn_app(store).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let resp = client
        .post(format!("http://127.0.0.1:{port}/downloads"))
        .json(&stub_plan())
        .send()
        .await
        .unwrap();
    let job_id: String = resp.json::<Value>().await.unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut failed: Option<Value> = None;
    for _ in 0..40 {
        let job: Value = client
            .get(format!("http://127.0.0.1:{port}/downloads/{job_id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if job["status"] == "failed" {
            failed = Some(job);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let job = failed.expect("job never reached failed");
    assert!(
        job["error"].as_str().unwrap().contains("engine missing"),
        "unexpected error: {job}"
    );
}
#[tokio::test]
async fn failed_probe_preserves_placement_details_and_marks_job_failed() {
    use cuttle::model_get::install::Stage;
    let store = DownloadStore::new(Arc::new(|_, _| Box::pin(async {
        let mut outcome = stub_outcome();
        outcome.ok = false;
        outcome.verified = false;
        outcome.stages.placement = Stage::Passed;
        outcome.stages.verification = Stage::Failed;
        outcome.message = "invalid inference response".into();
        Ok(outcome)
    })));
    let id = store.submit(stub_plan()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let job = store.get_json(&id).unwrap();
            if job["status"] != "running" {
                assert_eq!(job["status"], "failed");
                assert_eq!(job["outcome"]["stages"]["placement"], "passed");
                assert_eq!(job["outcome"]["stages"]["verification"], "failed");
                assert_eq!(job["error"], "invalid inference response");
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
}

use axum::{routing::post, Json, Router};
use cuttle::apply::apply_rendered_cluster;
use cuttle::cluster_edit::add_model;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn site_with_ports(dir: &Path, router: u16, controller: u16, litellm: u16) -> PathBuf {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/ollama-only/cluster.yaml");
    let text = std::fs::read_to_string(src).unwrap();
    let text = text.replacen(
        "gateway:\n  port: 4000\n",
        &format!(
            "gateway:\n  port: {router}\n  controller_port: {controller}\n  litellm_port: {litellm}\n"
        ),
        1,
    );
    let path = dir.join("cluster.yaml");
    std::fs::write(&path, text).unwrap();
    path
}

async fn reload_server(label: &'static str, hits: Arc<Mutex<Vec<String>>>) -> u16 {
    let app = Router::new().route(
        "/reload",
        post(move || {
            let hits = hits.clone();
            let label = label.to_string();
            async move {
                hits.lock().unwrap().push(label);
                Json(json!({ "ok": true }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    port
}

async fn wait_until_reload_answers(port: u16) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://127.0.0.1:{port}/reload");
    for _ in 0..50 {
        if client
            .post(&url)
            .timeout(Duration::from_millis(200))
            .send()
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("reload server on {port} did not accept a connection");
}

#[tokio::test]
async fn apply_reports_litellm_changed_when_model_list_grows() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let router_port = reload_server("router", hits.clone()).await;
    let controller_port = reload_server("controller", hits.clone()).await;
    wait_until_reload_answers(router_port).await;
    wait_until_reload_answers(controller_port).await;
    hits.lock().unwrap().clear();

    let dir = TempDir::new().unwrap();
    let path = site_with_ports(dir.path(), router_port, controller_port, free_port());

    let first = apply_rendered_cluster(&path).await.unwrap();
    assert!(
        first.litellm_changed,
        "the first render creates litellm.yaml, so the model list is new"
    );
    assert!(first.controller_reloaded);
    assert!(first.router_reloaded);
    assert!(!first.litellm_restarted);
    assert!(!first.litellm_restart_failed);

    let second = apply_rendered_cluster(&path).await.unwrap();
    assert!(
        !second.litellm_changed,
        "rendering the same cluster again must leave litellm.yaml unchanged"
    );
    assert!(second.controller_reloaded);
    assert!(second.router_reloaded);
    assert!(!second.litellm_restart_failed);

    add_model(
        &path,
        "extra-apply",
        "primary",
        "ollama",
        "extra-apply:latest",
        Some(1.0),
        None,
        None,
        false,
    )
    .unwrap();

    let third = apply_rendered_cluster(&path).await.unwrap();
    assert!(
        third.litellm_changed,
        "an extra model must change the rendered litellm model_list"
    );
    assert!(third.controller_reloaded);
    assert!(third.router_reloaded);
    assert!(!third.litellm_restarted);
    assert!(!third.litellm_restart_failed);

    let rendered = std::fs::read_to_string(dir.path().join("rendered/litellm.yaml")).unwrap();
    assert!(
        rendered.contains("extra-apply"),
        "rendered model_list must name the new model:\n{rendered}"
    );
    let recorded = hits.lock().unwrap().clone();
    assert!(
        recorded.iter().filter(|h| *h == "controller").count() >= 3,
        "controller /reload should run on every apply: {recorded:?}"
    );
    assert!(
        recorded.iter().filter(|h| *h == "router").count() >= 3,
        "router /reload should run on every apply: {recorded:?}"
    );
}

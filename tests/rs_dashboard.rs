use axum::{http::StatusCode, routing::get, Json, Router};
use cuttle::dashboard::{
    create_app, dump_config, parse_and_validate, read_config, structure_changed, write_config,
    DashboardService,
};
use serde_json::{json, Value};
use serde_yaml_ng::Value as YamlValue;
use std::path::PathBuf;
use tempfile::TempDir;
use tokio::net::TcpListener;

fn example_single_mac() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("single-mac")
        .join("cluster.yaml")
}

const LLAMA_SITE: &str = r#"version: 1
name: fw
hosts:
  fw:
    os: linux
    memory_gb: 32
    backend:
      llama_swap:
        gateway_url: http://host.docker.internal:8080/v1
        control_url: http://host.docker.internal:8080
        launcher: llama-server
models:
  old:
    memory_gb: 1
    placements:
      - host: fw
        backend: llama_swap
        model_id: old
        model_file: /models/old.gguf
routing:
  tiers:
    normal: [old]
"#;

#[test]
fn config_read_validate_backup_and_structure_changed() {
    let cfg = read_config(example_single_mac()).unwrap();
    assert_eq!(cfg.data.get("version").and_then(|v| v.as_i64()), Some(2));

    let err = parse_and_validate(example_single_mac(), "version: [unclosed").unwrap_err();
    assert!(err.0[0].contains("YAML parse error"));

    let mut bad = cfg.data.clone();
    bad.as_mapping_mut()
        .unwrap()
        .get_mut(YamlValue::from("routing"))
        .unwrap()
        .as_mapping_mut()
        .unwrap()
        .get_mut(YamlValue::from("tiers"))
        .unwrap()
        .as_mapping_mut()
        .unwrap()
        .insert(
            YamlValue::from("normal"),
            YamlValue::Sequence(vec![YamlValue::from("does-not-exist")]),
        );
    let err2 = parse_and_validate(example_single_mac(), &dump_config(&bad).unwrap()).unwrap_err();
    assert!(err2.0.iter().any(|s| s.contains("unknown model")));

    let dir = TempDir::new().unwrap();
    let target = dir.path().join("site.yaml");
    std::fs::copy(example_single_mac(), &target).unwrap();
    let backup = write_config(&target, &(cfg.yaml.clone() + "\n# edited\n"))
        .unwrap()
        .unwrap();
    assert!(backup.exists());
    assert!(std::fs::read_to_string(&target)
        .unwrap()
        .contains("# edited"));

    let old = read_config(example_single_mac()).unwrap().data;
    let mut tier_only = old.clone();
    tier_only
        .as_mapping_mut()
        .unwrap()
        .get_mut(YamlValue::from("routing"))
        .unwrap()
        .as_mapping_mut()
        .unwrap()
        .get_mut(YamlValue::from("tiers"))
        .unwrap()
        .as_mapping_mut()
        .unwrap()
        .insert(YamlValue::from("normal"), YamlValue::Sequence(vec![]));
    assert!(!structure_changed(&old, &tier_only));

    let mut model_added = old.clone();
    model_added
        .as_mapping_mut()
        .unwrap()
        .get_mut(YamlValue::from("models"))
        .unwrap()
        .as_mapping_mut()
        .unwrap()
        .insert(
            YamlValue::from("extra"),
            serde_yaml_ng::from_str("memory_gb: 1\ncloud: true\ncloud_params:\n  model: x\n  api_base: http://x\n").unwrap(),
        );
    assert!(structure_changed(&old, &model_added));
}

#[tokio::test]
async fn dashboard_save_model_local_cloud_and_available_models() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("site.yaml");
    std::fs::copy(example_single_mac(), &target).unwrap();
    let dash = DashboardService::new("http://127.0.0.1:1", "http://127.0.0.1:1", "http://127.0.0.1:1", Some(target.clone()));

    let res = dash
        .save_model(&json!({
            "name": "new-local",
            "cloud": false,
            "host": "studio",
            "backend": "omlx",
            "model_id": "New-4bit",
            "memory_gb": 12,
            "tiers": ["normal"],
        }))
        .await
        .unwrap();
    assert_eq!(res["ok"], true);
    let read = read_config(&target).unwrap();
    assert_eq!(
        read.data["models"]["new-local"]["placements"][0]["model_id"]
            .as_str(),
        Some("New-4bit")
    );

    let res_cloud = dash
        .save_model(&json!({
            "name": "new-cloud",
            "cloud": true,
            "model": "gpt-x",
            "api_base": "https://example.invalid/v1",
            "api_key_env": "X_KEY",
            "tiers": ["heavy"],
        }))
        .await
        .unwrap();
    assert_eq!(res_cloud["ok"], true);

    assert!(dash
        .save_model(&json!({
            "name": "glm-4.7-flash",
            "cloud": true,
            "model": "x",
            "api_base": "https://x/v1",
        }))
        .await
        .is_err());

    // llama_swap requires model_file
    let fw_path = dir.path().join("fw.yaml");
    std::fs::write(&fw_path, LLAMA_SITE).unwrap();
    let fw_dash = DashboardService::new("http://127.0.0.1:1", "http://127.0.0.1:1", "http://127.0.0.1:1", Some(fw_path));
    let err = fw_dash
        .save_model(&json!({
            "name": "muse",
            "cloud": false,
            "host": "fw",
            "backend": "llama_swap",
            "model_id": "muse",
            "memory_gb": 17,
        }))
        .await
        .unwrap_err();
    assert!(err.0[0].contains("model_file"));
    assert!(fw_dash
        .save_model(&json!({
            "name": "muse",
            "cloud": false,
            "host": "fw",
            "backend": "llama_swap",
            "model_id": "muse",
            "model_file": "/models/muse.gguf",
            "memory_gb": 17,
        }))
        .await
        .is_ok());

    // available_models excludes known
    let mock_omlx = Router::new().route(
        "/admin/api/models",
        get(|| async {
            (
                StatusCode::OK,
                Json(json!({
                    "models": [
                        {"id": "GLM-4.7-Flash-4bit", "loaded": true, "actual_size": 17 * 1024u64.pow(3)},
                        {"id": "brand-new", "loaded": false, "actual_size": 0},
                    ]
                })),
            )
        }),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let omlx_url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(l, mock_omlx).await;
    });

    let av_site = dir.path().join("av.yaml");
    std::fs::write(
        &av_site,
        format!(
            r#"version: 2
hosts:
  studio:
    os: macos
    memory_gb: 64
    backend:
      omlx:
        gateway_url: {omlx_url}/v1
        control_url: {omlx_url}
models:
  glm:
    memory_gb: 16
    placements:
      - host: studio
        backend: omlx
        model_id: GLM-4.7-Flash-4bit
routing:
  tiers:
    normal: [glm]
"#
        ),
    )
    .unwrap();
    let av_dash = DashboardService::new("http://127.0.0.1:1", "http://127.0.0.1:1", "http://127.0.0.1:1", Some(av_site));
    let avail = av_dash.available_models().await.unwrap();
    let ids: Vec<&str> = avail["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["model_id"].as_str())
        .collect();
    assert!(!ids.contains(&"GLM-4.7-Flash-4bit"));
    assert!(ids.contains(&"brand-new"));
}

#[tokio::test]
async fn dashboard_http_routes_serve_embedded_assets_and_validate() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("site.yaml");
    std::fs::copy(example_single_mac(), &target).unwrap();

    let (app, _) = create_app(
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
        Some(target.clone()),
    );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    let idx = c.get(format!("http://127.0.0.1:{port}/")).send().await.unwrap();
    assert_eq!(idx.status(), reqwest::StatusCode::OK);
    assert!(idx.text().await.unwrap().contains("<title>cuttle</title>"));

    let js = c
        .get(format!("http://127.0.0.1:{port}/static/dashboard.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(js.status(), reqwest::StatusCode::OK);
    assert!(js
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("javascript"));

    let yaml_text = std::fs::read_to_string(&target).unwrap();
    let v_ok: Value = c
        .post(format!("http://127.0.0.1:{port}/api/config/validate"))
        .json(&json!({ "yaml": yaml_text }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v_ok["ok"], true);
}

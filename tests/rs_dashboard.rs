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
            "host": "node-a",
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
        })).await;
    assert!(res_cloud.is_err());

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
    let url = format!("http://127.0.0.1:{port}/api/config");
    let loaded: Value = c.get(&url).send().await.unwrap().json().await.unwrap();
    assert!(loaded["revision"].as_str().is_some());
    let updated = format!("# concurrent edit\n{yaml_text}");
    std::fs::write(&target, &updated).unwrap();
    for (suffix, mut payload) in [
        ("", json!({"yaml": yaml_text})),
        ("/policy", json!({"policy": {"idle_minutes": 60}})),
    ] {
        payload["revision"] = loaded["revision"].clone();
        let res = c.post(format!("{url}{suffix}")).json(&payload).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), updated);
    }
}

#[test]
fn structured_edit_preserves_unrelated_yaml() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cluster.yaml");
    let original = LLAMA_SITE.replace("name: fw", "# site\nname:   'fw'  # keep")
        .replace("  tiers:", "  # unchanged\n  tiers:");
    std::fs::write(&path, &original).unwrap();
    cuttle::cluster_edit::update_yaml(&path, "adjust policy", |raw| {
        raw["routing"]["policy"]["idle_minutes"] = 20.into();
        Ok(())
    }).unwrap();
    let result = std::fs::read_to_string(&path).unwrap();
    assert!(result.starts_with(&original), "{result}");
}

#[test]
fn unwriteable_backup_aborts_in_place_save() {
    // Keep the process-global backup override confined to this test.
    const CHILD: &str = "TEST_CUTTLE_BACKUP_FAILURE";
    if std::env::var_os(CHILD).is_none() {
        let tmp = TempDir::new().unwrap();
        let blocked = tmp.path().join("file");
        std::fs::write(&blocked, "occupied").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "unwriteable_backup_aborts_in_place_save"])
            .env(CHILD, "1")
            .env("CUTTLE_BACKUP_DIR", blocked)
            .status().unwrap();
        assert!(status.success());
        return;
    }
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, LLAMA_SITE).unwrap();
    let err = write_config(&path, &format!("{LLAMA_SITE}# edit\n")).unwrap_err();
    assert!(err.to_string().contains("cannot back up"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), LLAMA_SITE);
}

#[tokio::test]
async fn failed_render_keeps_dashboard_source_and_projections() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, LLAMA_SITE).unwrap();
    let out = dir.path().join("rendered");
    std::fs::create_dir_all(out.join("controller.json")).unwrap();
    std::fs::write(out.join("litellm.yaml"), "last good").unwrap();
    let dash = DashboardService::new("", "", "", Some(path.clone()));
    let base = cuttle::cluster_edit::revision(LLAMA_SITE);
    let draft = LLAMA_SITE.replace("name: fw", "name: next");
    let err = dash.save_config(&draft, &base).await.unwrap_err();
    assert!(err.to_string().contains("controller.json"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), LLAMA_SITE);
    assert_eq!(std::fs::read_to_string(out.join("litellm.yaml")).unwrap(), "last good");
}

#[tokio::test]
async fn dashboard_rotation_uses_prior_router_key_and_preserves_mounted_file() {
    use axum::{http::HeaderMap, routing::post};
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("cluster.yaml");
    let base = LLAMA_SITE.replace("routing:", "routing:\n  api_key: before");
    std::fs::write(&path, &base).unwrap();
    let mounted = temp.path().join("mounted.yaml");
    std::fs::hard_link(&path, &mounted).unwrap();
    let app = Router::new()
        .route("/router/reload", post(|headers: HeaderMap| async move {
            if headers.get("x-api-key").is_some_and(|v| v == "before")
                && !headers.contains_key("authorization") {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        }))
        .route("/controller/reload", post(|headers: HeaderMap| async move {
            if headers.contains_key("x-api-key") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::FORBIDDEN
            }
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dash = DashboardService::new(
        format!("{origin}/controller"), "", format!("{origin}/router"), Some(path.clone()),
    );
    let new = base.replace("before", "after");
    let result = dash.save_config(&new, &cuttle::cluster_edit::revision(&base)).await.unwrap();
    assert_eq!(result["reloads"]["router"]["status"], 200);
    assert_eq!(result["reloads"]["controller"]["status"], 403);
    assert_eq!(std::fs::read_to_string(mounted).unwrap(), new);
    assert_eq!(std::fs::read_to_string(result["backup"].as_str().unwrap()).unwrap(), base);
}

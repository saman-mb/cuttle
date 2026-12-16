use axum::{http::StatusCode, routing::get, Router};
use cuttle::doctor::{format_report, format_rows_json, run_doctor, DoctorRow};
use cuttle::engines::{
    install_llama_cpp_from_release, pick_asset, EngineFetchError, Release, ReleaseAsset,
};
use cuttle::harness::{install_pi, pi_config, uninstall_pi};
use cuttle::probe::{detect_backends, starter_site, ProbeInfo, ProbedModel};
use cuttle::schema::{load_and_validate, validate_site, Site};
use cuttle::skills::{install_skills, skill_names, write_prompt, INSTALL_PROMPT};
use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use tar::{Builder, Header};
use tempfile::TempDir;
use tokio::net::TcpListener;

fn starter_valid(info: &ProbeInfo) -> (Value, Vec<String>) {
    let raw = starter_site(info, false);
    let yaml_val: serde_yaml_ng::Value = serde_json::from_value(raw.clone()).unwrap();
    let site = Site::from_value("site.yaml", yaml_val).unwrap();
    (raw, validate_site(&site))
}

#[test]
fn probe_starter_site_variants_always_validate() {
    let empty = ProbeInfo {
        os: "linux".into(),
        chip: "x".into(),
        memory_gb: 32.0,
        backends: vec![],
        models: HashMap::new(),
    };
    let (site, errs) = starter_valid(&empty);
    assert!(errs.is_empty(), "{errs:?}");
    assert!(site["models"].get("replace-me").is_some());

    let mut ollama_models = HashMap::new();
    ollama_models.insert(
        "ollama".into(),
        vec![ProbedModel {
            id: "llama3.2:latest".into(),
            size_gb: Some(2.0),
        }],
    );
    let (site2, errs2) = starter_valid(&ProbeInfo {
        os: "linux".into(),
        chip: "x".into(),
        memory_gb: 32.0,
        backends: vec![("ollama".into(), "http://localhost:11434".into())],
        models: ollama_models,
    });
    assert!(errs2.is_empty(), "{errs2:?}");
    assert_eq!(
        site2["models"]["llama3.2:latest"]["placements"][0]["backend"],
        "ollama"
    );

    let mut ls_models = HashMap::new();
    ls_models.insert(
        "llama_swap".into(),
        vec![ProbedModel {
            id: "muse".into(),
            size_gb: Some(17.0),
        }],
    );
    let (site3, errs3) = starter_valid(&ProbeInfo {
        os: "linux".into(),
        chip: "x".into(),
        memory_gb: 64.0,
        backends: vec![("llama_swap".into(), "http://localhost:8080".into())],
        models: ls_models,
    });
    assert!(errs3.is_empty(), "{errs3:?}");
    assert!(site3["models"]["muse"]["placements"][0]["model_file"]
        .as_str()
        .unwrap()
        .ends_with("muse.gguf"));

    // docker=true vs docker=false
    let mut omlx_models = HashMap::new();
    omlx_models.insert(
        "omlx".into(),
        vec![ProbedModel {
            id: "m".into(),
            size_gb: Some(2.0),
        }],
    );
    let omlx_info = ProbeInfo {
        os: "darwin".into(),
        chip: "m".into(),
        memory_gb: 64.0,
        backends: vec![("omlx".into(), "http://127.0.0.1:8000".into())],
        models: omlx_models,
    };
    let docker_site = starter_site(&omlx_info, true);
    assert_eq!(
        docker_site["hosts"]["primary"]["backend"]["omlx"]["control_url"],
        "http://host.docker.internal:8000"
    );
    let native_site = starter_site(&omlx_info, false);
    assert_eq!(
        native_site["hosts"]["primary"]["backend"]["omlx"]["control_url"],
        "http://127.0.0.1:8000"
    );

    // Tier sorting by memory_gb
    let mut gen_models = HashMap::new();
    gen_models.insert(
        "generic".into(),
        vec![
            ProbedModel { id: "small".into(), size_gb: Some(2.0) },
            ProbedModel { id: "mid".into(), size_gb: Some(10.0) },
            ProbedModel { id: "big".into(), size_gb: Some(40.0) },
        ],
    );
    let (tiered, errs4) = starter_valid(&ProbeInfo {
        os: "linux".into(),
        chip: "x".into(),
        memory_gb: 64.0,
        backends: vec![("generic".into(), "http://localhost:8000".into())],
        models: gen_models,
    });
    assert!(errs4.is_empty(), "{errs4:?}");
    assert_eq!(tiered["routing"]["tiers"]["trivial"], json!(["small"]));
    assert_eq!(tiered["routing"]["tiers"]["heavy"], json!(["big"]));
}

#[tokio::test]
async fn detect_backends_prefers_omlx_over_vllm_on_same_port() {
    let app = Router::new()
        .route("/admin/api/models", get(|| async { (StatusCode::OK, "{}") }))
        .route("/v1/models", get(|| async { (StatusCode::OK, "{}") }));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let found = detect_backends(Some(&[
        ("omlx", &base, "/admin/api/models"),
        ("vllm", &base, "/v1/models"),
    ]))
    .await;
    assert_eq!(found, vec![("omlx".into(), base)]);
}

#[tokio::test]
async fn doctor_treats_supervised_down_as_ok() {
    let dir = TempDir::new().unwrap();
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(
        &cluster,
        r#"
version: 2
gateway:
  port: 1
hosts:
  studio:
    os: macos
    memory_gb: 256
    backend:
      llama_cpp:
        kind: supervised
        gateway_url: http://127.0.0.1:1/v1
        command: llama-server --model {model_id} --port {port}
        port: 1
models:
  m:
    memory_gb: 4
    placements: [{host: studio, backend: llama_cpp, model_id: m}]
routing:
  tiers: {normal: [m]}
"#,
    )
    .unwrap();
    let site = load_and_validate(&cluster).unwrap();
    let (rows, all_ok) = run_doctor(&site).await;
    assert!(!all_ok); // gateway :4000 is checked too
    let sup = rows.iter().find(|r| r.name == "studio/llama_cpp").unwrap();
    assert!(sup.ok);
    assert!(sup.detail.contains("supervised"));
}

fn row(name: &str, ok: bool, detail: &str) -> DoctorRow {
    DoctorRow {
        name: name.into(),
        ok,
        detail: detail.into(),
        fix: None,
        consequence: None,
    }
}

#[test]
fn doctor_json_schema_omits_absent_fields_and_keeps_present_ones() {
    // Issue #86: stable JSON schema — name/ok/detail always, fix/consequence
    // only when populated (serde skip-if-none).
    let plain = row("gateway :4000", false, "connection refused");
    let v: Value = serde_json::from_str(&format_rows_json(&[plain], false)).unwrap();
    assert_eq!(v["all_ok"], json!(false));
    assert_eq!(v["rows"].as_array().unwrap().len(), 1);
    let r = &v["rows"][0];
    assert_eq!(r["name"], json!("gateway :4000"));
    assert_eq!(r["ok"], json!(false));
    assert_eq!(r["detail"], json!("connection refused"));
    assert!(r.get("fix").is_none(), "{r}");
    assert!(r.get("consequence").is_none(), "{r}");

    let fixed = DoctorRow {
        fix: Some("`cuttle up` adopts it".into()),
        consequence: Some("the daemon cannot track it".into()),
        ..row("cuttle-router untracked", false, "pid 7 holds port 4000")
    };
    let v: Value = serde_json::from_str(&format_rows_json(&[fixed], false)).unwrap();
    assert_eq!(v["all_ok"], json!(false));
    let r = &v["rows"][0];
    assert_eq!(r["fix"], json!("`cuttle up` adopts it"));
    assert_eq!(r["consequence"], json!("the daemon cannot track it"));
    assert_eq!(r["detail"], json!("pid 7 holds port 4000"));
}

#[tokio::test]
async fn doctor_json_rows_carry_name_ok_detail_for_every_row() {
    let dir = TempDir::new().unwrap();
    let cluster = dir.path().join("cluster.yaml");
    std::fs::write(
        &cluster,
        r#"
version: 2
gateway:
  port: 1
hosts:
  studio:
    os: macos
    memory_gb: 256
    backend:
      llama_cpp:
        kind: supervised
        gateway_url: http://127.0.0.1:1/v1
        command: llama-server --model {model_id} --port {port}
        port: 1
models:
  m:
    memory_gb: 4
    placements: [{host: studio, backend: llama_cpp, model_id: m}]
routing:
  tiers: {normal: [m]}
"#,
    )
    .unwrap();
    let site = load_and_validate(&cluster).unwrap();
    let (rows, all_ok) = run_doctor(&site).await;
    let v: Value = serde_json::from_str(&format_rows_json(&rows, all_ok)).unwrap();
    assert_eq!(v["all_ok"], json!(all_ok));
    let arr = v["rows"].as_array().expect("rows array");
    assert_eq!(arr.len(), rows.len());
    assert!(arr.iter().any(|r| r["name"] == json!("studio/llama_cpp")));
    for r in arr {
        for field in ["name", "ok", "detail"] {
            assert!(r.get(field).is_some(), "missing {field} in {r}");
        }
        assert!(
            r.get("fix").is_none() || r["fix"].is_string(),
            "fix must be a string when present: {r}"
        );
    }
}

#[test]
fn doctor_text_rows_without_fix_render_byte_compatibly() {
    // Issue #86: text format unchanged where fix is absent — `OK/FAIL name detail`.
    let text = format_report(&[
        row("gateway :4000", true, "HTTP 200 (12 bytes)"),
        row("studio/llama_cpp", true, "supervised, starts on demand"),
    ]);
    assert_eq!(
        text,
        "OK   gateway :4000      HTTP 200 (12 bytes)\n\
         OK   studio/llama_cpp   supervised, starts on demand\n"
    );
}

#[test]
fn doctor_text_row_with_fix_appends_fix_line_only_when_present() {
    let text = format_report(&[DoctorRow {
        fix: Some("`cuttle up` adopts it".into()),
        ..row("cuttle-router untracked", false, "pid 7 holds port 4000")
    }]);
    assert_eq!(
        text,
        "FAIL cuttle-router untracked   pid 7 holds port 4000\n  fix: `cuttle up` adopts it\n"
    );
}

#[test]
fn engine_asset_selection_and_tar_extraction() {
    let assets = vec![
        ReleaseAsset { name: "llama-b13024-bin-macos-arm64.tar.gz".into(), browser_download_url: "u1".into() },
        ReleaseAsset { name: "llama-b13024-bin-ubuntu-cuda-12.8-x64.tar.gz".into(), browser_download_url: "u2".into() },
        ReleaseAsset { name: "llama-b13024-bin-ubuntu-x64.tar.gz".into(), browser_download_url: "u3".into() },
    ];
    assert_eq!(
        pick_asset(&assets, "darwin", "arm64").unwrap().name,
        "llama-b13024-bin-macos-arm64.tar.gz"
    );
    assert_eq!(
        pick_asset(&assets, "linux", "x86_64").unwrap().name,
        "llama-b13024-bin-ubuntu-x64.tar.gz"
    );
    assert!(pick_asset(&[assets[0].clone()], "windows", "x86_64").is_err());

    // Build fake .tar.gz with llama-server + README.md
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);
        for (path, data) in [
            ("build/bin/llama-server", b"#!/bin/sh\n# fake\n".as_slice()),
            ("build/bin/libggml.dylib", b"linked".as_slice()),
            ("build/bin/libllama.so.0", b"linux".as_slice()),
            ("build/bin/README.md", b"docs".as_slice()),
        ] {
            let mut h = Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, path, data).unwrap();
        }
        tar.finish().unwrap();
    }
    let blob = enc.finish().unwrap();

    let dir = TempDir::new().unwrap();
    let release = Release { assets: assets.clone() };
    let path = install_llama_cpp_from_release(
        &release,
        "darwin",
        "arm64",
        Some(dir.path()),
        |_| Ok(blob),
    )
    .unwrap();
    assert!(path.exists());
    assert_eq!(path.file_name().unwrap(), "llama-server");
    assert!(!dir.path().join("README.md").exists());
    assert_eq!(std::fs::read(dir.path().join("libggml.dylib")).unwrap(), b"linked");
    assert_eq!(std::fs::read(dir.path().join("libllama.so.0")).unwrap(), b"linux");

    let err = install_llama_cpp_from_release(&release, "darwin", "arm64", Some(dir.path()), |_| {
        Err(EngineFetchError("network down".into()))
    })
    .unwrap_err();
    assert!(err.0.contains("network down"));
}

#[test]
fn pi_harness_install_dry_run_and_uninstall() {
    let cluster = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("single-mac")
        .join("cluster.yaml");
    let site = load_and_validate(cluster).unwrap();

    let cfg = pi_config(&site);
    assert!(cfg.get("router_url").is_some());
    assert!(cfg.get("tiers").is_none());

    let dry = TempDir::new().unwrap();
    let res_dry = install_pi(&site, Some(dry.path()), true, true).unwrap();
    assert!(res_dry.dry_run);
    assert!(!dry.path().join("cuttle-router.json").exists());

    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("models.json"),
        serde_json::to_string(&json!({"providers": {"other": {"models": []}}})).unwrap(),
    )
    .unwrap();
    let res = install_pi(&site, Some(dir.path()), true, false).unwrap();
    assert_eq!(res.virtual_model, "cuttle/auto");
    assert!(dir.path().join("cuttle-router.json").exists());
    assert!(dir.path().join("extensions/cuttle-router.ts").exists());

    let models: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("models.json")).unwrap())
            .unwrap();
    assert!(models["providers"].get("other").is_some());
    assert!(models["providers"].get("llama.cpp").is_some());

    let settings: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["defaultProvider"], "cuttle");
    assert_eq!(settings["defaultModel"], "auto");

    let un = uninstall_pi(Some(dir.path())).unwrap();
    assert!(!un.actions.is_empty());
    assert!(!dir.path().join("cuttle-router.json").exists());
}

#[test]
fn skills_ship_install_and_prompt() {
    let names = skill_names();
    assert_eq!(
        names,
        vec![
            "cuttle-admin",
            "cuttle-benchmark",
            "cuttle-dream",
            "cuttle-setup",
            "cuttle-swarm",
            "cuttle-troubleshoot"
        ]
    );
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("skills");
    let installed = install_skills(dest.to_str().unwrap()).unwrap();
    assert_eq!(installed, names);
    for n in &names {
        assert!(dest.join(n).join("SKILL.md").exists());
    }
    assert!(INSTALL_PROMPT.contains("cuttle status"));
    assert!(INSTALL_PROMPT.contains("x-served-model"));
    let p = write_prompt(dir.path().join("prompt.md")).unwrap();
    assert!(std::fs::read_to_string(p).unwrap().contains("cuttle"));
}


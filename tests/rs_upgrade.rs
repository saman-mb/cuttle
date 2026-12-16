//! `cuttle upgrade` against a local release server: checksums, the atomic
//! swap, backups, pinning, `--check`, and the cargo-install refusal.

use axum::{extract::State, http::Uri, response::IntoResponse, routing::get, Router};
use cuttle::upgrade::{
    asset_name, compare_versions, parse_sums, target_triple, Options, Report, Settings,
};
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::net::TcpListener;

struct Mock {
    base: String,
    tag: String,
    tarballs: HashMap<String, Vec<u8>>,
    sums: String,
    requests: Mutex<Vec<String>>,
}

fn release_json(m: &Mock) -> serde_json::Value {
    let mut assets: Vec<serde_json::Value> = m
        .tarballs
        .keys()
        .map(|name| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("{}/assets/{name}", m.base),
            })
        })
        .collect();
    assets.push(serde_json::json!({
        "name": "SHA256SUMS",
        "browser_download_url": format!("{}/assets/SHA256SUMS", m.base),
    }));
    serde_json::json!({ "tag_name": m.tag, "assets": assets })
}

async fn latest(State(m): State<Arc<Mock>>, uri: Uri) -> impl IntoResponse {
    m.requests.lock().unwrap().push(uri.path().to_string());
    axum::Json(release_json(&m))
}

async fn tagged(
    State(m): State<Arc<Mock>>,
    uri: Uri,
    axum::extract::Path((_owner, _repo, tag)): axum::extract::Path<(String, String, String)>,
) -> impl IntoResponse {
    m.requests.lock().unwrap().push(uri.path().to_string());
    let mut rel = release_json(&m);
    rel["tag_name"] = serde_json::Value::String(format!("v{tag}"));
    axum::Json(rel)
}

async fn asset(
    State(m): State<Arc<Mock>>,
    uri: Uri,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> impl IntoResponse {
    m.requests.lock().unwrap().push(uri.path().to_string());
    if name == "SHA256SUMS" {
        return (axum::http::StatusCode::OK, m.sums.clone().into_bytes());
    }
    match m.tarballs.get(&name) {
        Some(bytes) => (axum::http::StatusCode::OK, bytes.clone()),
        None => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
    }
}

async fn start_mock(tag: &str, tarballs: HashMap<String, Vec<u8>>, sums: String) -> Arc<Mock> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock = Arc::new(Mock {
        base: format!("http://{addr}"),
        tag: tag.to_string(),
        tarballs,
        sums,
        requests: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route("/repos/{owner}/{repo}/releases/latest", get(latest))
        .route("/repos/{owner}/{repo}/releases/tags/{tag}", get(tagged))
        .route("/assets/{name}", get(asset))
        .with_state(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    mock
}

fn script(version: &str) -> String {
    format!("#!/bin/sh\necho \"cuttle {version}\"\n")
}

fn write_exe(dir: &Path, version: &str) -> PathBuf {
    let path = dir.join("cuttle");
    std::fs::write(&path, script(version)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn run_version(path: &Path) -> String {
    let out = Command::new(path).arg("--version").output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn tarball(name: &str, version: &str) -> Vec<u8> {
    let body = script(version);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut ar = tar::Builder::new(&mut enc);
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        ar.append_data(&mut header, name, body.as_bytes()).unwrap();
        ar.finish().unwrap();
    }
    enc.finish().unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn settings(mock: &Mock) -> Settings {
    Settings {
        repo: "saman-mb/cuttle".to_string(),
        api_base: mock.base.clone(),
    }
}

fn triple() -> &'static str {
    target_triple().expect("tests run on a supported release target")
}

/// One release: v0.6.0 with a tarball whose binary reports 0.6.0.
async fn release_0_6(mismatch: bool) -> (Arc<Mock>, String) {
    let name = asset_name("0.6.0", triple());
    let bytes = tarball("cuttle", "0.6.0");
    let hash = if mismatch {
        "0".repeat(64)
    } else {
        sha256(&bytes)
    };
    let sums = format!("{hash}  {name}\n");
    let mut map = HashMap::new();
    map.insert(name.clone(), bytes);
    (start_mock("v0.6.0", map, sums).await, name)
}

#[tokio::test]
async fn upgrade_replaces_the_binary_and_keeps_a_prev_backup() {
    let (mock, _name) = release_0_6(false).await;
    let tmp = TempDir::new().unwrap();
    let exe = write_exe(tmp.path(), "0.5.0");

    let report = cuttle::upgrade::run(&Options::default(), &exe, "0.5.0", &settings(&mock))
        .await
        .unwrap();

    match report {
        Report::Installed { from, to, backup } => {
            assert_eq!(from, "0.5.0");
            assert_eq!(to, "0.6.0");
            assert!(backup.exists());
        }
        other => panic!("expected Installed, got {other:?}"),
    }
    assert_eq!(run_version(&exe), "cuttle 0.6.0");
    let prev = tmp.path().join("cuttle.prev");
    assert_eq!(run_version(&prev), "cuttle 0.5.0");
}

#[tokio::test]
async fn checksum_mismatch_leaves_the_original_untouched() {
    let (mock, _name) = release_0_6(true).await;
    let tmp = TempDir::new().unwrap();
    let exe = write_exe(tmp.path(), "0.5.0");

    let err = cuttle::upgrade::run(&Options::default(), &exe, "0.5.0", &settings(&mock))
        .await
        .unwrap_err();

    assert!(
        format!("{err:#}").contains("checksum mismatch"),
        "unexpected error: {err:#}"
    );
    assert_eq!(run_version(&exe), "cuttle 0.5.0");
    assert!(!tmp.path().join("cuttle.prev").exists());
}

#[tokio::test]
async fn check_reports_newer_and_current_without_downloading() {
    let (mock, name) = release_0_6(false).await;
    let tmp = TempDir::new().unwrap();
    let exe = write_exe(tmp.path(), "0.5.0");

    let check = Options {
        check: true,
        ..Options::default()
    };
    match cuttle::upgrade::run(&check, &exe, "0.5.0", &settings(&mock))
        .await
        .unwrap()
    {
        Report::NewerAvailable { current, latest } => {
            assert_eq!(current, "0.5.0");
            assert_eq!(latest, "0.6.0");
        }
        other => panic!("expected NewerAvailable, got {other:?}"),
    }

    match cuttle::upgrade::run(&check, &exe, "0.6.0", &settings(&mock))
        .await
        .unwrap()
    {
        Report::UpToDate { current } => assert_eq!(current, "0.6.0"),
        other => panic!("expected UpToDate, got {other:?}"),
    }

    let requests = mock.requests.lock().unwrap().clone();
    assert!(
        !requests.iter().any(|p| p.contains(&name)),
        "--check downloaded the archive: {requests:?}"
    );
}

#[tokio::test]
async fn pinned_version_hits_the_tag_endpoint() {
    let (mock, _name) = release_0_6(false).await;
    let tmp = TempDir::new().unwrap();
    let exe = write_exe(tmp.path(), "0.5.0");
    let opts = Options {
        version: Some("0.6.0".to_string()),
        ..Options::default()
    };

    let report = cuttle::upgrade::run(&opts, &exe, "0.5.0", &settings(&mock))
        .await
        .unwrap();
    assert!(matches!(report, Report::Installed { .. }));
    assert_eq!(run_version(&exe), "cuttle 0.6.0");
    assert!(mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|p| p == "/repos/saman-mb/cuttle/releases/tags/v0.6.0"));
}

#[tokio::test]
async fn cargo_install_is_refused() {
    let (mock, _name) = release_0_6(false).await;
    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join(".cargo").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = write_exe(&bin, "0.4.1");

    let err = cuttle::upgrade::run(&Options::default(), &exe, "0.4.1", &settings(&mock))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("cargo install"),
        "unexpected error: {err:#}"
    );
    assert_eq!(run_version(&exe), "cuttle 0.4.1");
}

#[tokio::test]
async fn rollback_restores_the_previous_binary() {
    let tmp = TempDir::new().unwrap();
    let exe = write_exe(tmp.path(), "0.6.0");
    let prev = tmp.path().join("cuttle.prev");
    std::fs::write(&prev, script("0.5.0")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&prev, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let opts = Options {
        rollback: true,
        ..Options::default()
    };

    // No server is needed for a rollback.
    let unused = Settings {
        repo: "saman-mb/cuttle".to_string(),
        api_base: "http://127.0.0.1:1".to_string(),
    };
    let report = cuttle::upgrade::run(&opts, &exe, "0.6.0", &unused)
        .await
        .unwrap();
    match report {
        Report::RolledBack { version, .. } => assert_eq!(version, "0.5.0"),
        other => panic!("expected RolledBack, got {other:?}"),
    }
    assert_eq!(run_version(&exe), "cuttle 0.5.0");
    assert!(!prev.exists());
}

#[test]
fn versions_and_sums_parse() {
    assert!(compare_versions("0.6.0", "0.5.0").is_gt());
    assert_eq!(compare_versions("v0.5.0", "0.5.0"), std::cmp::Ordering::Equal);
    let sums = parse_sums("abc123  cuttle-0.6.0-x.tar.gz\n");
    assert_eq!(sums[0].0, "cuttle-0.6.0-x.tar.gz");
    assert_eq!(sums[0].1, "abc123");
}

#[cfg(unix)]
#[test]
fn installer_reuses_enrolled_worker_upgrade_without_repairing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(home.join(".cuttle/agent")).unwrap();
    std::fs::write(home.join(".cuttle/agent/node.json"), "{}").unwrap();
    for (name, command) in [("cuttle", r#"echo "$@""#), ("curl", "exit 12")] {
        let path = bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{command}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = std::process::Command::new("sh")
        .args(["scripts/install.sh", "--version", "v0.9.1"])
        .env("HOME", home)
        .env_remove("CUTTLE_CODE")
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "upgrade --version 0.9.1");
}

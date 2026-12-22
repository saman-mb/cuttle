//! Exercise the planner with two enrolled hosts and a live capacity fixture.
use axum::{
    extract::Path,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    fs,
    process::Command,
    sync::{Arc, Mutex},
};

fn row<'a>(plan: &'a Value, name: &str) -> &'a Value {
    plan["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["host"] == name)
        .unwrap()
}

fn run(args: &[&str], scenario: &'static str) -> (bool, Value, Vec<String>) {
    let home = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let capacity_read = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let read = Arc::clone(&capacity_read);
    let api = Router::new()
        .route(
            "/{host}/fingerprint",
            get(move |Path(host): Path<String>, h: HeaderMap| {
                seen.lock().unwrap().push(host.clone());
                async move {
                    if h.get("x-cuttle-token").and_then(|v| v.to_str().ok())
                        != Some(format!("private-{host}").as_str())
                    {
                        return Err(StatusCode::UNAUTHORIZED.into_response());
                    }
                    if host == "beta" && scenario == "offline" {
                        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
                    }
                    if host == "beta" && scenario == "redirect" {
                        return Err(axum::response::Redirect::temporary("/trap/fingerprint").into_response());
                    }
                    let version = match scenario {
                        "newer" => "999.0.0",
                        "current" => env!("CARGO_PKG_VERSION"),
                        s if s.starts_with("mixed-") && host == "alpha" => env!("CARGO_PKG_VERSION"),
                        "invalid" => "1.0.0-beta",
                        _ => "0.1.0",
                    };
                    let target = if host == "beta" && scenario == "platform" {
                        "unsupported-platform"
                    } else {
                        "x86_64-unknown-linux-gnu"
                    };
                    Ok(Json(
                        json!({"version":version,"target":(scenario != "legacy").then_some(target),"os":"linux","backends":{}}),
                    ))
                }
            }),
        )
        .route(
            "/capacity",
            get(move |headers: HeaderMap| async move {
                read.store(true, std::sync::atomic::Ordering::Relaxed);
                if scenario == "unavailable" {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                if headers.get("x-api-key").is_none_or(|h| h != "router-test") {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let (alpha, beta) = match scenario {
                    "busy" => (3, 2),
                    "tie" => (2, 2),
                    _ => (2, 0),
                };
                let mut cap = json!({"host_active":{"alpha":alpha,"beta":beta},"pools":{
                    "pool-a":{"hardware_slots":5,"free_slots":5-alpha-beta,
                        "hosts":{"alpha":{"hardware_slots":3,"free_slots":3-alpha},
                                 "beta":{"hardware_slots":2,"free_slots":2-beta}}}
                }});
                match scenario {
                    "inconsistent" | "mixed-invalid-capacity" => {
                        cap["pools"]["pool-a"]["hardware_slots"] = json!(4);
                    }
                    "mixed-exclusive" => {
                        cap["pools"]["pool-b"] = json!({
                            "hardware_slots":2,"hosts":{"beta":{"hardware_slots":2}}
                        });
                    }
                    "incomplete" => cap["pools"]["pool-a"]["hosts"] = Value::Null,
                    "single" => cap["pools"]["pool-b"] = json!({"hardware_slots":1,"hosts":{"alpha":{"hardware_slots":1}}}),
                    _ => (),
                }
                Ok(Json(cap))
            }),
        );
    rt.spawn(async move { axum::serve(listener, api).await.unwrap() });
    let path = home.path().join("cluster.yaml");
    let base = format!("http://127.0.0.1:{port}");
    let cluster = format!(
        r#"version: 2
name: fixture
gateway:
  port: {port}
hosts:
  local:
    os: linux
    memory_gb: 16
    backend:
      ollama: {{gateway_url: 'http://127.0.0.1:1234/v1'}}
  alpha:
    os: linux
    memory_gb: 16
    agent_url: '{base}/alpha'
    backend:
      ollama: {{gateway_url: 'http://127.0.0.1:1235/v1'}}
  beta:
    os: linux
    memory_gb: 16
    agent_url: '{base}/beta'
    backend:
      ollama: {{gateway_url: 'http://127.0.0.1:1236/v1'}}
models:
  chat:
    memory_gb: 1
    placements:
      - {{host: alpha, backend: ollama, model_id: a}}
      - {{host: beta, backend: ollama, model_id: b}}
routing:
  api_key: router-test
  tiers: {{normal: [chat]}}
"#
    );
    fs::write(&path, &cluster).unwrap();
    fs::create_dir(home.path().join(".cuttle")).unwrap();
    let registry = home.path().join(".cuttle/agents.json");
    let beta = if scenario == "mismatch" {
        "stale"
    } else {
        "beta"
    };
    let agents = json!({
        "alpha":{"agent_url":format!("{base}/alpha"),"agent_token":"private-alpha"},
        "beta":{"agent_url":format!("{base}/{beta}"),"agent_token":"private-beta"}
    })
    .to_string();
    fs::write(&registry, &agents).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .env("HOME", home.path())
        .current_dir(home.path())
        .env("CUTTLE_NO_AUTO_INSTALL", "1")
        .env_remove("CUTTLE_CLUSTER")
        .env_remove("CUTTLE_MASTER_KEY")
        .args(["upgrade", "--workers", "--dry-run", "--json", "--cluster"])
        .arg(&path)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), cluster);
    assert_eq!(fs::read_to_string(registry).unwrap(), agents);
    for bytes in [&out.stdout, &out.stderr] {
        let s = String::from_utf8_lossy(bytes);
        assert!(!s.contains("private-") && !s.contains("router-test"));
    }
    let plan =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("expected JSON: {out:?}"));
    if scenario == "no-probes" {
        assert!(!capacity_read.load(std::sync::atomic::Ordering::Relaxed));
    }
    let mut seen = calls.lock().unwrap().clone();
    seen.sort();
    (out.status.success(), plan, seen)
}

#[test]
fn idle_first_and_capacity_impact() {
    let (ok, v, seen) = run(&[], "ready");
    assert!(ok, "{v}");
    assert_eq!(seen, ["alpha", "beta"]);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["target"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["order"], json!(["beta", "alpha"]));
    assert_eq!(v["workers"].as_array().unwrap().len(), 2);
    let alpha = row(&v, "alpha");
    assert_eq!(alpha["current"], "0.1.0");
    assert_eq!(alpha["status"], "upgrade");
    assert_eq!(alpha["active_requests"], 2);
    assert_eq!(alpha["impact"]["pool-a"]["remaining_slots"], 2);
    assert_eq!(alpha["impact"]["pool-a"]["lost_slots"], 3);
}
#[test]
fn order_busy_workers_by_load_then_name() {
    for (scenario, alpha_active, order) in [
        ("busy", 3, ["beta", "alpha"]),
        ("tie", 2, ["alpha", "beta"]),
    ] {
        let (ok, v, _) = run(&[], scenario);
        assert!(ok, "{v}");
        assert_eq!(row(&v, "alpha")["active_requests"], alpha_active);
        assert_eq!(row(&v, "beta")["active_requests"], 2);
        assert_eq!(v["order"], json!(order));
    }
}

#[test]
fn current_host_keeps_its_status_when_an_upgrade_is_unsafe() {
    for (scenario, beta, order) in [
        ("mixed-shared", "upgrade", json!(["beta"])),
        ("mixed-exclusive", "blocked", json!([])),
        ("mixed-invalid-capacity", "blocked", json!([])),
    ] {
        let (ok, v, _) = run(&[], scenario);
        assert_eq!(ok, beta == "upgrade", "{v}");
        assert_eq!(row(&v, "alpha")["status"], "current", "{scenario}");
        assert_eq!(row(&v, "beta")["status"], beta, "{scenario}");
        assert_eq!(v["order"], order, "{scenario}");
    }
}

#[test]
fn failed_members_are_not_scheduled() {
    for (kind, status) in [
        ("mismatch", "unmanaged"),
        ("offline", "offline"),
        ("platform", "unsupported"),
    ] {
        let (ok, v, seen) = run(&[], kind);
        assert!(!ok, "{v}");
        assert_eq!(row(&v, "beta")["status"], status);
        assert_eq!(v["order"], json!(["alpha"]));
        if kind == "mismatch" {
            assert_eq!(seen, ["alpha"]);
        }
    }
}
#[test]
fn selection_is_enforced_before_probes() {
    let (ok, v, seen) = run(&["--host", "beta"], "ready");
    assert!(ok, "{v}");
    assert_eq!(seen, ["beta"]);
    assert_eq!(v["order"], json!(["beta"]));
    assert_eq!(v["workers"].as_array().unwrap().len(), 1);
    let (ok, v, seen) = run(&["--host", "alpha", "--host", "ghost"], "ready");
    assert!(!ok);
    assert!(seen.is_empty());
    assert!(!v["order"].as_array().is_some_and(|v| !v.is_empty()));
}

#[test]
fn target_and_local_host_rejected_before_any_probe() {
    for args in [
        ["--version", "garbage"],
        ["--version", "999.0.0"],
        ["--host", "local"],
    ] {
        let (ok, v, seen) = run(&args, "no-probes");
        assert!(!ok);
        assert!(v["error"].is_string());
        assert_eq!(v["order"], json!([]));
        assert!(seen.is_empty());
    }
}

#[test]
fn never_downgrade_or_assume_legacy_platform_support() {
    for (kind, status) in [
        ("newer", "blocked"),
        ("invalid", "blocked"),
        ("legacy", "unsupported"),
        ("current", "current"),
    ] {
        let (ok, v, _) = run(
            &["--version", concat!("v", env!("CARGO_PKG_VERSION"))],
            kind,
        );
        assert_eq!(ok, kind == "current");
        assert_eq!(v["order"], json!([]));
        assert_eq!(row(&v, "alpha")["status"], status);
    }
}

#[test]
fn redirects_never_receive_enrollment_secrets() {
    let (ok, v, seen) = run(&["--host", "beta"], "redirect");
    assert!(!ok);
    assert_eq!(row(&v, "beta")["status"], "offline");
    assert_eq!(seen, ["beta"]);
}

#[test]
fn require_per_host_capacity_and_preserve_every_pool() {
    for kind in ["unavailable", "inconsistent", "incomplete"] {
        let (ok, v, _) = run(&[], kind);
        assert!(!ok, "{v}");
        assert_eq!(row(&v, "alpha")["status"], "blocked");
        assert_eq!(v["order"], json!([]));
    }
    let (ok, v, _) = run(&[], "single");
    assert!(!ok);
    assert_eq!(row(&v, "alpha")["status"], "blocked");
    assert_eq!(row(&v, "alpha")["impact"]["pool-b"]["remaining_slots"], 0);
    assert_eq!(v["order"], json!(["beta"]));
}

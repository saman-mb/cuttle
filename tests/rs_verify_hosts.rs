//! End-to-end verification against a two-host gateway with a common alias.
use axum::{
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs,
    process::Command,
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    status: u16,
    host_proof: Vec<String>,
    model_proof: Vec<String>,
    answer: Value,
    ready: bool,
}

fn good(host: &str) -> Reply {
    Reply {
        status: 200,
        host_proof: vec![host.into()],
        model_proof: vec!["chat".into()],
        answer: json!("OK"),
        ready: true,
    }
}

fn cases() -> Vec<Reply> {
    let cases: Vec<Reply> = include_str!("fixtures/host-verification-v1.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(cases.len(), 26);
    cases
}

fn run(args: &[&str], beta: &Reply) -> (bool, Value, Vec<String>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let beta = beta.clone();
    let api = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(payload): Json<Value>| {
            let host = headers
                .get("x-cuttle-require-host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            seen.lock().unwrap().push(host.to_owned());
            assert_eq!(payload["model"], "chat");
            assert_eq!(headers["x-api-key"], "router-test");
            assert_eq!(headers["authorization"], "Bearer gateway-test");
            let reply = if host == "beta" {
                beta.clone()
            } else {
                good(host)
            };
            let mut proof = HeaderMap::new();
            for value in reply.host_proof {
                proof.append("x-cuttle-host", value.parse().unwrap());
            }
            for value in reply.model_proof {
                proof.append("x-served-model", value.parse().unwrap());
            }
            async move {
                (
                    StatusCode::from_u16(reply.status).unwrap(),
                    proof,
                    Json(json!({"choices":[{"message":{"content":reply.answer}}]})),
                )
            }
        }),
    );
    rt.spawn(async move { axum::serve(listener, api).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("cluster.yaml");
    fs::write(
        &path,
        format!(
            r#"version: 2
name: fixture
gateway:
  port: {port}
  master_key: gateway-test
hosts:
  alpha:
    os: linux
    memory_gb: 16
    backend:
      ollama: {{gateway_url: 'http://127.0.0.1:1234/v1'}}
  beta:
    os: linux
    memory_gb: 16
    backend:
      ollama: {{gateway_url: 'http://127.0.0.1:1235/v1'}}
models:
  vector:
    memory_gb: 0.25
    embedding: true
    placements:
      - {{host: beta, backend: ollama, model_id: native-vector}}
  archived:
    memory_gb: 0.5
    placements:
      - {{host: beta, backend: ollama, model_id: native-old, manual: true}}
  chat:
    memory_gb: 1
    placements:
      - {{host: alpha, backend: ollama, model_id: native-a}}
      - {{host: beta, backend: ollama, model_id: native-b}}
routing:
  api_key: router-test
  tiers: {{normal: [chat]}}
"#
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .env("HOME", home.path())
        .current_dir(home.path())
        .env_remove("CUTTLE_MASTER_KEY")
        .env_remove("CUTTLE_CLUSTER")
        .env_remove("LITELLM_MASTER_KEY")
        .env_remove("MASTER_KEY")
        .env("CUTTLE_NO_AUTO_INSTALL", "1")
        .args(["verify", "--cluster"])
        .arg(path)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    let result =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("expected JSON: {out:?}"));
    let seen = requests.lock().unwrap().clone();
    (out.status.success(), result, seen)
}

#[test]
fn real_completion_is_pinned_and_identified() {
    let (ok, out, calls) = run(&["--host", "beta"], &good("beta"));
    assert!(ok, "{out}");
    assert_eq!(calls, ["beta"]);
    assert_eq!(out["host"], "beta");
    assert_eq!(out["model"], "chat");
    assert_eq!(out["ready"], true);
}
#[test]
fn rejects_unproven_or_empty_completion() {
    for case in cases() {
        let (ok, out, calls) = run(&["--host", "beta"], &case);
        assert_eq!(ok, case.ready, "{case:?}");
        assert_eq!(calls, ["beta"], "{case:?}");
        assert_eq!(out["ready"], case.ready, "{case:?}");
        if !ok {
            assert!(
                out["error"].as_str().is_some_and(|s| !s.is_empty()),
                "{case:?}"
            );
        }
    }
}
#[test]
fn no_request_for_unknown_target() {
    let (ok, v, seen) = run(&["--host", "missing"], &good("beta"));
    assert!(!ok && seen.is_empty());
    assert_eq!(v["ready"], false);
}
#[test]
fn fleet_checks_all_hosts_and_reports_partial_failure() {
    for case in cases() {
        let (ok, v, seen) = run(&["--all"], &case);
        assert_eq!(ok, case.ready, "{case:?}");
        assert_eq!(v["ready"], case.ready, "{case:?}");
        assert_eq!(seen, ["alpha", "beta"], "{case:?}");
        let hosts = v["hosts"].as_array().unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0]["host"], "alpha");
        assert_eq!(hosts[0]["ready"], true);
        assert_eq!(hosts[1]["host"], "beta");
        assert_eq!(hosts[1]["ready"], case.ready, "{case:?}");
    }
}

#[test]
fn installed_skills_check_the_requested_worker() {
    let home = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .env("HOME", home.path())
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("CODEX_HOME")
        .current_dir(home.path())
        .args(["skills", "install"])
        .output()
        .unwrap();
    assert!(result.status.success());
    for skill in ["setup", "troubleshoot"] {
        let guide = fs::read_to_string(
            home.path()
                .join(format!(".agents/skills/cuttle-{skill}/SKILL.md")),
        )
        .unwrap();
        assert!(
            guide.contains("cuttle verify --host NAME --json"),
            "{skill}"
        );
    }
}

//! Issue #56 remainder: worker-side model download on join. The coordinator's
//! `/node/join` reply carries `expected_models` (names only); the worker must
//! end up with those weights on ITS OWN disk by pulling through the existing
//! `model_get` resolve -> plan -> download path — never by copying the
//! coordinator's files. The pure seam (`plan_join_pulls` + `join_model_present`)
//! decides what to pull; `warm_join_models` is the thin glue that warns and
//! continues so a failed pull can never fail the join.

use axum::{
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Router,
};
use cuttle::model_get::{
    is_downloadable_id, join_model_present, plan_join_pulls, warm_join_models, HubConfig,
};
use serde_json::{json, Value};
use std::net::TcpListener as StdTcpListener;
use std::sync::{Arc, Mutex};

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn payload_with(expected: &[&str]) -> Value {
    json!({ "slice": {}, "expected_models": expected })
}

/// Mock HF-shaped base that records every `/api/models/{repo}` request path,
/// answering 404 so resolution fails fast (a pull *attempt* is observable as a
/// recorded request without any real network).
async fn counting_hf_base() -> (String, Arc<Mutex<Vec<String>>>) {
    let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let record = hits.clone();
    let app = Router::new().route(
        "/api/models/{*repo}",
        get(move |axum::extract::Path(repo): axum::extract::Path<String>| {
            let record = record.clone();
            async move {
                record.lock().unwrap().push(repo);
                (StatusCode::NOT_FOUND, "no such model").into_response()
            }
        }),
    );
    let port = free_port();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://127.0.0.1:{port}"), hits)
}

// (a) The plan asks for exactly the missing models — one pull target each,
// blanks dropped, duplicates collapsed.
#[test]
fn plan_join_pulls_selects_exactly_the_missing_models() {
    let expected: Vec<String> = ["TestOrg/missing-a", "TestOrg/present-b", "TestOrg/missing-a", "  "]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let pulls = plan_join_pulls(&expected, |m| m == "TestOrg/present-b");
    assert_eq!(pulls, vec!["TestOrg/missing-a".to_string()]);
}

// Issue #103: bare local engine ids are never re-queried as HF downloads.
// plan_join_pulls keeps HF org/repo and explicit Ollama forms, drops local-only
// bare names; blanks/dupes behavior is unchanged.
#[test]
fn plan_join_pulls_drops_local_only_ids_and_keeps_downloadable_ones() {
    let expected: Vec<String> = [
        "prism-ml/bonsai-27b",
        "ollama:qwen:14b",
        "library/llama:13b",
        "qwen:14b",
        "qwen4-35b",
        "Qwen4-35B-A3B-oQ4e-mtp",
        "mtplx-inkling-2-mini-optimized-quality",
        "qwen4-35b",
        "  ",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let pulls = plan_join_pulls(&expected, |_| false);
    assert_eq!(
        pulls,
        vec![
            "prism-ml/bonsai-27b".to_string(),
            "ollama:qwen:14b".to_string(),
            "library/llama:13b".to_string(),
            "qwen:14b".to_string(),
        ]
    );
}

// Issue #103: the downloadable predicate itself — HF org/repo and explicit
// Ollama syntax are downloadable; bare local engine ids are not.
#[test]
fn is_downloadable_id_accepts_hf_and_ollama_forms_only() {
    assert!(is_downloadable_id("prism-ml/bonsai-27b"));
    assert!(is_downloadable_id("ollama:qwen:14b"));
    assert!(is_downloadable_id("library/llama:13b"));
    assert!(is_downloadable_id("qwen:14b"));
    assert!(!is_downloadable_id("qwen4-35b"));
    assert!(!is_downloadable_id("Qwen4-35B-A3B-oQ4e-mtp"));
    assert!(!is_downloadable_id("mtplx-inkling-2-mini-optimized-quality"));
    assert!(!is_downloadable_id("   "));
}

// Issue #103: warm_join_models emits one skip diagnostic naming the local-only
// ids and makes no download attempts for them.
#[tokio::test]
async fn warm_skip_diagnostic_names_local_only_ids_and_pulls_nothing_for_them() {
    let (base, hits) = counting_hf_base().await;
    let dir = tempfile::TempDir::new().unwrap();
    let cfg = HubConfig::with_base_url(base, dir.path());
    let lines = warm_join_models(
        &payload_with(&["qwen4-35b", "mtplx-inkling-2-mini-optimized-quality", "qwen4-35b"]),
        &cfg,
        false,
    )
    .await;
    assert_eq!(hits.lock().unwrap().len(), 0, "local-only ids must not be re-queried");
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].starts_with("model warm-up: skipped 2 local-only id(s)"),
        "{}",
        lines[0]
    );
    assert!(
        lines[0].contains("qwen4-35b") && lines[0].contains("mtplx-inkling-2-mini-optimized-quality"),
        "{lines:?}"
    );
}

// (b) A model already on disk is skipped by the presence oracle: HF repo dirs
// count when non-empty; bare names and ollama tags are never claimed present.
#[test]
fn join_model_present_only_claims_non_empty_hf_repo_dirs() {
    let dir = tempfile::TempDir::new().unwrap();
    let cfg = HubConfig {
        models_dir: dir.path().join("models"),
        ..HubConfig::default()
    };
    assert!(!join_model_present(&cfg, "TestOrg/qwen3-gguf"), "absent repo");
    std::fs::create_dir_all(cfg.models_dir.join("TestOrg/qwen3-gguf")).unwrap();
    assert!(
        !join_model_present(&cfg, "TestOrg/qwen3-gguf"),
        "empty repo dir is not present"
    );
    std::fs::write(cfg.models_dir.join("TestOrg/qwen3-gguf/model.gguf"), b"x").unwrap();
    assert!(join_model_present(&cfg, "TestOrg/qwen3-gguf"));
    assert!(!join_model_present(&cfg, "llama3.2:latest"), "ollama tag");
    assert!(!join_model_present(&cfg, "bonsai-27b"), "bare name");
}

// (a)+(b) end-to-end glue: the missing model gets exactly one pull attempt
// against the worker's own HTTP path, the present model is never touched.
#[tokio::test]
async fn warm_pulls_only_the_missing_model_exactly_once() {
    let (base, hits) = counting_hf_base().await;
    let dir = tempfile::TempDir::new().unwrap();
    let cfg = HubConfig::with_base_url(base, dir.path());
    // Pre-place the "present" model's weights under this worker's models_dir.
    let present_repo = cfg.models_dir.join("TestOrg/present-model");
    std::fs::create_dir_all(&present_repo).unwrap();
    std::fs::write(present_repo.join("model.gguf"), b"weights").unwrap();

    let lines = warm_join_models(
        &payload_with(&["TestOrg/missing-model", "TestOrg/present-model"]),
        &cfg,
        false,
    )
    .await;

    let requested = hits.lock().unwrap();
    assert_eq!(
        requested.iter().filter(|r| *r == "TestOrg/missing-model").count(),
        1,
        "missing model must be pulled exactly once: {requested:?}"
    );
    assert!(
        !requested.iter().any(|r| r == "TestOrg/present-model"),
        "present model must not be pulled: {requested:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("TestOrg/missing-model") && l.contains("warning")),
        "failed pull must warn naming the model: {lines:?}"
    );
}

// (c) A pull error warns and the join still succeeds: warm_join_models never
// returns an error, only stderr lines.
#[tokio::test]
async fn warm_pull_error_warns_and_never_fails() {
    let dir = tempfile::TempDir::new().unwrap();
    // Port 1 on loopback: connection refused, deterministic resolve failure.
    let cfg = HubConfig::with_base_url("http://127.0.0.1:1", dir.path());
    let lines = warm_join_models(&payload_with(&["TestOrg/missing-model"]), &cfg, false).await;
    assert!(
        lines.iter().any(|l| l.starts_with("warning:") && l.contains("TestOrg/missing-model")),
        "expected a warning line naming the model: {lines:?}"
    );
}

// (d) The opt-out skips pulls entirely: zero HTTP requests, one skip line.
#[tokio::test]
async fn warm_opt_out_skips_pulls_without_any_request() {
    let (base, hits) = counting_hf_base().await;
    let dir = tempfile::TempDir::new().unwrap();
    let cfg = HubConfig::with_base_url(base, dir.path());
    let lines = warm_join_models(&payload_with(&["TestOrg/missing-model"]), &cfg, true).await;
    assert_eq!(hits.lock().unwrap().len(), 0, "opt-out must not pull");
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("CUTTLE_NO_BOOTSTRAP=1"),
        "skip line must name the opt-out: {lines:?}"
    );
}

// No expected models (older coordinator) => silent no-op.
#[tokio::test]
async fn warm_without_expected_models_is_silent() {
    let (base, hits) = counting_hf_base().await;
    let dir = tempfile::TempDir::new().unwrap();
    let cfg = HubConfig::with_base_url(base, dir.path());
    let lines = warm_join_models(&json!({ "slice": {} }), &cfg, false).await;
    assert!(lines.is_empty());
    assert_eq!(hits.lock().unwrap().len(), 0);
}

// All expected models already on disk => no pulls, one summary line.
#[tokio::test]
async fn warm_with_all_present_models_pulls_nothing() {
    let (base, hits) = counting_hf_base().await;
    let dir = tempfile::TempDir::new().unwrap();
    let cfg = HubConfig::with_base_url(base, dir.path());
    let repo = cfg.models_dir.join("TestOrg/present-model");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("model.gguf"), b"weights").unwrap();
    let lines = warm_join_models(&payload_with(&["TestOrg/present-model"]), &cfg, false).await;
    assert_eq!(hits.lock().unwrap().len(), 0);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("already on this worker"), "{lines:?}");
}


//! Worker-side join-time model warm-up (issue #56 remainder).
//!
//! When a worker enrolls, the coordinator's `/node/join` reply carries
//! `expected_models` — the model IDs the cluster config already expects this
//! node to serve (names only; see `crate::nodes::expected_models_for_node`).
//! The worker pulls each missing model onto its OWN disk through the same
//! resolve -> plan -> download path as `cuttle model get` — never by copying
//! the coordinator's files.
//!
//! This is a best-effort warm-up: engine installation and placement stay lazy
//! in the placement flow, and a failed pull only warns — it can never fail
//! the join.

use anyhow::Result;
use serde_json::Value;
use tokio::sync::mpsc;

use super::apply::hub_http_client;
use super::download::download_plan_weights;
use super::hub::resolve_model;
use super::plan::{build_install_plan, repo_dest_dir};
use super::quant::normalize_ollama_tag;
use super::types::*;

/// True for ids the pull path can actually resolve/download: HF `org/repo`
/// names (contain '/') and explicit Ollama forms (`ollama:...`, `library/...`,
/// or bare `<name>:<tag>`, mirroring `normalize_ollama_tag`). Bare local
/// engine ids from cluster placement (e.g. `example-model`) are NOT downloadable
/// and must never be re-queried as HF repos (issue #103).
pub fn is_downloadable_id(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.contains('/') || normalize_ollama_tag(trimmed).is_some()
}

/// Pure planning seam: which expected models still need pulling. Blanks and
/// duplicates are dropped, non-downloadable local-only ids are excluded
/// (issue #103), and anything the presence oracle already has on disk is
/// skipped, so each surviving name gets exactly one pull attempt.
pub fn plan_join_pulls(expected: &[String], present: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for name in expected {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || !is_downloadable_id(trimmed)
            || out.iter().any(|m| m == trimmed)
        {
            continue;
        }
        if !present(trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// On-disk presence oracle for the join warm-up. An HF-style `org/repo` name
/// counts as present when its models-dir repo directory exists and holds at
/// least one entry. Bare names and Ollama tags are never claimed present:
/// the pull path dedups at file level (resumable, checksum-verified HF
/// files) or inside Ollama itself, so a false "missing" only costs a re-check.
pub fn join_model_present(cfg: &HubConfig, name: &str) -> bool {
    if !name.contains('/') {
        return false;
    }
    match repo_dest_dir(&cfg.models_dir, name) {
        Ok(dir) => dir.read_dir().ok().and_then(|mut it| it.next()).is_some(),
        Err(_) => false,
    }
}

/// Pull one expected model onto this worker's own disk: resolve -> plan ->
/// download weights via the existing `model_get` path. Engine installation
/// and placement are deliberately NOT done here (the placement flow owns
/// those); an error just means the model is reported as missing.
async fn pull_expected_model(
    client: &reqwest::Client,
    cfg: &HubConfig,
    name: &str,
    progress: Option<ProgressSender>,
) -> Result<DownloadOutcome> {
    let resolved = resolve_model(client, cfg, name, None, None).await?;
    let plan = build_install_plan(cfg, &resolved, None, &PlanOptions::default())?;
    download_plan_weights(client, cfg, &plan, progress).await
}

/// Join-time warm-up glue: parse `expected_models` from the `/node/join` 200
/// payload, pull each missing model locally, and return the lines the CLI
/// prints to stderr. Returns lines instead of a `Result` on purpose: a failed
/// pull becomes a warning line, never a join failure.
pub async fn warm_join_models(
    payload: &Value,
    cfg: &HubConfig,
    no_bootstrap: bool,
) -> Vec<String> {
    let expected: Vec<String> = payload
        .get("expected_models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if expected.is_empty() {
        return Vec::new();
    }
    if no_bootstrap {
        return vec![
            "model warm-up skipped: CUTTLE_NO_BOOTSTRAP=1 set — expected models \
             will be pulled lazily by the placement flow"
                .to_string(),
        ];
    }

    let to_pull = plan_join_pulls(&expected, |m| join_model_present(cfg, m));
    // Deduped local-only ids dropped by plan_join_pulls, for the diagnostic (issue #103).
    let mut skipped: Vec<String> = Vec::new();
    for name in &expected {
        let trimmed = name.trim();
        if !is_downloadable_id(trimmed) && !skipped.iter().any(|m| m == trimmed) {
            skipped.push(trimmed.to_string());
        }
    }
    let mut lines = Vec::new();
    if !skipped.is_empty() {
        lines.push(format!(
            "model warm-up: skipped {} local-only id(s) — not HF org/repo or ollama tag, \
             never re-queried: {}",
            skipped.len(),
            skipped.join(", ")
        ));
    }
    if to_pull.is_empty() {
        if lines.is_empty() {
            lines.push(format!(
                "model warm-up: all {} expected model(s) already on this worker",
                expected.len()
            ));
        }
        return lines;
    }

    let client = match hub_http_client(cfg) {
        Ok(c) => c,
        Err(e) => {
            lines.push(format!(
                "warning: model warm-up skipped ({e}) — join succeeded"
            ));
            return lines;
        }
    };

    lines.push(format!(
        "model warm-up: pulling {} expected model(s) onto this worker: {}",
        to_pull.len(),
        to_pull.join(", ")
    ));
    for name in &to_pull {
        let (tx, rx) = mpsc::unbounded_channel::<DownloadProgress>();
        let printer = tokio::spawn(stderr_progress_printer(rx));
        match pull_expected_model(&client, cfg, name, Some(tx)).await {
            Ok(outcome) => {
                let _ = printer.await;
                lines.push(format!("warmed {name} -> {}", outcome.dest_path.display()));
            }
            Err(e) => {
                let _ = printer.await;
                lines.push(format!(
                    "warning: could not pre-pull '{name}' ({e}) — join succeeded; \
                     the model will be pulled on demand"
                ));
            }
        }
    }
    lines
}

/// Download progress to stderr as plain lines — no `\r` spinners, because join
/// output must stay append-only and machine-readable stdout stays untouched.
async fn stderr_progress_printer(mut rx: mpsc::UnboundedReceiver<DownloadProgress>) {
    let mut last_pct: Option<u64> = None;
    while let Some(p) = rx.recv().await {
        let pct = p
            .downloaded_bytes
            .saturating_mul(100)
            .checked_div(p.total_bytes)
            .unwrap_or(0)
            .min(100);
        let noteworthy = last_pct != Some(pct)
            || matches!(p.status, DownloadStatus::Completed | DownloadStatus::Verifying);
        if noteworthy {
            eprintln!(
                "[{:>3}%] {} {} / {} [{}]",
                pct,
                p.file,
                format_gib(p.downloaded_bytes),
                format_gib(p.total_bytes),
                p.status
            );
        }
        last_pct = Some(pct);
    }
}

fn format_gib(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    format!("{:.2} GiB", bytes as f64 / GIB)
}
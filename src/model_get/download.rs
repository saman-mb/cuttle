use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde_json::{json, Value};
use futures_util::StreamExt;
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::hub::{extract_context_from_hf_json, extract_ollama_tag_quant};
use super::plan::{repo_dest_dir, validate_safe_rel_path};
use super::quant::{estimate_memory_gb, parse_param_info};
use super::types::*;

use crate::controller::adapters::strip_v1;

// ---------------------------------------------------------------------------
// Resumable HF downloads & Ollama pull with live progress
// ---------------------------------------------------------------------------

fn emit_progress(tx: &Option<ProgressSender>, progress: DownloadProgress) {
    if let Some(sender) = tx {
        let _ = sender.send(progress);
    }
}

fn verify_file_sha256_streaming(path: &Path, expected_hex: &str) -> Result<()> {
    let file = File::open(path).with_context(|| format!("opening {} for SHA-256", path.display()))?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if actual.eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        bail!(
            "SHA-256 mismatch for {}: expected {expected_hex}, got {actual}",
            path.display()
        )
    }
}

fn encode_url_path(path: &str) -> String {
    path.split('/')
        .map(|seg| urlencoding::encode(seg).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn parse_content_range_start_and_total(header_val: &str) -> Option<(u64, Option<u64>)> {
    let rest = header_val.trim().strip_prefix("bytes ")?;
    let (range, total_str) = rest.split_once('/')?;
    let (start_str, _) = range.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let total = if total_str.trim() == "*" {
        None
    } else {
        total_str.trim().parse::<u64>().ok()
    };
    Some((start, total))
}

/// Download a set of Hugging Face repository files into `dest_dir` with HTTP `Range`
/// resume support, streaming SHA-256 verification, and live progress updates.
pub async fn download_hf_files(
    client: &Client,
    cfg: &HubConfig,
    repo_id: &str,
    revision: &str,
    files: &[RepoFile],
    dest_dir: &Path,
    progress: Option<ProgressSender>,
) -> Result<DownloadOutcome> {
    if files.is_empty() {
        bail!("no files to download for {repo_id}");
    }
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("creating destination directory {}", dest_dir.display()))?;

    let mut total_bytes_all: u64 = files.iter().map(|f| f.size_bytes).sum();
    let mut prior_completed_bytes: u64 = 0;
    let mut downloaded_paths = Vec::with_capacity(files.len());
    let mut any_resumed = false;
    let cdn = cfg.hf_cdn_base.trim_end_matches('/');
    let total_files = files.len();

    for (idx, file) in files.iter().enumerate() {
        let rel = validate_safe_rel_path(&file.path)?;
        let target = dest_dir.join(&rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let part = PathBuf::from(format!("{}.part", target.display()));

        // Skip if final file already exists and passes size + checksum checks.
        if target.is_file() {
            let meta_len = fs::metadata(&target)?.len();
            let size_ok = if file.size_bytes > 0 {
                meta_len == file.size_bytes
            } else {
                meta_len > 0
            };
            if size_ok {
                let hash_ok = match &file.sha256 {
                    Some(expected) => {
                        emit_progress(
                            &progress,
                            DownloadProgress {
                                file: file.path.clone(),
                                file_index: idx,
                                total_files,
                                downloaded_bytes: prior_completed_bytes.saturating_add(meta_len),
                                total_bytes: total_bytes_all.max(prior_completed_bytes + meta_len),
                                bytes_per_sec: 0.0,
                                status: DownloadStatus::Verifying,
                            },
                        );
                        verify_file_sha256_streaming(&target, expected).is_ok()
                    }
                    None => true,
                };
                if hash_ok {
                    prior_completed_bytes = prior_completed_bytes.saturating_add(meta_len);
                    downloaded_paths.push(target);
                    continue;
                }
                let _ = fs::remove_file(&target);
            }
        }

        let mut offset = if part.is_file() {
            fs::metadata(&part)?.len()
        } else {
            0
        };
        if file.size_bytes > 0 && offset > file.size_bytes {
            let _ = fs::remove_file(&part);
            offset = 0;
        }

        let url = format!(
            "{cdn}/{}/resolve/{}/{}",
            repo_id.trim_matches('/'),
            urlencoding::encode(revision),
            encode_url_path(&file.path)
        );

        let needs_transfer = !(file.size_bytes > 0 && offset == file.size_bytes);
        let mut expected_file_size = file.size_bytes;

        if needs_transfer {
            let mut req = client.get(&url);
            if let Some(tok) = &cfg.hf_token {
                req = req.bearer_auth(tok);
            }
            if offset > 0 {
                req = req.header(reqwest::header::RANGE, format!("bytes={offset}-"));
            }

            let resp = req
                .send()
                .await
                .with_context(|| format!("downloading {url}"))?;
            let status = resp.status();

            if status == StatusCode::RANGE_NOT_SATISFIABLE
                && expected_file_size > 0
                && offset == expected_file_size
            {
                // Entire file is already in `.part`; proceed directly to verification.
            } else if status == StatusCode::PARTIAL_CONTENT {
                let cr_info = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range_start_and_total);

                if let Some((start, total_opt)) = cr_info {
                    if start != offset {
                        bail!("unexpected Content-Range start {start} (requested {offset}) for {url}");
                    }
                    if let Some(total) = total_opt {
                        if expected_file_size == 0 {
                            expected_file_size = total;
                            total_bytes_all = total_bytes_all.saturating_add(total);
                        }
                    }
                }

                any_resumed = true;
                emit_progress(
                    &progress,
                    DownloadProgress {
                        file: file.path.clone(),
                        file_index: idx,
                        total_files,
                        downloaded_bytes: prior_completed_bytes.saturating_add(offset),
                        total_bytes: total_bytes_all,
                        bytes_per_sec: 0.0,
                        status: DownloadStatus::Resuming,
                    },
                );

                let mut out = OpenOptions::new().create(true).append(true).open(&part)?;
                stream_response_to_file(
                    resp,
                    &mut out,
                    &file.path,
                    idx,
                    total_files,
                    prior_completed_bytes,
                    offset,
                    total_bytes_all,
                    &progress,
                )
                .await?;
            } else if status == StatusCode::OK {
                if expected_file_size == 0 {
                    if let Some(cl) = resp.content_length() {
                        expected_file_size = cl;
                        total_bytes_all = total_bytes_all.saturating_add(cl);
                    }
                }
                offset = 0;
                let mut out = File::create(&part)?;
                stream_response_to_file(
                    resp,
                    &mut out,
                    &file.path,
                    idx,
                    total_files,
                    prior_completed_bytes,
                    0,
                    total_bytes_all,
                    &progress,
                )
                .await?;
            } else {
                let msg = format!("download failed (HTTP {}) for {url}", status.as_u16());
                emit_progress(
                    &progress,
                    DownloadProgress {
                        file: file.path.clone(),
                        file_index: idx,
                        total_files,
                        downloaded_bytes: prior_completed_bytes.saturating_add(offset),
                        total_bytes: total_bytes_all,
                        bytes_per_sec: 0.0,
                        status: DownloadStatus::Failed(msg.clone()),
                    },
                );
                bail!("{msg}");
            }
        } else {
            any_resumed = true;
        }

        let part_len = fs::metadata(&part)?.len();
        if expected_file_size > 0 && part_len != expected_file_size {
            bail!(
                "incomplete download for {}: expected {expected_file_size} bytes, got {part_len}",
                file.path
            );
        }

        if let Some(expected_sha) = &file.sha256 {
            emit_progress(
                &progress,
                DownloadProgress {
                    file: file.path.clone(),
                    file_index: idx,
                    total_files,
                    downloaded_bytes: prior_completed_bytes.saturating_add(part_len),
                    total_bytes: total_bytes_all.max(prior_completed_bytes + part_len),
                    bytes_per_sec: 0.0,
                    status: DownloadStatus::Verifying,
                },
            );
            if let Err(e) = verify_file_sha256_streaming(&part, expected_sha) {
                let _ = fs::remove_file(&part);
                emit_progress(
                    &progress,
                    DownloadProgress {
                        file: file.path.clone(),
                        file_index: idx,
                        total_files,
                        downloaded_bytes: prior_completed_bytes,
                        total_bytes: total_bytes_all,
                        bytes_per_sec: 0.0,
                        status: DownloadStatus::Failed(e.to_string()),
                    },
                );
                return Err(e);
            }
        }

        fs::rename(&part, &target)
            .with_context(|| format!("moving {} to {}", part.display(), target.display()))?;
        prior_completed_bytes = prior_completed_bytes.saturating_add(part_len);
        downloaded_paths.push(target);
    }

    emit_progress(
        &progress,
        DownloadProgress {
            file: files
                .last()
                .map(|f| f.path.clone())
                .unwrap_or_default(),
            file_index: total_files.saturating_sub(1),
            total_files,
            downloaded_bytes: prior_completed_bytes,
            total_bytes: total_bytes_all.max(prior_completed_bytes),
            bytes_per_sec: 0.0,
            status: DownloadStatus::Completed,
        },
    );

    let dest_path = if files
        .first()
        .is_some_and(|f| f.path.to_ascii_lowercase().ends_with(".gguf"))
    {
        downloaded_paths[0].clone()
    } else {
        dest_dir.to_path_buf()
    };

    Ok(DownloadOutcome {
        dest_path,
        downloaded_files: downloaded_paths,
        total_bytes: prior_completed_bytes,
        resumed: any_resumed,
        actual_memory_gb: 0.0,
        actual_context: 0,
    })
}

#[allow(clippy::too_many_arguments)]
async fn stream_response_to_file(
    resp: reqwest::Response,
    out: &mut File,
    file_name: &str,
    file_index: usize,
    total_files: usize,
    prior_completed: u64,
    start_offset: u64,
    total_bytes_all: u64,
    progress: &Option<ProgressSender>,
) -> Result<()> {
    let mut stream = resp.bytes_stream();
    let mut current_file_bytes = start_offset;
    let mut session_bytes = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("reading download chunk")?;
        out.write_all(&chunk)?;
        let len = chunk.len() as u64;
        current_file_bytes = current_file_bytes.saturating_add(len);
        session_bytes = session_bytes.saturating_add(len);

        if last_emit.elapsed() >= Duration::from_millis(100) {
            let secs = started.elapsed().as_secs_f64().max(0.001);
            emit_progress(
                progress,
                DownloadProgress {
                    file: file_name.to_string(),
                    file_index,
                    total_files,
                    downloaded_bytes: prior_completed.saturating_add(current_file_bytes),
                    total_bytes: total_bytes_all.max(prior_completed + current_file_bytes),
                    bytes_per_sec: session_bytes as f64 / secs,
                    status: DownloadStatus::Downloading,
                },
            );
            last_emit = Instant::now();
        }
    }
    out.flush()?;

    let secs = started.elapsed().as_secs_f64().max(0.001);
    emit_progress(
        progress,
        DownloadProgress {
            file: file_name.to_string(),
            file_index,
            total_files,
            downloaded_bytes: prior_completed.saturating_add(current_file_bytes),
            total_bytes: total_bytes_all.max(prior_completed + current_file_bytes),
            bytes_per_sec: session_bytes as f64 / secs,
            status: DownloadStatus::Downloading,
        },
    );
    Ok(())
}

/// Pull a model via Ollama's streaming `/api/pull` endpoint, emitting live progress
/// updates and returning real size & context queried from `/api/tags` + `/api/show`.
pub async fn pull_ollama_model(
    client: &Client,
    api_base: &str,
    tag: &str,
    progress: Option<ProgressSender>,
) -> Result<DownloadOutcome> {
    let root = strip_v1(api_base);
    let url = format!("{root}/api/pull");
    let resp = client
        .post(&url)
        .json(&json!({ "name": tag, "stream": true }))
        .send()
        .await
        .with_context(|| format!("contacting Ollama at {url}"))?;

    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        bail!("Ollama pull failed (HTTP {code}): {body}");
    }

    let mut stream = resp.bytes_stream();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut last_total = 0u64;
    let mut last_completed = 0u64;
    let started = Instant::now();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("reading Ollama pull stream")?;
        line_buf.extend_from_slice(&chunk);
        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = line_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                    emit_progress(
                        &progress,
                        DownloadProgress {
                            file: tag.to_string(),
                            file_index: 0,
                            total_files: 1,
                            downloaded_bytes: last_completed,
                            total_bytes: last_total,
                            bytes_per_sec: 0.0,
                            status: DownloadStatus::Failed(err.to_string()),
                        },
                    );
                    bail!("Ollama pull error: {err}");
                }
                let total = v.get("total").and_then(|x| x.as_u64()).unwrap_or(last_total);
                let completed = v
                    .get("completed")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(last_completed);
                last_total = total;
                last_completed = completed;
                let status_str = v.get("status").and_then(|s| s.as_str()).unwrap_or("");
                let status = if status_str.contains("verifying") {
                    DownloadStatus::Verifying
                } else if status_str == "success" {
                    DownloadStatus::Completed
                } else {
                    DownloadStatus::Pulling
                };
                let secs = started.elapsed().as_secs_f64().max(0.001);
                emit_progress(
                    &progress,
                    DownloadProgress {
                        file: tag.to_string(),
                        file_index: 0,
                        total_files: 1,
                        downloaded_bytes: completed,
                        total_bytes: total,
                        bytes_per_sec: completed as f64 / secs,
                        status,
                    },
                );
            }
        }
    }

    // Query real size + context from Ollama after pull.
    let mut real_bytes = last_total;
    if let Ok(tags_resp) = client
        .get(format!("{root}/api/tags"))
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        if let Ok(tags_json) = tags_resp.json::<Value>().await {
            if let Some(arr) = tags_json.get("models").and_then(|v| v.as_array()) {
                if let Some(entry) = arr.iter().find(|m| {
                    m.get("name").and_then(|v| v.as_str()) == Some(tag)
                        || m.get("model").and_then(|v| v.as_str()) == Some(tag)
                }) {
                    if let Some(sz) = entry.get("size").and_then(|v| v.as_u64()) {
                        real_bytes = sz;
                    }
                }
            }
        }
    }

    let mut real_ctx = 8192u64;
    if let Ok(show_resp) = client
        .post(format!("{root}/api/show"))
        .json(&json!({ "name": tag }))
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        if let Ok(show_json) = show_resp.json::<Value>().await {
            if let Some(info) = show_json.get("model_info").and_then(|v| v.as_object()) {
                for (k, v) in info {
                    if k.ends_with(".context_length") {
                        if let Some(c) = v.as_u64() {
                            real_ctx = c;
                            break;
                        }
                    }
                }
            }
        }
    }

    let (_, params_raw, _) = parse_param_info(tag);
    let quant = tag
        .split_once(':')
        .and_then(|(_, t)| extract_ollama_tag_quant(t));
    let actual_memory_gb = estimate_memory_gb(real_bytes, real_ctx, params_raw, quant.as_deref());

    emit_progress(
        &progress,
        DownloadProgress {
            file: tag.to_string(),
            file_index: 0,
            total_files: 1,
            downloaded_bytes: real_bytes,
            total_bytes: real_bytes,
            bytes_per_sec: 0.0,
            status: DownloadStatus::Completed,
        },
    );

    Ok(DownloadOutcome {
        dest_path: PathBuf::from(format!("ollama://{tag}")),
        downloaded_files: Vec::new(),
        total_bytes: real_bytes,
        resumed: false,
        actual_memory_gb,
        actual_context: real_ctx,
    })
}

/// Execute the download/pull phase of an `InstallPlan`, emitting live progress
/// updates and refining real `memory_gb` and `context`.
pub async fn download_plan_weights(
    client: &Client,
    cfg: &HubConfig,
    plan: &InstallPlan,
    progress: Option<ProgressSender>,
) -> Result<DownloadOutcome> {
    match &plan.source {
        ModelSource::HuggingFace {
            repo_id,
            revision,
            files,
            ..
        } => {
            let repo_dir = repo_dest_dir(&cfg.models_dir, repo_id)?;
            let mut outcome =
                download_hf_files(client, cfg, repo_id, revision, files, &repo_dir, progress)
                    .await?;
            let actual_context = read_local_context(&repo_dir).unwrap_or(plan.context);
            let actual_memory_gb = estimate_memory_gb(
                outcome.total_bytes,
                actual_context,
                plan.parameters_raw,
                plan.quant.as_deref(),
            );
            outcome.actual_context = actual_context;
            outcome.actual_memory_gb = actual_memory_gb;
            Ok(outcome)
        }
        ModelSource::Ollama { tag, .. } => {
            pull_ollama_model(client, &cfg.ollama_api_base, tag, progress).await
        }
    }
}

fn read_local_context(repo_dir: &Path) -> Option<u64> {
    let cfg_path = repo_dir.join("config.json");
    if cfg_path.is_file() {
        if let Ok(text) = fs::read_to_string(cfg_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                return extract_context_from_hf_json(&json!({ "config": val }));
            }
        }
    }
    None
}


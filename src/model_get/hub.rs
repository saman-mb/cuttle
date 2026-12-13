use anyhow::{anyhow, bail, Context, Result};
use reqwest::Client;
use std::collections::HashMap;
use serde_json::{json, Value};
use std::fs;
use std::str::FromStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::quant::*;
use super::types::*;

// ---------------------------------------------------------------------------
// HTTP clients & caching
// ---------------------------------------------------------------------------

pub(crate) fn build_http_client(base_url: &str) -> Result<Client> {
    let mut builder = Client::builder()
        .user_agent(format!("cuttle/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60));
    if base_url.contains("127.0.0.1") || base_url.contains("localhost") {
        builder = builder.no_proxy();
    }
    builder.build().context("building HTTP client")
}

pub(crate) fn local_client() -> Result<Client> {
    Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(180))
        .build()
        .context("building local HTTP client")
}

fn is_mlx_repo(id: &str, library_name: Option<&str>, tags: &[String]) -> bool {
    let id_lower = id.to_ascii_lowercase();
    library_name == Some("mlx")
        || tags.iter().any(|t| t.eq_ignore_ascii_case("mlx"))
        || id_lower.starts_with("mlx-community/")
        || id_lower.contains("-mlx")
}

fn is_gguf_repo(id: &str, tags: &[String], files: &[RepoFile]) -> bool {
    id.to_ascii_lowercase().contains("gguf")
        || tags.iter().any(|t| t.eq_ignore_ascii_case("gguf"))
        || files
            .iter()
            .any(|f| f.path.to_ascii_lowercase().ends_with(".gguf") && !is_mmproj_file(&f.path))
}

fn is_safetensors_weight_or_config(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if name.starts_with('.') {
        return false;
    }
    lower.ends_with(".safetensors")
        || lower.ends_with(".json")
        || lower.ends_with(".model")
        || lower.ends_with(".tiktoken")
        || lower.ends_with(".jinja")
        || name == "merges.txt"
        || name == "tokenizer.model"
        || lower.ends_with(".py")
}

fn parse_hf_files_from_siblings(val: &Value) -> Vec<RepoFile> {
    val.get("siblings")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let path = item.get("rfilename")?.as_str()?.to_string();
                    let lfs = item.get("lfs");
                    let size_bytes = lfs
                        .and_then(|l| l.get("size"))
                        .and_then(|v| v.as_u64())
                        .or_else(|| item.get("size").and_then(|v| v.as_u64()))
                        .unwrap_or(0);
                    let sha256 = lfs
                        .and_then(|l| {
                            l.get("sha256")
                                .or_else(|| l.get("oid"))
                                .and_then(|v| v.as_str())
                        })
                        .map(ToString::to_string);
                    Some(RepoFile {
                        path,
                        size_bytes,
                        sha256,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_hf_files_from_tree(val: &Value) -> Vec<RepoFile> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter(|item| item.get("type").and_then(|v| v.as_str()) != Some("directory"))
                .filter_map(|item| {
                    let path = item.get("path")?.as_str()?.to_string();
                    let lfs = item.get("lfs");
                    let size_bytes = lfs
                        .and_then(|l| l.get("size"))
                        .and_then(|v| v.as_u64())
                        .or_else(|| item.get("size").and_then(|v| v.as_u64()))
                        .unwrap_or(0);
                    let sha256 = lfs
                        .and_then(|l| {
                            l.get("sha256")
                                .or_else(|| l.get("oid"))
                                .and_then(|v| v.as_str())
                        })
                        .map(ToString::to_string);
                    Some(RepoFile {
                        path,
                        size_bytes,
                        sha256,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn extract_context_from_hf_json(val: &Value) -> Option<u64> {
    let gguf_ctx = val
        .get("gguf")
        .and_then(|g| g.get("context_length"))
        .and_then(|v| v.as_u64());
    if gguf_ctx.is_some() {
        return gguf_ctx;
    }
    let cfg = val.get("config")?;
    for key in [
        "max_position_embeddings",
        "seq_length",
        "n_ctx",
        "context_length",
        "model_max_length",
    ] {
        if let Some(ctx) = cfg.get(key).and_then(|v| v.as_u64()) {
            return Some(ctx);
        }
    }
    cfg.get("text_config")
        .and_then(|tc| tc.get("max_position_embeddings"))
        .and_then(|v| v.as_u64())
}

fn parse_hf_model_summary(val: &Value, tree_files: Option<Vec<RepoFile>>) -> Option<HfModelSummary> {
    let id = val
        .get("id")
        .or_else(|| val.get("modelId"))
        .and_then(|v| v.as_str())?
        .to_string();
    let author = val
        .get("author")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| id.split_once('/').map(|(a, _)| a.to_string()));
    let downloads = val.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
    let likes = val.get("likes").and_then(|v| v.as_u64()).unwrap_or(0);
    let tags: Vec<String> = val
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let library_name = val
        .get("library_name")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let pipeline_tag = val
        .get("pipeline_tag")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let mut files = parse_hf_files_from_siblings(val);
    if let Some(tf) = tree_files {
        if !tf.is_empty() {
            // Merge any sizes/sha256s missing from siblings.
            let by_path: HashMap<&str, &RepoFile> =
                tf.iter().map(|f| (f.path.as_str(), f)).collect();
            if files.is_empty() {
                files = tf;
            } else {
                for f in &mut files {
                    if let Some(t) = by_path.get(f.path.as_str()) {
                        if f.size_bytes == 0 {
                            f.size_bytes = t.size_bytes;
                        }
                        if f.sha256.is_none() {
                            f.sha256 = t.sha256.clone();
                        }
                    }
                }
            }
        }
    }

    let format = if is_gguf_repo(&id, &tags, &files) {
        ModelFormat::Gguf
    } else if is_mlx_repo(&id, library_name.as_deref(), &tags) {
        ModelFormat::Mlx
    } else {
        ModelFormat::Safetensors
    };

    let quant_variants = if format == ModelFormat::Gguf {
        parse_gguf_variants(&files)
    } else {
        Vec::new()
    };

    let (param_label, mut params_raw, mut is_moe) = parse_param_info(&id);
    if params_raw.is_none() {
        params_raw = val
            .get("safetensors")
            .and_then(|s| s.get("total"))
            .and_then(|v| v.as_u64());
    }
    if !is_moe {
        is_moe = tags.iter().any(|t| t.eq_ignore_ascii_case("moe"))
            || val
                .get("config")
                .and_then(|c| c.get("num_local_experts").or_else(|| c.get("n_routed_experts")))
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n > 1);
    }

    let context_length = extract_context_from_hf_json(val);

    let total_bytes = match format {
        ModelFormat::Gguf => quant_variants
            .first()
            .map(|v| v.total_bytes)
            .filter(|&b| b > 0)
            .or_else(|| {
                val.get("gguf")
                    .and_then(|g| g.get("total"))
                    .and_then(|v| v.as_u64())
            })
            .or_else(|| val.get("usedStorage").and_then(|v| v.as_u64())),
        ModelFormat::Mlx | ModelFormat::Safetensors => {
            let file_sum: u64 = files
                .iter()
                .filter(|f| is_safetensors_weight_or_config(&f.path))
                .map(|f| f.size_bytes)
                .sum();
            if file_sum > 0 {
                Some(file_sum)
            } else {
                val.get("usedStorage").and_then(|v| v.as_u64())
            }
        }
        ModelFormat::Ollama => None,
    };

    let active_parameters = parse_active_param_raw(&id);
    let release_date = val
        .get("createdAt")
        .or_else(|| val.get("lastModified"))
        .and_then(|v| v.as_str())
        .map(|s| s.chars().take(10).collect());

    Some(HfModelSummary {
        id,
        author,
        downloads,
        likes,
        tags,
        library_name,
        pipeline_tag,
        format,
        parameter_count: param_label,
        parameters_raw: params_raw,
        is_moe,
        active_parameters,
        context_length,
        quant_variants,
        total_bytes,
        files,
        release_date,
        from_cache: false,
    })
}

pub fn parse_hf_model_list(val: &Value) -> Vec<HfModelSummary> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| parse_hf_model_summary(item, None))
                .collect()
        })
        .unwrap_or_default()
}

/// Parse an `llmfit` `hf_models_cache.json` catalog payload into `HfModelSummary` records.
pub fn parse_llmfit_cache_str(text: &str, label: &str) -> Result<Vec<HfModelSummary>> {
    let doc: Value =
        serde_json::from_str(text).with_context(|| format!("parsing {label}"))?;
    let models = doc
        .get("models")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("invalid llmfit cache {label}: missing models array"))?;

    let mut out = Vec::with_capacity(models.len());
    for m in models {
        let Some(name) = m.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let format_str = m.get("format").and_then(|v| v.as_str()).unwrap_or("gguf");
        let format = if is_mlx_repo(name, None, &[]) {
            ModelFormat::Mlx
        } else {
            ModelFormat::from_str(format_str).unwrap_or(ModelFormat::Gguf)
        };
        let quant = m
            .get("quantization")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let params_raw = m.get("parameters_raw").and_then(|v| v.as_u64());
        let min_vram_gb = m
            .get("min_vram_gb")
            .or_else(|| m.get("min_ram_gb"))
            .and_then(|v| v.as_f64());
        let approx_bytes = min_vram_gb.map(|g| (g * 1024_f64.powi(3)) as u64);

        let mut quant_variants = Vec::new();
        let mut files = Vec::new();
        if let Some(sources) = m.get("gguf_sources").and_then(|v| v.as_array()) {
            for s in sources {
                if let Some(file_path) = s
                    .get("filename")
                    .or_else(|| s.get("path"))
                    .and_then(|v| v.as_str())
                {
                    let size_bytes = s.get("size_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                    files.push(RepoFile {
                        path: file_path.to_string(),
                        size_bytes,
                        sha256: None,
                    });
                }
            }
            if !files.is_empty() {
                quant_variants = parse_gguf_variants(&files);
            }
        }
        if quant_variants.is_empty() && format == ModelFormat::Gguf {
            if let Some(q) = &quant {
                let tail = name.rsplit('/').next().unwrap_or(name);
                let synthetic = RepoFile {
                    path: format!("{tail}-{q}.gguf"),
                    size_bytes: approx_bytes.unwrap_or(0),
                    sha256: None,
                };
                quant_variants.push(GgufQuantVariant {
                    quant: q.clone(),
                    files: vec![synthetic.clone()],
                    total_bytes: synthetic.size_bytes,
                    is_split: false,
                });
                files.push(synthetic);
            }
        }

        out.push(HfModelSummary {
            id: name.to_string(),
            author: m
                .get("provider")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            downloads: 0,
            likes: 0,
            tags: m
                .get("capabilities")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            library_name: None,
            pipeline_tag: Some("text-generation".to_string()),
            format,
            parameter_count: m
                .get("parameter_count")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            parameters_raw: params_raw,
            is_moe: m.get("is_moe").and_then(|v| v.as_bool()).unwrap_or(false),
            active_parameters: m
                .get("active_parameters")
                .and_then(|v| v.as_u64())
                .or_else(|| parse_active_param_raw(name)),
            context_length: m.get("context_length").and_then(|v| v.as_u64()),
            quant_variants,
            total_bytes: approx_bytes,
            files,
            release_date: m
                .get("release_date")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
            from_cache: true,
        });
    }
    Ok(out)
}

/// Parse an `llmfit` `hf_models_cache.json` catalog file into `HfModelSummary` records.
pub fn load_llmfit_cache(path: &Path) -> Result<Vec<HfModelSummary>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading llmfit cache {}", path.display()))?;
    parse_llmfit_cache_str(&text, &path.display().to_string())
}

fn cache_catalog_path(cfg: &HubConfig) -> PathBuf {
    cfg.cache_dir.join("hf_catalog_cache.json")
}

fn save_catalog_cache(cfg: &HubConfig, items: &[HfModelSummary]) {
    if items.is_empty() {
        return;
    }
    if fs::create_dir_all(&cfg.cache_dir).is_err() {
        return;
    }
    let path = cache_catalog_path(cfg);
    let mut existing: HashMap<String, HfModelSummary> = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<HfModelSummary>>(&t).ok())
        .map(|list| list.into_iter().map(|m| (m.id.clone(), m)).collect())
        .unwrap_or_default();

    for item in items {
        let mut cached = item.clone();
        cached.from_cache = true;
        existing.insert(cached.id.clone(), cached);
    }

    let mut merged: Vec<HfModelSummary> = existing.into_values().collect();
    merged.sort_by(|a, b| b.downloads.cmp(&a.downloads).then_with(|| a.id.cmp(&b.id)));
    merged.truncate(500);
    if let Ok(json) = serde_json::to_string_pretty(&merged) {
        let _ = fs::write(path, json);
    }
}

fn search_offline_caches(cfg: &HubConfig, query: &str, limit: usize) -> Option<Vec<HfModelSummary>> {
    let mut combined: Vec<HfModelSummary> = Vec::new();
    let mut had_any_cache = false;

    let cuttle_cache = cache_catalog_path(cfg);
    if cuttle_cache.exists() {
        if let Ok(text) = fs::read_to_string(&cuttle_cache) {
            if let Ok(list) = serde_json::from_str::<Vec<HfModelSummary>>(&text) {
                had_any_cache = true;
                combined.extend(list.into_iter().map(|mut m| {
                    m.from_cache = true;
                    m
                }));
            }
        }
    }

    if let Some(llmfit_path) = &cfg.llmfit_cache_path {
        if llmfit_path.exists() {
            if let Ok(list) = load_llmfit_cache(llmfit_path) {
                had_any_cache = true;
                combined.extend(list);
            }
        }
    }

    if !had_any_cache {
        return None;
    }

    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let mut seen = std::collections::HashSet::new();
    let mut matches: Vec<HfModelSummary> = combined
        .into_iter()
        .filter(|m| seen.insert(m.id.clone()))
        .filter(|m| {
            if tokens.is_empty() {
                return true;
            }
            let hay = format!(
                "{} {} {}",
                m.id.to_ascii_lowercase(),
                m.author.as_deref().unwrap_or("").to_ascii_lowercase(),
                m.tags.join(" ").to_ascii_lowercase()
            );
            tokens.iter().all(|tok| hay.contains(tok))
        })
        .collect();

    matches.sort_by(|a, b| b.downloads.cmp(&a.downloads).then_with(|| a.id.cmp(&b.id)));
    matches.truncate(limit.max(1));
    Some(matches)
}

/// Search Hugging Face Hub models (with automatic local/llmfit cache fallback when
/// offline or unreachable).
pub async fn search_models(
    client: &Client,
    cfg: &HubConfig,
    query: &str,
    limit: usize,
) -> Result<Vec<HfModelSummary>> {
    let limit = limit.clamp(1, 100);
    if cfg.offline {
        return search_offline_caches(cfg, query, limit)
            .ok_or_else(|| anyhow!("offline mode enabled and no cached model catalog found"));
    }

    let base = cfg.hf_api_base.trim_end_matches('/');
    let url = format!(
        "{base}/api/models?search={}&limit={limit}&sort=downloads&direction=-1&full=true&blobs=true",
        urlencoding::encode(query.trim())
    );
    let mut req = client.get(&url).timeout(Duration::from_secs(15));
    if let Some(tok) = &cfg.hf_token {
        req = req.bearer_auth(tok);
    }

    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            let items = resp
                .json::<Vec<Value>>()
                .await
                .with_context(|| format!("decoding HF search response from {url}"))?;
            let parsed: Vec<HfModelSummary> = items
                .into_iter()
                .filter_map(|v| parse_hf_model_summary(&v, None))
                .collect();
            save_catalog_cache(cfg, &parsed);
            Ok(parsed)
        }
        Ok(resp) => {
            let status = resp.status();
            if let Some(cached) = search_offline_caches(cfg, query, limit) {
                return Ok(cached);
            }
            bail!("Hugging Face search returned HTTP {} for {url}", status.as_u16());
        }
        Err(err) => {
            if let Some(cached) = search_offline_caches(cfg, query, limit) {
                return Ok(cached);
            }
            Err(err).with_context(|| format!("searching Hugging Face at {url}"))
        }
    }
}

/// Fetch full repository metadata and file tree sizes/checksums for `repo_id`.
pub async fn fetch_model_details(
    client: &Client,
    cfg: &HubConfig,
    repo_id: &str,
) -> Result<HfModelSummary> {
    let repo = strip_hf_prefix(repo_id);
    if cfg.offline {
        if let Some(cached) = search_offline_caches(cfg, &repo, 20) {
            if let Some(exact) = cached.into_iter().find(|m| m.id.eq_ignore_ascii_case(&repo)) {
                return Ok(exact);
            }
        }
        bail!("offline mode enabled and '{repo}' is not in the local cache");
    }

    let base = cfg.hf_api_base.trim_end_matches('/');
    let meta_url = format!("{base}/api/models/{repo}?blobs=true");
    let mut req = client.get(&meta_url).timeout(Duration::from_secs(15));
    if let Some(tok) = &cfg.hf_token {
        req = req.bearer_auth(tok);
    }

    let meta_resp = match req.send().await {
        Ok(r) if r.status().is_success() => r.json::<Value>().await?,
        Ok(r) => {
            if let Some(cached) = search_offline_caches(cfg, &repo, 20) {
                if let Some(exact) = cached.into_iter().find(|m| m.id.eq_ignore_ascii_case(&repo)) {
                    return Ok(exact);
                }
            }
            bail!(
                "Hugging Face metadata lookup failed (HTTP {}) for {repo}",
                r.status().as_u16()
            );
        }
        Err(err) => {
            if let Some(cached) = search_offline_caches(cfg, &repo, 20) {
                if let Some(exact) = cached.into_iter().find(|m| m.id.eq_ignore_ascii_case(&repo)) {
                    return Ok(exact);
                }
            }
            return Err(err).with_context(|| format!("fetching HF metadata for {repo}"));
        }
    };

    let sibling_files = parse_hf_files_from_siblings(&meta_resp);
    let need_tree = sibling_files.is_empty() || sibling_files.iter().all(|f| f.size_bytes == 0);
    let tree_files = if need_tree {
        let tree_url = format!("{base}/api/models/{repo}/tree/main?recursive=true");
        let mut tree_req = client.get(&tree_url).timeout(Duration::from_secs(15));
        if let Some(tok) = &cfg.hf_token {
            tree_req = tree_req.bearer_auth(tok);
        }
        match tree_req.send().await {
            Ok(tr) if tr.status().is_success() => tr
                .json::<Value>()
                .await
                .ok()
                .map(|v| parse_hf_files_from_tree(&v)),
            _ => None,
        }
    } else {
        None
    };

    let mut summary = parse_hf_model_summary(&meta_resp, tree_files)
        .ok_or_else(|| anyhow!("invalid Hugging Face metadata payload for {repo}"))?;

    if summary.context_length.is_none()
        && summary.files.iter().any(|f| f.path == "config.json")
    {
        let cfg_url = format!("{}/{repo}/raw/main/config.json", cfg.hf_cdn_base.trim_end_matches('/'));
        let mut cfg_req = client.get(&cfg_url).timeout(Duration::from_secs(6));
        if let Some(tok) = &cfg.hf_token {
            cfg_req = cfg_req.bearer_auth(tok);
        }
        if let Ok(resp) = cfg_req.send().await {
            if resp.status().is_success() {
                if let Ok(cfg_json) = resp.json::<Value>().await {
                    summary.context_length = extract_context_from_hf_json(&json!({ "config": cfg_json }));
                }
            }
        }
    }

    save_catalog_cache(cfg, std::slice::from_ref(&summary));
    Ok(summary)
}

fn strip_hf_prefix(input: &str) -> String {
    let s = input.trim();
    let s = s
        .strip_prefix("https://huggingface.co/")
        .or_else(|| s.strip_prefix("http://huggingface.co/"))
        .or_else(|| s.strip_prefix("hf.co/"))
        .unwrap_or(s);
    s.trim_matches('/').to_string()
}

/// Resolve an Ollama library tag against the Ollama registry manifest API (with
/// offline heuristic sizing fallback).
pub async fn resolve_ollama_tag(
    client: &Client,
    cfg: &HubConfig,
    tag_input: &str,
) -> Result<OllamaModelSpec> {
    let canonical = normalize_ollama_tag(tag_input).unwrap_or_else(|| {
        let t = tag_input.trim();
        if t.contains(':') {
            t.to_string()
        } else {
            format!("{t}:latest")
        }
    });
    let (name_part, tag_part) = canonical
        .split_once(':')
        .unwrap_or((canonical.as_str(), "latest"));
    let (param_label, params_raw, _) = parse_param_info(&canonical);
    let quant = extract_ollama_tag_quant(tag_part);

    if !cfg.offline {
        let base = cfg.ollama_registry_base.trim_end_matches('/');
        let url = format!(
            "{base}/v2/library/{}/manifests/{}",
            urlencoding::encode(name_part),
            urlencoding::encode(tag_part)
        );
        if let Ok(resp) = client
            .get(&url)
            .header(
                "Accept",
                "application/vnd.docker.distribution.manifest.v2+json",
            )
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(manifest) = resp.json::<Value>().await {
                    let config_size = manifest
                        .get("config")
                        .and_then(|c| c.get("size"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let mut layers_size = 0u64;
                    let mut model_digest = None;
                    if let Some(layers) = manifest.get("layers").and_then(|v| v.as_array()) {
                        for l in layers {
                            layers_size = layers_size
                                .saturating_add(l.get("size").and_then(|v| v.as_u64()).unwrap_or(0));
                            if l.get("mediaType").and_then(|v| v.as_str())
                                == Some("application/vnd.ollama.image.model")
                            {
                                model_digest = l
                                    .get("digest")
                                    .and_then(|v| v.as_str())
                                    .map(ToString::to_string);
                            }
                        }
                    }
                    let total = config_size.saturating_add(layers_size);
                    return Ok(OllamaModelSpec {
                        tag: canonical,
                        size_bytes: (total > 0).then_some(total),
                        digest: model_digest,
                        parameter_count: param_label,
                        quant,
                        context_length: Some(8192),
                        from_registry: true,
                    });
                }
            }
        }
    }

    let fallback_bytes = params_raw.map(|p| (p as f64 * quant_bytes_per_param(quant.as_deref())) as u64);
    Ok(OllamaModelSpec {
        tag: canonical,
        size_bytes: fallback_bytes,
        digest: None,
        parameter_count: param_label,
        quant,
        context_length: Some(8192),
        from_registry: false,
    })
}

pub(crate) fn extract_ollama_tag_quant(tag: &str) -> Option<String> {
    let synthetic = format!("model-{tag}.gguf");
    extract_gguf_quant(&synthetic)
}

fn extract_mlx_quant(id: &str) -> Option<String> {
    let lower = id.to_ascii_lowercase();
    for bit in ["2bit", "3bit", "4bit", "6bit", "8bit", "bf16", "fp16"] {
        if lower.contains(bit) {
            return Some(bit.to_string());
        }
    }
    None
}

fn is_embedding_summary(summary: &HfModelSummary) -> bool {
    let id_l = summary.id.to_ascii_lowercase();
    matches!(
        summary.pipeline_tag.as_deref(),
        Some("feature-extraction" | "sentence-similarity")
    ) || summary
        .tags
        .iter()
        .any(|t| t == "sentence-transformers" || t == "embeddings")
        || id_l.contains("embed")
        || id_l.contains("bge-")
}

/// Resolve an arbitrary model identifier (HF repo `owner/repo[:quant]`, HF URL,
/// Ollama tag `llama3.2:latest`, or search query) into a concrete `ResolvedModel`.
pub async fn resolve_model(
    client: &Client,
    cfg: &HubConfig,
    input: &str,
    preferred_quant: Option<&str>,
    preferred_engine: Option<TargetEngine>,
) -> Result<ResolvedModel> {
    let trimmed = strip_hf_prefix(input);
    if trimmed.is_empty() {
        bail!("model id must not be empty");
    }

    // Explicit Ollama syntax (`ollama:...`, `library/...`, or `<name>:<tag>` without `/`)
    if let Some(ollama_tag) = normalize_ollama_tag(input) {
        let prefer_non_ollama = matches!(
            preferred_engine,
            Some(
                TargetEngine::LlamaCpp
                    | TargetEngine::LlamaSwap
                    | TargetEngine::Omlx
                    | TargetEngine::Vllm
                    | TargetEngine::LmStudio
                    | TargetEngine::Mtplx
            )
        );
        if !prefer_non_ollama || input.trim_start().starts_with("ollama") {
            let spec = resolve_ollama_tag(client, cfg, &ollama_tag).await?;
            let bytes = spec.size_bytes.unwrap_or(0);
            let ctx = spec.context_length.unwrap_or(8192);
            let (_, params_raw, _) = parse_param_info(&spec.tag);
            let mem_gb = estimate_memory_gb(bytes, ctx, params_raw, spec.quant.as_deref());
            return Ok(ResolvedModel {
                query: input.to_string(),
                logical_name: derive_logical_model_name(&spec.tag, None),
                display_id: spec.tag.clone(),
                format: ModelFormat::Ollama,
                quant: spec.quant,
                download_bytes: bytes,
                estimated_memory_gb: mem_gb,
                context: ctx,
                parameters_raw: params_raw,
                is_embedding: spec.tag.to_ascii_lowercase().contains("embed"),
                source: ModelSource::Ollama {
                    tag: spec.tag,
                    digest: spec.digest,
                },
                available_quants: Vec::new(),
            });
        }
    }

    if preferred_engine == Some(TargetEngine::Ollama) && !trimmed.contains('/') {
        let spec = resolve_ollama_tag(client, cfg, &trimmed).await?;
        let bytes = spec.size_bytes.unwrap_or(0);
        let ctx = spec.context_length.unwrap_or(8192);
        let (_, params_raw, _) = parse_param_info(&spec.tag);
        let mem_gb = estimate_memory_gb(bytes, ctx, params_raw, spec.quant.as_deref());
        return Ok(ResolvedModel {
            query: input.to_string(),
            logical_name: derive_logical_model_name(&spec.tag, None),
            display_id: spec.tag.clone(),
            format: ModelFormat::Ollama,
            quant: spec.quant,
            download_bytes: bytes,
            estimated_memory_gb: mem_gb,
            context: ctx,
            parameters_raw: params_raw,
            is_embedding: spec.tag.to_ascii_lowercase().contains("embed"),
            source: ModelSource::Ollama {
                tag: spec.tag,
                digest: spec.digest,
            },
            available_quants: Vec::new(),
        });
    }

    // Direct `owner/repo` or `owner/repo:quant`
    let (repo_or_query, inline_quant) = if let Some((lhs, rhs)) = trimmed.split_once(':') {
        if lhs.contains('/') {
            (lhs.to_string(), Some(rhs.to_string()))
        } else {
            (lhs.replace('-', " "), Some(rhs.to_string()))
        }
    } else {
        (trimmed.clone(), None)
    };
    let effective_quant = preferred_quant.or(inline_quant.as_deref());

    let summary = if repo_or_query.contains('/') {
        fetch_model_details(client, cfg, &repo_or_query).await?
    } else {
        let want_mlx = preferred_engine == Some(TargetEngine::Omlx);
        let search_q = if want_mlx && !repo_or_query.to_ascii_lowercase().contains("mlx") {
            format!("{repo_or_query} mlx")
        } else if !want_mlx && !repo_or_query.to_ascii_lowercase().contains("gguf") {
            format!("{repo_or_query} gguf")
        } else {
            repo_or_query.clone()
        };
        let mut results = search_models(client, cfg, &search_q, 10).await?;
        if results.is_empty() && search_q != repo_or_query {
            results = search_models(client, cfg, &repo_or_query, 10).await?;
        }
        let picked = pick_search_candidate(&results, preferred_engine)
            .ok_or_else(|| anyhow!("no Hugging Face model found matching '{input}'"))?;
        if picked.files.is_empty() && !cfg.offline {
            fetch_model_details(client, cfg, &picked.id).await?
        } else {
            picked
        }
    };

    resolved_from_summary(input, &summary, effective_quant)
}

fn pick_search_candidate(
    candidates: &[HfModelSummary],
    preferred_engine: Option<TargetEngine>,
) -> Option<HfModelSummary> {
    if candidates.is_empty() {
        return None;
    }
    let want_format = match preferred_engine {
        Some(TargetEngine::Omlx) => Some(ModelFormat::Mlx),
        Some(TargetEngine::LlamaCpp | TargetEngine::LlamaSwap) => Some(ModelFormat::Gguf),
        Some(TargetEngine::Vllm) => Some(ModelFormat::Safetensors),
        None => Some(ModelFormat::Gguf),
        _ => None,
    };
    if let Some(fmt) = want_format {
        if let Some(found) = candidates.iter().find(|c| c.format == fmt) {
            return Some(found.clone());
        }
    }
    Some(candidates[0].clone())
}

/// Convert a detailed `HfModelSummary` + optional quant into a `ResolvedModel`.
pub fn resolved_from_summary(
    query: &str,
    summary: &HfModelSummary,
    preferred_quant: Option<&str>,
) -> Result<ResolvedModel> {
    let is_embedding = is_embedding_summary(summary);
    match summary.format {
        ModelFormat::Gguf => {
            let variants = if summary.quant_variants.is_empty() {
                parse_gguf_variants(&summary.files)
            } else {
                summary.quant_variants.clone()
            };
            let chosen = select_gguf_variant(&variants, preferred_quant)?;
            let primary_file = chosen
                .files
                .first()
                .map(|f| f.path.clone())
                .ok_or_else(|| anyhow!("GGUF variant {} has no files", chosen.quant))?;
            let download_bytes = chosen.total_bytes;
            let context = summary.context_length.unwrap_or(8192);
            let mem_gb = estimate_memory_gb(
                download_bytes,
                context,
                summary.parameters_raw,
                Some(&chosen.quant),
            );
            Ok(ResolvedModel {
                query: query.to_string(),
                logical_name: derive_logical_model_name(&summary.id, Some(&chosen.quant)),
                display_id: summary.id.clone(),
                format: ModelFormat::Gguf,
                quant: Some(chosen.quant.clone()),
                download_bytes,
                estimated_memory_gb: mem_gb,
                context,
                parameters_raw: summary.parameters_raw,
                is_embedding,
                source: ModelSource::HuggingFace {
                    repo_id: summary.id.clone(),
                    revision: "main".to_string(),
                    files: chosen.files.clone(),
                    primary_file,
                },
                available_quants: variants,
            })
        }
        ModelFormat::Mlx | ModelFormat::Safetensors => {
            let files: Vec<RepoFile> = summary
                .files
                .iter()
                .filter(|f| is_safetensors_weight_or_config(&f.path))
                .cloned()
                .collect();
            let file_sum: u64 = files.iter().map(|f| f.size_bytes).sum();
            let download_bytes = if file_sum > 0 {
                file_sum
            } else {
                summary.total_bytes.unwrap_or(0)
            };
            let quant = extract_mlx_quant(&summary.id).or_else(|| preferred_quant.map(ToString::to_string));
            let context = summary.context_length.unwrap_or(32768);
            let mem_gb = estimate_memory_gb(
                download_bytes,
                context,
                summary.parameters_raw,
                quant.as_deref(),
            );
            Ok(ResolvedModel {
                query: query.to_string(),
                logical_name: derive_logical_model_name(&summary.id, None),
                display_id: summary.id.clone(),
                format: summary.format,
                quant,
                download_bytes,
                estimated_memory_gb: mem_gb,
                context,
                parameters_raw: summary.parameters_raw,
                is_embedding,
                source: ModelSource::HuggingFace {
                    repo_id: summary.id.clone(),
                    revision: "main".to_string(),
                    files,
                    primary_file: ".".to_string(),
                },
                available_quants: Vec::new(),
            })
        }
        ModelFormat::Ollama => bail!("unexpected Ollama format in HF summary"),
    }
}


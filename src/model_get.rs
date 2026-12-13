//! Model resolution, Hugging Face search & catalog, resumable weight downloads,
//! safe engine installation, cluster placement, and completion verification.
//!
//! Used by both `cuttle model get <id>` (#7) and the TUI HF model browser (#27).

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use regex::Regex;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use serde_yaml_ng::Value as YamlValue;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::net::TcpListener as StdTcpListener;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::cluster_edit::{add_host, add_model, set_tier, Change};
use crate::controller::adapters::{adapter_for, ensure_v1, strip_v1};
use crate::engines::{install_llama_cpp, install_llama_cpp_from_release, Release};
use crate::fit::cluster_hosts_from_site;
use crate::model_families::{classify_family, family_defaults, Family};
use crate::proc;
use crate::render::render_all;
use crate::schema::{load_and_validate, validate_site, Site};

pub const DEFAULT_HF_API_BASE: &str = "https://huggingface.co";
pub const DEFAULT_HF_CDN_BASE: &str = "https://huggingface.co";
pub const DEFAULT_OLLAMA_REGISTRY_BASE: &str = "https://registry.ollama.ai";
pub const DEFAULT_OLLAMA_API_BASE: &str = "http://127.0.0.1:11434";

const PREFERRED_QUANT_ORDER: &[&str] = &[
    "Q4_K_M",
    "Q4_K_S",
    "IQ4_XS",
    "IQ4_NL",
    "UD-Q4_K_XL",
    "Q4_0",
    "Q5_K_M",
    "Q5_K_S",
    "Q6_K",
    "Q8_0",
    "Q3_K_M",
    "Q3_K_L",
    "Q3_K_S",
    "Q2_K",
    "BF16",
    "FP16",
    "F16",
    "F32",
];

/// Channel sender used to stream live download progress updates to CLI or TUI.
pub type ProgressSender = mpsc::UnboundedSender<DownloadProgress>;

/// Configuration for Hugging Face, Ollama, local storage, and offline cache paths.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubConfig {
    pub hf_api_base: String,
    pub hf_cdn_base: String,
    pub ollama_registry_base: String,
    pub ollama_api_base: String,
    pub models_dir: PathBuf,
    pub engines_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub llmfit_cache_path: Option<PathBuf>,
    pub hf_token: Option<String>,
    pub offline: bool,
}

impl Default for HubConfig {
    fn default() -> Self {
        let home = proc::home_dir();
        let cuttle_root = home.join(".cuttle");
        let models_dir = std::env::var("CUTTLE_MODELS_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| proc::expand_tilde(s.trim()))
            .unwrap_or_else(|| cuttle_root.join("models"));
        let engines_dir = std::env::var("CUTTLE_ENGINES_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| proc::expand_tilde(s.trim()))
            .unwrap_or_else(|| cuttle_root.join("engines"));
        let cache_dir = std::env::var("CUTTLE_CACHE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| proc::expand_tilde(s.trim()))
            .unwrap_or_else(|| cuttle_root.join("cache"));
        let hf_token = std::env::var("HF_TOKEN")
            .ok()
            .or_else(|| std::env::var("HUGGING_FACE_HUB_TOKEN").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self {
            hf_api_base: std::env::var("CUTTLE_HF_API_BASE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_HF_API_BASE.to_string()),
            hf_cdn_base: std::env::var("CUTTLE_HF_CDN_BASE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_HF_CDN_BASE.to_string()),
            ollama_registry_base: std::env::var("CUTTLE_OLLAMA_REGISTRY_BASE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_OLLAMA_REGISTRY_BASE.to_string()),
            ollama_api_base: std::env::var("CUTTLE_OLLAMA_API_BASE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_OLLAMA_API_BASE.to_string()),
            models_dir,
            engines_dir,
            cache_dir,
            llmfit_cache_path: default_llmfit_cache_path(&home),
            hf_token,
            offline: false,
        }
    }
}

impl HubConfig {
    /// Construct an isolated config rooted at `root_dir`, pointing all HTTP endpoints
    /// at `base_url` (for mock-HTTP tests).
    pub fn with_base_url(base_url: impl Into<String>, root_dir: &Path) -> Self {
        let base = base_url.into().trim_end_matches('/').to_string();
        Self {
            hf_api_base: base.clone(),
            hf_cdn_base: base.clone(),
            ollama_registry_base: base.clone(),
            ollama_api_base: base,
            models_dir: root_dir.join("models"),
            engines_dir: root_dir.join("engines"),
            cache_dir: root_dir.join("cache"),
            llmfit_cache_path: Some(root_dir.join("hf_models_cache.json")),
            hf_token: None,
            offline: false,
        }
    }
}

fn default_llmfit_cache_path(home: &Path) -> Option<PathBuf> {
    let candidates = [
        home.join("Library")
            .join("Application Support")
            .join("llmfit")
            .join("hf_models_cache.json"),
        home.join(".local")
            .join("share")
            .join("llmfit")
            .join("hf_models_cache.json"),
        home.join(".cache")
            .join("llmfit")
            .join("hf_models_cache.json"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

/// Artifact packaging format for a resolved model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFormat {
    Gguf,
    Mlx,
    Safetensors,
    Ollama,
}

impl fmt::Display for ModelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gguf => write!(f, "gguf"),
            Self::Mlx => write!(f, "mlx"),
            Self::Safetensors => write!(f, "safetensors"),
            Self::Ollama => write!(f, "ollama"),
        }
    }
}

impl FromStr for ModelFormat {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "gguf" => Ok(Self::Gguf),
            "mlx" => Ok(Self::Mlx),
            "safetensors" | "hf" | "transformers" => Ok(Self::Safetensors),
            "ollama" => Ok(Self::Ollama),
            other => bail!("unknown model format '{other}'"),
        }
    }
}

/// Target inference engine / cuttle backend kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetEngine {
    LlamaCpp,
    LlamaSwap,
    Ollama,
    Omlx,
    LmStudio,
    Vllm,
    Mtplx,
}

impl TargetEngine {
    /// Cuttle `cluster.yaml` backend key for this engine.
    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::LlamaCpp => "llama_cpp",
            Self::LlamaSwap => "llama_swap",
            Self::Ollama => "ollama",
            Self::Omlx => "omlx",
            Self::LmStudio => "lmstudio",
            Self::Vllm => "vllm",
            Self::Mtplx => "mtplx",
        }
    }

    /// Primary local CLI binary name associated with this engine, if any.
    pub fn binary_name(&self) -> Option<&'static str> {
        match self {
            Self::LlamaCpp => Some("llama-server"),
            Self::LlamaSwap => Some("llama-swap"),
            Self::Ollama => Some("ollama"),
            Self::Omlx => Some("omlx"),
            Self::LmStudio => Some("lms"),
            Self::Vllm => Some("vllm"),
            Self::Mtplx => Some("mtplx"),
        }
    }
}

impl fmt::Display for TargetEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.backend_name())
    }
}

impl FromStr for TargetEngine {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "llama_cpp" | "llama-cpp" | "llama.cpp" | "llama-server" | "llamacpp" => {
                Ok(Self::LlamaCpp)
            }
            "llama_swap" | "llama-swap" | "llamaswap" => Ok(Self::LlamaSwap),
            "ollama" => Ok(Self::Ollama),
            "omlx" => Ok(Self::Omlx),
            "lmstudio" | "lm-studio" | "lm_studio" => Ok(Self::LmStudio),
            "vllm" => Ok(Self::Vllm),
            "mtplx" => Ok(Self::Mtplx),
            other => bail!(
                "unknown engine '{other}' (expected llama_cpp, llama_swap, ollama, omlx, lmstudio, vllm, or mtplx)"
            ),
        }
    }
}

/// A file entry inside a Hugging Face model repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoFile {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: Option<String>,
}

/// A grouped GGUF quantization variant (single file or multi-part shards).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GgufQuantVariant {
    pub quant: String,
    pub files: Vec<RepoFile>,
    pub total_bytes: u64,
    pub is_split: bool,
}

/// Hugging Face repository summary returned by catalog search or detail fetch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HfModelSummary {
    pub id: String,
    pub author: Option<String>,
    pub downloads: u64,
    pub likes: u64,
    pub tags: Vec<String>,
    pub library_name: Option<String>,
    pub pipeline_tag: Option<String>,
    pub format: ModelFormat,
    pub parameter_count: Option<String>,
    pub parameters_raw: Option<u64>,
    pub is_moe: bool,
    #[serde(default)]
    pub active_parameters: Option<u64>,
    pub context_length: Option<u64>,
    pub quant_variants: Vec<GgufQuantVariant>,
    pub total_bytes: Option<u64>,
    pub files: Vec<RepoFile>,
    pub release_date: Option<String>,
    pub from_cache: bool,
}

/// Resolved Ollama library tag metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OllamaModelSpec {
    pub tag: String,
    pub size_bytes: Option<u64>,
    pub digest: Option<String>,
    pub parameter_count: Option<String>,
    pub quant: Option<String>,
    pub context_length: Option<u64>,
    pub from_registry: bool,
}

/// Source descriptor for downloading or pulling a model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ModelSource {
    HuggingFace {
        repo_id: String,
        revision: String,
        files: Vec<RepoFile>,
        primary_file: String,
    },
    Ollama {
        tag: String,
        digest: Option<String>,
    },
}

/// Fully resolved model candidate ready for install planning.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResolvedModel {
    pub query: String,
    pub logical_name: String,
    pub display_id: String,
    pub format: ModelFormat,
    pub quant: Option<String>,
    pub download_bytes: u64,
    pub estimated_memory_gb: f64,
    pub context: u64,
    pub parameters_raw: Option<u64>,
    pub is_embedding: bool,
    pub source: ModelSource,
    pub available_quants: Vec<GgufQuantVariant>,
}

/// Overrides controlling how an install plan is constructed.
#[derive(Debug, Clone, Default)]
pub struct PlanOptions {
    pub target_host: Option<String>,
    pub engine: Option<TargetEngine>,
    pub model_name: Option<String>,
    pub context: Option<u64>,
    pub tier: Option<String>,
}

/// Description of a missing engine and how to install or configure it safely.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MissingEngineInfo {
    pub engine: TargetEngine,
    pub binary_name: String,
    pub auto_installable: bool,
    pub install_target: Option<PathBuf>,
    pub guidance: String,
}

/// Previewable installation plan confirmed by CLI (`--yes` / prompt) or TUI (#27).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InstallPlan {
    pub model_name: String,
    pub model_id: String,
    pub format: ModelFormat,
    pub quant: Option<String>,
    pub target_host: String,
    pub target_host_is_local: bool,
    pub engine: TargetEngine,
    pub backend_key: String,
    pub download_bytes: u64,
    pub estimated_memory_gb: f64,
    pub context: u64,
    pub available_disk_bytes: Option<u64>,
    pub host_memory_gb: Option<f64>,
    pub host_ceiling_gb: Option<f64>,
    pub missing_engine: Option<MissingEngineInfo>,
    pub existing_engine_path: Option<PathBuf>,
    pub dest_path: PathBuf,
    pub files: Vec<RepoFile>,
    pub source: ModelSource,
    pub tier: Option<String>,
    pub parameters_raw: Option<u64>,
    pub is_embedding: bool,
    pub warnings: Vec<String>,
}

/// Current stage of a model weight download or Ollama pull.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Pending,
    Resuming,
    Downloading,
    Verifying,
    Pulling,
    Completed,
    Failed(String),
}

impl fmt::Display for DownloadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Resuming => write!(f, "resuming"),
            Self::Downloading => write!(f, "downloading"),
            Self::Verifying => write!(f, "verifying"),
            Self::Pulling => write!(f, "pulling"),
            Self::Completed => write!(f, "completed"),
            Self::Failed(msg) => write!(f, "failed: {msg}"),
        }
    }
}

/// Live progress update emitted during weight streaming or Ollama pull.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub file: String,
    pub file_index: usize,
    pub total_files: usize,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: f64,
    pub status: DownloadStatus,
}

/// Outcome of ensuring an engine is available without clobbering existing installs.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEnsureOutcome {
    AlreadyPresent {
        engine: TargetEngine,
        location: String,
        path: Option<PathBuf>,
    },
    Installed {
        engine: TargetEngine,
        path: PathBuf,
    },
    GuidanceRequired {
        info: MissingEngineInfo,
    },
}

/// Outcome of downloading model weights or pulling an Ollama model.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadOutcome {
    pub dest_path: PathBuf,
    pub downloaded_files: Vec<PathBuf>,
    pub total_bytes: u64,
    pub resumed: bool,
    pub actual_memory_gb: f64,
    pub actual_context: u64,
}

/// Options controlling `place_and_apply` and `load_and_verify`.
#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub render: bool,
    pub rendered_dir: Option<PathBuf>,
    pub controller_url: Option<String>,
    pub router_url: Option<String>,
    pub supervised_port: Option<u16>,
    pub engine_binary: Option<PathBuf>,
    pub start_supervised_if_no_controller: bool,
    pub load_wait_ms: u64,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            render: true,
            rendered_dir: None,
            controller_url: None,
            router_url: None,
            supervised_port: None,
            engine_binary: None,
            start_supervised_if_no_controller: true,
            load_wait_ms: 60_000,
        }
    }
}

/// Result of writing placement and applying config to rendered files / control plane.
#[derive(Debug, Clone)]
pub struct PlacementOutcome {
    pub change: Change,
    pub host_backend_added: bool,
    pub tier_added: Option<String>,
    pub rendered_files: Vec<PathBuf>,
    pub controller_reloaded: bool,
    pub router_reloaded: bool,
    pub placement_model_id: String,
    pub memory_gb: f64,
    pub context: u64,
}

/// Result of triggering model load and running a minimal completion probe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VerifyOutcome {
    pub loaded: bool,
    pub completion_ok: bool,
    pub endpoint: String,
    pub latency_ms: u64,
    pub response_preview: Option<String>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Quantization, naming, and memory/context helpers
// ---------------------------------------------------------------------------

fn quant_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[-_./])((?:UD-)?(?:IQ[1-4]_(?:XXS|XS|S|M|NL)|Q[2-8]_(?:K_(?:XL|L|M|S)|K|0_4_[48]|0_8_8|[01])|MXFP4_MOE|MXFP4|TQ[12]_0|BF16|FP16|F16|F32))(?:[-_.]|$)",
        )
        .expect("valid quant regex")
    })
}

fn shard_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[-_.](\d{5})-of-(\d{5})\.gguf$").expect("valid shard regex")
    })
}

fn param_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[-_/:])(\d+(?:\.\d+)?)\s*([bm])(?:[-_/:A-Z]|$)").expect("param regex")
    })
}

fn moe_active_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[-_/])a(\d+(?:\.\d+)?)[bm](?:[-_/]|$)").expect("moe regex"))
}

/// Returns true if `path` refers to a multimodal projector GGUF (`mmproj*.gguf`).
pub fn is_mmproj_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    name.starts_with("mmproj") || name.contains("-mmproj-") || name.contains("_mmproj_")
}

/// Extract a normalized GGUF quantization label (e.g. `Q4_K_M`, `IQ4_XS`, `Q8_0`)
/// from a GGUF file path (supporting split shards and quant subdirectories).
pub fn extract_gguf_quant(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    if !lower.ends_with(".gguf") {
        return None;
    }
    let clean = shard_regex().replace(path, ".gguf");
    let filename = clean.rsplit('/').next().unwrap_or(&clean);
    let stem = filename
        .strip_suffix(".gguf")
        .or_else(|| filename.strip_suffix(".GGUF"))
        .unwrap_or(filename);

    if let Some(caps) = quant_regex().captures(stem) {
        return caps.get(1).map(|m| m.as_str().to_ascii_uppercase());
    }

    // Fallback: inspect parent directory segments (e.g. `Q4_K_M/model-00001-of-00002.gguf`).
    let mut parts: Vec<&str> = clean.split('/').collect();
    if parts.len() > 1 {
        parts.pop();
        for seg in parts.into_iter().rev() {
            if let Some(caps) = quant_regex().captures(seg) {
                return caps.get(1).map(|m| m.as_str().to_ascii_uppercase());
            }
        }
    }
    None
}

fn shard_info(path: &str) -> (String, u32) {
    if let Some(caps) = shard_regex().captures(path) {
        let idx = caps
            .get(1)
            .and_then(|m| m.as_str().parse::<u32>().ok())
            .unwrap_or(0);
        let base = shard_regex().replace(path, ".gguf").into_owned();
        (base, idx)
    } else {
        (path.to_string(), 0)
    }
}

fn quant_rank(quant: &str) -> usize {
    let upper = quant.to_ascii_uppercase();
    PREFERRED_QUANT_ORDER
        .iter()
        .position(|q| *q == upper)
        .unwrap_or(PREFERRED_QUANT_ORDER.len())
}

/// Group repository `.gguf` files into sorted quantization variants, merging
/// multi-part shards and excluding `mmproj` files.
pub fn parse_gguf_variants(files: &[RepoFile]) -> Vec<GgufQuantVariant> {
    let mut grouped: BTreeMap<(String, String), Vec<(u32, RepoFile)>> = BTreeMap::new();

    for f in files {
        if !f.path.to_ascii_lowercase().ends_with(".gguf") || is_mmproj_file(&f.path) {
            continue;
        }
        let quant = extract_gguf_quant(&f.path).unwrap_or_else(|| "GGUF".to_string());
        let (base_key, idx) = shard_info(&f.path);
        grouped
            .entry((quant, base_key))
            .or_default()
            .push((idx, f.clone()));
    }

    let mut variants: Vec<GgufQuantVariant> = grouped
        .into_iter()
        .map(|((quant, _), mut items)| {
            items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
            let is_split = items.len() > 1;
            let files: Vec<RepoFile> = items.into_iter().map(|(_, f)| f).collect();
            let total_bytes = files.iter().map(|f| f.size_bytes).sum();
            GgufQuantVariant {
                quant,
                files,
                total_bytes,
                is_split,
            }
        })
        .collect();

    variants.sort_by(|a, b| {
        quant_rank(&a.quant)
            .cmp(&quant_rank(&b.quant))
            .then_with(|| a.is_split.cmp(&b.is_split))
            .then_with(|| a.total_bytes.cmp(&b.total_bytes))
            .then_with(|| a.quant.cmp(&b.quant))
    });
    variants
}

/// Select the requested quantization variant (case-insensitive) or the best default
/// quantization (`Q4_K_M` preferred).
pub fn select_gguf_variant<'a>(
    variants: &'a [GgufQuantVariant],
    preferred_quant: Option<&str>,
) -> Result<&'a GgufQuantVariant> {
    if variants.is_empty() {
        bail!("no GGUF weight files found in repository");
    }
    let Some(req) = preferred_quant.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(&variants[0]);
    };
    let req_upper = req.to_ascii_uppercase();
    if let Some(exact) = variants
        .iter()
        .find(|v| v.quant.eq_ignore_ascii_case(&req_upper))
    {
        return Ok(exact);
    }
    if let Some(partial) = variants
        .iter()
        .find(|v| v.quant.to_ascii_uppercase().contains(&req_upper))
    {
        return Ok(partial);
    }
    let avail: Vec<&str> = variants.iter().map(|v| v.quant.as_str()).collect();
    bail!(
        "quantization '{req}' not available (found: {})",
        avail.join(", ")
    );
}

/// Normalize an Ollama model reference into a canonical `name:tag` form, or `None`
/// if the input looks like a Hugging Face repo path (`owner/repo`).
pub fn normalize_ollama_tag(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("ollama://")
        .or_else(|| trimmed.strip_prefix("ollama:"))
        .or_else(|| trimmed.strip_prefix("https://registry.ollama.ai/library/"))
        .or_else(|| trimmed.strip_prefix("registry.ollama.ai/library/"))
        .or_else(|| trimmed.strip_prefix("library/"));

    if let Some(s) = stripped {
        let s = s.trim_matches('/');
        if s.is_empty() {
            return None;
        }
        return Some(if s.contains(':') {
            s.to_string()
        } else {
            format!("{s}:latest")
        });
    }

    if trimmed.contains('/') {
        return None;
    }
    if trimmed.contains(':') {
        return Some(trimmed.to_string());
    }
    None
}

fn parse_param_info(text: &str) -> (Option<String>, Option<u64>, bool) {
    let is_moe = moe_active_regex().is_match(text) || text.to_ascii_lowercase().contains("moe");
    if let Some(caps) = param_regex().captures(text) {
        let num_str = caps.get(1).map(|m| m.as_str()).unwrap_or("0");
        let unit = caps
            .get(2)
            .map(|m| m.as_str().to_ascii_uppercase())
            .unwrap_or_else(|| "B".to_string());
        if let Ok(num) = num_str.parse::<f64>() {
            let mult = if unit == "M" { 1e6 } else { 1e9 };
            let raw = (num * mult) as u64;
            let label = if (num.fract()).abs() < 1e-6 {
                format!("{}{unit}", num as u64)
            } else {
                format!("{num}{unit}")
            };
            return (Some(label), Some(raw), is_moe);
        }
    }
    (None, None, is_moe)
}

fn parse_active_param_raw(text: &str) -> Option<u64> {
    let caps = moe_active_regex().captures(text)?;
    let num: f64 = caps.get(1)?.as_str().parse().ok()?;
    let matched = caps.get(0)?.as_str().to_ascii_lowercase();
    let mult = if matched.contains('m') && !matched.contains('b') {
        1e6
    } else {
        1e9
    };
    Some((num * mult) as u64)
}

fn quant_bytes_per_param(quant: Option<&str>) -> f64 {
    let q = quant.unwrap_or("Q4_K_M").to_ascii_uppercase();
    if q.contains("BF16") || q.contains("F16") || q.contains("FP16") || q.contains("16BIT") {
        2.0
    } else if q.contains("F32") {
        4.0
    } else if q.contains("Q8") || q.contains("8BIT") {
        1.05
    } else if q.contains("Q6") || q.contains("6BIT") {
        0.82
    } else if q.contains("Q5") || q.contains("5BIT") {
        0.72
    } else if q.contains("Q3") || q.contains("3BIT") {
        0.48
    } else if q.contains("Q2") || q.contains("2BIT") {
        0.35
    } else {
        0.58
    }
}

/// Estimate resident memory footprint in GiB from weight size, context length,
/// parameter count, and quantization.
pub fn estimate_memory_gb(
    weight_bytes: u64,
    context: u64,
    parameters_raw: Option<u64>,
    quant: Option<&str>,
) -> f64 {
    let gib = 1024_f64.powi(3);
    let bpp = quant_bytes_per_param(quant);
    let weights_gb = if weight_bytes > 0 {
        weight_bytes as f64 / gib
    } else if let Some(p) = parameters_raw {
        (p as f64 * bpp) / gib
    } else {
        4.0
    };

    let params_b = parameters_raw
        .map(|p| (p as f64) / 1e9)
        .unwrap_or_else(|| (weights_gb * gib / bpp) / 1e9)
        .max(0.5);

    // Approximate GQA fp16 KV cache footprint + runtime compute buffers.
    let kv_bytes_per_tok = params_b.powf(0.6) * 24_000.0;
    let kv_gb = ((context as f64) * kv_bytes_per_tok) / gib;
    let runtime_overhead_gb = (weights_gb * 0.08).clamp(0.15, 1.5);
    let total = (weights_gb + kv_gb + runtime_overhead_gb).max(0.1);
    (total * 100.0).round() / 100.0
}

/// Derive a clean `cluster.yaml` model key from an HF repo id or Ollama tag.
pub fn derive_logical_model_name(display_id: &str, quant: Option<&str>) -> String {
    let tail = display_id.rsplit('/').next().unwrap_or(display_id);
    let base = tail
        .trim()
        .trim_end_matches("-GGUF")
        .trim_end_matches("-gguf")
        .replace(':', "-");
    let mut slug = String::with_capacity(base.len());
    let mut prev_dash = false;
    for ch in base.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
            slug.push(c);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    let slug = if slug.is_empty() {
        "model".to_string()
    } else {
        slug
    };
    if let Some(q) = quant {
        let q_lower = q.to_ascii_lowercase().replace('_', "-");
        if !slug.contains(&q_lower) && !slug.ends_with("-latest") {
            return format!("{slug}-{q_lower}");
        }
    }
    slug
}

/// Format a byte count into a concise human-readable size string.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

// ---------------------------------------------------------------------------
// HTTP clients & caching
// ---------------------------------------------------------------------------

fn build_http_client(base_url: &str) -> Result<Client> {
    let mut builder = Client::builder()
        .user_agent(format!("cuttle/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60));
    if base_url.contains("127.0.0.1") || base_url.contains("localhost") {
        builder = builder.no_proxy();
    }
    builder.build().context("building HTTP client")
}

fn local_client() -> Result<Client> {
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

fn extract_context_from_hf_json(val: &Value) -> Option<u64> {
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

fn extract_ollama_tag_quant(tag: &str) -> Option<String> {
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

// ---------------------------------------------------------------------------
// Install Plan & Confirmation Preview
// ---------------------------------------------------------------------------

fn host_is_local_in_site(site: &Site, host: &str) -> bool {
    let Some(hmap) = site
        .hosts_map()
        .and_then(|h| h.get(YamlValue::from(host)))
        .and_then(|v| v.as_mapping())
    else {
        return true;
    };
    let Some(backends) = hmap
        .get(YamlValue::from("backend"))
        .and_then(|v| v.as_mapping())
    else {
        return true;
    };
    for bv in backends.values() {
        let Some(bm) = bv.as_mapping() else { continue };
        for key in ["control_url", "gateway_url"] {
            if let Some(u) = bm.get(YamlValue::from(key)).and_then(|v| v.as_str()) {
                if u.contains("127.0.0.1")
                    || u.contains("localhost")
                    || u.contains("host.docker.internal")
                {
                    return true;
                }
            }
        }
    }
    false
}

fn host_mem_and_ceiling(site: &Site, host: &str) -> (Option<f64>, Option<f64>) {
    let Some(hmap) = site
        .hosts_map()
        .and_then(|h| h.get(YamlValue::from(host)))
        .and_then(|v| v.as_mapping())
    else {
        return (None, None);
    };
    let mem = hmap.get(YamlValue::from("memory_gb")).and_then(|v| v.as_f64());
    let ceil = hmap
        .get(YamlValue::from("ceiling_gb"))
        .and_then(|v| v.as_f64())
        .or(mem);
    (mem, ceil)
}

fn host_has_backend(site: &Site, host: &str, name: &str) -> bool {
    site.host_backend(host, name).is_some()
}

fn choose_target_host(
    site: Option<&Site>,
    explicit_host: Option<&str>,
    needed_gb: f64,
    preferred_engine: Option<TargetEngine>,
) -> Result<(String, bool, Option<f64>, Option<f64>)> {
    let Some(site) = site else {
        let host = explicit_host.unwrap_or("primary").to_string();
        return Ok((host, true, None, None));
    };
    let hosts = site
        .hosts_map()
        .ok_or_else(|| anyhow!("cluster.yaml has no hosts"))?;
    if let Some(h) = explicit_host {
        if !hosts.contains_key(YamlValue::from(h)) {
            let names: Vec<&str> = hosts.keys().filter_map(|k| k.as_str()).collect();
            bail!("unknown host '{h}' (available: {})", names.join(", "));
        }
        let is_local = host_is_local_in_site(site, h);
        let (mem, ceil) = host_mem_and_ceiling(site, h);
        return Ok((h.to_string(), is_local, mem, ceil));
    }

    struct HostCandidate {
        score: i32,
        name: String,
        is_local: bool,
        mem: Option<f64>,
        ceil: Option<f64>,
    }

    let mut candidates: Vec<HostCandidate> = Vec::new();
    for hk in hosts.keys() {
        let Some(hname) = hk.as_str() else { continue };
        let is_local = host_is_local_in_site(site, hname);
        let (mem, ceil) = host_mem_and_ceiling(site, hname);
        let fits = ceil.is_none_or(|c| needed_gb <= c);
        let has_engine = preferred_engine
            .map(|e| host_has_backend(site, hname, e.backend_name()))
            .unwrap_or(false);

        // A host that can actually hold the model beats a local host that cannot:
        // fitting is the primary criterion, locality only breaks ties.
        let mut score = 0i32;
        if fits {
            score += 200;
        }
        if is_local {
            score += 100;
        }
        if has_engine {
            score += 20;
        }
        candidates.push(HostCandidate {
            score,
            name: hname.to_string(),
            is_local,
            mem,
            ceil,
        });
    }
    candidates.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    let best = candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("cluster.yaml has no usable hosts"))?;
    Ok((best.name, best.is_local, best.mem, best.ceil))
}

fn choose_engine_for_plan(
    format: ModelFormat,
    explicit_engine: Option<TargetEngine>,
    site: Option<&Site>,
    target_host: &str,
) -> (TargetEngine, String) {
    if let Some(eng) = explicit_engine {
        return (eng, eng.backend_name().to_string());
    }
    if let Some(site) = site {
        match format {
            ModelFormat::Ollama => return (TargetEngine::Ollama, "ollama".to_string()),
            ModelFormat::Gguf => {
                if host_has_backend(site, target_host, "llama_cpp") {
                    return (TargetEngine::LlamaCpp, "llama_cpp".to_string());
                }
                if host_has_backend(site, target_host, "llama_swap") {
                    return (TargetEngine::LlamaSwap, "llama_swap".to_string());
                }
                if host_has_backend(site, target_host, "lmstudio") {
                    return (TargetEngine::LmStudio, "lmstudio".to_string());
                }
                return (TargetEngine::LlamaCpp, "llama_cpp".to_string());
            }
            ModelFormat::Mlx => {
                if host_has_backend(site, target_host, "omlx") {
                    return (TargetEngine::Omlx, "omlx".to_string());
                }
                if host_has_backend(site, target_host, "lmstudio") {
                    return (TargetEngine::LmStudio, "lmstudio".to_string());
                }
                return (TargetEngine::Omlx, "omlx".to_string());
            }
            ModelFormat::Safetensors => {
                if host_has_backend(site, target_host, "vllm") {
                    return (TargetEngine::Vllm, "vllm".to_string());
                }
                if host_has_backend(site, target_host, "omlx") {
                    return (TargetEngine::Omlx, "omlx".to_string());
                }
                return (TargetEngine::Vllm, "vllm".to_string());
            }
        }
    }

    let eng = match format {
        ModelFormat::Gguf => TargetEngine::LlamaCpp,
        ModelFormat::Mlx => TargetEngine::Omlx,
        ModelFormat::Safetensors => TargetEngine::Vllm,
        ModelFormat::Ollama => TargetEngine::Ollama,
    };
    (eng, eng.backend_name().to_string())
}

pub fn format_engine_compatible(format: ModelFormat, engine: TargetEngine) -> Result<()> {
    match (format, engine) {
        (ModelFormat::Gguf, TargetEngine::LlamaCpp | TargetEngine::LlamaSwap | TargetEngine::LmStudio) => Ok(()),
        (ModelFormat::Mlx, TargetEngine::Omlx | TargetEngine::LmStudio) => Ok(()),
        (ModelFormat::Safetensors, TargetEngine::Vllm | TargetEngine::Omlx) => Ok(()),
        (ModelFormat::Ollama, TargetEngine::Ollama) => Ok(()),
        (ModelFormat::Gguf, TargetEngine::Ollama) => bail!(
            "use an Ollama tag (e.g. `llama3.2:latest`) with `--engine ollama`, or use `--engine llama_cpp` for Hugging Face GGUF weights"
        ),
        (fmt, eng) => bail!("format '{fmt}' is not compatible with engine '{eng}'"),
    }
}

fn validate_safe_rel_path(rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    if rel.trim().is_empty() || p.is_absolute() {
        bail!("unsafe relative file path '{rel}'");
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            _ => bail!("unsafe path traversal component in '{rel}'"),
        }
    }
    Ok(clean)
}

fn repo_dest_dir(models_dir: &Path, repo_id: &str) -> Result<PathBuf> {
    let mut out = models_dir.to_path_buf();
    for part in repo_id.split('/') {
        let safe = validate_safe_rel_path(part)?;
        out.push(safe);
    }
    Ok(out)
}

fn fit_context_to_ceiling(
    resolved: &ResolvedModel,
    explicit_ctx: Option<u64>,
    host_ceiling_gb: Option<f64>,
) -> (u64, f64) {
    if let Some(ctx) = explicit_ctx {
        let mem = estimate_memory_gb(
            resolved.download_bytes,
            ctx,
            resolved.parameters_raw,
            resolved.quant.as_deref(),
        );
        return (ctx, mem);
    }
    let mut ctx = resolved.context.max(1024);
    let mut mem = estimate_memory_gb(
        resolved.download_bytes,
        ctx,
        resolved.parameters_raw,
        resolved.quant.as_deref(),
    );
    if let Some(ceiling) = host_ceiling_gb {
        if mem > ceiling {
            for candidate in [131_072u64, 65_536, 32_768, 16_384, 8_192, 4_096] {
                if candidate < ctx {
                    let candidate_mem = estimate_memory_gb(
                        resolved.download_bytes,
                        candidate,
                        resolved.parameters_raw,
                        resolved.quant.as_deref(),
                    );
                    ctx = candidate;
                    mem = candidate_mem;
                    if mem <= ceiling {
                        break;
                    }
                }
            }
        }
    }
    (ctx, mem)
}

/// Return available free bytes on the filesystem containing `path` (or its nearest existing parent).
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let mut probe = path.to_path_buf();
        while !probe.exists() {
            if !probe.pop() {
                probe = PathBuf::from("/");
                break;
            }
        }
        let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc == 0 {
            #[allow(clippy::unnecessary_cast)]
            let avail = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            return Some(avail);
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn default_which_probe(bin: &str) -> Option<PathBuf> {
    which::which(bin).ok()
}

fn extract_binary_from_command(cmd: &str) -> Option<PathBuf> {
    let parts = shlex::split(cmd)?;
    let bin = parts.first()?;
    let p = proc::expand_tilde(bin);
    if p.exists() {
        return Some(p);
    }
    which::which(bin).ok()
}

fn detect_engine_with_probe<F>(
    cfg: &HubConfig,
    engine: TargetEngine,
    site: Option<&Site>,
    host: &str,
    probe_bin: &F,
) -> (Option<PathBuf>, Option<MissingEngineInfo>)
where
    F: Fn(&str) -> Option<PathBuf>,
{
    match engine {
        TargetEngine::LlamaCpp => {
            let managed = cfg.engines_dir.join("llama-cpp").join("llama-server");
            if managed.is_file() {
                return (Some(managed), None);
            }
            if let Some(site) = site {
                if let Some(b) = site.host_backend(host, "llama_cpp") {
                    if let Some(cmd) = b.get(YamlValue::from("command")).and_then(|v| v.as_str()) {
                        if let Some(found) = extract_binary_from_command(cmd) {
                            return (Some(found), None);
                        }
                    }
                }
            }
            if let Some(on_path) = probe_bin("llama-server") {
                return (Some(on_path), None);
            }
            (
                None,
                Some(MissingEngineInfo {
                    engine,
                    binary_name: "llama-server".to_string(),
                    auto_installable: true,
                    install_target: Some(managed.clone()),
                    guidance: format!(
                        "llama-server is missing locally; cuttle will install it from official llama.cpp releases into {}",
                        managed.display()
                    ),
                }),
            )
        }
        TargetEngine::Ollama => {
            if let Some(on_path) = probe_bin("ollama") {
                return (Some(on_path), None);
            }
            let mac_app = PathBuf::from("/Applications/Ollama.app/Contents/MacOS/ollama");
            if mac_app.is_file() {
                return (Some(mac_app), None);
            }
            // If cluster.yaml points at an already-configured Ollama URL, treat engine as externally managed.
            if site.is_some_and(|s| s.host_backend(host, "ollama").is_some()) {
                return (None, None);
            }
            let guidance = if cfg!(target_os = "macos") {
                "Ollama is not installed locally. Install via `brew install ollama` (or https://ollama.com/download), then run `ollama serve`.".to_string()
            } else {
                "Ollama is not installed locally. Install via `curl -fsSL https://ollama.com/install.sh | sh` (or https://ollama.com/download), then run `ollama serve`.".to_string()
            };
            (
                None,
                Some(MissingEngineInfo {
                    engine,
                    binary_name: "ollama".to_string(),
                    auto_installable: false,
                    install_target: None,
                    guidance,
                }),
            )
        }
        other => {
            let bin = other.binary_name().unwrap_or(other.backend_name());
            if let Some(on_path) = probe_bin(bin) {
                return (Some(on_path), None);
            }
            if site.is_some_and(|s| s.host_backend(host, other.backend_name()).is_some()) {
                return (None, None);
            }
            (
                None,
                Some(MissingEngineInfo {
                    engine: other,
                    binary_name: bin.to_string(),
                    auto_installable: false,
                    install_target: None,
                    guidance: format!(
                        "Engine '{other}' ({bin}) is not configured on host '{host}' or found on PATH. Start it or run `cuttle host add {host} --backend {} --url <url>`.",
                        other.backend_name()
                    ),
                }),
            )
        }
    }
}

/// Detect an existing local `llama-server` binary without modifying anything.
pub fn detect_existing_llama_server(
    cfg: &HubConfig,
    site: Option<&Site>,
    host: &str,
) -> Option<PathBuf> {
    detect_engine_with_probe(cfg, TargetEngine::LlamaCpp, site, host, &default_which_probe).0
}

/// Build an `InstallPlan` using default system binary lookup on `PATH`.
pub fn build_install_plan(
    cfg: &HubConfig,
    resolved: &ResolvedModel,
    site: Option<&Site>,
    opts: &PlanOptions,
) -> Result<InstallPlan> {
    build_install_plan_with_engine_probe(cfg, resolved, site, opts, default_which_probe)
}

/// Build an `InstallPlan` with an injectable binary-probe function (for deterministic tests).
pub fn build_install_plan_with_engine_probe<F>(
    cfg: &HubConfig,
    resolved: &ResolvedModel,
    site: Option<&Site>,
    opts: &PlanOptions,
    probe_bin: F,
) -> Result<InstallPlan>
where
    F: Fn(&str) -> Option<PathBuf>,
{
    let (target_host, target_host_is_local, host_memory_gb, host_ceiling_gb) = choose_target_host(
        site,
        opts.target_host.as_deref(),
        resolved.estimated_memory_gb,
        opts.engine,
    )?;

    let (engine, backend_key) =
        choose_engine_for_plan(resolved.format, opts.engine, site, &target_host);
    format_engine_compatible(resolved.format, engine)?;

    let (context, estimated_memory_gb) =
        fit_context_to_ceiling(resolved, opts.context, host_ceiling_gb);
    let model_name = opts
        .model_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| resolved.logical_name.clone());

    let (dest_path, files, model_id) = match &resolved.source {
        ModelSource::HuggingFace {
            repo_id,
            files,
            primary_file,
            ..
        } => {
            let repo_dir = repo_dest_dir(&cfg.models_dir, repo_id)?;
            let dest = if resolved.format == ModelFormat::Gguf && primary_file != "." {
                repo_dir.join(validate_safe_rel_path(primary_file)?)
            } else {
                repo_dir
            };
            (dest, files.clone(), repo_id.clone())
        }
        ModelSource::Ollama { tag, .. } => (
            cfg.models_dir.join("ollama"),
            Vec::new(),
            tag.clone(),
        ),
    };

    let (existing_engine_path, missing_engine) = if target_host_is_local {
        detect_engine_with_probe(cfg, engine, site, &target_host, &probe_bin)
    } else {
        (None, None)
    };

    // Refuse pre-download when the placement provably cannot be applied later.
    // `place_and_apply` only auto-adds a backend for a local llama.cpp/ollama
    // target; every other engine needs its backend to exist in cluster.yaml.
    if let Some(site) = site {
        let backend_present = site.host_backend(&target_host, &backend_key).is_some();
        let auto_added = target_host_is_local
            && matches!(engine, TargetEngine::LlamaCpp | TargetEngine::Ollama);
        if !backend_present && !auto_added {
            bail!(
                "host '{target_host}' has no '{backend_key}' backend in cluster.yaml, so the \
                 placement would fail after downloading; add the backend or pick another \
                 host/engine"
            );
        }
    }

    if let Some(ceiling) = host_ceiling_gb {
        if estimated_memory_gb > ceiling {
            bail!(
                "estimated memory {estimated_memory_gb:.2} GiB exceeds host '{target_host}' \
                 ceiling {ceiling:.1} GiB; lower --context, choose a smaller quant, or pick \
                 another host"
            );
        }
    }

    let available_disk_bytes = if target_host_is_local {
        available_disk_bytes(&cfg.models_dir)
    } else {
        None
    };

    let mut warnings = Vec::new();
    if let Some(avail) = available_disk_bytes {
        if resolved.download_bytes > 0 && avail < resolved.download_bytes {
            warnings.push(format!(
                "insufficient disk space: need {}, only {} free",
                format_bytes(resolved.download_bytes),
                format_bytes(avail)
            ));
        }
    }
    if !target_host_is_local && matches!(resolved.format, ModelFormat::Gguf | ModelFormat::Mlx) {
        warnings.push(format!(
            "target host '{target_host}' appears remote; weights download locally to {}",
            dest_path.display()
        ));
    }

    Ok(InstallPlan {
        model_name,
        model_id,
        format: resolved.format,
        quant: resolved.quant.clone(),
        target_host,
        target_host_is_local,
        engine,
        backend_key,
        download_bytes: resolved.download_bytes,
        estimated_memory_gb,
        context,
        available_disk_bytes,
        host_memory_gb,
        host_ceiling_gb,
        missing_engine,
        existing_engine_path,
        dest_path,
        files,
        source: resolved.source.clone(),
        tier: opts.tier.clone(),
        parameters_raw: resolved.parameters_raw,
        is_embedding: resolved.is_embedding,
        warnings,
    })
}

/// Format an `InstallPlan` as a concise preview block for CLI confirmation and `--dry-run`.
pub fn format_install_plan(plan: &InstallPlan) -> String {
    let mut lines = Vec::new();
    lines.push(format!("Install plan for '{}':", plan.model_name));
    let quant_str = plan
        .quant
        .as_deref()
        .map(|q| format!(" ({q})"))
        .unwrap_or_default();
    lines.push(format!(
        "  source:   {} [{}{quant_str}]",
        plan.model_id, plan.format
    ));
    lines.push(format!(
        "  target:   {}/{}",
        plan.target_host, plan.backend_key
    ));
    let dl_str = if plan.download_bytes > 0 {
        format_bytes(plan.download_bytes)
    } else {
        "unknown size".to_string()
    };
    let disk_str = plan
        .available_disk_bytes
        .map(|d| format!(" ({} free)", format_bytes(d)))
        .unwrap_or_default();
    lines.push(format!("  download: {dl_str}{disk_str}"));
    lines.push(format!("  dest:     {}", plan.dest_path.display()));
    lines.push(format!(
        "  memory:   {:.2} GiB est. · context {} tokens",
        plan.estimated_memory_gb, plan.context
    ));
    if let Some(tier) = &plan.tier {
        lines.push(format!("  tier:     {tier}"));
    }
    if let Some(existing) = &plan.existing_engine_path {
        lines.push(format!(
            "  engine:   {} ready at {} (existing install preserved)",
            plan.engine,
            existing.display()
        ));
    } else if let Some(missing) = &plan.missing_engine {
        let action = if missing.auto_installable {
            "will install"
        } else {
            "missing"
        };
        lines.push(format!("  engine:   {action} — {}", missing.guidance));
    } else {
        lines.push(format!("  engine:   {} (configured)", plan.engine));
    }
    for w in &plan.warnings {
        lines.push(format!("  warning:  {w}"));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Safe engine installation (never clobber)
// ---------------------------------------------------------------------------

/// Safely extract and install `llama-server` into `engines_dir/llama-cpp/llama-server`
/// only when neither `engines_dir/llama-cpp/llama-server` nor `existing_on_path` exists.
pub fn install_llama_cpp_no_clobber_with<F>(
    engines_dir: &Path,
    existing_on_path: Option<PathBuf>,
    release: &Release,
    system: &str,
    machine: &str,
    download_fn: F,
) -> Result<EngineEnsureOutcome>
where
    F: FnOnce(&str) -> std::result::Result<Vec<u8>, crate::engines::EngineFetchError>,
{
    let managed_dir = engines_dir.join("llama-cpp");
    let managed_bin = managed_dir.join("llama-server");
    if managed_bin.is_file() {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: TargetEngine::LlamaCpp,
            location: "managed".to_string(),
            path: Some(managed_bin),
        });
    }
    if let Some(path_bin) = existing_on_path.filter(|p| p.is_file()) {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: TargetEngine::LlamaCpp,
            location: "PATH".to_string(),
            path: Some(path_bin),
        });
    }

    let installed = install_llama_cpp_from_release(
        release,
        system,
        machine,
        Some(&managed_dir),
        download_fn,
    )
    .map_err(|e| anyhow!("installing llama.cpp: {e}"))?;

    Ok(EngineEnsureOutcome::Installed {
        engine: TargetEngine::LlamaCpp,
        path: installed,
    })
}

/// Read-only pre-flight check for engines that cannot be auto-installed (such as
/// Ollama or remote engines), returning `Some(MissingEngineInfo)` if missing.
pub async fn check_missing_engine_guidance(
    client: &Client,
    cfg: &HubConfig,
    plan: &InstallPlan,
    site: Option<&Site>,
) -> Option<MissingEngineInfo> {
    let missing = plan.missing_engine.as_ref()?;
    if missing.auto_installable {
        return None;
    }
    if plan.engine == TargetEngine::Ollama && plan.target_host_is_local {
        let api_base = site
            .and_then(|s| s.host_backend(&plan.target_host, "ollama"))
            .and_then(|b| b.get(YamlValue::from("control_url")).and_then(|v| v.as_str()))
            .unwrap_or(&cfg.ollama_api_base);
        let tags_url = format!("{}/api/tags", strip_v1(api_base));
        if let Ok(resp) = client
            .get(&tags_url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            if resp.status().is_success() {
                return None;
            }
        }
    }
    Some(missing.clone())
}

/// Ensure the chosen engine for `plan` is available without overwriting any
/// existing installation.
pub async fn ensure_engine_installed(
    client: &Client,
    cfg: &HubConfig,
    plan: &InstallPlan,
    site: Option<&Site>,
) -> Result<EngineEnsureOutcome> {
    if !plan.target_host_is_local {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: plan.engine,
            location: format!("remote host '{}'", plan.target_host),
            path: None,
        });
    }

    if let Some(existing) = detect_engine_with_probe(
        cfg,
        plan.engine,
        site,
        &plan.target_host,
        &default_which_probe,
    )
    .0
    {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: plan.engine,
            location: "local".to_string(),
            path: Some(existing),
        });
    }

    match plan.engine {
        TargetEngine::LlamaCpp => {
            let managed_dir = cfg.engines_dir.join("llama-cpp");
            let managed_bin = managed_dir.join("llama-server");
            if managed_bin.is_file() {
                return Ok(EngineEnsureOutcome::AlreadyPresent {
                    engine: TargetEngine::LlamaCpp,
                    location: "managed".to_string(),
                    path: Some(managed_bin),
                });
            }
            let installed = install_llama_cpp(Some(&managed_dir))
                .await
                .map_err(|e| anyhow!("installing llama.cpp: {e}"))?;
            Ok(EngineEnsureOutcome::Installed {
                engine: TargetEngine::LlamaCpp,
                path: installed,
            })
        }
        TargetEngine::Ollama => {
            // Even if `ollama` binary isn't on default PATH, check if the API daemon answers.
            let api_base = site
                .and_then(|s| s.host_backend(&plan.target_host, "ollama"))
                .and_then(|b| b.get(YamlValue::from("control_url")).and_then(|v| v.as_str()))
                .unwrap_or(&cfg.ollama_api_base);
            let tags_url = format!("{}/api/tags", strip_v1(api_base));
            if let Ok(resp) = client
                .get(&tags_url)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return Ok(EngineEnsureOutcome::AlreadyPresent {
                        engine: TargetEngine::Ollama,
                        location: api_base.to_string(),
                        path: None,
                    });
                }
            }
            let (_, missing) = detect_engine_with_probe(
                cfg,
                TargetEngine::Ollama,
                site,
                &plan.target_host,
                &default_which_probe,
            );
            let info = missing.unwrap_or_else(|| MissingEngineInfo {
                engine: TargetEngine::Ollama,
                binary_name: "ollama".to_string(),
                auto_installable: false,
                install_target: None,
                guidance: "Ollama is not installed locally.".to_string(),
            });
            Ok(EngineEnsureOutcome::GuidanceRequired { info })
        }
        _ => {
            if let Some(missing) = &plan.missing_engine {
                Ok(EngineEnsureOutcome::GuidanceRequired {
                    info: missing.clone(),
                })
            } else {
                Ok(EngineEnsureOutcome::AlreadyPresent {
                    engine: plan.engine,
                    location: format!("cluster host '{}'", plan.target_host),
                    path: None,
                })
            }
        }
    }
}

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

// ---------------------------------------------------------------------------
// Auto-place, apply, load & verify
// ---------------------------------------------------------------------------

fn collect_used_ports(site: &Site) -> std::collections::HashSet<u16> {
    let mut ports = std::collections::HashSet::new();
    if let Some(hosts) = site.hosts_map() {
        for hval in hosts.values() {
            let Some(backends) = hval
                .as_mapping()
                .and_then(|h| h.get(YamlValue::from("backend")))
                .and_then(|v| v.as_mapping())
            else {
                continue;
            };
            for bval in backends.values() {
                let Some(bm) = bval.as_mapping() else {
                    continue;
                };
                if let Some(p) = bm.get(YamlValue::from("port")).and_then(|v| v.as_u64()) {
                    ports.insert(p as u16);
                }
                for key in ["control_url", "gateway_url"] {
                    if let Some(url) = bm.get(YamlValue::from(key)).and_then(|v| v.as_str()) {
                        if let Some(p) = parse_url_port(url) {
                            ports.insert(p);
                        }
                    }
                }
            }
        }
    }
    ports
}

fn parse_url_port(url: &str) -> Option<u16> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    let port_str = authority.rsplit_once(':')?.1;
    port_str.parse::<u16>().ok()
}

fn pick_free_local_port(site: &Site) -> u16 {
    let used = collect_used_ports(site);
    for port in 8081..=8098u16 {
        if used.contains(&port) {
            continue;
        }
        if StdTcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    if let Ok(listener) = StdTcpListener::bind(("127.0.0.1", 0)) {
        if let Ok(addr) = listener.local_addr() {
            return addr.port();
        }
    }
    8081
}

fn build_supervised_llama_cmd(bin: &Path) -> String {
    let raw = bin.to_string_lossy();
    let quoted = shlex::try_quote(&raw)
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| raw.into_owned());
    format!("{quoted} --model {{model_id}} --alias {{model_id}} --port {{port}}")
}

/// Write host backend (if missing on a local host), model placement, and optional tier
/// to `cluster.yaml` via `cluster_edit` (`validate -> backup -> write`), render configs,
/// and reload controller/router if reachable.
pub async fn place_and_apply(
    cfg: &HubConfig,
    plan: &InstallPlan,
    download: &DownloadOutcome,
    cluster_path: &Path,
    opts: &ApplyOptions,
) -> Result<PlacementOutcome> {
    let site = load_and_validate(cluster_path)?;
    let mut host_backend_added = false;

    if site
        .host_backend(&plan.target_host, &plan.backend_key)
        .is_none()
    {
        let hmap = site
            .hosts_map()
            .and_then(|h| h.get(YamlValue::from(plan.target_host.as_str())))
            .and_then(|v| v.as_mapping())
            .ok_or_else(|| {
                anyhow!(
                    "unknown host '{}' in {}",
                    plan.target_host,
                    cluster_path.display()
                )
            })?;
        let os = hmap
            .get(YamlValue::from("os"))
            .and_then(|v| v.as_str())
            .unwrap_or(std::env::consts::OS);
        let host_mem = hmap
            .get(YamlValue::from("memory_gb"))
            .and_then(|v| v.as_f64())
            .unwrap_or(32.0);
        let ceiling_gb = hmap
            .get(YamlValue::from("ceiling_gb"))
            .and_then(|v| v.as_f64());

        if plan.engine == TargetEngine::LlamaCpp && plan.target_host_is_local {
            let bin = opts
                .engine_binary
                .clone()
                .or_else(|| detect_existing_llama_server(cfg, Some(&site), &plan.target_host))
                .ok_or_else(|| anyhow!("llama-server binary not found locally"))?;
            let port = opts
                .supervised_port
                .unwrap_or_else(|| pick_free_local_port(&site));
            let cmd = build_supervised_llama_cmd(&bin);
            let url = format!("http://127.0.0.1:{port}");
            add_host(
                cluster_path,
                &plan.target_host,
                os,
                host_mem,
                ceiling_gb,
                &plan.backend_key,
                &url,
                None,
                None,
                Some("supervised"),
                Some(&cmd),
                Some(port as u64),
                Some("/v1/models"),
            )?;
            host_backend_added = true;
        } else if plan.engine == TargetEngine::Ollama && plan.target_host_is_local {
            add_host(
                cluster_path,
                &plan.target_host,
                os,
                host_mem,
                ceiling_gb,
                "ollama",
                &cfg.ollama_api_base,
                None,
                None,
                None,
                None,
                None,
                None,
            )?;
            host_backend_added = true;
        } else {
            bail!(
                "host '{}' has no backend '{}' — add it first with `cuttle host add`",
                plan.target_host,
                plan.backend_key
            );
        }
    }

    let real_memory_gb = if download.actual_memory_gb > 0.0 {
        download.actual_memory_gb
    } else {
        plan.estimated_memory_gb
    }
    .max(0.1);
    let real_context = if download.actual_context > 0 {
        download.actual_context
    } else {
        plan.context
    };

    let (placement_model_id, model_file) = match plan.engine {
        TargetEngine::LlamaCpp => {
            let p = download.dest_path.to_string_lossy().into_owned();
            (p.clone(), Some(p))
        }
        TargetEngine::LlamaSwap => (
            plan.model_name.clone(),
            Some(download.dest_path.to_string_lossy().into_owned()),
        ),
        TargetEngine::Ollama => (plan.model_id.clone(), None),
        TargetEngine::Omlx | TargetEngine::LmStudio | TargetEngine::Vllm | TargetEngine::Mtplx => (
            plan.model_id.clone(),
            Some(download.dest_path.to_string_lossy().into_owned()),
        ),
    };

    let change = add_model(
        cluster_path,
        &plan.model_name,
        &plan.target_host,
        &plan.backend_key,
        &placement_model_id,
        Some(real_memory_gb),
        Some(real_context),
        model_file.as_deref(),
        plan.is_embedding,
    )?;

    let mut tier_added = None;
    if let Some(tier) = &plan.tier {
        if !plan.is_embedding {
            set_tier(cluster_path, tier, &plan.model_name, true)?;
            tier_added = Some(tier.clone());
        }
    }

    let updated_site = load_and_validate(cluster_path)?;
    let rendered_files = if opts.render {
        let out_dir = opts.rendered_dir.clone().unwrap_or_else(|| {
            cluster_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("rendered")
        });
        render_all(&updated_site, &out_dir)?
    } else {
        Vec::new()
    };

    let client = local_client()?;
    let controller_reloaded = reload_endpoint(&client, opts.controller_url.as_deref()).await;
    let router_reloaded = reload_endpoint(&client, opts.router_url.as_deref()).await;

    Ok(PlacementOutcome {
        change,
        host_backend_added,
        tier_added,
        rendered_files,
        controller_reloaded,
        router_reloaded,
        placement_model_id,
        memory_gb: real_memory_gb,
        context: real_context,
    })
}

async fn reload_endpoint(client: &Client, url: Option<&str>) -> bool {
    let Some(base) = url else {
        return false;
    };
    let reload_url = format!("{}/reload", base.trim_end_matches('/'));
    client
        .post(&reload_url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// Initialize a minimal valid `cluster.yaml` when starting from zero (`cuttle model get`
/// with no existing `cluster.yaml`).
pub fn init_minimal_cluster_for_plan(
    cfg: &HubConfig,
    plan: &InstallPlan,
    cluster_path: &Path,
    opts: &ApplyOptions,
) -> Result<()> {
    if cluster_path.exists() {
        return Ok(());
    }
    if let Some(parent) = cluster_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let os = crate::probe::detect_os();
    let chip = crate::probe::detect_chip();
    let mem = crate::probe::detect_memory_gb().max(16.0);

    let (backend_entry, port_used) = match plan.engine {
        TargetEngine::LlamaCpp => {
            let bin = opts
                .engine_binary
                .clone()
                .or_else(|| detect_existing_llama_server(cfg, None, &plan.target_host))
                .ok_or_else(|| anyhow!("llama-server binary not found locally"))?;
            let port = opts.supervised_port.unwrap_or(8081);
            let cmd = build_supervised_llama_cmd(&bin);
            (
                json!({
                    "kind": "supervised",
                    "gateway_url": format!("http://127.0.0.1:{port}/v1"),
                    "control_url": format!("http://127.0.0.1:{port}"),
                    "command": cmd,
                    "port": port,
                    "readiness_path": "/v1/models",
                }),
                port,
            )
        }
        TargetEngine::Ollama => (
            json!({
                "gateway_url": format!("{}/v1", strip_v1(&cfg.ollama_api_base)),
                "control_url": strip_v1(&cfg.ollama_api_base),
            }),
            11434,
        ),
        TargetEngine::Omlx => (
            json!({
                "gateway_url": "http://127.0.0.1:8000/v1",
                "control_url": "http://127.0.0.1:8000",
            }),
            8000,
        ),
        TargetEngine::LlamaSwap => (
            json!({
                "gateway_url": "http://127.0.0.1:8080/v1",
                "control_url": "http://127.0.0.1:8080",
                "launcher": "llama-server",
            }),
            8080,
        ),
        TargetEngine::LmStudio => (
            json!({
                "gateway_url": "http://127.0.0.1:1234/v1",
                "control_url": "http://127.0.0.1:1234",
            }),
            1234,
        ),
        TargetEngine::Vllm => (
            json!({
                "gateway_url": "http://127.0.0.1:8000/v1",
                "control_url": "http://127.0.0.1:8000",
            }),
            8000,
        ),
        TargetEngine::Mtplx => (
            json!({
                "gateway_url": "http://127.0.0.1:8004/v1",
                "control_url": "http://127.0.0.1:8004",
            }),
            8004,
        ),
    };
    let _ = port_used;

    let tier_key = plan.tier.as_deref().unwrap_or("normal");
    let tiers_json = if plan.is_embedding {
        json!({ "trivial": [], "normal": [], "heavy": [] })
    } else {
        json!({ tier_key: [plan.model_name] })
    };

    let (placement_model_id, model_file) = match plan.engine {
        TargetEngine::LlamaCpp => {
            let p = plan.dest_path.to_string_lossy().into_owned();
            (p.clone(), Some(p))
        }
        TargetEngine::LlamaSwap => (
            plan.model_name.clone(),
            Some(plan.dest_path.to_string_lossy().into_owned()),
        ),
        _ => (plan.model_id.clone(), None),
    };

    let mut placement_json = json!({
        "host": plan.target_host,
        "backend": plan.backend_key,
        "model_id": placement_model_id,
        "context": plan.context,
    });
    if let Some(mf) = model_file {
        placement_json["model_file"] = json!(mf);
    }

    let doc = json!({
        "version": 2,
        "name": "my-cluster",
        "hosts": {
            &plan.target_host: {
                "os": os,
                "chip": chip,
                "memory_gb": mem,
                "backend": {
                    &plan.backend_key: backend_entry,
                }
            }
        },
        "models": {
            &plan.model_name: {
                "memory_gb": plan.estimated_memory_gb,
                "embedding": plan.is_embedding,
                "placements": [placement_json],
            }
        },
        "routing": {
            "tiers": tiers_json,
            "fallbacks": {},
            "policy": {
                "idle_minutes": 15,
                "headroom_gb": 8,
                "default_tier": "normal",
                "wait_ms": { "default": 5000, "trivial": 2000, "normal": 6000 },
            }
        }
    });

    let yaml_val: YamlValue = serde_json::from_value(doc)?;
    let site = Site::from_value(cluster_path, yaml_val.clone())?;
    let errs = validate_site(&site);
    if !errs.is_empty() {
        bail!("generated starter cluster is invalid: {}", errs.join("; "));
    }
    let text = serde_yaml_ng::to_string(&yaml_val)?;
    fs::write(cluster_path, text)?;
    Ok(())
}

/// Trigger model loading (via controller `/ensure` or backend adapter/supervised spawn)
/// and verify a minimal OpenAI-compatible completion (or embeddings request).
pub async fn load_and_verify(
    client: &Client,
    plan: &InstallPlan,
    placement: &PlacementOutcome,
    site: &Site,
    opts: &ApplyOptions,
) -> Result<VerifyOutcome> {
    let backend = site
        .host_backend(&plan.target_host, &plan.backend_key)
        .ok_or_else(|| {
            anyhow!(
                "placement backend {}/{} missing after apply",
                plan.target_host,
                plan.backend_key
            )
        })?;
    let gateway_url = backend
        .get(YamlValue::from("gateway_url"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("backend missing gateway_url"))?;
    let control_url = backend
        .get(YamlValue::from("control_url"))
        .and_then(|v| v.as_str())
        .unwrap_or(gateway_url);
    let api_key = backend
        .get(YamlValue::from("api_key"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let is_supervised =
        backend.get(YamlValue::from("kind")).and_then(|v| v.as_str()) == Some("supervised");

    let mut loaded = false;

    // 1. Trigger load via controller if reachable, otherwise directly via backend.
    if let Some(ctl_url) = &opts.controller_url {
        let ctl_base = ctl_url.trim_end_matches('/');
        let ensure_url = format!(
            "{ctl_base}/ensure?model={}&wait_ms={}",
            urlencoding::encode(&plan.model_name),
            opts.load_wait_ms
        );
        let resp = client
            .post(&ensure_url)
            .timeout(Duration::from_millis(opts.load_wait_ms.saturating_add(10_000)))
            .send()
            .await
            .with_context(|| format!("calling controller {ensure_url}"))?;
        let mut status = resp.status();
        let mut body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));

        let deadline = Instant::now() + Duration::from_millis(opts.load_wait_ms);
        while status == StatusCode::ACCEPTED && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let poll = client
                .post(&ensure_url)
                .timeout(Duration::from_secs(15))
                .send()
                .await;
            if let Ok(r) = poll {
                status = r.status();
                body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
            }
        }
        if !status.is_success() {
            let detail = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("load failed");
            return Ok(VerifyOutcome {
                loaded: false,
                completion_ok: false,
                endpoint: ensure_url,
                latency_ms: 0,
                response_preview: None,
                error: Some(format!("controller returned HTTP {}: {detail}", status.as_u16())),
            });
        }
        loaded = true;
    } else if is_supervised {
        let sup = adapter_for("supervised");
        let matches_target = |list: &[String]| {
            let fname = Path::new(&placement.placement_model_id)
                .file_name()
                .and_then(|n| n.to_str());
            list.iter()
                .any(|id| id == &placement.placement_model_id || fname == Some(id.as_str()))
        };
        let already_up = sup
            .available(client, control_url)
            .await
            .is_ok_and(|list| matches_target(&list));
        if already_up {
            loaded = true;
        } else if opts.start_supervised_if_no_controller {
            let cmd_tpl = backend
                .get(YamlValue::from("command"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("supervised backend missing command"))?;
            let port = backend
                .get(YamlValue::from("port"))
                .and_then(|v| v.as_u64())
                .unwrap_or(8081);
            let expanded = cmd_tpl
                .replace("{model_id}", &placement.placement_model_id)
                .replace("{port}", &port.to_string());
            let argv = shlex::split(&expanded)
                .ok_or_else(|| anyhow!("invalid supervised command: {expanded}"))?;
            let proc_name = format!("{}-{}", plan.target_host, plan.backend_key);
            proc::spawn(&proc_name, &argv, None)?;

            let deadline = Instant::now() + Duration::from_millis(opts.load_wait_ms.max(3000));
            while Instant::now() < deadline {
                if sup
                    .available(client, control_url)
                    .await
                    .is_ok_and(|list| matches_target(&list))
                {
                    proc::refresh_meta(&proc_name);
                    loaded = true;
                    break;
                }
                if !proc::running(&proc_name) {
                    let tail = proc::log_tail(&proc_name, 400);
                    return Ok(VerifyOutcome {
                        loaded: false,
                        completion_ok: false,
                        endpoint: control_url.to_string(),
                        latency_ms: 0,
                        response_preview: None,
                        error: Some(format!("supervised engine exited during startup: {tail}")),
                    });
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if !loaded {
                return Ok(VerifyOutcome {
                    loaded: false,
                    completion_ok: false,
                    endpoint: control_url.to_string(),
                    latency_ms: 0,
                    response_preview: None,
                    error: Some("supervised engine did not become ready before timeout".into()),
                });
            }
        }
    } else {
        let adapter = adapter_for(&plan.backend_key);
        if adapter.capabilities().supports_ensure {
            if let Err(e) = adapter
                .load(client, control_url, &placement.placement_model_id)
                .await
            {
                return Ok(VerifyOutcome {
                    loaded: false,
                    completion_ok: false,
                    endpoint: control_url.to_string(),
                    latency_ms: 0,
                    response_preview: None,
                    error: Some(format!("backend load failed: {e}")),
                });
            }
            loaded = true;
        } else {
            loaded = adapter
                .available(client, control_url)
                .await
                .is_ok_and(|list| list.iter().any(|id| id == &placement.placement_model_id));
        }
    }

    // 2. Send minimal completion (or embedding) probe to verify inference end-to-end.
    let v1_base = ensure_v1(gateway_url);
    let (endpoint, payload) = if plan.is_embedding {
        (
            format!("{v1_base}/embeddings"),
            json!({
                "model": placement.placement_model_id,
                "input": "ok",
            }),
        )
    } else {
        (
            format!("{v1_base}/chat/completions"),
            json!({
                "model": placement.placement_model_id,
                "messages": [{ "role": "user", "content": "Reply with OK." }],
                "max_tokens": 8,
                "temperature": 0,
                "stream": false,
            }),
        )
    };

    let started = Instant::now();
    let mut req = client
        .post(&endpoint)
        .timeout(Duration::from_secs(60))
        .json(&payload);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let latency_ms = started.elapsed().as_millis() as u64;
            let body_text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Ok(VerifyOutcome {
                    loaded,
                    completion_ok: false,
                    endpoint,
                    latency_ms,
                    response_preview: None,
                    error: Some(format!(
                        "completion probe returned HTTP {}: {}",
                        status.as_u16(),
                        body_text.chars().take(200).collect::<String>()
                    )),
                });
            }
            let json_body: Value = match serde_json::from_str(&body_text) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(VerifyOutcome {
                        loaded,
                        completion_ok: false,
                        endpoint,
                        latency_ms,
                        response_preview: None,
                        error: Some(format!("invalid JSON from completion probe: {e}")),
                    });
                }
            };
            let preview = if plan.is_embedding {
                json_body
                    .get("data")
                    .and_then(|v| v.as_array())
                    .filter(|a| !a.is_empty())
                    .map(|a| format!("{} embedding vector(s)", a.len()))
            } else {
                json_body
                    .get("choices")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .and_then(|c| {
                        c.get("message")
                            .and_then(|m| m.get("content"))
                            .and_then(|v| v.as_str())
                            .or_else(|| c.get("text").and_then(|v| v.as_str()))
                    })
                    .map(|s| s.trim().to_string())
            };
            let ok = if plan.is_embedding {
                preview.is_some()
            } else {
                json_body
                    .get("choices")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| !a.is_empty())
            };
            Ok(VerifyOutcome {
                loaded: loaded || ok,
                completion_ok: ok,
                endpoint,
                latency_ms,
                response_preview: preview,
                error: (!ok).then(|| "completion response contained no choices".to_string()),
            })
        }
        Err(err) => Ok(VerifyOutcome {
            loaded,
            completion_ok: false,
            endpoint,
            latency_ms: started.elapsed().as_millis() as u64,
            response_preview: None,
            error: Some(err.to_string()),
        }),
    }
}

/// Build an HTTP client tuned for Hugging Face / Ollama / backend requests in `model_get`.
pub fn hub_http_client(cfg: &HubConfig) -> Result<Client> {
    build_http_client(&cfg.hf_api_base)
}

// ---------------------------------------------------------------------------
// On-disk model scan (#76): dry-run adoption of models already on local disk.
// ---------------------------------------------------------------------------

/// Dry-run verdict for a model found on local disk. Nothing is written.
#[derive(Debug, Clone, PartialEq)]
pub enum ScanVerdict {
    Add { reason: String },
    Skip { reason: String },
}

/// A model weight directory/file found under a local model cache root.
#[derive(Debug, Clone)]
pub struct DiskScanCandidate {
    pub path: PathBuf,
    pub model_id: String,
    pub family: Family,
    pub context: Option<u64>,
    pub verdict: ScanVerdict,
}

/// Local cache roots scanned by [`scan_disk_models_with_roots`]. Exposed so
/// tests can point at temp dirs without touching `$HOME`.
#[derive(Debug, Clone, Default)]
pub(crate) struct DiskScanRoots {
    pub hf_hub: PathBuf,
    pub lmstudio_models: PathBuf,
    pub omlx_models: PathBuf,
}

fn sum_dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(dir) else {
        return total;
    };
    for entry in entries.flatten() {
        // `metadata` follows symlinks, so HF `snapshots/` links resolve to
        // real blob sizes.
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total += sum_dir_bytes(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

fn find_gguf_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            find_gguf_files(&entry.path(), out);
        } else if entry
            .path()
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
        {
            out.push(entry.path());
        }
    }
}

/// Derive an HF-style `org/repo` id from a `models--org--repo` cache dir name.
fn hf_cache_dir_id(dir_name: &str) -> Option<String> {
    let rest = dir_name.strip_prefix("models--")?;
    let (org, repo) = rest.split_once("--")?;
    if org.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{org}/{repo}"))
}

/// Scan local model cache dirs (`~/.cache/huggingface/hub`,
/// `~/.lmstudio/models`, `~/.omlx/models`) and decide Add vs Skip per
/// candidate. Read-only; the result is meant for `render_disk_scan` dry runs.
pub fn scan_disk_models(site: &Site) -> Vec<DiskScanCandidate> {
    let home = proc::home_dir();
    scan_disk_models_with_roots(
        site,
        &DiskScanRoots {
            hf_hub: home.join(".cache").join("huggingface").join("hub"),
            lmstudio_models: home.join(".lmstudio").join("models"),
            omlx_models: home.join(".omlx").join("models"),
        },
    )
}

/// Testable inner scan: same as [`scan_disk_models`] but with explicit roots.
pub(crate) fn scan_disk_models_with_roots(
    site: &Site,
    roots: &DiskScanRoots,
) -> Vec<DiskScanCandidate> {
    let registered: std::collections::HashSet<String> = site
        .models_map()
        .map(|m| {
            m.iter()
                .filter_map(|(k, _)| k.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default();

    // Smallest honest fit gate: the most capable local host's ceiling.
    let best_host = cluster_hosts_from_site(site)
        .into_iter()
        .max_by(|a, b| {
            a.effective_ceiling_gb()
                .partial_cmp(&b.effective_ceiling_gb())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

    let mut candidates = Vec::new();

    // HF cache: `models--org--repo/{blobs,snapshots}` dirs.
    if let Ok(entries) = fs::read_dir(&roots.hf_hub) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            let Some(model_id) = hf_cache_dir_id(&name) else {
                continue;
            };
            if !path.is_dir() {
                continue;
            }
            let bytes = sum_dir_bytes(&path);
            candidates.push(judge_disk_candidate(
                path, model_id, bytes, &registered, best_host.as_ref(),
            ));
        }
    }

    // LM Studio: nested `publisher/model/file.gguf` trees.
    let mut lmstudio_ggufs = Vec::new();
    find_gguf_files(&roots.lmstudio_models, &mut lmstudio_ggufs);
    for file in lmstudio_ggufs {
        let model_id = file
            .strip_prefix(&roots.lmstudio_models)
            .unwrap_or(&file)
            .to_string_lossy()
            .trim_end_matches(".gguf")
            .trim_end_matches(".GGUF")
            .to_string();
        let bytes = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        candidates.push(judge_disk_candidate(
            file, model_id, bytes, &registered, best_host.as_ref(),
        ));
    }

    // Omlx: one directory per model id under `~/.omlx/models`.
    if let Ok(entries) = fs::read_dir(&roots.omlx_models) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(model_id) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            if !path.is_dir() {
                continue;
            }
            let bytes = sum_dir_bytes(&path);
            candidates.push(judge_disk_candidate(
                path, model_id, bytes, &registered, best_host.as_ref(),
            ));
        }
    }

    candidates
}

fn judge_disk_candidate(
    path: PathBuf,
    model_id: String,
    weight_bytes: u64,
    registered: &std::collections::HashSet<String>,
    best_host: Option<&crate::fit::HostHardwareSpec>,
) -> DiskScanCandidate {
    let family = classify_family(&model_id);
    let context = family_defaults(family).context;
    let verdict = if family == Family::Unknown {
        ScanVerdict::Skip {
            reason: "unknown family; no context to assume".to_string(),
        }
    } else if registered.contains(&model_id.to_ascii_lowercase())
        || registered
            .contains(&model_id.rsplit('/').next().unwrap_or(&model_id).to_ascii_lowercase())
    {
        ScanVerdict::Skip {
            reason: "already registered".to_string(),
        }
    } else {
        match best_host {
            None => ScanVerdict::Skip {
                reason: "no hosts in site to fit against".to_string(),
            },
            Some(host) => {
                let gib = 1024_f64.powi(3);
                let needed_gb = weight_bytes as f64 / gib;
                let ceiling = host.effective_ceiling_gb();
                if needed_gb > ceiling {
                    ScanVerdict::Skip {
                        reason: format!(
                            "needs {:.2} GB but best host '{}' ceiling is {:.2} GB",
                            needed_gb, host.name, ceiling
                        ),
                    }
                } else {
                    ScanVerdict::Add {
                        reason: format!(
                            "fits '{}' ({:.2} GB weights <= {:.2} GB ceiling)",
                            host.name, needed_gb, ceiling
                        ),
                    }
                }
            }
        }
    };
    DiskScanCandidate {
        path,
        model_id,
        family,
        context,
        verdict,
    }
}

/// Render a dry-run scan report: one line per candidate, plus header and
/// footer. Writes nothing.
pub fn render_disk_scan(candidates: &[DiskScanCandidate]) -> String {
    let adds = candidates
        .iter()
        .filter(|c| matches!(c.verdict, ScanVerdict::Add { .. }))
        .count();
    let skips = candidates.len() - adds;
    let mut lines = vec![format!("{} candidate(s): {adds} add, {skips} skip", candidates.len())];
    for c in candidates {
        match &c.verdict {
            ScanVerdict::Add { .. } => {
                let ctx = c
                    .context
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "none".to_string());
                lines.push(format!("add  {}  ({:?}, ctx {ctx})", c.model_id, c.family));
            }
            ScanVerdict::Skip { reason } => {
                lines.push(format!("skip {}  ({reason})", c.model_id));
            }
        }
    }
    lines.push("remote hosts not scanned".to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gguf_quant_extraction_handles_shards_subdirs_and_mmproj() {
        assert_eq!(
            extract_gguf_quant("qwen2.5-0.5b-instruct-q4_k_m.gguf").as_deref(),
            Some("Q4_K_M")
        );
        assert_eq!(
            extract_gguf_quant("Qwen3-30B-A3B-UD-Q4_K_XL-00001-of-00003.gguf").as_deref(),
            Some("UD-Q4_K_XL")
        );
        assert_eq!(
            extract_gguf_quant("Q4_K_M/gemma-2-9b-it-00002-of-00002.gguf").as_deref(),
            Some("Q4_K_M")
        );
        assert_eq!(
            extract_gguf_quant("Meta-Llama-3.1-8B.IQ4_XS.gguf").as_deref(),
            Some("IQ4_XS")
        );
        assert_eq!(
            extract_gguf_quant("model-fp16.gguf").as_deref(),
            Some("FP16")
        );
        assert!(is_mmproj_file("mmproj-model-f16.gguf"));
        assert!(is_mmproj_file("sub/mmproj-BF16.gguf"));
        assert!(!is_mmproj_file("qwen2.5-7b-q4_k_m.gguf"));
    }

    #[test]
    fn gguf_variants_merge_shards_and_exclude_mmproj() {
        let files = vec![
            RepoFile {
                path: "mmproj-model-f16.gguf".into(),
                size_bytes: 500,
                sha256: None,
            },
            RepoFile {
                path: "model-Q4_K_M-00002-of-00002.gguf".into(),
                size_bytes: 2000,
                sha256: Some("b".into()),
            },
            RepoFile {
                path: "model-Q4_K_M-00001-of-00002.gguf".into(),
                size_bytes: 3000,
                sha256: Some("a".into()),
            },
            RepoFile {
                path: "model-Q8_0.gguf".into(),
                size_bytes: 8000,
                sha256: Some("c".into()),
            },
        ];
        let variants = parse_gguf_variants(&files);
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0].quant, "Q4_K_M");
        assert!(variants[0].is_split);
        assert_eq!(variants[0].total_bytes, 5000);
        assert_eq!(
            variants[0].files[0].path,
            "model-Q4_K_M-00001-of-00002.gguf"
        );
        assert_eq!(variants[1].quant, "Q8_0");
        assert!(!variants[1].is_split);
    }

    #[test]
    fn ollama_tag_normalization_distinguishes_hf_repos() {
        assert_eq!(
            normalize_ollama_tag("llama3.2:latest").as_deref(),
            Some("llama3.2:latest")
        );
        assert_eq!(
            normalize_ollama_tag("ollama:qwen2.5:7b").as_deref(),
            Some("qwen2.5:7b")
        );
        assert_eq!(
            normalize_ollama_tag("library/llama3.2").as_deref(),
            Some("llama3.2:latest")
        );
        assert_eq!(normalize_ollama_tag("Qwen/Qwen2.5-7B-Instruct-GGUF"), None);
        assert_eq!(
            normalize_ollama_tag("Qwen/Qwen2.5-7B-Instruct-GGUF:Q4_K_M"),
            None
        );
    }

    #[test]
    fn safe_rel_path_rejects_traversal() {
        assert!(validate_safe_rel_path("../secret.gguf").is_err());
        assert!(validate_safe_rel_path("/etc/passwd").is_err());
        assert!(validate_safe_rel_path("Q4_K_M/model.gguf").is_ok());
    }

    // ------------------------------------------------------------------
    // On-disk model scan (#76): dry-run adoption of local weights.
    // ------------------------------------------------------------------

    fn scan_tmpdir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cuttle-disk-scan-{tag}-{process}-{n}",
            process = std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Site with a single tiny host (0.001 GB ceiling) for fit-gate tests.
    fn tiny_host_site(models: Option<&str>) -> Site {
        let models_block = models
            .map(|m| format!("models:\n{m}\n"))
            .unwrap_or_default();
        let yaml = format!(
            "hosts:\n  tiny:\n    os: macos\n    memory_gb: 0.001\n{models_block}"
        );
        Site::from_value(
            "scan-test.yaml",
            serde_yaml_ng::from_str(&yaml).expect("test site yaml"),
        )
        .expect("test site")
    }

    #[test]
    fn disk_scan_adds_known_family_from_hf_cache() {
        let base = scan_tmpdir("add");
        let hf = base.join("hub");
        let snap = hf.join("models--TestOrg--qwen3-4b-GGUF/snapshots/abc123");
        fs::create_dir_all(&snap).unwrap();
        fs::write(snap.join("qwen3-4b-Q4_K_M.gguf"), vec![0u8; 512 * 1024]).unwrap();
        let roots = DiskScanRoots {
            hf_hub: hf,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(None);
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        let c = &cands[0];
        assert_eq!(c.model_id, "TestOrg/qwen3-4b-GGUF");
        assert_eq!(c.family, Family::Qwen);
        assert_eq!(c.context, Some(262144));
        assert!(matches!(c.verdict, ScanVerdict::Add { .. }), "{:?}", c.verdict);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_skips_unknown_family() {
        let base = scan_tmpdir("unknown");
        let hf = base.join("hub");
        let snap = hf.join("models--anon--mystery-weights/snapshots/abc123");
        fs::create_dir_all(&snap).unwrap();
        fs::write(snap.join("model-Q4_K_M.gguf"), vec![0u8; 1024]).unwrap();
        let roots = DiskScanRoots {
            hf_hub: hf,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(None);
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        let c = &cands[0];
        assert_eq!(c.family, Family::Unknown);
        match &c.verdict {
            ScanVerdict::Skip { reason } => {
                assert_eq!(reason, "unknown family; no context to assume");
            }
            other => panic!("expected Skip, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_skips_already_registered_id() {
        let base = scan_tmpdir("registered");
        let omlx = base.join("omlx-models");
        let model_dir = omlx.join("bonsai-27b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors"), vec![0u8; 1024]).unwrap();
        let roots = DiskScanRoots {
            omlx_models: omlx,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(Some("  bonsai-27b:\n    memory_gb: 20"));
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        match &cands[0].verdict {
            ScanVerdict::Skip { reason } => assert_eq!(reason, "already registered"),
            other => panic!("expected Skip, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_skips_unfit_model_naming_gb() {
        let base = scan_tmpdir("unfit");
        let omlx = base.join("omlx-models");
        let model_dir = omlx.join("qwen3-70b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors"), vec![0u8; 4 * 1024 * 1024]).unwrap();
        let roots = DiskScanRoots {
            omlx_models: omlx,
            ..DiskScanRoots::default()
        };
        let site = tiny_host_site(None);
        let cands = scan_disk_models_with_roots(&site, &roots);
        assert_eq!(cands.len(), 1);
        match &cands[0].verdict {
            ScanVerdict::Skip { reason } => {
                assert!(reason.contains("GB"), "reason must name GB: {reason}");
                assert!(reason.contains("needs"), "reason must name need: {reason}");
            }
            other => panic!("expected Skip, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_scan_render_header_lines_and_footer() {
        let cands = vec![
            DiskScanCandidate {
                path: "/x".into(),
                model_id: "qwen3-4b".into(),
                family: Family::Qwen,
                context: Some(262144),
                verdict: ScanVerdict::Add {
                    reason: "fits 'tiny'".into(),
                },
            },
            DiskScanCandidate {
                path: "/y".into(),
                model_id: "mystery".into(),
                family: Family::Unknown,
                context: None,
                verdict: ScanVerdict::Skip {
                    reason: "unknown family; no context to assume".into(),
                },
            },
        ];
        let out = render_disk_scan(&cands);
        println!("{out}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "2 candidate(s): 1 add, 1 skip");
        assert_eq!(lines[1], "add  qwen3-4b  (Qwen, ctx 262144)");
        assert_eq!(lines[2], "skip mystery  (unknown family; no context to assume)");
        assert_eq!(lines[3], "remote hosts not scanned");
    }
}

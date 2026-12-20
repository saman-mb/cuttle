use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tokio::sync::mpsc;

use crate::cluster_edit::Change;
use crate::proc;

pub const DEFAULT_HF_API_BASE: &str = "https://huggingface.co";
pub const DEFAULT_HF_CDN_BASE: &str = "https://huggingface.co";
pub const DEFAULT_OLLAMA_REGISTRY_BASE: &str = "https://registry.ollama.ai";
pub const DEFAULT_OLLAMA_API_BASE: &str = "http://127.0.0.1:11434";

pub(crate) const PREFERRED_QUANT_ORDER: &[&str] = &[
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
    pub activation: Option<crate::apply::ApplyReport>,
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

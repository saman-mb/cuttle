//! Hardware-aware model fitting, engine ranking, placement, pre-flight capacity
//! guards, fleet upgrade audits, and Day-1 throughput priors powered by
//! `llmfit-core`.
//!
//! # Critical Bandwidth Gate
//! `llmfit` silently falls back to generic constants (for example `153.6 GB/s`
//! on Apple Silicon chips missing from its bandwidth table such as M5 Ultra,
//! or per-backend heuristic constants for unrecognized GPUs). All automated
//! engine/quant ranking, multi-host placement, fleet upgrade audits, and Day-1
//! `estimated_tps` priors in this module **refuse** to guess when a host's
//! bandwidth is a fallback, surfacing an explicit refusal reason instead.
//!
//! Split into submodules (issue #63): [`core`] (verdicts & refusals),
//! [`hardware`] (specs/bandwidth gate), [`catalog`] (llmfit catalog + GGUF
//! audit), [`engine`] (engine ranking), [`placement`] (multi-host placement,
//! fleet fit lines, search), [`preflight`] (capacity guards), [`audit`]
//! (fleet upgrade audit), [`priors`] (Day-1 throughput priors). The public API
//! is re-exported here unchanged.

pub use llmfit_core::fit::{CalcConfig, FitLevel, InferenceRuntime, ModelFit, RunMode};
pub use llmfit_core::hardware::{gpu_memory_bandwidth_gbps, GpuBackend, GpuInfo, SystemSpecs};
pub use llmfit_core::hwprofile::{catalog as hardware_profile_catalog, HardwareProfile, LoadedProfile};
pub use llmfit_core::models::{KvQuant, LlmModel, ModelDatabase, ModelFormat, UseCase};

/// Default minimum live samples required before measured tok/s supersedes
/// `llmfit` Day-1 estimates.
pub const DEFAULT_MIN_MEASURED_SAMPLES: u32 = 3;

/// Default headroom (GB) reserved for the OS and runtime buffers when
/// `routing.policy.headroom_gb` is not explicitly configured.
pub const DEFAULT_HEADROOM_GB: f64 = 8.0;

/// Fraction of host ceiling above which a single model is treated as "solo"
/// (matching `docs/routing.md` and `src/render.rs`).
pub const SOLO_MODEL_FRACTION: f64 = 0.60;

/// Conservative context length assumed when a placement omits `context`.
pub const DEFAULT_PLACEMENT_CONTEXT: u32 = 8_192;

mod audit;
mod catalog;
mod core;
mod engine;
mod hardware;
mod placement;
mod preflight;
mod priors;
mod search;

#[cfg(test)]
mod tests;

pub use audit::*;
pub use catalog::*;
pub use core::*;
pub use engine::*;
pub use hardware::*;
pub use placement::*;
pub use preflight::*;
pub use priors::*;
pub use search::*;

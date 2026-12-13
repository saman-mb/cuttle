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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value as YamlValue;
use thiserror::Error;

use crate::model_families::{classify_family, family_defaults};
use crate::nodes::match_hosts;
use crate::router::telemetry::PersistedStats;
use crate::schema::Site;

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

// ---------------------------------------------------------------------------
// Core Verdicts & Refusal Errors
// ---------------------------------------------------------------------------

/// Serializable fit verdict mirroring `llmfit_core::fit::FitLevel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FitVerdict {
    Perfect,
    Good,
    Marginal,
    TooTight,
}

impl FitVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            FitVerdict::Perfect => "Perfect",
            FitVerdict::Good => "Good",
            FitVerdict::Marginal => "Marginal",
            FitVerdict::TooTight => "TooTight",
        }
    }

    pub fn is_viable(&self) -> bool {
        *self != FitVerdict::TooTight
    }
}

impl std::fmt::Display for FitVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<FitLevel> for FitVerdict {
    fn from(level: FitLevel) -> Self {
        match level {
            FitLevel::Perfect => FitVerdict::Perfect,
            FitLevel::Good => FitVerdict::Good,
            FitLevel::Marginal => FitVerdict::Marginal,
            FitLevel::TooTight => FitVerdict::TooTight,
        }
    }
}

/// Explicit refusal returned when the bandwidth gate or model metadata gate
/// prevents safe automatic ranking or placement.
#[derive(Debug, Clone, PartialEq, Error, Serialize, Deserialize)]
#[error("{reason}")]
pub struct FitRefusal {
    pub host: String,
    pub reason: String,
    pub detected_fallback_gbps: Option<f64>,
}

// ---------------------------------------------------------------------------
// Bandwidth Provenance & The Critical Fallback Gate
// ---------------------------------------------------------------------------

/// Provenance for a host's resolved memory bandwidth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandwidthSource {
    ExplicitHostConfig,
    HardwareProfile { name: String, origin: String },
    LlmfitTable { gpu_name: String },
    Fallback { reason: String },
}

/// Resolved hardware bandwidth profile and gate status for one host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostBandwidth {
    pub host: String,
    pub gbps: Option<f64>,
    pub verified: bool,
    pub is_fallback: bool,
    pub source: BandwidthSource,
    pub hardware_profile: Option<String>,
    pub ddr_bandwidth_gbps: Option<f64>,
    pub gpu_compute_tflops_fp16: Option<f64>,
    pub unified_memory: bool,
    pub refusal_reason: Option<String>,
}

impl HostBandwidth {
    pub fn summary(&self) -> String {
        match (&self.source, self.gbps) {
            (BandwidthSource::ExplicitHostConfig, Some(gbps)) => {
                format!("{gbps:.1} GB/s (cluster.yaml memory_bandwidth_gbps)")
            }
            (BandwidthSource::HardwareProfile { name, .. }, Some(gbps)) => {
                format!("{gbps:.1} GB/s (hardware_profile: {name})")
            }
            (BandwidthSource::LlmfitTable { gpu_name }, Some(gbps)) => {
                format!("{gbps:.1} GB/s (llmfit table: {gpu_name})")
            }
            (BandwidthSource::Fallback { reason }, Some(gbps)) => {
                format!("FALLBACK {gbps:.1} GB/s — {reason}")
            }
            (BandwidthSource::Fallback { reason }, None) => {
                format!("FALLBACK (unverified) — {reason}")
            }
            (_, None) => "FALLBACK (unverified)".to_string(),
        }
    }
}

/// Hardware description of a host (from `cluster.yaml`, `probe`, or tests).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostHardwareSpec {
    pub name: String,
    pub os: String,
    pub chip: Option<String>,
    pub gpu: Option<String>,
    pub memory_gb: f64,
    pub ceiling_gb: Option<f64>,
    pub memory_bandwidth_gbps: Option<f64>,
    pub hardware_profile: Option<String>,
    pub backends: Vec<String>,
    pub unified_memory: Option<bool>,
    pub gpu_backend: Option<String>,
}

impl HostHardwareSpec {
    /// Effective usable memory ceiling in GB (`ceiling_gb` if set, else `memory_gb`).
    pub fn effective_ceiling_gb(&self) -> f64 {
        self.ceiling_gb.unwrap_or(self.memory_gb)
    }

    pub fn unified(&self) -> bool {
        if let Some(u) = self.unified_memory {
            return u;
        }
        let os = self.os.to_lowercase();
        let combined = format!(
            "{} {}",
            self.chip.as_deref().unwrap_or(""),
            self.gpu.as_deref().unwrap_or("")
        )
        .to_lowercase();
        if os == "macos" && (combined.contains("apple") || combined.contains("m1") || combined.contains("m2") || combined.contains("m3") || combined.contains("m4") || combined.contains("m5")) {
            return true;
        }
        combined.contains("gfx1151")
            || combined.contains("strix halo")
            || combined.contains("8060s")
            || combined.contains("8050s")
            || combined.contains("ryzen ai max")
            || combined.contains("dgx spark")
            || combined.contains("gb10")
    }
}

/// Extract a `HostHardwareSpec` for `host_name` from a parsed `Site`.
pub fn host_spec_from_site(site: &Site, host_name: &str) -> Option<HostHardwareSpec> {
    let host_map = site.hosts_map()?.get(YamlValue::from(host_name))?.as_mapping()?;
    let opt_str = |k: &str| {
        host_map
            .get(YamlValue::from(k))
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
    };
    let opt_f64 = |k: &str| host_map.get(YamlValue::from(k)).and_then(|v| v.as_f64());
    let backends = host_map
        .get(YamlValue::from("backend"))
        .and_then(|v| v.as_mapping())
        .map(|bm| {
            bm.keys()
                .filter_map(|k| k.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();

    Some(HostHardwareSpec {
        name: host_name.to_string(),
        os: opt_str("os").unwrap_or_else(|| "unknown".to_string()),
        chip: opt_str("chip"),
        gpu: opt_str("gpu"),
        memory_gb: opt_f64("memory_gb").unwrap_or(0.0),
        ceiling_gb: opt_f64("ceiling_gb"),
        memory_bandwidth_gbps: opt_f64("memory_bandwidth_gbps"),
        hardware_profile: opt_str("hardware_profile"),
        backends,
        unified_memory: host_map
            .get(YamlValue::from("unified_memory"))
            .and_then(|v| v.as_bool()),
        gpu_backend: opt_str("gpu_backend"),
    })
}

/// Extract all hosts declared in a `Site`, preserving YAML declaration order.
pub fn cluster_hosts_from_site(site: &Site) -> Vec<HostHardwareSpec> {
    let Some(hosts) = site.hosts_map() else {
        return Vec::new();
    };
    hosts
        .keys()
        .filter_map(|k| k.as_str())
        .filter_map(|name| host_spec_from_site(site, name))
        .collect()
}

fn normalize_hw_token(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '-' | '_' => ' ',
            other => other.to_ascii_lowercase(),
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn canonical_gpu_lookup_name(raw: &str) -> String {
    let norm = normalize_hw_token(raw);
    if norm.contains("gfx1151") {
        return "AMD Radeon 8060S Graphics (gfx1151)".to_string();
    }
    if norm.starts_with("apple m") || norm.contains("apple silicon") {
        // Turn "apple m5 ultra" into "Apple M5 Ultra" while preserving full tokens.
        return norm
            .split_whitespace()
            .map(|w| {
                let mut chars = w.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
    }
    raw.trim().to_string()
}

/// Detect when `llmfit_core::hardware::gpu_memory_bandwidth_gbps` returned a
/// generic/base-tier fallback instead of an exact SKU match (for example
/// `"Apple M5 Ultra"` falling back to base M5 `153.6 GB/s`).
pub fn is_fallback_table_bandwidth(gpu_or_chip: &str, memory_gb: f64, table_gbps: f64) -> Option<String> {
    let norm = normalize_hw_token(gpu_or_chip);
    let is_apple = norm.contains("apple")
        || norm.starts_with("m1")
        || norm.starts_with("m2")
        || norm.starts_with("m3")
        || norm.starts_with("m4")
        || norm.starts_with("m5");

    if is_apple {
        let is_high_tier = norm.contains("ultra") || norm.contains("max") || norm.contains("pro");
        // Base M-series bandwidths in llmfit's lookup table:
        // M5 = 153.6, M4 = 120.0, M3 = 100.0, M2 = 100.0, M1 = 68.0
        if norm.contains("m5") && (table_gbps - 153.6).abs() < 0.2 && (is_high_tier || memory_gb >= 64.0) {
            return Some(format!(
                "'{gpu_or_chip}' is missing from llmfit's bandwidth table and fell back to generic M5 153.6 GB/s (~6.5x underestimate on M5 Ultra); configure memory_bandwidth_gbps or hardware_profile"
            ));
        }
        if is_high_tier && ((table_gbps - 153.6).abs() < 0.2
            || (table_gbps - 120.0).abs() < 0.2
            || (table_gbps - 100.0).abs() < 0.2
            || (table_gbps - 68.0).abs() < 0.2)
        {
            return Some(format!(
                "'{gpu_or_chip}' fell back to base Apple Silicon bandwidth {table_gbps:.1} GB/s; configure memory_bandwidth_gbps or hardware_profile"
            ));
        }
    }
    None
}

fn load_profile_by_ref(
    prof_ref: &str,
    profiles: &[LoadedProfile],
) -> Result<(HardwareProfile, String), String> {
    let trimmed = prof_ref.trim();
    if trimmed.is_empty() {
        return Err("hardware_profile cannot be empty".to_string());
    }
    let as_path = Path::new(trimmed);
    if trimmed.ends_with(".json") || trimmed.contains('/') || trimmed.contains('\\') {
        let text = std::fs::read_to_string(as_path)
            .map_err(|e| format!("cannot read hardware_profile {}: {e}", as_path.display()))?;
        let profile = HardwareProfile::parse(&text)
            .map_err(|e| format!("{}: {e}", as_path.display()))?;
        profile
            .validate()
            .map_err(|e| format!("{}: {e}", as_path.display()))?;
        return Ok((profile, as_path.display().to_string()));
    }
    if let Some(loaded) = profiles.iter().find(|p| p.profile.name == trimmed) {
        return Ok((loaded.profile.clone(), loaded.origin.label()));
    }
    Err(format!(
        "hardware_profile '{trimmed}' not found in llmfit hardware profiles"
    ))
}

fn match_profile_for_host<'a>(
    host: &HostHardwareSpec,
    profiles: &'a [LoadedProfile],
) -> Option<&'a LoadedProfile> {
    let candidates: Vec<String> = [host.gpu.as_deref(), host.chip.as_deref()]
        .into_iter()
        .flatten()
        .map(canonical_gpu_lookup_name)
        .collect();
    if candidates.is_empty() {
        return None;
    }

    // Prefer user profiles over bundled profiles when both match.
    let mut ordered: Vec<&LoadedProfile> = profiles.iter().collect();
    ordered.sort_by_key(|p| match p.origin {
        llmfit_core::hwprofile::ProfileOrigin::User(_)
        | llmfit_core::hwprofile::ProfileOrigin::File(_) => 0,
        llmfit_core::hwprofile::ProfileOrigin::Embedded => 1,
    });

    ordered.into_iter().find(|loaded| {
        loaded.profile.matcher.as_ref().is_some_and(|m| {
            let needle = normalize_hw_token(&m.gpu_name_contains);
            !needle.is_empty()
                && candidates
                    .iter()
                    .any(|cand| normalize_hw_token(cand).contains(&needle))
        })
    })
}

/// Resolve a host's verified memory bandwidth using the installed + embedded
/// `llmfit` hardware profile catalog.
pub fn resolve_host_bandwidth(host: &HostHardwareSpec) -> HostBandwidth {
    let cat = hardware_profile_catalog();
    resolve_host_bandwidth_with_profiles(host, &cat.profiles)
}

/// Resolve a host's memory bandwidth against an explicit profile catalog slice
/// (deterministic and race-free for unit tests).
pub fn resolve_host_bandwidth_with_profiles(
    host: &HostHardwareSpec,
    profiles: &[LoadedProfile],
) -> HostBandwidth {
    let unified = host.unified();

    // Load optional profile metadata if explicitly referenced.
    let explicit_profile = host
        .hardware_profile
        .as_deref()
        .map(|pref| load_profile_by_ref(pref, profiles));

    if let Some(bw) = host.memory_bandwidth_gbps {
        if !bw.is_finite() || bw <= 0.0 {
            let reason = format!(
                "host '{}' has invalid memory_bandwidth_gbps ({bw}); must be > 0",
                host.name
            );
            return HostBandwidth {
                host: host.name.clone(),
                gbps: None,
                verified: false,
                is_fallback: true,
                source: BandwidthSource::Fallback {
                    reason: reason.clone(),
                },
                hardware_profile: host.hardware_profile.clone(),
                ddr_bandwidth_gbps: None,
                gpu_compute_tflops_fp16: None,
                unified_memory: unified,
                refusal_reason: Some(reason),
            };
        }
        let (prof_name, ddr, tflops, prof_unified) = match explicit_profile {
            Some(Ok((p, _))) => (
                Some(p.name),
                p.hardware.ddr_bandwidth_gbps,
                p.hardware.gpu_compute_tflops_fp16,
                p.hardware.unified_memory,
            ),
            _ => (host.hardware_profile.clone(), None, None, unified),
        };
        return HostBandwidth {
            host: host.name.clone(),
            gbps: Some(bw),
            verified: true,
            is_fallback: false,
            source: BandwidthSource::ExplicitHostConfig,
            hardware_profile: prof_name,
            ddr_bandwidth_gbps: ddr,
            gpu_compute_tflops_fp16: tflops,
            unified_memory: prof_unified,
            refusal_reason: None,
        };
    }

    if let Some(prof_res) = explicit_profile {
        match prof_res {
            Ok((profile, origin)) => {
                if let Some(bw) = profile.hardware.gpu_memory_bandwidth_gbps {
                    return HostBandwidth {
                        host: host.name.clone(),
                        gbps: Some(bw),
                        verified: true,
                        is_fallback: false,
                        source: BandwidthSource::HardwareProfile {
                            name: profile.name.clone(),
                            origin,
                        },
                        hardware_profile: Some(profile.name),
                        ddr_bandwidth_gbps: profile.hardware.ddr_bandwidth_gbps,
                        gpu_compute_tflops_fp16: profile.hardware.gpu_compute_tflops_fp16,
                        unified_memory: profile.hardware.unified_memory,
                        refusal_reason: None,
                    };
                }
                let reason = format!(
                    "hardware_profile '{}' on host '{}' has no gpu_memory_bandwidth_gbps",
                    profile.name, host.name
                );
                return HostBandwidth {
                    host: host.name.clone(),
                    gbps: None,
                    verified: false,
                    is_fallback: true,
                    source: BandwidthSource::Fallback {
                        reason: reason.clone(),
                    },
                    hardware_profile: Some(profile.name),
                    ddr_bandwidth_gbps: profile.hardware.ddr_bandwidth_gbps,
                    gpu_compute_tflops_fp16: profile.hardware.gpu_compute_tflops_fp16,
                    unified_memory: profile.hardware.unified_memory,
                    refusal_reason: Some(reason),
                };
            }
            Err(err) => {
                let reason = format!("host '{}': {err}", host.name);
                return HostBandwidth {
                    host: host.name.clone(),
                    gbps: None,
                    verified: false,
                    is_fallback: true,
                    source: BandwidthSource::Fallback {
                        reason: reason.clone(),
                    },
                    hardware_profile: host.hardware_profile.clone(),
                    ddr_bandwidth_gbps: None,
                    gpu_compute_tflops_fp16: None,
                    unified_memory: unified,
                    refusal_reason: Some(reason),
                };
            }
        }
    }

    // Check hardware profile matcher rules (user profiles take precedence over bundled).
    if let Some(matched) = match_profile_for_host(host, profiles) {
        if let Some(bw) = matched.profile.hardware.gpu_memory_bandwidth_gbps {
            return HostBandwidth {
                host: host.name.clone(),
                gbps: Some(bw),
                verified: true,
                is_fallback: false,
                source: BandwidthSource::HardwareProfile {
                    name: matched.profile.name.clone(),
                    origin: matched.origin.label(),
                },
                hardware_profile: Some(matched.profile.name.clone()),
                ddr_bandwidth_gbps: matched.profile.hardware.ddr_bandwidth_gbps,
                gpu_compute_tflops_fp16: matched.profile.hardware.gpu_compute_tflops_fp16,
                unified_memory: matched.profile.hardware.unified_memory,
                refusal_reason: None,
            };
        }
    }

    // Fall back to llmfit's GPU bandwidth table, gating out generic fallbacks.
    let raw_id = host.gpu.as_deref().or(host.chip.as_deref()).unwrap_or("");
    if raw_id.trim().is_empty() {
        let reason = format!(
            "host '{}' has no chip, gpu, memory_bandwidth_gbps, or hardware_profile configured (would use generic backend fallback)",
            host.name
        );
        return HostBandwidth {
            host: host.name.clone(),
            gbps: None,
            verified: false,
            is_fallback: true,
            source: BandwidthSource::Fallback {
                reason: reason.clone(),
            },
            hardware_profile: None,
            ddr_bandwidth_gbps: None,
            gpu_compute_tflops_fp16: None,
            unified_memory: unified,
            refusal_reason: Some(reason),
        };
    }

    let lookup_name = canonical_gpu_lookup_name(raw_id);
    match gpu_memory_bandwidth_gbps(&lookup_name) {
        Some(bw) => {
            if let Some(reason) = is_fallback_table_bandwidth(&lookup_name, host.memory_gb, bw) {
                return HostBandwidth {
                    host: host.name.clone(),
                    gbps: Some(bw),
                    verified: false,
                    is_fallback: true,
                    source: BandwidthSource::Fallback {
                        reason: reason.clone(),
                    },
                    hardware_profile: None,
                    ddr_bandwidth_gbps: None,
                    gpu_compute_tflops_fp16: None,
                    unified_memory: unified,
                    refusal_reason: Some(reason),
                };
            }
            HostBandwidth {
                host: host.name.clone(),
                gbps: Some(bw),
                verified: true,
                is_fallback: false,
                source: BandwidthSource::LlmfitTable {
                    gpu_name: lookup_name,
                },
                hardware_profile: None,
                ddr_bandwidth_gbps: unified.then_some(bw),
                gpu_compute_tflops_fp16: None,
                unified_memory: unified,
                refusal_reason: None,
            }
        }
        None => {
            let reason = format!(
                "GPU/chip '{lookup_name}' on host '{}' is absent from llmfit's bandwidth table (backend constant fallback); configure hardware_profile or memory_bandwidth_gbps",
                host.name
            );
            HostBandwidth {
                host: host.name.clone(),
                gbps: None,
                verified: false,
                is_fallback: true,
                source: BandwidthSource::Fallback {
                    reason: reason.clone(),
                },
                hardware_profile: None,
                ddr_bandwidth_gbps: None,
                gpu_compute_tflops_fp16: None,
                unified_memory: unified,
                refusal_reason: Some(reason),
            }
        }
    }
}

/// Resolve the local machine's bandwidth profile (used by `cuttle probe`).
pub fn resolve_local_bandwidth(chip: &str, gpu: Option<&str>, memory_gb: f64) -> HostBandwidth {
    let os = std::env::consts::OS.to_string();
    let host = HostHardwareSpec {
        name: "local".to_string(),
        os,
        chip: (!chip.trim().is_empty()).then(|| chip.to_string()),
        gpu: gpu.map(ToString::to_string),
        memory_gb,
        ceiling_gb: None,
        memory_bandwidth_gbps: None,
        hardware_profile: None,
        backends: Vec::new(),
        unified_memory: None,
        gpu_backend: None,
    };
    resolve_host_bandwidth(&host)
}

/// Enforce the critical bandwidth gate, returning verified GB/s or `FitRefusal`.
pub fn check_bandwidth_gate(bw: &HostBandwidth) -> Result<f64, FitRefusal> {
    if bw.verified && !bw.is_fallback {
        if let Some(gbps) = bw.gbps.filter(|v| v.is_finite() && *v > 0.0) {
            return Ok(gbps);
        }
    }
    Err(FitRefusal {
        host: bw.host.clone(),
        reason: bw.refusal_reason.clone().unwrap_or_else(|| {
            format!(
                "refusing automatic ranking on host '{}': bandwidth profile is unverified fallback",
                bw.host
            )
        }),
        detected_fallback_gbps: bw.gbps,
    })
}

fn host_gpu_backend(host: &HostHardwareSpec) -> GpuBackend {
    if let Some(ref b) = host.gpu_backend {
        match b.to_lowercase().as_str() {
            "metal" => return GpuBackend::Metal,
            "cuda" => return GpuBackend::Cuda,
            "rocm" | "hip" => return GpuBackend::Rocm,
            "vulkan" => return GpuBackend::Vulkan,
            "sycl" => return GpuBackend::Sycl,
            _ => {}
        }
    }
    let os = host.os.to_lowercase();
    let hw = format!(
        "{} {}",
        host.chip.as_deref().unwrap_or(""),
        host.gpu.as_deref().unwrap_or("")
    )
    .to_lowercase();
    if os == "macos" {
        GpuBackend::Metal
    } else if hw.contains("nvidia") || hw.contains("rtx") || hw.contains("h100") || hw.contains("a100") || hw.contains("l40") {
        GpuBackend::Cuda
    } else if hw.contains("gfx1151") || hw.contains("8060s") || hw.contains("strix halo") || hw.contains("radeon") {
        GpuBackend::Vulkan
    } else if hw.contains("amd") || hw.contains("instinct") || hw.contains("mi") {
        GpuBackend::Rocm
    } else if std::env::consts::ARCH == "aarch64" {
        GpuBackend::CpuArm
    } else {
        GpuBackend::CpuX86
    }
}

/// Build an `llmfit_core::hardware::SystemSpecs` representing `host` for a
/// specific cuttle engine/backend.
pub fn build_system_specs(
    host: &HostHardwareSpec,
    bw: &HostBandwidth,
    engine: Option<&str>,
) -> SystemSpecs {
    let ceiling = host.effective_ceiling_gb();
    let unified = bw.unified_memory || host.unified();
    let default_backend = host_gpu_backend(host);

    // llmfit-core's `analyze_with_config` picks MLX automatically when
    // `backend == GpuBackend::Metal && unified_memory`. When evaluating a
    // GGUF/llama.cpp engine (e.g. `llama_swap`, `ollama`, `supervised`) on
    // Apple Silicon, route through `GpuBackend::Vulkan` with the exact verified
    // `gpu_bandwidth_gbps_override` so llmfit uses `QUANT_HIERARCHY` instead of
    // `MLX_QUANT_HIERARCHY` while preserving the real bandwidth roofline.
    let engine_lower = engine.unwrap_or("").to_lowercase();
    let backend = match engine_lower.as_str() {
        "omlx" | "mlx" => GpuBackend::Metal,
        "llama_swap" | "llama_cpp" | "llamacpp" | "ollama" | "supervised" => {
            if default_backend == GpuBackend::Metal {
                GpuBackend::Vulkan
            } else {
                default_backend
            }
        }
        "vllm" => {
            if default_backend == GpuBackend::Metal {
                GpuBackend::Cuda
            } else {
                default_backend
            }
        }
        "vulkan" => GpuBackend::Vulkan,
        "rocm" => GpuBackend::Rocm,
        _ => default_backend,
    };

    let gpu_name = host
        .gpu
        .as_deref()
        .or(host.chip.as_deref())
        .map(canonical_gpu_lookup_name);
    let has_gpu = gpu_name.is_some()
        || matches!(
            backend,
            GpuBackend::Metal | GpuBackend::Cuda | GpuBackend::Rocm | GpuBackend::Vulkan | GpuBackend::Sycl
        );

    let gpus = if has_gpu {
        vec![GpuInfo {
            name: gpu_name.clone().unwrap_or_else(|| "Host GPU".to_string()),
            vram_gb: Some(ceiling),
            backend,
            count: 1,
            unified_memory: unified,
            free_vram_gb: None,
            free_vram_per_card_gb: Vec::new(),
            pcie_links: Vec::new(),
        }]
    } else {
        Vec::new()
    };

    SystemSpecs {
        total_ram_gb: host.memory_gb,
        available_ram_gb: ceiling,
        total_cpu_cores: 16,
        cpu_name: host
            .chip
            .clone()
            .unwrap_or_else(|| format!("{} host", host.os)),
        has_gpu,
        gpu_vram_gb: has_gpu.then_some(ceiling),
        total_gpu_vram_gb: has_gpu.then_some(ceiling),
        gpu_available_gb: None,
        gpu_name,
        gpu_count: u32::from(has_gpu),
        unified_memory: unified,
        backend,
        gpus,
        cluster_mode: false,
        cluster_node_count: 1,
        cluster_node_gpu_counts: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Minimal GGUF Header Audit (handles models absent from llmfit's HF DB)
// ---------------------------------------------------------------------------

const GGUF_MAGIC: u32 = 0x4655_4747;
const MAX_GGUF_STRING_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GGUF_DIMS: usize = 16;

/// Architecture and weight summary extracted directly from a GGUF file header
/// without reading tensor weights.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GgufAuditSummary {
    pub model_name: Option<String>,
    pub architecture: Option<String>,
    pub gguf_version: u32,
    pub block_count: Option<u64>,
    pub attention_heads: Option<u64>,
    pub key_value_heads: Option<u64>,
    pub key_length: Option<u64>,
    pub context_length: Option<u64>,
    pub embedding_length: Option<u64>,
    pub expert_count: Option<u64>,
    pub expert_used_count: Option<u64>,
    pub expert_feed_forward_length: Option<u64>,
    pub kv_lora_rank: Option<u64>,
    pub vocab_size: Option<u64>,
    pub total_parameters: u64,
    pub active_parameters: Option<u64>,
    pub weights_bytes: u64,
    pub dominant_quant: Option<String>,
    pub is_moe: bool,
    pub shard_count: u32,
}

fn ggml_layout(dtype_id: u32) -> Option<(u64, u64, &'static str)> {
    match dtype_id {
        0 => Some((1, 4, "F32")),
        1 => Some((1, 2, "F16")),
        2 => Some((32, 18, "Q4_0")),
        3 => Some((32, 20, "Q4_1")),
        6 => Some((32, 22, "Q5_0")),
        7 => Some((32, 24, "Q5_1")),
        8 => Some((32, 34, "Q8_0")),
        9 => Some((32, 36, "Q8_1")),
        10 => Some((256, 84, "Q2_K")),
        11 => Some((256, 110, "Q3_K_M")),
        12 => Some((256, 144, "Q4_K_M")),
        13 => Some((256, 176, "Q5_K_M")),
        14 => Some((256, 210, "Q6_K")),
        15 => Some((256, 292, "Q8_0")),
        16..=23 | 29 => Some((256, 98, "Q3_K_M")),
        30 => Some((1, 2, "BF16")),
        34 | 35 => Some((256, 60, "I2_S")),
        39 => Some((32, 17, "MXFP4")),
        40 => Some((64, 36, "MXFP4")),
        _ => None,
    }
}

struct GgufReader<R: Read + Seek> {
    inner: R,
}

impl<R: Read + Seek> GgufReader<R> {
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        self.inner
            .read_exact(buf)
            .map_err(|e| format!("truncated GGUF header: {e}"))
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0])
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let mut b = [0u8; 2];
        self.read_exact(&mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let mut b = [0u8; 4];
        self.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        let mut b = [0u8; 8];
        self.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn skip(&mut self, n: u64) -> Result<(), String> {
        let off: i64 = n
            .try_into()
            .map_err(|_| format!("GGUF skip offset overflow: {n}"))?;
        self.inner
            .seek(SeekFrom::Current(off))
            .map_err(|e| format!("cannot seek in GGUF header: {e}"))?;
        Ok(())
    }

    fn read_string(&mut self, wide: bool) -> Result<String, String> {
        let len = if wide {
            self.read_u64()?
        } else {
            u64::from(self.read_u32()?)
        };
        if len > MAX_GGUF_STRING_BYTES {
            return Err(format!("GGUF string exceeds safety limit: {len}"));
        }
        let mut buf = vec![0u8; len as usize];
        self.read_exact(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn read_scalar_or_skip(&mut self, vtype: u32, wide: bool) -> Result<Option<GgufMetaVal>, String> {
        Ok(match vtype {
            0 => Some(GgufMetaVal::U64(u64::from(self.read_u8()?))),
            1 => Some(GgufMetaVal::I64(i64::from(self.read_u8()? as i8))),
            2 => Some(GgufMetaVal::U64(u64::from(self.read_u16()?))),
            3 => Some(GgufMetaVal::I64(i64::from(self.read_u16()? as i16))),
            4 => Some(GgufMetaVal::U64(u64::from(self.read_u32()?))),
            5 => Some(GgufMetaVal::I64(i64::from(self.read_u32()? as i32))),
            6 => {
                let _ = self.read_u32()?;
                None
            }
            7 => Some(GgufMetaVal::Bool(self.read_u8()? != 0)),
            8 => Some(GgufMetaVal::Str(self.read_string(wide)?)),
            9 => {
                let elem_type = self.read_u32()?;
                let len = if wide {
                    self.read_u64()?
                } else {
                    u64::from(self.read_u32()?)
                };
                match elem_type {
                    0 | 1 | 7 => self.skip(len)?,
                    2 | 3 => self.skip(len.saturating_mul(2))?,
                    4..=6 => self.skip(len.saturating_mul(4))?,
                    10..=12 => self.skip(len.saturating_mul(8))?,
                    8 => {
                        for _ in 0..len {
                            let slen = if wide {
                                self.read_u64()?
                            } else {
                                u64::from(self.read_u32()?)
                            };
                            self.skip(slen)?;
                        }
                    }
                    other => return Err(format!("unsupported GGUF array element type {other}")),
                }
                None
            }
            10 => Some(GgufMetaVal::U64(self.read_u64()?)),
            11 => Some(GgufMetaVal::I64(self.read_u64()? as i64)),
            12 => {
                let _ = self.read_u64()?;
                None
            }
            other => return Err(format!("unknown GGUF metadata value type {other}")),
        })
    }
}

#[derive(Debug, Clone)]
enum GgufMetaVal {
    U64(u64),
    I64(i64),
    Bool(bool),
    Str(String),
}

impl GgufMetaVal {
    fn as_u64(&self) -> Option<u64> {
        match self {
            GgufMetaVal::U64(v) => Some(*v),
            GgufMetaVal::I64(v) if *v >= 0 => Some(*v as u64),
            GgufMetaVal::Bool(b) => Some(u64::from(*b)),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            GgufMetaVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

/// Detect sharded GGUF filename suffix `...-NNNNN-of-MMMMM.gguf` -> `MMMMM`.
fn parse_gguf_shard_total(name: &str) -> u32 {
    let Some(stem) = name.strip_suffix(".gguf") else {
        return 1;
    };
    let Some((prefix, total_str)) = stem.rsplit_once("-of-") else {
        return 1;
    };
    let Some((_, idx_str)) = prefix.rsplit_once('-') else {
        return 1;
    };
    if idx_str.len() == 5
        && total_str.len() == 5
        && idx_str.chars().all(|c| c.is_ascii_digit())
        && total_str.chars().all(|c| c.is_ascii_digit())
    {
        total_str.parse::<u32>().ok().filter(|&n| n >= 1).unwrap_or(1)
    } else {
        1
    }
}

/// Inspect a GGUF header from any seekable reader.
pub fn inspect_gguf_header<R: Read + Seek>(
    reader: R,
    shard_count: u32,
) -> Result<GgufAuditSummary, String> {
    let mut r = GgufReader { inner: reader };
    let magic = r.read_u32()?;
    if magic != GGUF_MAGIC {
        return Err(format!("not a GGUF file (bad magic {magic:#010x})"));
    }
    let version = r.read_u32()?;
    if !(1..=3).contains(&version) {
        return Err(format!("unsupported GGUF version {version}"));
    }
    let wide = version >= 2;
    let (tensor_count, kv_count) = if wide {
        (r.read_u64()?, r.read_u64()?)
    } else {
        (u64::from(r.read_u32()?), u64::from(r.read_u32()?))
    };

    let mut meta: BTreeMap<String, GgufMetaVal> = BTreeMap::new();
    for _ in 0..kv_count {
        let key = r.read_string(wide)?;
        let vtype = r.read_u32()?;
        if let Some(val) = r.read_scalar_or_skip(vtype, wide)? {
            meta.insert(key, val);
        }
    }

    let mut total_parameters = 0u64;
    let mut routed_expert_elements = 0u64;
    let mut has_routed_experts = false;
    let mut weights_bytes = 0u64;
    let mut quant_bytes: HashMap<&'static str, u64> = HashMap::new();

    for _ in 0..tensor_count {
        let name = r.read_string(wide)?;
        let ndims = r.read_u32()? as usize;
        if ndims == 0 || ndims > MAX_GGUF_DIMS {
            return Err(format!("tensor '{name}' has implausible ndims {ndims}"));
        }
        let mut elements = 1u64;
        for _ in 0..ndims {
            elements = elements.saturating_mul(r.read_u64()?);
        }
        let dtype_id = r.read_u32()?;
        let _offset = r.read_u64()?;

        total_parameters = total_parameters.saturating_add(elements);
        if name.contains("_exps.") {
            has_routed_experts = true;
            routed_expert_elements = routed_expert_elements.saturating_add(elements);
        }
        if let Some((block, tsize, label)) = ggml_layout(dtype_id) {
            let bytes = elements.div_ceil(block).saturating_mul(tsize);
            weights_bytes = weights_bytes.saturating_add(bytes);
            *quant_bytes.entry(label).or_default() += bytes;
        }
    }

    let arch = meta
        .get("general.architecture")
        .and_then(GgufMetaVal::as_str)
        .map(ToString::to_string);
    let prefix = arch.as_deref().unwrap_or("");
    let get_arch_u64 = |suffix: &str| {
        if prefix.is_empty() {
            None
        } else {
            meta.get(&format!("{prefix}.{suffix}"))
                .and_then(GgufMetaVal::as_u64)
        }
    };

    let expert_count = get_arch_u64("expert_count");
    let expert_used_count = get_arch_u64("expert_used_count");
    let scale = u64::from(shard_count.max(1));
    let total_parameters = total_parameters.saturating_mul(scale);
    let routed_expert_elements = routed_expert_elements.saturating_mul(scale);
    let weights_bytes = weights_bytes.saturating_mul(scale);

    let is_moe = has_routed_experts || expert_count.is_some_and(|c| c > 1);
    let active_parameters = if is_moe {
        match (expert_count, expert_used_count) {
            (Some(count), Some(used)) if count > 0 => {
                let inactive = routed_expert_elements
                    .saturating_mul(count.saturating_sub(used.min(count)))
                    / count;
                Some(total_parameters.saturating_sub(inactive))
            }
            _ => None,
        }
    } else {
        Some(total_parameters)
    };

    let dominant_quant = quant_bytes
        .into_iter()
        .max_by_key(|(_, b)| *b)
        .map(|(q, _)| q.to_string());

    let block_count = get_arch_u64("block_count");
    let attention_heads = get_arch_u64("attention.head_count");
    let key_value_heads = get_arch_u64("attention.head_count_kv");
    let key_length = get_arch_u64("attention.key_length");
    let context_length = get_arch_u64("context_length");
    let embedding_length = get_arch_u64("embedding_length");
    let expert_feed_forward_length = get_arch_u64("expert_feed_forward_length");
    let kv_lora_rank = get_arch_u64("attention.kv_lora_rank");
    let vocab_size = get_arch_u64("vocab_size");

    Ok(GgufAuditSummary {
        model_name: meta
            .get("general.name")
            .or_else(|| meta.get("general.basename"))
            .and_then(GgufMetaVal::as_str)
            .map(ToString::to_string),
        architecture: arch,
        gguf_version: version,
        block_count,
        attention_heads,
        key_value_heads,
        key_length,
        context_length,
        embedding_length,
        expert_count,
        expert_used_count,
        expert_feed_forward_length,
        kv_lora_rank,
        vocab_size,
        total_parameters,
        active_parameters,
        weights_bytes,
        dominant_quant,
        is_moe,
        shard_count: shard_count.max(1),
    })
}

/// Inspect a local `.gguf` file header on disk.
pub fn inspect_gguf_file(path: &Path) -> Result<GgufAuditSummary, String> {
    let f = File::open(path).map_err(|e| format!("cannot open GGUF {}: {e}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let shards = parse_gguf_shard_total(name);
    inspect_gguf_header(BufReader::new(f), shards)
}

/// Convert a `GgufAuditSummary` into an `LlmModel` compatible with `llmfit-core`.
pub fn gguf_summary_to_llm_model(summary: &GgufAuditSummary, display_name: &str) -> LlmModel {
    let params_b = (summary.total_parameters as f64) / 1e9;
    let quant = summary
        .dominant_quant
        .clone()
        .unwrap_or_else(|| "Q4_K_M".to_string());
    let param_str = if params_b >= 1.0 {
        format!("{params_b:.1}B")
    } else {
        format!("{:.0}M", params_b * 1000.0)
    };
    let head_dim = summary.key_length.or_else(|| {
        match (summary.embedding_length, summary.attention_heads) {
            (Some(emb), Some(h)) if h > 0 => Some(emb / h),
            _ => None,
        }
    });
    let weights_gb = (summary.weights_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
    let min_ram = (weights_gb + 0.5).max(0.5);

    LlmModel {
        name: summary
            .model_name
            .clone()
            .unwrap_or_else(|| display_name.to_string()),
        provider: "gguf".to_string(),
        parameter_count: param_str,
        parameters_raw: (summary.total_parameters > 0).then_some(summary.total_parameters),
        min_ram_gb: min_ram,
        recommended_ram_gb: min_ram * 1.25,
        min_vram_gb: Some(min_ram),
        quantization: quant,
        context_length: summary
            .context_length
            .and_then(|c| u32::try_from(c).ok())
            .unwrap_or(32_768),
        use_case: "General text generation".to_string(),
        is_moe: summary.is_moe,
        num_experts: summary.expert_count.and_then(|v| u32::try_from(v).ok()),
        active_experts: summary
            .expert_used_count
            .and_then(|v| u32::try_from(v).ok()),
        active_parameters: summary.active_parameters,
        release_date: None,
        gguf_sources: Vec::new(),
        capabilities: Vec::new(),
        languages: Vec::new(),
        format: ModelFormat::Gguf,
        num_attention_heads: summary.attention_heads.and_then(|v| u32::try_from(v).ok()),
        num_key_value_heads: summary.key_value_heads.and_then(|v| u32::try_from(v).ok()),
        num_hidden_layers: summary.block_count.and_then(|v| u32::try_from(v).ok()),
        head_dim: head_dim.and_then(|v| u32::try_from(v).ok()),
        attention_layout: None,
        license: None,
        hidden_size: summary
            .embedding_length
            .and_then(|v| u32::try_from(v).ok()),
        moe_intermediate_size: summary
            .expert_feed_forward_length
            .and_then(|v| u32::try_from(v).ok()),
        vocab_size: summary.vocab_size.and_then(|v| u32::try_from(v).ok()),
        shared_expert_intermediate_size: None,
        architecture: summary.architecture.clone(),
    }
}

// ---------------------------------------------------------------------------
// Catalog Loading & Model Resolution
// ---------------------------------------------------------------------------

/// Lazily load and cache the merged `llmfit-core` catalog (embedded + local
/// `hf_models_cache.json` + custom models).
pub fn cached_model_catalog() -> &'static [LlmModel] {
    static CATALOG: OnceLock<Vec<LlmModel>> = OnceLock::new();
    CATALOG.get_or_init(|| ModelDatabase::new().get_all_models().clone())
}

fn strip_model_suffixes(raw: &str) -> String {
    let base = raw.rsplit('/').next().unwrap_or(raw).to_lowercase();
    let base = base.split(':').next().unwrap_or(&base);
    let mut s = base.trim_end_matches(".gguf").to_string();
    for suffix in [
        "-gguf",
        "-mlx-4bit",
        "-mlx-8bit",
        "-mlx-6bit",
        "-mlx-bf16",
        "-mlx",
        "-oq4e-mtp",
        "-oq4e",
        "-mtp",
        "-4bit",
        "-8bit",
        "-q4_k_m",
        "-q8_0",
        "-optimized-quality",
        "-instruct",
        "-chat",
    ] {
        if let Some(trimmed) = s.strip_suffix(suffix) {
            s = trimmed.to_string();
        }
    }
    if let Some(rest) = s.strip_prefix("mtplx-") {
        s = rest.to_string();
    }
    s
}

fn alnum_norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Resolve a model identifier against a slice of `LlmModel`s, rejecting
/// speculative-decoding draft heads (Eagle3/DFlash) and low-confidence matches.
pub fn resolve_model_in_catalog<'a>(catalog: &'a [LlmModel], query: &str) -> Option<&'a LlmModel> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return None;
    }
    let q_lower = q_trim.to_lowercase();
    let q_stripped = strip_model_suffixes(q_trim);
    let q_norm = alnum_norm(&q_stripped);

    let candidates: Vec<&LlmModel> = catalog
        .iter()
        .filter(|m| !m.is_sanitization_demoted() && !m.requires_specialized_runtime())
        .collect();

    // 1. Exact full-repo or repo-basename match (preferring canonical providers).
    if let Some(found) = candidates.iter().copied().find(|m| {
        m.name.eq_ignore_ascii_case(q_trim)
            || m.name
                .rsplit('/')
                .next()
                .is_some_and(|b| b.eq_ignore_ascii_case(q_trim))
    }) {
        return Some(found);
    }

    // 2. Normalized stripped match (handles `llama3.2:latest`, `GLM-4.7-Flash-4bit`, etc.).
    let mut norm_matches: Vec<&LlmModel> = candidates
        .iter()
        .copied()
        .filter(|m| {
            let m_norm = alnum_norm(&strip_model_suffixes(&m.name));
            let m_raw_norm = alnum_norm(m.name.rsplit('/').next().unwrap_or(&m.name));
            m_norm == q_norm || m_raw_norm == q_norm
        })
        .collect();

    if !norm_matches.is_empty() {
        norm_matches.sort_by_key(|m| model_match_rank(m, &q_lower));
        return norm_matches.into_iter().next();
    }

    // 3. Prefix/token match where all stripped query tokens appear in the model
    //    name (guarding against version drift like `qwen4` matching `qwen3`).
    let q_tokens: Vec<&str> = q_stripped
        .split(['-', '_', '.', ' ', '/'])
        .filter(|t| !t.is_empty())
        .collect();
    if q_tokens.is_empty() {
        return None;
    }
    let mut token_matches: Vec<&LlmModel> = candidates
        .into_iter()
        .filter(|m| {
            let m_lower = m.name.to_lowercase();
            let m_tokens: Vec<&str> = m_lower
                .rsplit('/')
                .next()
                .unwrap_or(&m_lower)
                .split(['-', '_', ' ', '/'])
                .filter(|t| !t.is_empty())
                .collect();
            q_tokens.iter().all(|qt| {
                m_tokens.iter().any(|mt| {
                    *mt == *qt || (qt.len() >= 3 && mt.starts_with(qt))
                })
            })
        })
        .collect();

    token_matches.sort_by_key(|m| model_match_rank(m, &q_lower));
    token_matches.into_iter().next()
}

fn model_match_rank(m: &LlmModel, q_lower: &str) -> (u8, u8, usize) {
    let lower = m.name.to_lowercase();
    let official_tier = if lower.starts_with("qwen/")
        || lower.starts_with("meta-llama/")
        || lower.starts_with("google/")
        || lower.starts_with("deepseek-ai/")
        || lower.starts_with("zai-org/")
        || lower.starts_with("openai/")
        || lower.starts_with("mistralai/")
        || lower.starts_with("moonshotai/")
    {
        0
    } else if lower.contains("abliterated") || lower.contains("uncensored") {
        2
    } else {
        1
    };
    let fmt_tier = if (q_lower.contains("mlx") || q_lower.contains("4bit")) && m.is_mlx_model() {
        0
    } else if m.format == ModelFormat::Gguf {
        1
    } else {
        2
    };
    (official_tier, fmt_tier, m.name.len())
}

// ---------------------------------------------------------------------------
// Engine Ranking & `--engine` Override (#13)
// ---------------------------------------------------------------------------

/// Whether a throughput figure is a live measurement or an `llmfit` estimate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TpsSource {
    Measured {
        samples: u32,
        origin: String,
    },
    LlmfitEstimate {
        basis_method: String,
        bandwidth_gbps: f64,
    },
    ManualOverride {
        reason: String,
    },
}

/// A measured throughput observation keyed by `(host, engine, model)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasuredSample {
    pub host: String,
    pub engine: String,
    pub model: String,
    pub tok_s: f64,
    pub samples: u32,
}

/// Optional explicit model specification when a model is absent from `llmfit`'s DB.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpecOverride {
    pub name: String,
    pub params_b: f64,
    pub is_moe: bool,
    pub active_params_b: Option<f64>,
    pub quant: Option<String>,
    pub context_length: Option<u32>,
    pub format: Option<String>,
}

impl ModelSpecOverride {
    pub fn to_llm_model(&self) -> LlmModel {
        let params_raw = (self.params_b.max(0.1) * 1e9) as u64;
        let active_parameters = self
            .active_params_b
            .map(|a| (a.max(0.05) * 1e9) as u64);
        let quant = self
            .quant
            .clone()
            .unwrap_or_else(|| "Q4_K_M".to_string());
        let format = match self.format.as_deref().map(str::to_lowercase).as_deref() {
            Some("mlx") => ModelFormat::Mlx,
            Some("safetensors") => ModelFormat::Safetensors,
            Some("awq") => ModelFormat::Awq,
            Some("gptq") => ModelFormat::Gptq,
            _ => ModelFormat::Gguf,
        };
        let mut model = LlmModel {
            name: self.name.clone(),
            provider: "custom".to_string(),
            parameter_count: format!("{:.1}B", self.params_b),
            parameters_raw: Some(params_raw),
            min_ram_gb: 0.0,
            recommended_ram_gb: 0.0,
            min_vram_gb: None,
            quantization: quant.clone(),
            context_length: self.context_length.unwrap_or(32_768),
            use_case: "General text generation".to_string(),
            is_moe: self.is_moe,
            num_experts: self.is_moe.then_some(64),
            active_experts: self.is_moe.then_some(8),
            active_parameters,
            release_date: None,
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format,
            num_attention_heads: None,
            num_key_value_heads: None,
            num_hidden_layers: None,
            head_dim: None,
            attention_layout: None,
            license: None,
            hidden_size: None,
            moe_intermediate_size: None,
            vocab_size: None,
            shared_expert_intermediate_size: None,
            architecture: None,
        };
        let mem = model.estimate_memory_gb(&quant, DEFAULT_PLACEMENT_CONTEXT);
        model.min_ram_gb = mem;
        model.recommended_ram_gb = mem * 1.25;
        model.min_vram_gb = Some(mem);
        model
    }
}

/// Input parameters for ranking viable engines on a single host.
#[derive(Debug, Clone, Default)]
pub struct EngineSelectionRequest {
    pub model_query: String,
    pub explicit_model: Option<LlmModel>,
    pub gguf_path: Option<PathBuf>,
    pub model_override: Option<ModelSpecOverride>,
    pub available_engines: Vec<String>,
    pub engine_override: Option<String>,
    pub context: Option<u32>,
    pub quant_override: Option<String>,
    pub measured_samples: Vec<MeasuredSample>,
    pub min_measured_samples: Option<u32>,
}

/// Ranked candidate engine with speed, memory footprint, and source provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineCandidate {
    pub engine: String,
    pub runtime: String,
    pub estimated_tps: Option<f64>,
    pub measured_tps: Option<f64>,
    pub effective_tps: Option<f64>,
    pub source: TpsSource,
    pub fit_level: FitVerdict,
    pub best_quant: String,
    pub memory_required_gb: f64,
    pub kv_cache_gb: f64,
    pub usable_context: u32,
    pub score: f64,
    pub notes: Vec<String>,
}

impl EngineCandidate {
    /// Format e.g. `engine omlx: ~134 tok/s (measured, n=12)` or `~147 tok/s (llmfit estimate)`.
    pub fn display_summary(&self) -> String {
        let tps_part = self.display_tps_badge();
        format!("engine {}: {tps_part}", self.engine)
    }

    pub fn display_tps_badge(&self) -> String {
        match (&self.source, self.effective_tps) {
            (TpsSource::Measured { samples, .. }, Some(tps)) => {
                format!("~{tps:.0} tok/s (measured, n={samples})")
            }
            (TpsSource::LlmfitEstimate { .. }, Some(tps)) => {
                format!("~{tps:.0} tok/s (llmfit estimate)")
            }
            (TpsSource::ManualOverride { reason }, _) => format!("manual override ({reason})"),
            (_, None) => "unestimated".to_string(),
        }
    }
}

/// Output of ranking viable engines on a single host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineRanking {
    pub host: String,
    pub model_name: String,
    pub chosen: EngineCandidate,
    pub candidates: Vec<EngineCandidate>,
    pub host_bandwidth: HostBandwidth,
    pub override_applied: bool,
    pub fallback_warning: Option<String>,
    pub summary_line: String,
}

fn engine_is_viable_for_host_and_model(
    engine: &str,
    host: &HostHardwareSpec,
    model: &LlmModel,
) -> (bool, Option<String>) {
    let eng = engine.to_lowercase();
    let os = host.os.to_lowercase();
    let unified = host.unified();
    let host_backend = host_gpu_backend(host);

    match eng.as_str() {
        "omlx" | "mlx" => {
            if os != "macos" || !unified {
                return (
                    false,
                    Some("omlx/MLX requires macOS Apple Silicon unified memory".to_string()),
                );
            }
            if model.is_prequantized() && !model.is_mlx_model() {
                return (
                    false,
                    Some(format!("omlx cannot load pre-quantized {:?} weights", model.format)),
                );
            }
            (true, None)
        }
        "mtplx" => {
            if os != "macos" || !unified {
                return (
                    false,
                    Some("mtplx requires macOS Apple Silicon".to_string()),
                );
            }
            let lower = model.name.to_lowercase();
            let mtp_hint = lower.contains("mtplx") || lower.contains("-mtp");
            if !mtp_hint && model.format == ModelFormat::Gguf && model.provider == "gguf" {
                return (
                    false,
                    Some("mtplx only runs verified MTPLX packs".to_string()),
                );
            }
            (true, None)
        }
        "vllm" => {
            if !matches!(host_backend, GpuBackend::Cuda | GpuBackend::Rocm) {
                return (
                    false,
                    Some("vllm requires CUDA or ROCm GPU host".to_string()),
                );
            }
            if model.is_mlx_model() {
                return (false, Some("vllm cannot run MLX-only weights".to_string()));
            }
            (true, None)
        }
        "llama_swap" | "llama_cpp" | "llamacpp" | "ollama" | "supervised" | "vulkan" | "rocm" => {
            if model.is_mlx_model() {
                return (
                    false,
                    Some(format!("{engine} cannot run MLX-native weights")),
                );
            }
            if model.is_prequantized() {
                return (
                    false,
                    Some(format!("{engine} cannot run AWQ/GPTQ pre-quantized weights")),
                );
            }
            (true, None)
        }
        "lmstudio" => {
            if model.is_prequantized() && !model.is_mlx_model() {
                return (
                    false,
                    Some("lmstudio requires GGUF or MLX weights".to_string()),
                );
            }
            (true, None)
        }
        _ => (true, None),
    }
}

/// Apply documented hardware/engine priors on top of `llmfit-core`'s roofline
/// so engine ordering reflects real platform differences when measured samples
/// do not exist yet (`docs/hardware-notes.md`, #13).
fn engine_efficiency_multiplier(engine: &str, host: &HostHardwareSpec, model: &LlmModel) -> (f64, Option<String>) {
    let eng = engine.to_lowercase();
    let os = host.os.to_lowercase();
    let hw = format!(
        "{} {}",
        host.chip.as_deref().unwrap_or(""),
        host.gpu.as_deref().unwrap_or("")
    )
    .to_lowercase();

    match eng.as_str() {
        // On Apple Silicon, oMLX is native MLX with fused kernels (vs llama.cpp GGUF).
        "omlx" | "mlx" if os == "macos" => (
            1.08,
            Some("native Apple Silicon MLX fused kernels (+8% prior over GGUF)".to_string()),
        ),
        // On Strix Halo (gfx1151), measured llama.cpp Vulkan RADV beats ROCm (~13.4%)
        // and LM Studio (~30%).
        "vulkan" if hw.contains("gfx1151") || hw.contains("strix halo") || hw.contains("8060s") => (
            1.0,
            Some("Vulkan RADV baseline on gfx1151".to_string()),
        ),
        "rocm" if hw.contains("gfx1151") || hw.contains("strix halo") || hw.contains("8060s") => (
            0.88,
            Some("ROCm HIP (~12-13% slower than Vulkan RADV on gfx1151 MoE)".to_string()),
        ),
        "lmstudio" if hw.contains("gfx1151") || hw.contains("strix halo") || hw.contains("8060s") => (
            0.77,
            Some("LM Studio runtime (~23-30% slower than upstream Vulkan llama.cpp on gfx1151)".to_string()),
        ),
        "ollama" => (
            0.96,
            Some("Ollama wrapper slight overhead vs direct engine".to_string()),
        ),
        _ if model.is_mlx_model() && eng == "omlx" => (1.05, None),
        _ => (1.0, None),
    }
}

fn runtime_label_for_engine(engine: &str, fit_runtime: InferenceRuntime) -> String {
    match engine.to_lowercase().as_str() {
        "omlx" | "mlx" => "MLX".to_string(),
        "mtplx" => "MTPLX".to_string(),
        "vllm" => "vLLM".to_string(),
        "llama_swap" | "llama_cpp" | "llamacpp" | "ollama" | "supervised" | "vulkan" | "rocm" => {
            "llama.cpp".to_string()
        }
        "lmstudio" => fit_runtime.label().to_string(),
        _ => fit_runtime.label().to_string(),
    }
}

fn find_measured_sample<'a>(
    samples: &'a [MeasuredSample],
    host: &str,
    engine: &str,
    model_query: &str,
    model_name: &str,
    min_samples: u32,
) -> Option<&'a MeasuredSample> {
    let q_norm = alnum_norm(&strip_model_suffixes(model_query));
    let m_norm = alnum_norm(&strip_model_suffixes(model_name));
    samples.iter().find(|s| {
        s.host.eq_ignore_ascii_case(host)
            && s.engine.eq_ignore_ascii_case(engine)
            && s.samples >= min_samples
            && s.tok_s.is_finite()
            && s.tok_s > 0.0
            && {
                let s_norm = alnum_norm(&strip_model_suffixes(&s.model));
                s.model.eq_ignore_ascii_case(model_query)
                    || s.model.eq_ignore_ascii_case(model_name)
                    || (!s_norm.is_empty() && (s_norm == q_norm || s_norm == m_norm))
            }
    })
}

fn resolve_request_model(
    req: &EngineSelectionRequest,
    host_name: &str,
    catalog: &[LlmModel],
) -> Result<LlmModel, FitRefusal> {
    if let Some(ref m) = req.explicit_model {
        return Ok(m.clone());
    }
    if let Some(ref ov) = req.model_override {
        return Ok(ov.to_llm_model());
    }
    if let Some(model) = resolve_model_in_catalog(catalog, &req.model_query) {
        return Ok(model.clone());
    }
    if let Some(ref gguf_path) = req.gguf_path {
        let summary = inspect_gguf_file(gguf_path).map_err(|e| FitRefusal {
            host: host_name.to_string(),
            reason: format!(
                "model '{}' absent from llmfit catalog and GGUF audit failed: {e}",
                req.model_query
            ),
            detected_fallback_gbps: None,
        })?;
        return Ok(gguf_summary_to_llm_model(&summary, &req.model_query));
    }
    Err(FitRefusal {
        host: host_name.to_string(),
        reason: format!(
            "model '{}' is not in llmfit's catalog and no GGUF header or explicit model parameters were provided; refusing to guess",
            req.model_query
        ),
        detected_fallback_gbps: None,
    })
}

fn analyze_engine_candidate(
    engine: &str,
    host: &HostHardwareSpec,
    bw: &HostBandwidth,
    model: &LlmModel,
    req: &EngineSelectionRequest,
) -> EngineCandidate {
    let ctx = req.context.unwrap_or(DEFAULT_PLACEMENT_CONTEXT);
    let min_samples = req.min_measured_samples.unwrap_or(DEFAULT_MIN_MEASURED_SAMPLES);
    let specs = build_system_specs(host, bw, Some(engine));

    let measured = find_measured_sample(
        &req.measured_samples,
        &host.name,
        engine,
        &req.model_query,
        &model.name,
        min_samples,
    )
    .map(|s| (s.tok_s, s.samples, "cuttle telemetry".to_string()))
    .or_else(|| {
        let q = req
            .quant_override
            .as_deref()
            .unwrap_or(&model.quantization);
        llmfit_core::benchmarks::measured_tps_for(&specs, &model.name, q)
            .filter(|m| m.sample_count >= min_samples)
            .map(|m| (m.tok_s, m.sample_count, "llmfit community".to_string()))
    });

    let cfg = CalcConfig {
        context_cap: Some(ctx),
        gpu_bandwidth_gbps_override: bw.verified.then_some(bw.gbps).flatten(),
        ddr_bandwidth_gbps: bw.ddr_bandwidth_gbps,
        gpu_compute_tflops_fp16: bw.gpu_compute_tflops_fp16,
        ..CalcConfig::default()
    };

    let mut target_model = model.clone();
    if let Some(ref q) = req.quant_override {
        target_model.quantization = q.clone();
    }

    // Also compute exact footprint when quant is overridden.
    let fit = ModelFit::analyze_with_config(&target_model, &specs, cfg);
    let chosen_quant = req
        .quant_override
        .clone()
        .unwrap_or_else(|| fit.best_quant.clone());
    let kv_cache_gb = target_model.kv_cache_gb(ctx, KvQuant::Fp16);
    let memory_required_gb = if req.quant_override.is_some() {
        target_model.estimate_memory_gb(&chosen_quant, ctx)
    } else {
        fit.memory_required_gb
    };

    let mut notes = fit.notes.clone();
    let (mult, eff_note) = engine_efficiency_multiplier(engine, host, &target_model);
    if let Some(n) = eff_note {
        notes.push(n);
    }

    let estimated_tps = if bw.verified && !bw.is_fallback {
        let base_est = if req.quant_override.is_some() {
            // Scale by quant bytes ratio when caller pinned an explicit quant
            // that differs from fit.best_quant.
            let ratio = llmfit_core::models::quant_bytes_per_param(&fit.best_quant)
                / llmfit_core::models::quant_bytes_per_param(&chosen_quant).max(0.1);
            (fit.estimated_tps * ratio).max(0.1)
        } else {
            fit.estimated_tps
        };
        Some((base_est * mult * 10.0).round() / 10.0)
    } else {
        None
    };

    let measured_tps = measured.as_ref().map(|(t, _, _)| (t * 10.0).round() / 10.0);
    let (effective_tps, source) = if let Some((mtps, n, origin)) = measured {
        (
            Some((mtps * 10.0).round() / 10.0),
            TpsSource::Measured { samples: n, origin },
        )
    } else if let Some(est) = estimated_tps {
        (
            Some(est),
            TpsSource::LlmfitEstimate {
                basis_method: fit.estimate_basis.method.clone(),
                bandwidth_gbps: bw.gbps.unwrap_or(0.0),
            },
        )
    } else {
        (
            None,
            TpsSource::ManualOverride {
                reason: bw
                    .refusal_reason
                    .clone()
                    .unwrap_or_else(|| "fallback bandwidth".to_string()),
            },
        )
    };

    let verdict = if memory_required_gb > host.effective_ceiling_gb() {
        FitVerdict::TooTight
    } else {
        FitVerdict::from(fit.fit_level)
    };

    EngineCandidate {
        engine: engine.to_string(),
        runtime: runtime_label_for_engine(engine, fit.runtime),
        estimated_tps,
        measured_tps,
        effective_tps,
        source,
        fit_level: verdict,
        best_quant: chosen_quant,
        memory_required_gb: (memory_required_gb * 100.0).round() / 100.0,
        kv_cache_gb: (kv_cache_gb * 100.0).round() / 100.0,
        usable_context: fit.usable_context,
        score: fit.score,
        notes,
    }
}

/// Rank viable engines on a single host using the default catalog and profiles.
pub fn rank_engines(
    host: &HostHardwareSpec,
    req: &EngineSelectionRequest,
) -> Result<EngineRanking, FitRefusal> {
    let cat = hardware_profile_catalog();
    rank_engines_with_catalog(host, req, cached_model_catalog(), &cat.profiles)
}

/// Rank viable engines on a single host with explicit catalog & hardware profiles.
pub fn rank_engines_with_catalog(
    host: &HostHardwareSpec,
    req: &EngineSelectionRequest,
    catalog: &[LlmModel],
    profiles: &[LoadedProfile],
) -> Result<EngineRanking, FitRefusal> {
    let bw = resolve_host_bandwidth_with_profiles(host, profiles);
    let engines: Vec<String> = if req.available_engines.is_empty() {
        host.backends.clone()
    } else {
        req.available_engines.clone()
    };

    if engines.is_empty() && req.engine_override.is_none() {
        return Err(FitRefusal {
            host: host.name.clone(),
            reason: format!("host '{}' has no configured engines/backends", host.name),
            detected_fallback_gbps: bw.gbps,
        });
    }

    // Handle explicit `--engine` override: never blocked by the fallback gate,
    // because the operator made a manual choice.
    if let Some(ref override_eng) = req.engine_override {
        if !engines.is_empty() && !engines.iter().any(|e| e.eq_ignore_ascii_case(override_eng)) {
            return Err(FitRefusal {
                host: host.name.clone(),
                reason: format!(
                    "engine '{override_eng}' is not configured on host '{}' (available: {})",
                    host.name,
                    engines.join(", ")
                ),
                detected_fallback_gbps: bw.gbps,
            });
        }
        let model = match resolve_request_model(req, &host.name, catalog) {
            Ok(m) => m,
            Err(_) => {
                // Manual `--engine` on an uncatalogued model without GGUF: honor the
                // manual override with explicit unestimated provenance rather than failing
                // unless we lack any context at all.
                ModelSpecOverride {
                    name: req.model_query.clone(),
                    params_b: 7.0,
                    is_moe: false,
                    active_params_b: None,
                    quant: req.quant_override.clone(),
                    context_length: req.context,
                    format: None,
                }
                .to_llm_model()
            }
        };
        let chosen = analyze_engine_candidate(override_eng, host, &bw, &model, req);
        let summary_line = chosen.display_summary();
        return Ok(EngineRanking {
            host: host.name.clone(),
            model_name: model.name.clone(),
            chosen: chosen.clone(),
            candidates: vec![chosen],
            fallback_warning: bw.is_fallback.then(|| bw.summary()),
            host_bandwidth: bw,
            override_applied: true,
            summary_line,
        });
    }

    // CRITICAL GATE: refuse automatic engine/quant ranking on fallback bandwidth.
    check_bandwidth_gate(&bw)?;

    // Refuse when model is unknown and lacks GGUF / explicit params.
    let model = resolve_request_model(req, &host.name, catalog)?;

    let mut candidates = Vec::new();
    let mut rejected_notes = Vec::new();
    for eng in &engines {
        let (viable, why_not) = engine_is_viable_for_host_and_model(eng, host, &model);
        if !viable {
            if let Some(w) = why_not {
                rejected_notes.push(format!("{eng}: {w}"));
            }
            continue;
        }
        candidates.push(analyze_engine_candidate(eng, host, &bw, &model, req));
    }

    if candidates.is_empty() {
        return Err(FitRefusal {
            host: host.name.clone(),
            reason: format!(
                "no viable engines for '{}' on host '{}' ({})",
                model.name,
                host.name,
                if rejected_notes.is_empty() {
                    "no engines available".to_string()
                } else {
                    rejected_notes.join("; ")
                }
            ),
            detected_fallback_gbps: None,
        });
    }

    // Sort by:
    // 1. Viable fit (not TooTight) before TooTight
    // 2. Measured before estimate at equal speed, else highest effective_tps
    // 3. FitVerdict (Perfect < Good < Marginal < TooTight)
    // 4. Composite score
    candidates.sort_by(|a, b| {
        b.fit_level
            .is_viable()
            .cmp(&a.fit_level.is_viable())
            .then_with(|| {
                let ta = a.effective_tps.unwrap_or(0.0);
                let tb = b.effective_tps.unwrap_or(0.0);
                tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                let ma = matches!(a.source, TpsSource::Measured { .. });
                let mb = matches!(b.source, TpsSource::Measured { .. });
                mb.cmp(&ma)
            })
            .then_with(|| a.fit_level.cmp(&b.fit_level))
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let chosen = candidates[0].clone();
    let summary_line = chosen.display_summary();

    Ok(EngineRanking {
        host: host.name.clone(),
        model_name: model.name,
        chosen,
        candidates,
        host_bandwidth: bw,
        override_applied: false,
        fallback_warning: None,
        summary_line,
    })
}

// ---------------------------------------------------------------------------
// Multi-Host Placement & Initial Tier Suggestion (#28 item 1)
// ---------------------------------------------------------------------------

/// High-level tier taxonomy required by #28 (`fast` / `mid` / `heavy`),
/// with deterministic mapping to `cluster.yaml`'s `trivial` / `normal` / `heavy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedTier {
    Fast,
    Mid,
    Heavy,
}

impl SuggestedTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            SuggestedTier::Fast => "fast",
            SuggestedTier::Mid => "mid",
            SuggestedTier::Heavy => "heavy",
        }
    }

    pub fn cluster_tier_name(&self) -> &'static str {
        match self {
            SuggestedTier::Fast => "trivial",
            SuggestedTier::Mid => "normal",
            SuggestedTier::Heavy => "heavy",
        }
    }
}

impl std::fmt::Display for SuggestedTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Suggest an initial routing tier (`fast` / `mid` / `heavy`) from model size,
/// estimated/measured tok/s, and host ceiling.
pub fn suggest_initial_tier(
    params_b: f64,
    memory_gb: f64,
    effective_tps: f64,
    host_ceiling_gb: f64,
) -> (SuggestedTier, String) {
    let solo = host_ceiling_gb > 0.0 && memory_gb > SOLO_MODEL_FRACTION * host_ceiling_gb;
    if solo || params_b >= 70.0 || effective_tps < 30.0 {
        let mut reasons = Vec::new();
        if solo {
            reasons.push(format!(
                "solo footprint ({memory_gb:.1} GB > 60% of {host_ceiling_gb:.1} GB ceiling)"
            ));
        }
        if params_b >= 70.0 {
            reasons.push(format!("{params_b:.0}B class parameters"));
        }
        if effective_tps < 30.0 {
            reasons.push(format!("~{effective_tps:.0} tok/s < 30 tok/s"));
        }
        return (
            SuggestedTier::Heavy,
            format!("heavy ({})", reasons.join(", ")),
        );
    }

    if memory_gb <= 18.0 && effective_tps >= 60.0 {
        return (
            SuggestedTier::Fast,
            format!(
                "fast (lightweight {memory_gb:.1} GB footprint at ~{effective_tps:.0} tok/s)"
            ),
        );
    }

    (
        SuggestedTier::Mid,
        format!("mid (balanced {memory_gb:.1} GB footprint at ~{effective_tps:.0} tok/s)"),
    )
}

fn resolve_cluster_tier_key(site: &Site, suggested: SuggestedTier) -> String {
    if let Some(tiers) = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("tiers")))
        .and_then(|v| v.as_mapping())
    {
        if tiers.contains_key(YamlValue::from(suggested.as_str())) {
            return suggested.as_str().to_string();
        }
    }
    suggested.cluster_tier_name().to_string()
}

/// Recommended `(host, engine, quant, tier)` placement on one host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostPlacementPick {
    pub host: String,
    pub engine: String,
    pub model_format: String,
    pub best_quant: String,
    pub estimated_memory_gb: f64,
    pub kv_cache_gb: f64,
    pub context: u32,
    pub fit_level: FitVerdict,
    pub effective_tps: f64,
    pub tps_source: TpsSource,
    pub sample_count: Option<u32>,
    pub tier: SuggestedTier,
    pub cluster_tier: String,
    pub tier_reason: String,
    pub placement_score: f64,
    pub reasoning: String,
}

/// Host excluded during multi-host placement or fleet audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkippedHost {
    pub host: String,
    pub reason: String,
    pub is_fallback_bandwidth: bool,
}

/// Result of scoring a candidate model across every host in a cluster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacementRecommendation {
    pub model_name: String,
    pub recommended: Option<HostPlacementPick>,
    pub alternatives: Vec<HostPlacementPick>,
    pub skipped_hosts: Vec<SkippedHost>,
}

fn site_headroom_gb(site: &Site) -> f64 {
    site.routing_map()
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|p| p.as_mapping())
        .and_then(|p| p.get(YamlValue::from("headroom_gb")))
        .and_then(|v| v.as_f64())
        .unwrap_or(DEFAULT_HEADROOM_GB)
}

/// Recommend the best host, engine, quant, and initial tier (`fast`/`mid`/`heavy`)
/// across all enrolled hosts in `site`.
pub fn recommend_placement(
    site: &Site,
    req: &EngineSelectionRequest,
) -> Result<PlacementRecommendation, FitRefusal> {
    let cat = hardware_profile_catalog();
    recommend_placement_with_catalog(site, req, cached_model_catalog(), &cat.profiles)
}

/// Recommend multi-host placement against explicit catalog and hardware profiles.
pub fn recommend_placement_with_catalog(
    site: &Site,
    req: &EngineSelectionRequest,
    catalog: &[LlmModel],
    profiles: &[LoadedProfile],
) -> Result<PlacementRecommendation, FitRefusal> {
    let hosts = cluster_hosts_from_site(site);
    if hosts.is_empty() {
        return Err(FitRefusal {
            host: "cluster".to_string(),
            reason: "cluster has no local hosts configured".to_string(),
            detected_fallback_gbps: None,
        });
    }

    let model = resolve_request_model(req, "cluster", catalog)?;
    let headroom = site_headroom_gb(site);
    let ctx = req.context.unwrap_or(DEFAULT_PLACEMENT_CONTEXT);

    let mut picks = Vec::new();
    let mut skipped_hosts = Vec::new();
    let mut all_fallback = true;
    let mut first_refusal: Option<FitRefusal> = None;

    for host in &hosts {
        let host_req = EngineSelectionRequest {
            model_query: req.model_query.clone(),
            explicit_model: Some(model.clone()),
            gguf_path: req.gguf_path.clone(),
            model_override: req.model_override.clone(),
            available_engines: if req.available_engines.is_empty() {
                host.backends.clone()
            } else {
                req.available_engines
                    .iter()
                    .filter(|e| host.backends.iter().any(|b| b.eq_ignore_ascii_case(e)))
                    .cloned()
                    .collect()
            },
            engine_override: req.engine_override.clone(),
            context: req.context,
            quant_override: req.quant_override.clone(),
            measured_samples: req.measured_samples.clone(),
            min_measured_samples: req.min_measured_samples,
        };

        let ranking = match rank_engines_with_catalog(host, &host_req, catalog, profiles) {
            Ok(r) => {
                if !r.host_bandwidth.is_fallback {
                    all_fallback = false;
                }
                r
            }
            Err(refusal) => {
                let is_fb = refusal.detected_fallback_gbps.is_some()
                    || refusal.reason.to_lowercase().contains("fallback")
                    || refusal.reason.to_lowercase().contains("bandwidth");
                if !is_fb {
                    all_fallback = false;
                }
                if first_refusal.is_none() {
                    first_refusal = Some(refusal.clone());
                }
                skipped_hosts.push(SkippedHost {
                    host: host.name.clone(),
                    reason: refusal.reason,
                    is_fallback_bandwidth: is_fb,
                });
                continue;
            }
        };

        let best = ranking.chosen;
        let ceiling = host.effective_ceiling_gb();
        if !best.fit_level.is_viable() || best.memory_required_gb + headroom > ceiling {
            skipped_hosts.push(SkippedHost {
                host: host.name.clone(),
                reason: format!(
                    "TooTight: requires {:.1} GB (+ {:.1} GB headroom) > host '{}' ceiling {:.1} GB",
                    best.memory_required_gb, headroom, host.name, ceiling
                ),
                is_fallback_bandwidth: false,
            });
            continue;
        }

        let effective_tps = best.effective_tps.unwrap_or(0.0);
        let (tier, tier_reason) =
            suggest_initial_tier(model.params_b(), best.memory_required_gb, effective_tps, ceiling);
        let cluster_tier = resolve_cluster_tier_key(site, tier);
        let sample_count = match best.source {
            TpsSource::Measured { samples, .. } => Some(samples),
            _ => None,
        };

        // Score combining fit verdict, headroom margin, and tok/s.
        let fit_bonus = match best.fit_level {
            FitVerdict::Perfect => 30.0,
            FitVerdict::Good => 15.0,
            FitVerdict::Marginal => 5.0,
            FitVerdict::TooTight => -100.0,
        };
        let headroom_ratio = ((ceiling - best.memory_required_gb) / ceiling.max(1.0)).clamp(0.0, 1.0);
        let solo_penalty = if best.memory_required_gb > SOLO_MODEL_FRACTION * ceiling {
            -10.0
        } else {
            0.0
        };
        let placement_score = fit_bonus + effective_tps.min(300.0) * 0.4 + headroom_ratio * 20.0 + solo_penalty;

        let reasoning = format!(
            "host '{}' via {} ({}, {}): {:.1} GB / {:.1} GB ceiling, {}; suggested tier '{}'",
            host.name,
            best.engine,
            best.best_quant,
            best.fit_level,
            best.memory_required_gb,
            ceiling,
            best.display_tps_badge(),
            tier.as_str(),
        );

        picks.push(HostPlacementPick {
            host: host.name.clone(),
            engine: best.engine,
            model_format: format!("{:?}", model.format).to_lowercase(),
            best_quant: best.best_quant,
            estimated_memory_gb: best.memory_required_gb,
            kv_cache_gb: best.kv_cache_gb,
            context: ctx,
            fit_level: best.fit_level,
            effective_tps,
            tps_source: best.source,
            sample_count,
            tier,
            cluster_tier,
            tier_reason,
            placement_score,
            reasoning,
        });
    }

    if picks.is_empty() && all_fallback {
        if let Some(refusal) = first_refusal {
            return Err(refusal);
        }
    }

    picks.sort_by(|a, b| {
        b.placement_score
            .partial_cmp(&a.placement_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let recommended = if picks.is_empty() {
        None
    } else {
        Some(picks.remove(0))
    };

    Ok(PlacementRecommendation {
        model_name: model.name,
        recommended,
        alternatives: picks,
        skipped_hosts,
    })
}

// ---------------------------------------------------------------------------
// Fleet Catalog Fit Lines (#64)
// ---------------------------------------------------------------------------

/// One host's fit verdict for a catalog model, shown inline in the TUI's
/// model list. Produced by [`recommend_fleet_fits`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetFitRecommendation {
    pub host: String,
    /// Cluster routing tier this host's models already serve (cluster tier
    /// order); empty when the host serves no tier yet.
    pub tier: String,
    pub fits: bool,
    pub reason: String,
}

/// Capability suffix for a fleet-fit reason: the llmfit catalog row's context
/// when one exists, else `model_families` family defaults (#74). Unknown ids
/// with no catalog row get an empty suffix — never an invented claim.
fn fleet_fit_capability_note(model_id: &str) -> String {
    if let Some(m) = resolve_model_in_catalog(cached_model_catalog(), model_id) {
        return format!(" (llmfit catalog: {} ctx)", m.context_length);
    }
    let defaults = family_defaults(classify_family(model_id));
    let mut parts = Vec::new();
    if let Some(ctx) = defaults.context {
        parts.push(format!("{ctx} ctx"));
    }
    if defaults.vision == Some(true) {
        parts.push("vision".to_string());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" (family default: {})", parts.join(", "))
    }
}

/// Rank `model_id` across the whole fleet for the guided catalog view (#64):
/// one [`FleetFitRecommendation`] per host, sorted by usable memory
/// (descending), hosts without room marked `fits: false` with a reason naming
/// the GB shortfall.
///
/// Distinct from [`recommend_placement`], which resolves exactly one
/// `(host, engine, quant, tier)` placement decision through the full engine
/// ranking and bandwidth gate: this function ranks *every* host by memory
/// headroom alone (no engine ranking, no bandwidth gate) so the TUI can show
/// a fit line per host inline.
///
/// `tiers` maps a host name to the cluster routing tiers that host's models
/// already serve, in cluster tier order; the first entry becomes the
/// recommendation. `size_gb` is the model's declared footprint; the fit gate
/// reserves [`DEFAULT_HEADROOM_GB`] on top of it.
pub fn recommend_fleet_fits(
    model_id: &str,
    size_gb: f64,
    hosts: &[HostHardwareSpec],
    tiers: &HashMap<String, Vec<String>>,
) -> Vec<FleetFitRecommendation> {
    let note = fleet_fit_capability_note(model_id);
    let mut ordered: Vec<&HostHardwareSpec> = hosts.iter().collect();
    ordered.sort_by(|a, b| {
        b.effective_ceiling_gb()
            .partial_cmp(&a.effective_ceiling_gb())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    ordered
        .into_iter()
        .map(|host| {
            let free_gb = host.effective_ceiling_gb();
            let need_gb = size_gb + DEFAULT_HEADROOM_GB;
            let (fits, reason) = if need_gb <= free_gb {
                (
                    true,
                    format!(
                        "fits: {size_gb:.1} GB + {:.0} GB headroom <= {free_gb:.1} GB usable{note}",
                        DEFAULT_HEADROOM_GB
                    ),
                )
            } else {
                (
                    false,
                    format!(
                        "needs {need_gb:.1} GB ({size_gb:.1} GB model + {:.0} GB headroom) but only {free_gb:.1} GB usable — short by {:.1} GB{note}",
                        DEFAULT_HEADROOM_GB,
                        need_gb - free_gb
                    ),
                )
            };
            FleetFitRecommendation {
                host: host.name.clone(),
                tier: tiers
                    .get(&host.name)
                    .and_then(|t| t.first())
                    .cloned()
                    .unwrap_or_default(),
                fits,
                reason,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Pre-Flight Memory + KV-Cache + Warm-Standby Guard (#28 item 2)
// ---------------------------------------------------------------------------

/// Pre-flight capacity verdict for one configured placement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacementPreflight {
    pub model: String,
    pub host: String,
    pub backend: String,
    pub context: u32,
    pub weights_gb: f64,
    pub kv_cache_gb: f64,
    pub total_required_gb: f64,
    pub host_ceiling_gb: f64,
    pub headroom_gb: f64,
    pub verdict: FitVerdict,
    pub reason: String,
}

/// Aggregate warm-standby budget check for one host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmStandbyHostBudget {
    pub host: String,
    pub standby_models: Vec<String>,
    pub total_required_gb: f64,
    pub budget_gb: Option<f64>,
    pub host_ceiling_gb: f64,
    pub headroom_gb: f64,
    pub overrun_gb: f64,
    pub ok: bool,
    pub reason: String,
}

/// Complete pre-flight capacity audit report for `doctor` and `cluster_edit`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub placements: Vec<PlacementPreflight>,
    pub standby_budgets: Vec<WarmStandbyHostBudget>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub ok: bool,
}

/// Estimate KV-cache GB directly from a HuggingFace/MLX `config.json`,
/// handling MLA (`kv_lora_rank`) and hybrid architectures (`layer_types` with
/// `linear_attention` / SSM layers that do not allocate per-token KV).
pub fn estimate_kv_cache_gb_from_config(config_path: &Path, ctx: u32) -> Option<f64> {
    if ctx == 0 {
        return Some(0.0);
    }
    let raw = std::fs::read_to_string(config_path).ok()?;
    let root: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let cfg = root.get("text_config").unwrap_or(&root);

    let layer_types = cfg.get("layer_types").and_then(|v| v.as_array());
    let total_layers = cfg
        .get("num_hidden_layers")
        .and_then(|v| v.as_u64())
        .or_else(|| layer_types.map(|arr| arr.len() as u64))?;

    let kv_layers = if let Some(lt) = layer_types.filter(|a| !a.is_empty()) {
        lt.iter()
            .filter(|entry| {
                let Some(s) = entry.as_str() else {
                    return true;
                };
                let lower = s.to_ascii_lowercase();
                !matches!(
                    lower.as_str(),
                    "linear_attention" | "mamba" | "mamba2" | "ssm" | "conv" | "gated_deltanet" | "rwkv"
                )
            })
            .count() as u64
    } else {
        total_layers
    };

    if kv_layers == 0 {
        return Some(0.0);
    }

    let bytes_per_token: f64 = if let Some(kv_lora_rank) = cfg
        .get("kv_lora_rank")
        .and_then(|v| v.as_u64())
        .filter(|&r| r > 0)
    {
        let rope_dim = cfg
            .get("qk_rope_head_dim")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        // MLA caches compressed latent KV + decoupled RoPE key in fp16/bf16 (2 bytes).
        (kv_layers as f64) * ((kv_lora_rank + rope_dim) as f64) * 2.0
    } else {
        let kv_heads = cfg.get("num_key_value_heads").and_then(|v| v.as_u64())?;
        let head_dim = cfg
            .get("head_dim")
            .and_then(|v| v.as_u64())
            .filter(|&d| d > 0)
            .or_else(|| {
                let hidden = cfg.get("hidden_size").and_then(|v| v.as_u64())?;
                let heads = cfg.get("num_attention_heads").and_then(|v| v.as_u64())?;
                hidden.checked_div(heads).filter(|&d| d > 0)
            })?;
        2.0 * (kv_layers as f64) * (kv_heads as f64) * (head_dim as f64) * 2.0
    };

    Some((bytes_per_token * f64::from(ctx)) / (1024.0 * 1024.0 * 1024.0))
}

fn find_placement_config_json(
    site: &Site,
    placement: &serde_yaml_ng::Mapping,
    backend: &str,
    model_id: &str,
) -> Option<PathBuf> {
    if let Some(mf) = placement
        .get(YamlValue::from("model_file"))
        .and_then(|v| v.as_str())
    {
        if let Some(parent) = Path::new(mf).parent() {
            let candidate = parent.join("config.json");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let host_name = placement
        .get(YamlValue::from("host"))
        .and_then(|v| v.as_str());
    if let Some(hname) = host_name {
        if let Some(models_dir) = site
            .hosts_map()
            .and_then(|hm| hm.get(YamlValue::from(hname)))
            .and_then(|h| h.get(YamlValue::from("backends")))
            .and_then(|b| b.get(YamlValue::from(backend)))
            .and_then(|bc| bc.get(YamlValue::from("models_dir")))
            .and_then(|v| v.as_str())
        {
            let candidate = Path::new(models_dir).join(model_id).join("config.json");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        for rel in [".omlx/models", ".lmstudio/models"] {
            let candidate = home_path.join(rel).join(model_id).join("config.json");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Estimate KV-cache GB for a model at `ctx` tokens using `llmfit-core` when
/// the model resolves in the catalog, or a conservative GQA fallback when absent.
pub fn estimate_kv_cache_gb_for(
    model_query: &str,
    declared_weights_gb: f64,
    ctx: u32,
    catalog: &[LlmModel],
) -> f64 {
    if ctx == 0 {
        return 0.0;
    }
    if let Some(m) = resolve_model_in_catalog(catalog, model_query) {
        return m.kv_cache_gb(ctx, KvQuant::Fp16);
    }
    // Conservative GQA fp16 fallback when absent from catalog:
    // ~48 layers for 30B-class (scale with weight footprint), 4 KV heads, head_dim 128.
    let est_layers = (declared_weights_gb * 1.4).clamp(16.0, 80.0);
    let kv_heads = if declared_weights_gb >= 60.0 { 8.0 } else { 4.0 };
    let head_dim = 128.0;
    let bytes_per_token = 2.0 * est_layers * kv_heads * head_dim * 2.0;
    (bytes_per_token * f64::from(ctx)) / (1024.0 * 1024.0 * 1024.0)
}

fn collect_warm_standby_config(
    site: &Site,
    standby_override: Option<&[String]>,
) -> (HashSet<String>, Option<f64>) {
    let mut set = HashSet::new();
    let mut budget_gb: Option<f64> = None;

    if let Some(ov) = standby_override {
        for m in ov {
            set.insert(m.clone());
        }
    }

    if let Some(policy) = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|p| p.as_mapping())
    {
        for key in ["warm_standby", "standby"] {
            let Some(ws) = policy.get(YamlValue::from(key)) else {
                continue;
            };
            if let Some(seq) = ws.as_sequence() {
                for item in seq {
                    if let Some(name) = item.as_str() {
                        set.insert(name.to_string());
                    }
                }
            } else if let Some(map) = ws.as_mapping() {
                if let Some(b) = map.get(YamlValue::from("budget_gb")).and_then(|v| v.as_f64()) {
                    budget_gb = Some(b);
                }
                if let Some(seq) = map
                    .get(YamlValue::from("models"))
                    .and_then(|v| v.as_sequence())
                {
                    for item in seq {
                        if let Some(name) = item.as_str() {
                            set.insert(name.to_string());
                        }
                    }
                }
            }
        }
    }

    if let Some(models) = site.models_map() {
        for (mk, mv) in models {
            let Some(mname) = mk.as_str() else { continue };
            let Some(mmap) = mv.as_mapping() else { continue };
            for flag in ["warm_standby", "standby"] {
                if mmap
                    .get(YamlValue::from(flag))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    set.insert(mname.to_string());
                }
            }
        }
    }

    (set, budget_gb)
}

fn resolve_placement_target_hosts(
    site: &Site,
    placement: &serde_yaml_ng::Mapping,
    backend: &str,
) -> Vec<String> {
    if let Some(h) = placement
        .get(YamlValue::from("host"))
        .and_then(|v| v.as_str())
    {
        return vec![h.to_string()];
    }
    if let Some(select) = placement
        .get(YamlValue::from("select"))
        .and_then(|v| v.as_mapping())
    {
        return match_hosts(site, select)
            .into_iter()
            .filter(|h| site.host_backend(h, backend).is_some())
            .collect();
    }
    Vec::new()
}

/// Run pre-flight memory + KV-cache + warm-standby checks across `site`.
pub fn preflight_check_site(
    site: &Site,
    standby_override: Option<&[String]>,
) -> PreflightReport {
    preflight_check_site_with_catalog(site, standby_override, cached_model_catalog())
}

/// Run pre-flight memory + KV-cache + warm-standby checks with an explicit catalog.
pub fn preflight_check_site_with_catalog(
    site: &Site,
    standby_override: Option<&[String]>,
    catalog: &[LlmModel],
) -> PreflightReport {
    let mut placements_out = Vec::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let explicit_headroom = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|p| p.as_mapping())
        .and_then(|p| p.get(YamlValue::from("headroom_gb")))
        .and_then(|v| v.as_f64());
    let headroom = explicit_headroom.unwrap_or(0.0);

    let hosts_by_name: HashMap<String, HostHardwareSpec> = cluster_hosts_from_site(site)
        .into_iter()
        .map(|h| (h.name.clone(), h))
        .collect();
    let (standby_models, standby_budget_gb) = collect_warm_standby_config(site, standby_override);

    // Track per-host standby memory usage: host -> (models, total_gb)
    let mut host_standby: BTreeMap<String, (Vec<String>, f64)> = BTreeMap::new();

    if let Some(models) = site.models_map() {
        for (mk, mv) in models {
            let Some(mname) = mk.as_str() else { continue };
            let Some(mmap) = mv.as_mapping() else { continue };
            if mmap
                .get(YamlValue::from("cloud"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let declared_mem = mmap
                .get(YamlValue::from("memory_gb"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let model_ctx = mmap
                .get(YamlValue::from("context"))
                .and_then(|v| v.as_u64());

            for p in site.placements(mname) {
                let backend = p
                    .get(YamlValue::from("backend"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let model_id = p
                    .get(YamlValue::from("model_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(mname);
                let explicit_ctx = p
                    .get(YamlValue::from("context"))
                    .and_then(|v| v.as_u64())
                    .or(model_ctx);
                let ctx = explicit_ctx
                    .and_then(|c| u32::try_from(c).ok())
                    .unwrap_or(DEFAULT_PLACEMENT_CONTEXT);
                let kv_gb = if explicit_ctx.is_some() {
                    // Additional KV cache beyond the baseline 8k window included in
                    // `memory_gb` when context is explicitly declared.
                    if let Some((at_ctx, at_base)) =
                        find_placement_config_json(site, p, backend, model_id).and_then(|cfg_path| {
                            let c1 = estimate_kv_cache_gb_from_config(&cfg_path, ctx)?;
                            let c0 = estimate_kv_cache_gb_from_config(
                                &cfg_path,
                                DEFAULT_PLACEMENT_CONTEXT,
                            )?;
                            Some((c1, c0))
                        })
                    {
                        (at_ctx - at_base).max(0.0)
                    } else {
                        let at_ctx = estimate_kv_cache_gb_for(model_id, declared_mem, ctx, catalog)
                            .max(estimate_kv_cache_gb_for(mname, declared_mem, ctx, catalog));
                        let at_base = estimate_kv_cache_gb_for(
                            model_id,
                            declared_mem,
                            DEFAULT_PLACEMENT_CONTEXT,
                            catalog,
                        )
                        .max(estimate_kv_cache_gb_for(
                            mname,
                            declared_mem,
                            DEFAULT_PLACEMENT_CONTEXT,
                            catalog,
                        ));
                        (at_ctx - at_base).max(0.0)
                    }
                } else {
                    0.0
                };
                let total_req = declared_mem + kv_gb;
                let placement_standby = standby_models.contains(mname)
                    || p.get(YamlValue::from("warm_standby"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);

                for host_name in resolve_placement_target_hosts(site, p, backend) {
                    let Some(host) = hosts_by_name.get(&host_name) else {
                        continue;
                    };
                    let ceiling = host.effective_ceiling_gb();
                    let needed_with_headroom = total_req + headroom;

                    let (verdict, reason) = if total_req > ceiling {
                        let msg = format!(
                            "models.{mname} on {host_name}/{backend} (ctx {ctx}): TooTight — {declared_mem:.1} GB weights + {kv_gb:.1} GB KV = {total_req:.1} GB exceeds host '{host_name}' ceiling {ceiling:.1} GB"
                        );
                        errors.push(msg.clone());
                        (FitVerdict::TooTight, msg)
                    } else if explicit_headroom.is_some() && needed_with_headroom > ceiling {
                        let msg = format!(
                            "models.{mname} on {host_name}/{backend} (ctx {ctx}): TooTight — {total_req:.1} GB + {headroom:.1} GB headroom = {needed_with_headroom:.1} GB exceeds host '{host_name}' ceiling {ceiling:.1} GB"
                        );
                        errors.push(msg.clone());
                        (FitVerdict::TooTight, msg)
                    } else if total_req + DEFAULT_HEADROOM_GB > ceiling {
                        let msg = format!(
                            "models.{mname} on {host_name}/{backend} (ctx {ctx}): Marginal ({total_req:.1} GB leaves < {DEFAULT_HEADROOM_GB:.0} GB of {ceiling:.1} GB ceiling)"
                        );
                        warnings.push(msg.clone());
                        (FitVerdict::Marginal, msg)
                    } else if total_req <= ceiling * 0.75 {
                        (
                            FitVerdict::Perfect,
                            format!("{total_req:.1} GB / {ceiling:.1} GB ceiling (ctx {ctx})"),
                        )
                    } else {
                        (
                            FitVerdict::Good,
                            format!("{total_req:.1} GB / {ceiling:.1} GB ceiling (ctx {ctx})"),
                        )
                    };

                    placements_out.push(PlacementPreflight {
                        model: mname.to_string(),
                        host: host_name.clone(),
                        backend: backend.to_string(),
                        context: ctx,
                        weights_gb: (declared_mem * 100.0).round() / 100.0,
                        kv_cache_gb: (kv_gb * 100.0).round() / 100.0,
                        total_required_gb: (total_req * 100.0).round() / 100.0,
                        host_ceiling_gb: ceiling,
                        headroom_gb: headroom,
                        verdict,
                        reason,
                    });

                    if placement_standby {
                        let entry = host_standby
                            .entry(host_name.clone())
                            .or_insert_with(|| (Vec::new(), 0.0));
                        if !entry.0.iter().any(|x| x == mname) {
                            entry.0.push(mname.to_string());
                            entry.1 += total_req;
                        }
                    }
                }
            }
        }
    }

    let mut standby_budgets = Vec::new();
    for (host_name, (models_list, total_gb)) in host_standby {
        let Some(host) = hosts_by_name.get(&host_name) else {
            continue;
        };
        let ceiling = host.effective_ceiling_gb();
        let avail_after_headroom = (ceiling - headroom).max(0.0);
        let limit = match standby_budget_gb {
            Some(b) => b.min(avail_after_headroom),
            None => avail_after_headroom,
        };
        let overrun = (total_gb - limit).max(0.0);
        let ok = overrun <= 0.0;
        let reason = if ok {
            format!(
                "warm-standby [{}]: {total_gb:.1} GB <= {limit:.1} GB budget on '{host_name}'",
                models_list.join(", ")
            )
        } else {
            let msg = format!(
                "warm-standby overrun on '{host_name}': [{}] require {total_gb:.1} GB > {limit:.1} GB budget (exceeds by {overrun:.1} GB)",
                models_list.join(", ")
            );
            errors.push(msg.clone());
            msg
        };
        standby_budgets.push(WarmStandbyHostBudget {
            host: host_name,
            standby_models: models_list,
            total_required_gb: (total_gb * 100.0).round() / 100.0,
            budget_gb: standby_budget_gb,
            host_ceiling_gb: ceiling,
            headroom_gb: headroom,
            overrun_gb: (overrun * 100.0).round() / 100.0,
            ok,
            reason,
        });
    }

    let ok = errors.is_empty();
    PreflightReport {
        placements: placements_out,
        standby_budgets,
        errors,
        warnings,
        ok,
    }
}

/// Pre-flight check for a single candidate placement before `cluster_edit` writes it.
pub fn preflight_check_placement(
    site: &Site,
    model_name: &str,
    host_name: &str,
    backend: &str,
    declared_memory_gb: f64,
    context: Option<u64>,
) -> Result<PlacementPreflight, String> {
    let host = host_spec_from_site(site, host_name)
        .ok_or_else(|| format!("unknown host '{host_name}'"))?;
    let ctx = context
        .and_then(|c| u32::try_from(c).ok())
        .unwrap_or(DEFAULT_PLACEMENT_CONTEXT);
    let catalog = cached_model_catalog();
    let kv_gb = if context.is_some() {
        let at_ctx = estimate_kv_cache_gb_for(model_name, declared_memory_gb, ctx, catalog);
        let at_base = estimate_kv_cache_gb_for(
            model_name,
            declared_memory_gb,
            DEFAULT_PLACEMENT_CONTEXT,
            catalog,
        );
        (at_ctx - at_base).max(0.0)
    } else {
        0.0
    };
    let total_req = declared_memory_gb + kv_gb;
    let ceiling = host.effective_ceiling_gb();
    let explicit_headroom = site
        .routing_map()
        .and_then(|r| r.get(YamlValue::from("policy")))
        .and_then(|p| p.as_mapping())
        .and_then(|p| p.get(YamlValue::from("headroom_gb")))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    if total_req > ceiling || total_req + explicit_headroom > ceiling {
        return Err(format!(
            "models.{model_name} on {host_name}/{backend} (ctx {ctx}): TooTight — {declared_memory_gb:.1} GB weights + {kv_gb:.1} GB KV + {explicit_headroom:.1} GB headroom exceeds host '{host_name}' ceiling {ceiling:.1} GB"
        ));
    }

    Ok(PlacementPreflight {
        model: model_name.to_string(),
        host: host_name.to_string(),
        backend: backend.to_string(),
        context: ctx,
        weights_gb: (declared_memory_gb * 100.0).round() / 100.0,
        kv_cache_gb: (kv_gb * 100.0).round() / 100.0,
        total_required_gb: (total_req * 100.0).round() / 100.0,
        host_ceiling_gb: ceiling,
        headroom_gb: explicit_headroom,
        verdict: if total_req <= ceiling * 0.75 {
            FitVerdict::Perfect
        } else {
            FitVerdict::Good
        },
        reason: format!("{total_req:.1} GB / {ceiling:.1} GB ceiling (ctx {ctx})"),
    })
}

// ---------------------------------------------------------------------------
// Fleet Upgrade Audit (`audit_fleet`) (#28 item 3)
// ---------------------------------------------------------------------------

/// One actionable model upgrade suggestion surfaced by `audit_fleet`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpgradeSuggestion {
    pub host: String,
    pub current_model: String,
    pub current_model_id: String,
    pub current_memory_gb: f64,
    pub current_tps: f64,
    pub current_is_moe: bool,
    pub candidate_name: String,
    pub candidate_params: String,
    pub candidate_active_params_b: Option<f64>,
    pub candidate_is_moe: bool,
    pub candidate_quant: String,
    pub candidate_memory_gb: f64,
    pub candidate_tps: f64,
    pub candidate_context: u32,
    pub candidate_release_date: Option<String>,
    pub fit_level: FitVerdict,
    pub reason: String,
}

/// Output of `audit_fleet` across all configured placements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FleetAuditReport {
    pub suggestions: Vec<UpgradeSuggestion>,
    pub skipped_hosts: Vec<SkippedHost>,
}

/// Compare configured `cluster.yaml` models against `llmfit`'s HF catalog (`is_moe`,
/// active params, quant, release date) to surface better fits in the same
/// memory/tok-s envelope.
pub fn audit_fleet(site: &Site) -> FleetAuditReport {
    let cat = hardware_profile_catalog();
    audit_fleet_with_catalog(
        site,
        cached_model_catalog(),
        &cat.profiles,
        crate::router::telemetry::load_persisted_stats().as_ref(),
    )
}

/// Deterministic `audit_fleet` variant taking an explicit catalog, profiles,
/// and persisted telemetry (issue #91: measured samples replace roofline
/// figures for the current model wherever they exist).
pub fn audit_fleet_with_catalog(
    site: &Site,
    catalog: &[LlmModel],
    profiles: &[LoadedProfile],
    telemetry: Option<&PersistedStats>,
) -> FleetAuditReport {
    let mut suggestions = Vec::new();
    let mut skipped_hosts = Vec::new();
    let mut seen_skipped: HashSet<String> = HashSet::new();

    let Some(models_map) = site.models_map() else {
        return FleetAuditReport {
            suggestions,
            skipped_hosts,
        };
    };

    let configured_slugs: HashSet<String> = models_map
        .iter()
        .flat_map(|(mk, _)| {
            let Some(mname) = mk.as_str() else {
                return Vec::new();
            };
            let mut slugs = vec![alnum_norm(&strip_model_suffixes(mname))];
            for p in site.placements(mname) {
                if let Some(mid) = p.get(YamlValue::from("model_id")).and_then(|v| v.as_str()) {
                    slugs.push(alnum_norm(&strip_model_suffixes(mid)));
                }
            }
            slugs
        })
        .collect();

    let hosts: HashMap<String, HostHardwareSpec> = cluster_hosts_from_site(site)
        .into_iter()
        .map(|h| (h.name.clone(), h))
        .collect();

    // Cache resolved host bandwidths.
    let mut host_bw_map: HashMap<String, HostBandwidth> = HashMap::new();
    for (hname, hspec) in &hosts {
        let bw = resolve_host_bandwidth_with_profiles(hspec, profiles);
        if bw.is_fallback && seen_skipped.insert(hname.clone()) {
            skipped_hosts.push(SkippedHost {
                host: hname.clone(),
                reason: bw
                    .refusal_reason
                    .clone()
                    .unwrap_or_else(|| "fallback bandwidth".to_string()),
                is_fallback_bandwidth: true,
            });
        }
        host_bw_map.insert(hname.clone(), bw);
    }

    for (mk, mv) in models_map {
        let Some(mname) = mk.as_str() else { continue };
        let Some(mmap) = mv.as_mapping() else { continue };
        if mmap
            .get(YamlValue::from("cloud"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || mmap
                .get(YamlValue::from("embedding"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            continue;
        }
        let declared_mem = mmap
            .get(YamlValue::from("memory_gb"))
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0);

        for p in site.placements(mname) {
            let backend = p
                .get(YamlValue::from("backend"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let model_id = p
                .get(YamlValue::from("model_id"))
                .and_then(|v| v.as_str())
                .unwrap_or(mname);
            let ctx = p
                .get(YamlValue::from("context"))
                .and_then(|v| v.as_u64())
                .and_then(|c| u32::try_from(c).ok())
                .unwrap_or(DEFAULT_PLACEMENT_CONTEXT);

            for host_name in resolve_placement_target_hosts(site, p, backend) {
                let Some(host) = hosts.get(&host_name) else {
                    continue;
                };
                let Some(bw) = host_bw_map.get(&host_name) else {
                    continue;
                };
                let Ok(bw_gbps) = check_bandwidth_gate(bw) else {
                    continue;
                };

                let specs = build_system_specs(host, bw, Some(backend));
                let cfg = CalcConfig {
                    context_cap: Some(ctx),
                    gpu_bandwidth_gbps_override: Some(bw_gbps),
                    ddr_bandwidth_gbps: bw.ddr_bandwidth_gbps,
                    gpu_compute_tflops_fp16: bw.gpu_compute_tflops_fp16,
                    ..CalcConfig::default()
                };

                // Baseline model characteristics (either resolved from catalog or synthesized
                // conservatively from declared memory_gb).
                let current_resolved = resolve_model_in_catalog(catalog, model_id)
                    .or_else(|| resolve_model_in_catalog(catalog, mname));
                let (cur_fit_mem, cur_fit_tps, cur_is_moe, cur_params_b, cur_active_b, cur_rel, cur_score) =
                    if let Some(cur) = current_resolved {
                        let f = ModelFit::analyze_with_config(cur, &specs, cfg.clone());
                        let active_b = cur
                            .active_parameters
                            .map(|a| a as f64 / 1e9)
                            .unwrap_or_else(|| cur.params_b());
                        (
                            f.memory_required_gb,
                            f.estimated_tps,
                            cur.is_moe,
                            cur.params_b(),
                            active_b,
                            cur.release_date.clone(),
                            f.score,
                        )
                    } else {
                        // Dense Q4-equivalent estimate at declared memory_gb.
                        let est_params = (declared_mem / 0.58).max(1.0);
                        let est_tps = ((bw_gbps / declared_mem.max(0.5)) * 0.55).max(1.0);
                        (declared_mem, est_tps, false, est_params, est_params, None, 60.0)
                    };

                // Envelope bounds: keep memory within +15% of current footprint
                // (capped at host ceiling) and require at least 90% of current tok/s.
                let baseline_mem = declared_mem.max(cur_fit_mem);
                let mem_cap = (baseline_mem * 1.15).min(host.effective_ceiling_gb());
                let min_mem = (declared_mem * 0.40).max(1.0);
                let min_tps = cur_fit_tps * 0.90;

                // Evaluate candidate quants within `mem_cap` so high-RAM hosts
                // (like 256 GB Studio) don't inflate every candidate to Q8_0
                // and hide Q4_K_M / mlx-4bit fits in the same memory envelope.
                let mut envelope_specs = specs.clone();
                envelope_specs.available_ram_gb = mem_cap;
                envelope_specs.gpu_vram_gb = envelope_specs.gpu_vram_gb.map(|v| v.min(mem_cap));
                envelope_specs.total_gpu_vram_gb = envelope_specs.total_gpu_vram_gb.map(|v| v.min(mem_cap));
                for g in &mut envelope_specs.gpus {
                    g.vram_gb = g.vram_gb.map(|v| v.min(mem_cap));
                }

                let mut best: Option<(f64, UpgradeSuggestion)> = None;
                for cand in catalog {
                    if cand.is_sanitization_demoted()
                        || cand.requires_specialized_runtime()
                        || UseCase::from_model(cand) == UseCase::Embedding
                    {
                        continue;
                    }
                    let c_slug = alnum_norm(&strip_model_suffixes(&cand.name));
                    if configured_slugs.contains(&c_slug) {
                        continue;
                    }
                    let (viable, _) = engine_is_viable_for_host_and_model(backend, host, cand);
                    if !viable {
                        continue;
                    }

                    let c_fit = ModelFit::analyze_with_config(cand, &envelope_specs, cfg.clone());
                    let c_verdict = FitVerdict::from(c_fit.fit_level);
                    if !c_verdict.is_viable()
                        || c_fit.memory_required_gb > mem_cap
                        || c_fit.memory_required_gb < min_mem
                        || c_fit.estimated_tps < min_tps
                    {
                        continue;
                    }

                    // Grade fit against the real host ceiling for display.
                    let host_fit = ModelFit::analyze_with_config(cand, &specs, cfg.clone());
                    let display_verdict = FitVerdict::from(host_fit.fit_level);

                    let c_active_b = cand
                        .active_parameters
                        .map(|a| a as f64 / 1e9)
                        .unwrap_or_else(|| cand.params_b());
                    let c_total_b = cand.params_b();

                    let moe_upgrade = !cur_is_moe && cand.is_moe && c_total_b >= cur_params_b * 0.9;
                    let faster_active = c_fit.estimated_tps > cur_fit_tps * 1.15
                        && c_total_b >= cur_params_b * 0.9;
                    let newer_release = match (&cur_rel, &cand.release_date) {
                        (Some(old), Some(new)) => new > old,
                        (None, Some(_)) => true,
                        _ => false,
                    };
                    let higher_capability = c_total_b > cur_params_b * 1.35
                        && c_active_b <= cur_active_b * 1.15;

                    if !(moe_upgrade || faster_active || higher_capability || (newer_release && c_fit.score > cur_score + 4.0)) {
                        continue;
                    }

                    let mut gain_score = c_fit.score - cur_score;
                    if moe_upgrade {
                        gain_score += 20.0;
                    }
                    if higher_capability {
                        gain_score += 15.0;
                    }
                    if faster_active {
                        gain_score += ((c_fit.estimated_tps / cur_fit_tps.max(0.1)) - 1.0).min(2.0) * 15.0;
                    }
                    if newer_release {
                        gain_score += 8.0;
                    }

                    let mut reasons = Vec::new();
                    if cand.is_moe {
                        reasons.push(format!("MoE ({:.1}B active of {})", c_active_b, cand.parameter_count));
                    }
                    if c_fit.estimated_tps > cur_fit_tps * 1.05 {
                        // Issue #91: roofline figures must be labelled as
                        // estimates, and measured samples for the current
                        // model/host win — each figure carries its own
                        // source label, never a blended one.
                        let candidate_fig = format!("est ~{:.0} t/s (roofline)", c_fit.estimated_tps);
                        match telemetry_tps_for_placement(
                            telemetry,
                            mname,
                            &host_name,
                            backend,
                            DEFAULT_MIN_MEASURED_SAMPLES,
                        ) {
                            Some((tps_m, n, _)) => reasons.push(format!(
                                "{candidate_fig} vs ~{:.0} t/s (measured, n={n})",
                                (tps_m * 10.0).round() / 10.0
                            )),
                            None => reasons.push(format!(
                                "{candidate_fig} vs est ~{:.0} t/s (roofline)",
                                cur_fit_tps
                            )),
                        };
                    }
                    if let Some(ref rd) = cand.release_date {
                        reasons.push(format!("released {rd}"));
                    }
                    reasons.push(format!(
                        "{}, {:.1} GB <= {:.1} GB envelope",
                        c_fit.best_quant, c_fit.memory_required_gb, mem_cap
                    ));

                    let suggestion = UpgradeSuggestion {
                        host: host_name.clone(),
                        current_model: mname.to_string(),
                        current_model_id: model_id.to_string(),
                        current_memory_gb: declared_mem,
                        current_tps: (cur_fit_tps * 10.0).round() / 10.0,
                        current_is_moe: cur_is_moe,
                        candidate_name: cand.name.clone(),
                        candidate_params: cand.parameter_count.clone(),
                        candidate_active_params_b: cand.active_parameters.map(|a| (a as f64 / 1e8).round() / 10.0),
                        candidate_is_moe: cand.is_moe,
                        candidate_quant: c_fit.best_quant.clone(),
                        candidate_memory_gb: (c_fit.memory_required_gb * 100.0).round() / 100.0,
                        candidate_tps: (c_fit.estimated_tps * 10.0).round() / 10.0,
                        candidate_context: cand.context_length,
                        candidate_release_date: cand.release_date.clone(),
                        fit_level: display_verdict,
                        reason: reasons.join(" · "),
                    };

                    if best
                        .as_ref()
                        .is_none_or(|(best_g, _)| gain_score > *best_g)
                    {
                        best = Some((gain_score, suggestion));
                    }
                }

                if let Some((_, s)) = best {
                    suggestions.push(s);
                }
            }
        }
    }

    FleetAuditReport {
        suggestions,
        skipped_hosts,
    }
}

// ---------------------------------------------------------------------------
// Day-1 `estimated_tps` Priors Helper (#28 item 4)
// ---------------------------------------------------------------------------

/// Status of a Day-1 throughput prior for one placement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TpsPriorStatus {
    Measured {
        tps: f64,
        samples: u32,
        node: String,
    },
    Estimated {
        tps: f64,
        best_quant: String,
        fit_level: FitVerdict,
    },
    SkippedFallback {
        reason: String,
    },
    Unavailable {
        reason: String,
    },
}

/// Day-1 throughput prior for one `(model, host, backend)` placement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelTpsPrior {
    pub model: String,
    pub host: String,
    pub backend: String,
    pub model_id: String,
    pub status: TpsPriorStatus,
    pub summary: String,
}

fn telemetry_tps_for_placement(
    telemetry: Option<&PersistedStats>,
    model_name: &str,
    host_name: &str,
    backend: &str,
    min_samples: u32,
) -> Option<(f64, u32, String)> {
    let stats = telemetry?;
    let node_map = stats.models.get(model_name)?;
    let candidates = [
        format!("{host_name}/{backend}"),
        host_name.to_string(),
    ];
    for key in candidates {
        if let Some(ns) = node_map.get(&key) {
            if ns.requests >= u64::from(min_samples) {
                if let Some(avg) = ns.avg_tps() {
                    return Some((avg, ns.requests as u32, key));
                }
            }
        }
    }
    None
}

/// Compute Day-1 `estimated_tps` priors (or live measured tok/s when `>= min_measured_samples`
/// exist) for all local model placements in `site`. Hosts on fallback bandwidth
/// are skipped with an explicit refusal notice.
pub fn day1_tps_priors(
    site: &Site,
    telemetry: Option<&PersistedStats>,
    min_measured_samples: u32,
) -> Vec<ModelTpsPrior> {
    let cat = hardware_profile_catalog();
    day1_tps_priors_with_catalog(
        site,
        telemetry,
        min_measured_samples,
        cached_model_catalog(),
        &cat.profiles,
    )
}

/// Deterministic Day-1 priors helper taking explicit catalog and profiles.
pub fn day1_tps_priors_with_catalog(
    site: &Site,
    telemetry: Option<&PersistedStats>,
    min_measured_samples: u32,
    catalog: &[LlmModel],
    profiles: &[LoadedProfile],
) -> Vec<ModelTpsPrior> {
    let mut out = Vec::new();
    let Some(models_map) = site.models_map() else {
        return out;
    };
    let hosts: HashMap<String, HostHardwareSpec> = cluster_hosts_from_site(site)
        .into_iter()
        .map(|h| (h.name.clone(), h))
        .collect();
    let bws: HashMap<String, HostBandwidth> = hosts
        .iter()
        .map(|(k, h)| (k.clone(), resolve_host_bandwidth_with_profiles(h, profiles)))
        .collect();

    for (mk, mv) in models_map {
        let Some(mname) = mk.as_str() else { continue };
        let Some(mmap) = mv.as_mapping() else { continue };
        if mmap
            .get(YamlValue::from("cloud"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || mmap
                .get(YamlValue::from("embedding"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            continue;
        }
        let declared_mem = mmap
            .get(YamlValue::from("memory_gb"))
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0);

        for p in site.placements(mname) {
            let backend = p
                .get(YamlValue::from("backend"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let model_id = p
                .get(YamlValue::from("model_id"))
                .and_then(|v| v.as_str())
                .unwrap_or(mname);
            let ctx = p
                .get(YamlValue::from("context"))
                .and_then(|v| v.as_u64())
                .and_then(|c| u32::try_from(c).ok());
            let model_file = p
                .get(YamlValue::from("model_file"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from);

            for host_name in resolve_placement_target_hosts(site, p, backend) {
                if let Some((tps, n, node)) = telemetry_tps_for_placement(
                    telemetry,
                    mname,
                    &host_name,
                    backend,
                    min_measured_samples,
                ) {
                    let tps_r = (tps * 10.0).round() / 10.0;
                    out.push(ModelTpsPrior {
                        model: mname.to_string(),
                        host: host_name,
                        backend: backend.to_string(),
                        model_id: model_id.to_string(),
                        summary: format!("~{tps_r:.0} tok/s (measured, n={n})"),
                        status: TpsPriorStatus::Measured {
                            tps: tps_r,
                            samples: n,
                            node,
                        },
                    });
                    continue;
                }

                let Some(host) = hosts.get(&host_name) else {
                    continue;
                };
                let Some(bw) = bws.get(&host_name) else {
                    continue;
                };
                if let Err(refusal) = check_bandwidth_gate(bw) {
                    out.push(ModelTpsPrior {
                        model: mname.to_string(),
                        host: host_name,
                        backend: backend.to_string(),
                        model_id: model_id.to_string(),
                        summary: format!("skipped (fallback bandwidth: {})", refusal.reason),
                        status: TpsPriorStatus::SkippedFallback {
                            reason: refusal.reason,
                        },
                    });
                    continue;
                }

                let req = EngineSelectionRequest {
                    model_query: model_id.to_string(),
                    explicit_model: resolve_model_in_catalog(catalog, model_id)
                        .or_else(|| resolve_model_in_catalog(catalog, mname))
                        .cloned(),
                    gguf_path: model_file.as_ref().filter(|pf| pf.exists()).cloned(),
                    model_override: None,
                    available_engines: vec![backend.to_string()],
                    engine_override: None,
                    context: ctx,
                    quant_override: None,
                    measured_samples: Vec::new(),
                    min_measured_samples: Some(min_measured_samples),
                };

                match rank_engines_with_catalog(host, &req, catalog, profiles) {
                    Ok(ranking) => {
                        let tps = ranking.chosen.estimated_tps.unwrap_or(0.0);
                        let quant = ranking.chosen.best_quant.clone();
                        let fit_level = ranking.chosen.fit_level;
                        out.push(ModelTpsPrior {
                            model: mname.to_string(),
                            host: host_name,
                            backend: backend.to_string(),
                            model_id: model_id.to_string(),
                            summary: format!("~{tps:.0} tok/s (llmfit estimate)"),
                            status: TpsPriorStatus::Estimated {
                                tps,
                                best_quant: quant,
                                fit_level,
                            },
                        });
                    }
                    Err(refusal) => {
                        // Fallback notice only if catalog + GGUF couldn't resolve,
                        // keeping declared_mem noted rather than fabricating an estimate.
                        let _ = declared_mem;
                        out.push(ModelTpsPrior {
                            model: mname.to_string(),
                            host: host_name,
                            backend: backend.to_string(),
                            model_id: model_id.to_string(),
                            summary: format!("unestimated ({})", refusal.reason),
                            status: TpsPriorStatus::Unavailable {
                                reason: refusal.reason,
                            },
                        });
                    }
                }
            }
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Search & Fit Evaluation Helper (for TUI #27 / `cuttle model get` #7)
// ---------------------------------------------------------------------------

/// Evaluated candidate model from `llmfit`'s catalog for a target host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateModelFit {
    pub name: String,
    pub provider: String,
    pub parameter_count: String,
    pub is_moe: bool,
    pub active_params_b: Option<f64>,
    pub fit_level: FitVerdict,
    pub memory_required_gb: f64,
    pub kv_cache_gb: f64,
    pub best_quant: String,
    pub context_length: u32,
    pub usable_context: u32,
    pub estimated_tps: Option<f64>,
    pub recommended_engine: Option<String>,
    pub tps_source: Option<TpsSource>,
    pub suggested_tier: SuggestedTier,
    pub fallback_refusal: Option<String>,
    pub score: f64,
}

/// Search `llmfit`'s HF catalog and evaluate fit + auto-picked engine/quant on `host`.
pub fn search_and_evaluate_models(
    query: &str,
    host: &HostHardwareSpec,
    context: Option<u32>,
    limit: usize,
) -> Vec<CandidateModelFit> {
    let cat = hardware_profile_catalog();
    search_and_evaluate_models_with_catalog(
        query,
        host,
        context,
        limit,
        cached_model_catalog(),
        &cat.profiles,
    )
}

/// Deterministic catalog search + fit evaluation for tests and TUI #27.
pub fn search_and_evaluate_models_with_catalog(
    query: &str,
    host: &HostHardwareSpec,
    context: Option<u32>,
    limit: usize,
    catalog: &[LlmModel],
    profiles: &[LoadedProfile],
) -> Vec<CandidateModelFit> {
    let bw = resolve_host_bandwidth_with_profiles(host, profiles);
    let gate_err = check_bandwidth_gate(&bw).err().map(|r| r.reason);
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|s| s.to_lowercase())
        .collect();
    let ctx = context.unwrap_or(DEFAULT_PLACEMENT_CONTEXT);
    let ceiling = host.effective_ceiling_gb();

    let mut matched: Vec<&LlmModel> = catalog
        .iter()
        .filter(|m| !m.is_sanitization_demoted() && !m.requires_specialized_runtime())
        .filter(|m| {
            if terms.is_empty() {
                return true;
            }
            let hay = format!(
                "{} {} {}",
                m.name.to_lowercase(),
                m.provider.to_lowercase(),
                m.parameter_count.to_lowercase()
            );
            terms.iter().all(|t| hay.contains(t))
        })
        .collect();

    matched.sort_by_key(|m| model_match_rank(m, &query.to_lowercase()));
    matched.truncate(limit.max(1));

    let mut out = Vec::with_capacity(matched.len());
    for m in matched {
        let specs = build_system_specs(host, &bw, None);
        let cfg = CalcConfig {
            context_cap: Some(ctx),
            gpu_bandwidth_gbps_override: bw.verified.then_some(bw.gbps).flatten(),
            ddr_bandwidth_gbps: bw.ddr_bandwidth_gbps,
            gpu_compute_tflops_fp16: bw.gpu_compute_tflops_fp16,
            ..CalcConfig::default()
        };
        let fit = ModelFit::analyze_with_config(m, &specs, cfg);
        let fit_level = if fit.memory_required_gb > ceiling {
            FitVerdict::TooTight
        } else {
            FitVerdict::from(fit.fit_level)
        };

        let req = EngineSelectionRequest {
            model_query: m.name.clone(),
            explicit_model: Some(m.clone()),
            available_engines: host.backends.clone(),
            context: Some(ctx),
            ..Default::default()
        };

        let (recommended_engine, estimated_tps, best_quant, memory_required_gb, kv_cache_gb, tps_source, score) =
            if gate_err.is_none() && !host.backends.is_empty() {
                match rank_engines_with_catalog(host, &req, catalog, profiles) {
                    Ok(r) => (
                        Some(r.chosen.engine),
                        r.chosen.estimated_tps,
                        r.chosen.best_quant,
                        r.chosen.memory_required_gb,
                        r.chosen.kv_cache_gb,
                        Some(r.chosen.source),
                        r.chosen.score,
                    ),
                    Err(_) => (
                        None,
                        Some((fit.estimated_tps * 10.0).round() / 10.0),
                        fit.best_quant.clone(),
                        (fit.memory_required_gb * 100.0).round() / 100.0,
                        (m.kv_cache_gb(ctx, KvQuant::Fp16) * 100.0).round() / 100.0,
                        None,
                        fit.score,
                    ),
                }
            } else {
                (
                    None,
                    None,
                    fit.best_quant.clone(),
                    (fit.memory_required_gb * 100.0).round() / 100.0,
                    (m.kv_cache_gb(ctx, KvQuant::Fp16) * 100.0).round() / 100.0,
                    None,
                    fit.score,
                )
            };

        let (suggested_tier, _) = suggest_initial_tier(
            m.params_b(),
            memory_required_gb,
            estimated_tps.unwrap_or(40.0),
            ceiling,
        );

        out.push(CandidateModelFit {
            name: m.name.clone(),
            provider: m.provider.clone(),
            parameter_count: m.parameter_count.clone(),
            is_moe: m.is_moe,
            active_params_b: m
                .active_parameters
                .map(|a| (a as f64 / 1e8).round() / 10.0),
            fit_level,
            memory_required_gb,
            kv_cache_gb,
            best_quant,
            context_length: m.context_length,
            usable_context: fit.usable_context,
            estimated_tps,
            recommended_engine,
            tps_source,
            suggested_tier,
            fallback_refusal: gate_err.clone(),
            score,
        });
    }

    out
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use llmfit_core::hwprofile::{ProfileHardware, ProfileMatch, ProfileOrigin};
    use std::io::Cursor;

    fn studio_host(bw: Option<f64>, profile: Option<&str>) -> HostHardwareSpec {
        HostHardwareSpec {
            name: "studio".to_string(),
            os: "macos".to_string(),
            chip: Some("Apple M5 Ultra".to_string()),
            gpu: None,
            memory_gb: 256.0,
            ceiling_gb: None,
            memory_bandwidth_gbps: bw,
            hardware_profile: profile.map(ToString::to_string),
            backends: vec!["omlx".to_string(), "llama_swap".to_string()],
            unified_memory: Some(true),
            gpu_backend: Some("metal".to_string()),
        }
    }

    fn framework_host() -> HostHardwareSpec {
        HostHardwareSpec {
            name: "framework".to_string(),
            os: "linux".to_string(),
            chip: Some("AMD Ryzen AI MAX+ 395".to_string()),
            gpu: Some("gfx1151".to_string()),
            memory_gb: 124.0,
            ceiling_gb: Some(110.0),
            memory_bandwidth_gbps: None,
            hardware_profile: None,
            backends: vec!["vulkan".to_string(), "rocm".to_string(), "lmstudio".to_string()],
            unified_memory: Some(true),
            gpu_backend: Some("vulkan".to_string()),
        }
    }

    fn m5_ultra_profile() -> LoadedProfile {
        LoadedProfile {
            origin: ProfileOrigin::User(PathBuf::from("apple-m5-ultra-256gb.json")),
            profile: HardwareProfile {
                schema_version: 1,
                name: "apple-m5-ultra-256gb".to_string(),
                matcher: Some(ProfileMatch {
                    gpu_name_contains: "Apple M5 Ultra".to_string(),
                    unknown: BTreeMap::new(),
                }),
                hardware: ProfileHardware {
                    total_ram_gb: 256.0,
                    unified_memory: true,
                    gpu_memory_bandwidth_gbps: Some(992.0),
                    ddr_bandwidth_gbps: Some(992.0),
                    gpu_compute_tflops_fp16: None,
                    unknown: BTreeMap::new(),
                },
                estimation: None,
                calibration: Vec::new(),
                unknown: BTreeMap::new(),
            },
        }
    }

    fn test_qwen3_30b_a3b() -> LlmModel {
        LlmModel {
            name: "Qwen/Qwen3-30B-A3B".to_string(),
            provider: "Qwen".to_string(),
            parameter_count: "30.5B".to_string(),
            parameters_raw: Some(30_500_000_000),
            min_ram_gb: 18.0,
            recommended_ram_gb: 22.0,
            min_vram_gb: Some(18.0),
            quantization: "Q4_K_M".to_string(),
            context_length: 262_144,
            use_case: "General text generation".to_string(),
            is_moe: true,
            num_experts: Some(128),
            active_experts: Some(8),
            active_parameters: Some(3_300_000_000),
            release_date: Some("2025-07-01".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(32),
            num_key_value_heads: Some(4),
            num_hidden_layers: Some(48),
            head_dim: Some(128),
            attention_layout: None,
            license: Some("apache-2.0".to_string()),
            hidden_size: Some(2048),
            moe_intermediate_size: Some(768),
            vocab_size: Some(151_936),
            shared_expert_intermediate_size: None,
            architecture: Some("qwen3_moe".to_string()),
        }
    }

    fn test_dense_14b() -> LlmModel {
        LlmModel {
            name: "Qwen/Qwen2.5-14B-Instruct".to_string(),
            provider: "Qwen".to_string(),
            parameter_count: "14.8B".to_string(),
            parameters_raw: Some(14_800_000_000),
            min_ram_gb: 9.0,
            recommended_ram_gb: 12.0,
            min_vram_gb: Some(9.0),
            quantization: "Q4_K_M".to_string(),
            context_length: 131_072,
            use_case: "Coding".to_string(),
            is_moe: false,
            num_experts: None,
            active_experts: None,
            active_parameters: None,
            release_date: Some("2024-09-19".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(40),
            num_key_value_heads: Some(8),
            num_hidden_layers: Some(48),
            head_dim: Some(128),
            attention_layout: None,
            license: Some("apache-2.0".to_string()),
            hidden_size: Some(5120),
            moe_intermediate_size: None,
            vocab_size: Some(152_064),
            shared_expert_intermediate_size: None,
            architecture: Some("qwen2".to_string()),
        }
    }

    fn test_new_moe_2026() -> LlmModel {
        LlmModel {
            name: "ccore/Inkling-2-Mini-3D-Coder".to_string(),
            provider: "ccore".to_string(),
            parameter_count: "26.3B".to_string(),
            parameters_raw: Some(26_300_000_000),
            min_ram_gb: 10.3,
            recommended_ram_gb: 14.0,
            min_vram_gb: Some(10.3),
            quantization: "Q4_K_M".to_string(),
            context_length: 262_144,
            use_case: "Coding".to_string(),
            is_moe: true,
            num_experts: Some(128),
            active_experts: Some(8),
            active_parameters: Some(2_886_000_000),
            release_date: Some("2026-11-29".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(32),
            num_key_value_heads: Some(4),
            num_hidden_layers: Some(48),
            head_dim: Some(128),
            attention_layout: None,
            license: Some("apache-2.0".to_string()),
            hidden_size: Some(2048),
            moe_intermediate_size: Some(768),
            vocab_size: Some(151_936),
            shared_expert_intermediate_size: None,
            architecture: Some("qwen3_moe".to_string()),
        }
    }

    fn test_small_fast() -> LlmModel {
        LlmModel {
            name: "meta-llama/Llama-3.2-3B-Instruct".to_string(),
            provider: "meta-llama".to_string(),
            parameter_count: "3.2B".to_string(),
            parameters_raw: Some(3_200_000_000),
            min_ram_gb: 2.5,
            recommended_ram_gb: 4.0,
            min_vram_gb: Some(2.5),
            quantization: "Q4_K_M".to_string(),
            context_length: 131_072,
            use_case: "General text generation".to_string(),
            is_moe: false,
            num_experts: None,
            active_experts: None,
            active_parameters: None,
            release_date: Some("2024-09-25".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(24),
            num_key_value_heads: Some(8),
            num_hidden_layers: Some(28),
            head_dim: Some(128),
            attention_layout: None,
            license: None,
            hidden_size: Some(3072),
            moe_intermediate_size: None,
            vocab_size: Some(128_256),
            shared_expert_intermediate_size: None,
            architecture: Some("llama".to_string()),
        }
    }

    fn test_huge_200b() -> LlmModel {
        LlmModel {
            name: "tencent/Hy3".to_string(),
            provider: "tencent".to_string(),
            parameter_count: "298.8B".to_string(),
            parameters_raw: Some(298_800_000_000),
            min_ram_gb: 153.0,
            recommended_ram_gb: 185.0,
            min_vram_gb: Some(153.0),
            quantization: "Q4_K_M".to_string(),
            context_length: 262_144,
            use_case: "Reasoning".to_string(),
            is_moe: true,
            num_experts: Some(128),
            active_experts: Some(8),
            active_parameters: Some(18_000_000_000),
            release_date: Some("2026-08-01".to_string()),
            gguf_sources: Vec::new(),
            capabilities: Vec::new(),
            languages: Vec::new(),
            format: ModelFormat::Gguf,
            num_attention_heads: Some(64),
            num_key_value_heads: Some(8),
            num_hidden_layers: Some(64),
            head_dim: Some(128),
            attention_layout: None,
            license: None,
            hidden_size: Some(5120),
            moe_intermediate_size: Some(2048),
            vocab_size: Some(151_936),
            shared_expert_intermediate_size: None,
            architecture: Some("hunyuan".to_string()),
        }
    }

    #[test]
    fn critical_gate_m5_ultra_992_vs_fallback_153_6() {
        let catalog = vec![test_qwen3_30b_a3b()];

        // 1. Without a hardware profile or explicit memory_bandwidth_gbps, llmfit
        // returns generic 153.6 GB/s for "Apple M5 Ultra". The gate MUST refuse.
        let unverified = studio_host(None, None);
        let bw_fb = resolve_host_bandwidth_with_profiles(&unverified, &[]);
        assert!(bw_fb.is_fallback, "{bw_fb:?}");
        assert!(!bw_fb.verified);
        assert_eq!(bw_fb.gbps, Some(153.6));

        let req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["omlx".to_string(), "llama_swap".to_string()],
            ..Default::default()
        };
        let refusal = rank_engines_with_catalog(&unverified, &req, &catalog, &[]).unwrap_err();
        assert!(refusal.reason.contains("153.6"), "{refusal}");
        assert_eq!(refusal.detected_fallback_gbps, Some(153.6));

        // 2. With the real 992 GB/s hardware profile, ranking succeeds and picks
        // the faster engine (`omlx` MLX over `llama_swap` GGUF) at realistic tok/s.
        let profiles = vec![m5_ultra_profile()];
        let verified_via_profile = studio_host(None, Some("apple-m5-ultra-256gb"));
        let bw_ok = resolve_host_bandwidth_with_profiles(&verified_via_profile, &profiles);
        assert!(bw_ok.verified);
        assert!(!bw_ok.is_fallback);
        assert_eq!(bw_ok.gbps, Some(992.0));

        let ranked = rank_engines_with_catalog(&verified_via_profile, &req, &catalog, &profiles)
            .expect("992 GB/s profile passes gate");
        assert_eq!(ranked.chosen.engine, "omlx");
        assert!(
            ranked.chosen.effective_tps.unwrap() > 100.0,
            "992 GB/s M5 Ultra should estimate >100 tok/s for 30B-A3B, got {:?}",
            ranked.chosen.effective_tps
        );
        assert!(ranked.summary_line.contains("llmfit estimate"));

        // 3. Explicit memory_bandwidth_gbps: 992.0 on host also satisfies the gate.
        let explicit_host = studio_host(Some(992.0), None);
        let ranked2 = rank_engines_with_catalog(&explicit_host, &req, &catalog, &[])
            .expect("explicit 992 GB/s passes gate");
        assert_eq!(ranked2.chosen.engine, "omlx");
    }

    #[test]
    fn engine_override_and_measured_tps_take_precedence() {
        let catalog = vec![test_qwen3_30b_a3b()];
        let profiles = vec![m5_ultra_profile()];
        let unverified = studio_host(None, None);

        // `--engine llama_swap` works even when host bandwidth is fallback.
        let override_req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["omlx".to_string(), "llama_swap".to_string()],
            engine_override: Some("llama_swap".to_string()),
            ..Default::default()
        };
        let res = rank_engines_with_catalog(&unverified, &override_req, &catalog, &[])
            .expect("--engine override bypasses automatic ranking refusal");
        assert!(res.override_applied);
        assert_eq!(res.chosen.engine, "llama_swap");
        assert!(res.fallback_warning.is_some());

        // Measured tok/s overrides llmfit estimate when samples >= 3.
        let verified = studio_host(Some(992.0), None);
        let measured_req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["omlx".to_string(), "llama_swap".to_string()],
            measured_samples: vec![
                MeasuredSample {
                    host: "studio".to_string(),
                    engine: "omlx".to_string(),
                    model: "Qwen/Qwen3-30B-A3B".to_string(),
                    tok_s: 134.0,
                    samples: 12,
                },
                MeasuredSample {
                    host: "studio".to_string(),
                    engine: "llama_swap".to_string(),
                    model: "Qwen/Qwen3-30B-A3B".to_string(),
                    tok_s: 190.0,
                    samples: 10,
                },
            ],
            ..Default::default()
        };
        let ranked = rank_engines_with_catalog(&verified, &measured_req, &catalog, &profiles).unwrap();
        assert_eq!(ranked.chosen.engine, "llama_swap");
        assert!(ranked.summary_line.contains("measured, n=10"));
    }

    #[test]
    fn strix_halo_gfx1151_vulkan_beats_rocm_and_lmstudio() {
        let catalog = vec![test_qwen3_30b_a3b()];
        let fw = framework_host();
        let bw = resolve_host_bandwidth_with_profiles(&fw, &[]);
        assert!(bw.verified, "{bw:?}");
        assert_eq!(bw.gbps, Some(256.0));

        let req = EngineSelectionRequest {
            model_query: "Qwen/Qwen3-30B-A3B".to_string(),
            available_engines: vec!["rocm".to_string(), "lmstudio".to_string(), "vulkan".to_string()],
            ..Default::default()
        };
        let ranked = rank_engines_with_catalog(&fw, &req, &catalog, &[]).unwrap();
        assert_eq!(ranked.chosen.engine, "vulkan");
        assert_eq!(ranked.candidates.last().unwrap().engine, "lmstudio");
    }

    #[test]
    fn uncatalogued_model_uses_gguf_audit_or_refuses_to_guess() {
        let empty_catalog: Vec<LlmModel> = Vec::new();
        let verified = studio_host(Some(992.0), None);
        let req_missing = EngineSelectionRequest {
            model_query: "Qwen4-35B-A3B".to_string(),
            available_engines: vec!["llama_swap".to_string()],
            ..Default::default()
        };
        let err = rank_engines_with_catalog(&verified, &req_missing, &empty_catalog, &[]).unwrap_err();
        assert!(err.reason.contains("refusing to guess"), "{err}");

        // Build a synthetic GGUF v3 header with qwen4exp, 256 experts / 8 active.
        let mut buf = Vec::new();
        let push_str = |out: &mut Vec<u8>, s: &str| {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        };
        buf.extend_from_slice(&GGUF_MAGIC.to_le_bytes());
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&2u64.to_le_bytes()); // tensor_count
        buf.extend_from_slice(&5u64.to_le_bytes()); // kv_count
        // KV 1: general.architecture = "qwen4exp"
        push_str(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, "qwen4exp");
        // KV 2: qwen4exp.expert_count = 256
        push_str(&mut buf, "qwen4exp.expert_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&256u32.to_le_bytes());
        // KV 3: qwen4exp.expert_used_count = 8
        push_str(&mut buf, "qwen4exp.expert_used_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        // KV 4: qwen4exp.block_count = 40
        push_str(&mut buf, "qwen4exp.block_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        // KV 5: qwen4exp.context_length = 262144
        push_str(&mut buf, "qwen4exp.context_length");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&262_144u32.to_le_bytes());
        // Tensor 1: non-expert attention weights (2.0B)
        push_str(&mut buf, "blk.0.attn_q.weight");
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&2_000_000_000u64.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // Q8_0
        buf.extend_from_slice(&0u64.to_le_bytes());
        // Tensor 2: routed experts (32.0B across 256 experts -> 1.0B active at 8/256)
        push_str(&mut buf, "blk.0.ffn_gate_exps.weight");
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&32_000_000_000u64.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // Q8_0
        buf.extend_from_slice(&0u64.to_le_bytes());

        let summary = inspect_gguf_header(Cursor::new(buf), 1).unwrap();
        assert_eq!(summary.architecture.as_deref(), Some("qwen4exp"));
        assert!(summary.is_moe);
        assert_eq!(summary.expert_count, Some(256));
        assert_eq!(summary.expert_used_count, Some(8));
        assert_eq!(summary.total_parameters, 34_000_000_000);
        // 2B non-expert + (32B * 8 / 256 = 1B) = 3B active
        assert_eq!(summary.active_parameters, Some(3_000_000_000));

        let model = gguf_summary_to_llm_model(&summary, "Qwen4-35B-A3B");
        let req_gguf = EngineSelectionRequest {
            model_query: "Qwen4-35B-A3B".to_string(),
            explicit_model: Some(model.clone()),
            available_engines: vec!["llama_swap".to_string()],
            ..Default::default()
        };
        let ranked = rank_engines_with_catalog(&verified, &req_gguf, &empty_catalog, &[]).unwrap();
        assert_eq!(ranked.chosen.engine, "llama_swap");
        assert!(ranked.chosen.effective_tps.unwrap() > 50.0);

        let req_q4 = EngineSelectionRequest {
            model_query: "Qwen4-35B-A3B".to_string(),
            explicit_model: Some(model),
            available_engines: vec!["llama_swap".to_string()],
            quant_override: Some("Q4_K_M".to_string()),
            ..Default::default()
        };
        let ranked_q4 = rank_engines_with_catalog(&verified, &req_q4, &empty_catalog, &[]).unwrap();
        assert!(ranked_q4.chosen.effective_tps.unwrap() > 100.0);
    }

    #[test]
    fn multi_host_placement_and_tier_suggestion() {
        let yaml = r#"
version: 2
name: multi
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
      llama_swap: {gateway_url: "http://127.0.0.1:8080/v1"}
  framework:
    os: linux
    gpu: gfx1151
    memory_gb: 124
    ceiling_gb: 110
    backend:
      llama_swap: {gateway_url: "http://10.0.0.50:8080/v1"}
models:
  placeholder:
    memory_gb: 2
    placements: [{host: studio, backend: omlx, model_id: placeholder}]
routing:
  tiers: {trivial: [placeholder], normal: [placeholder], heavy: [placeholder]}
  policy: {headroom_gb: 8}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let catalog = vec![test_small_fast(), test_qwen3_30b_a3b(), test_huge_200b()];

        // Small model -> fast (trivial)
        let small_rec = recommend_placement_with_catalog(
            &site,
            &EngineSelectionRequest {
                model_query: "Llama-3.2-3B-Instruct".to_string(),
                ..Default::default()
            },
            &catalog,
            &[],
        )
        .unwrap();
        let best_small = small_rec.recommended.unwrap();
        assert_eq!(best_small.host, "studio");
        assert_eq!(best_small.tier, SuggestedTier::Fast);
        assert_eq!(best_small.cluster_tier, "trivial");

        // 298B model (~153+ GB) -> exceeds framework 110 GB ceiling, lands on studio as Heavy
        let huge_rec = recommend_placement_with_catalog(
            &site,
            &EngineSelectionRequest {
                model_query: "tencent/Hy3".to_string(),
                ..Default::default()
            },
            &catalog,
            &[],
        )
        .unwrap();
        let best_huge = huge_rec.recommended.unwrap();
        assert_eq!(best_huge.host, "studio");
        assert_eq!(best_huge.tier, SuggestedTier::Heavy);
        assert_eq!(best_huge.cluster_tier, "heavy");
        assert!(
            huge_rec
                .skipped_hosts
                .iter()
                .any(|s| s.host == "framework" && s.reason.contains("TooTight")),
            "{:?}",
            huge_rec.skipped_hosts
        );
    }

    #[test]
    fn preflight_guard_catches_context_kv_oom_and_warm_standby_overrun() {
        let catalog = vec![test_dense_14b()];
        let yaml = r#"
version: 2
name: oom-guard
hosts:
  worker:
    os: linux
    gpu: gfx1151
    memory_gb: 124
    ceiling_gb: 110
    backend:
      llama_swap: {gateway_url: "http://10.0.0.50:8080/v1"}
models:
  giant-ctx:
    memory_gb: 96
    warm_standby: true
    placements:
      - host: worker
        backend: llama_swap
        model_id: Qwen2.5-14B-Instruct
        model_file: /models/m.gguf
        context: 131072
  standby-two:
    memory_gb: 25
    warm_standby: true
    placements:
      - host: worker
        backend: llama_swap
        model_id: standby-two
        model_file: /models/s2.gguf
routing:
  tiers: {normal: [giant-ctx, standby-two]}
  policy:
    headroom_gb: 8
    warm_standby:
      budget_gb: 100
      models: [giant-ctx, standby-two]
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let report = preflight_check_site_with_catalog(&site, None, &catalog);
        assert!(!report.ok);
        assert!(
            report.errors.iter().any(|e| e.contains("TooTight") && e.contains("giant-ctx")),
            "expected KV-cache TooTight error, got {:?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("warm-standby overrun") && e.contains("worker")),
            "expected warm-standby overrun error, got {:?}",
            report.errors
        );
    }

    #[test]
    fn fleet_audit_surfaces_moe_upgrade_and_gates_fallback_hosts() {
        let catalog = vec![test_dense_14b(), test_new_moe_2026()];
        let yaml = r#"
version: 2
name: audit
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
  unverified:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8001/v1"}
models:
  legacy-14b:
    memory_gb: 12.0
    placements:
      - host: studio
        backend: omlx
        model_id: Qwen2.5-14B-Instruct
      - host: unverified
        backend: omlx
        model_id: Qwen2.5-14B-Instruct
routing:
  tiers: {normal: [legacy-14b]}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();
        let report = audit_fleet_with_catalog(&site, &catalog, &[], None);

        assert!(
            report
                .skipped_hosts
                .iter()
                .any(|s| s.host == "unverified" && s.is_fallback_bandwidth),
            "{:?}",
            report.skipped_hosts
        );
        assert!(
            report.suggestions.iter().any(|s| {
                s.host == "studio"
                    && s.candidate_name == "ccore/Inkling-2-Mini-3D-Coder"
                    && s.candidate_is_moe
                    && s.candidate_tps > s.current_tps
            }),
            "expected MoE upgrade suggestion, got {:?}",
            report.suggestions
        );
    }

    // Issue #91: audit upgrade suggestions must never present roofline
    // tok/s as measured. Without samples every figure carries the roofline
    // label; with >= DEFAULT_MIN_MEASURED_SAMPLES the current model's figure
    // is the measured one, labelled separately — never blended.
    #[test]
    fn fleet_audit_labels_roofline_tps_and_prefers_measured_samples() {
        let catalog = vec![test_dense_14b(), test_new_moe_2026()];
        let yaml = r#"
version: 2
name: audit
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
models:
  legacy-14b:
    memory_gb: 12.0
    placements:
      - host: studio
        backend: omlx
        model_id: Qwen2.5-14B-Instruct
routing:
  tiers: {normal: [legacy-14b]}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();

        // No samples: every tok/s figure is labelled as a roofline estimate.
        let report = audit_fleet_with_catalog(&site, &catalog, &[], None);
        let s = report
            .suggestions
            .iter()
            .find(|s| s.host == "studio")
            .expect("expected an upgrade suggestion");
        assert!(s.reason.contains("(roofline)"), "reason: {}", s.reason);
        assert!(!s.reason.contains("measured"), "reason: {}", s.reason);

        // >= 3 samples for the current model/host: measured wins and is
        // labelled '(measured, n=4)'; the candidate stays roofline-labelled.
        let mut stats = PersistedStats::default();
        let mut ns = crate::router::telemetry::NodeHistoricStats::default();
        for _ in 0..4 {
            ns.record_completion(1000.0, 134, Some(1.0), Some(40.0), Some(100), Some(0));
        }
        stats
            .models
            .entry("legacy-14b".to_string())
            .or_default()
            .insert("studio".to_string(), ns);
        let report2 = audit_fleet_with_catalog(&site, &catalog, &[], Some(&stats));
        let s2 = report2
            .suggestions
            .iter()
            .find(|s| s.host == "studio")
            .expect("expected an upgrade suggestion");
        assert!(
            s2.reason.contains("(measured, n=4)"),
            "reason: {}",
            s2.reason
        );
        assert!(s2.reason.contains("(roofline)"), "reason: {}", s2.reason);
        assert!(
            s2.reason.contains("134"),
            "measured figure must appear: {}",
            s2.reason
        );
    }

    #[test]
    fn day1_priors_prefer_measured_and_skip_fallback_hosts() {
        let catalog = vec![test_qwen3_30b_a3b()];
        let yaml = r#"
version: 2
name: priors
hosts:
  studio:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    memory_bandwidth_gbps: 992
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
  fallback-mac:
    os: macos
    chip: Apple M5 Ultra
    memory_gb: 256
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8001/v1"}
models:
  qwen3-moe:
    memory_gb: 20
    placements:
      - host: studio
        backend: omlx
        model_id: Qwen/Qwen3-30B-A3B
      - host: fallback-mac
        backend: omlx
        model_id: Qwen/Qwen3-30B-A3B
routing:
  tiers: {normal: [qwen3-moe]}
"#;
        let site = Site::from_value("cluster.yaml", serde_yaml_ng::from_str(yaml).unwrap()).unwrap();

        // Day-1 unmeasured: studio gets llmfit estimate, fallback-mac is skipped.
        let priors = day1_tps_priors_with_catalog(&site, None, 3, &catalog, &[]);
        let studio_est = priors.iter().find(|p| p.host == "studio").unwrap();
        assert!(
            matches!(studio_est.status, TpsPriorStatus::Estimated { .. }),
            "{studio_est:?}"
        );
        assert!(studio_est.summary.contains("llmfit estimate"));

        let fb = priors.iter().find(|p| p.host == "fallback-mac").unwrap();
        assert!(
            matches!(fb.status, TpsPriorStatus::SkippedFallback { .. }),
            "{fb:?}"
        );

        // Once telemetry has >=3 samples, measured overrides Day-1 estimate.
        let mut stats = PersistedStats::default();
        let mut ns = crate::router::telemetry::NodeHistoricStats::default();
        for _ in 0..4 {
            ns.record_completion(1000.0, 134, Some(1.0), Some(40.0), Some(100), Some(0));
        }
        stats
            .models
            .entry("qwen3-moe".to_string())
            .or_default()
            .insert("studio".to_string(), ns);

        let priors2 = day1_tps_priors_with_catalog(&site, Some(&stats), 3, &catalog, &[]);
        let studio_meas = priors2.iter().find(|p| p.host == "studio").unwrap();
        assert!(
            matches!(studio_meas.status, TpsPriorStatus::Measured { samples: 4, .. }),
            "{studio_meas:?}"
        );
        assert!(studio_meas.summary.contains("measured, n=4"));
    }

    #[test]
    fn config_json_mla_hybrid_kv_estimate_avoids_gqa_overestimate() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        let cfg = serde_json::json!({
            "text_config": {
                "num_hidden_layers": 45,
                "kv_lora_rank": 512,
                "qk_rope_head_dim": 0,
                "layer_types": [
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention", "linear_attention", "linear_attention", "deepseek_sparse_attention",
                    "linear_attention"
                ]
            }
        });
        std::fs::write(&cfg_path, serde_json::to_string(&cfg).unwrap()).unwrap();
        // 11 DSA layers * 512 * 2 bytes = 11264 B/tok -> at 262144 ctx = 2.75 GB
        let kv_256k = estimate_kv_cache_gb_from_config(&cfg_path, 262_144).unwrap();
        assert!(kv_256k > 2.5 && kv_256k < 3.0, "got {kv_256k}");
    }

    // ------------------------------------------------------------------
    // Fleet catalog fit recommendations (#64)
    // ------------------------------------------------------------------

    fn fleet_fit_host(name: &str, memory_gb: f64, ceiling_gb: Option<f64>) -> HostHardwareSpec {
        HostHardwareSpec {
            name: name.to_string(),
            os: "macos".to_string(),
            chip: None,
            gpu: None,
            memory_gb,
            ceiling_gb,
            memory_bandwidth_gbps: None,
            hardware_profile: None,
            backends: vec!["omlx".to_string()],
            unified_memory: Some(true),
            gpu_backend: None,
        }
    }

    #[test]
    fn fleet_fits_rank_hosts_by_free_memory_and_name_gb_shortfall() {
        // studio (256 GB) has room; mini (12 GB) cannot hold 8 GB + 8 GB headroom.
        let hosts = vec![
            fleet_fit_host("mini", 12.0, None),
            fleet_fit_host("studio", 256.0, None),
        ];
        let recs = recommend_fleet_fits("glm-test-model", 8.0, &hosts, &HashMap::new());
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].host, "studio", "free memory descending puts studio first");
        assert!(recs[0].fits);
        assert_eq!(recs[1].host, "mini");
        assert!(!recs[1].fits);
        // Skip reason must name the GB numbers: 8 GB model + 8 GB headroom,
        // 12 GB usable, short by 4 GB.
        assert!(recs[1].reason.contains("short by 4.0 GB"), "got: {}", recs[1].reason);
        assert!(recs[1].reason.contains("12.0 GB"), "got: {}", recs[1].reason);
    }

    #[test]
    fn fleet_fits_use_first_tier_the_host_models_already_serve() {
        let hosts = vec![fleet_fit_host("studio", 256.0, None)];
        let mut tiers = HashMap::new();
        tiers.insert("studio".to_string(), vec!["mid".to_string(), "heavy".to_string()]);
        let recs = recommend_fleet_fits("glm-test-model", 8.0, &hosts, &tiers);
        assert_eq!(recs[0].tier, "mid");
        // Host with no tier entry keeps an empty tier rather than an invented one.
        let mut tiers2 = HashMap::new();
        tiers2.insert("other".to_string(), vec!["fast".to_string()]);
        let recs2 = recommend_fleet_fits("glm-test-model", 8.0, &hosts, &tiers2);
        assert_eq!(recs2[0].tier, "");
    }

    #[test]
    fn fleet_fits_fill_context_from_family_defaults_when_llmfit_has_no_row() {
        // `qwen9-999b-fictional` is not in llmfit's catalog but classifies as
        // the Qwen family, whose defaults claim a 262144 context floor.
        let hosts = vec![fleet_fit_host("studio", 256.0, None)];
        let recs = recommend_fleet_fits("qwen9-999b-fictional", 8.0, &hosts, &HashMap::new());
        assert!(
            recs[0].reason.contains("262144"),
            "family context missing from reason: {}",
            recs[0].reason
        );
        assert!(recs[0].reason.contains("family default"));
    }

    #[test]
    fn fleet_fits_invent_no_context_for_unknown_ids() {
        let hosts = vec![fleet_fit_host("studio", 256.0, None)];
        let recs = recommend_fleet_fits("totally-unnamed-gguf", 8.0, &hosts, &HashMap::new());
        assert!(recs[0].fits);
        assert!(
            !recs[0].reason.contains("ctx") && !recs[0].reason.contains("family"),
            "invented capability claim: {}",
            recs[0].reason
        );
    }
}

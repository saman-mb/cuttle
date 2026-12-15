// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::GpuBackend;
use crate::fit::GpuInfo;
use crate::fit::HardwareProfile;
use crate::fit::LoadedProfile;
use crate::fit::SystemSpecs;
use crate::fit::core::FitRefusal;
use crate::fit::gpu_memory_bandwidth_gbps;
use crate::fit::hardware_profile_catalog;
use crate::schema::Site;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;
use std::path::Path;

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
    /// Dedicated VRAM on the primary GPU. Unified GPUs use the shared pool.
    pub gpu_vram_gb: Option<f64>,
    pub cpu_cores: Option<usize>,
    pub memory_gb: f64,
    pub ceiling_gb: Option<f64>,
    pub memory_bandwidth_gbps: Option<f64>,
    pub hardware_profile: Option<String>,
    pub backends: Vec<String>,
    pub unified_memory: Option<bool>,
    pub gpu_backend: Option<String>,
}

impl HostHardwareSpec {
    /// Limit GPU placement by both the operator's budget and dedicated VRAM.
    /// CPU-only and unified systems have a single pool.
    pub fn effective_ceiling_gb(&self) -> f64 {
        let ceiling = self.ceiling_gb.unwrap_or(self.memory_gb);
        if self.unified() {
            ceiling
        } else {
            self.gpu_vram_gb.map_or(ceiling, |v| v.min(ceiling))
        }
    }

    pub(crate) fn supports_mlx(&self) -> bool {
        self.os.eq_ignore_ascii_case("macos")
            && self.unified()
            && host_gpu_backend(self) == GpuBackend::Metal
    }

    pub(crate) fn supports_vllm(&self) -> bool {
        matches!(host_gpu_backend(self), GpuBackend::Cuda | GpuBackend::Rocm)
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
        gpu_vram_gb: opt_f64("gpu_vram_gb").filter(|v| v.is_finite() && *v > 0.0),
        cpu_cores: host_map
            .get("cpu_cores")
            .and_then(YamlValue::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0),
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
        gpu_vram_gb: None,
        cpu_cores: None,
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

/// Fill only missing inventory keys. A worker cannot set operator controls
/// (such as the host ceiling, profile or labels) through its fingerprint.
pub fn merge_hardware(host: &mut JsonValue, fingerprint: &JsonValue) {
    let Some(host) = host.as_object_mut() else {
        return;
    };
    for key in [
        "gpu",
        "gpu_backend",
        "gpu_vram_gb",
        "unified_memory",
        "cpu_cores",
    ] {
        let Some(value) = fingerprint.get(key) else {
            continue;
        };
        let valid = match key {
            "gpu_vram_gb" => value.as_f64().is_some_and(|n| n > 0.0),
            "cpu_cores" => value.as_u64().is_some_and(|n| n > 0),
            "unified_memory" => value.is_boolean(),
            _ => value.as_str().is_some_and(|s| !s.trim().is_empty()),
        };
        if valid && host.get(key).is_none_or(JsonValue::is_null) {
            host.insert(key.into(), value.clone());
        }
    }
}

/// Keep the existing default on large hosts without reserving an entire small machine.
pub fn starter_headroom_gb(ceiling_gb: f64) -> f64 {
    (ceiling_gb * 0.25).min(crate::fit::DEFAULT_HEADROOM_GB)
}

/// Probe static hardware once per process, including on headless workers.
pub(crate) fn local_hardware() -> &'static HostHardwareSpec {
    static LOCAL: std::sync::OnceLock<HostHardwareSpec> = std::sync::OnceLock::new();
    LOCAL.get_or_init(|| {
        let specs = SystemSpecs::detect();
        let backend = match specs.backend {
            GpuBackend::CpuArm => "cpu_arm".to_string(),
            GpuBackend::CpuX86 => "cpu_x86".to_string(),
            GpuBackend::Ascend => "ascend".to_string(),
            other => other.label().to_ascii_lowercase(),
        };
        HostHardwareSpec {
            name: "primary".into(),
            os: std::env::consts::OS.into(),
            chip: Some(specs.cpu_name),
            gpu: specs.gpu_name,
            gpu_vram_gb: specs
                .gpu_vram_gb
                .filter(|v| specs.has_gpu && !specs.unified_memory && *v > 0.0),
            gpu_backend: Some(backend),
            unified_memory: Some(specs.unified_memory),
            cpu_cores: Some(specs.total_cpu_cores),
            memory_gb: specs.total_ram_gb,
            ceiling_gb: None,
            memory_bandwidth_gbps: None,
            hardware_profile: None,
            backends: Vec::new(),
        }
    })
}

pub fn enrich_local_hardware(host: &mut JsonValue) {
    merge_hardware(host, &serde_json::json!(local_hardware()));
}

fn host_gpu_backend(host: &HostHardwareSpec) -> GpuBackend {
    if let Some(ref b) = host.gpu_backend {
        match b.to_lowercase().as_str() {
            "metal" => return GpuBackend::Metal,
            "cuda" => return GpuBackend::Cuda,
            "rocm" | "hip" => return GpuBackend::Rocm,
            "vulkan" => return GpuBackend::Vulkan,
            "sycl" => return GpuBackend::Sycl,
            "cpu_arm" => return GpuBackend::CpuArm,
            "cpu" | "cpu_x86" => return GpuBackend::CpuX86,
            "ascend" => return GpuBackend::Ascend,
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
    if os == "macos" && host.unified() {
        GpuBackend::Metal
    } else if hw.contains("nvidia")
        || hw.contains("rtx")
        || hw.contains("h100")
        || hw.contains("a100")
        || hw.contains("l40")
    {
        GpuBackend::Cuda
    } else if hw.contains("gfx1151")
        || hw.contains("8060s")
        || hw.contains("strix halo")
        || hw.contains("radeon")
    {
        GpuBackend::Vulkan
    } else if hw.contains("instinct")
        || host
            .gpu
            .as_deref()
            .is_some_and(|g| g.to_lowercase().contains("amd"))
    {
        GpuBackend::Rocm
    } else if host.gpu.is_some() || host.gpu_vram_gb.is_some() {
        GpuBackend::Vulkan
    } else if hw.contains("arm") || hw.contains("ampere") || hw.contains("apple") {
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
    let default_backend = host_gpu_backend(host);
    let has_gpu = !matches!(default_backend, GpuBackend::CpuArm | GpuBackend::CpuX86);
    let unified = has_gpu
        && host
            .unified_memory
            .unwrap_or(bw.unified_memory || host.unified());
    let vram = if unified {
        Some(ceiling)
    } else {
        host.gpu_vram_gb.filter(|_| has_gpu)
    };

    // llmfit-core's `analyze_with_config` picks MLX automatically when
    // `backend == GpuBackend::Metal && unified_memory`. When evaluating a
    // GGUF/llama.cpp engine (e.g. `llama_swap`, `ollama`, `supervised`) on
    // Apple Silicon, route through `GpuBackend::Vulkan` with the exact verified
    // `gpu_bandwidth_gbps_override` so llmfit uses `QUANT_HIERARCHY` instead of
    // `MLX_QUANT_HIERARCHY` while preserving the real bandwidth roofline.
    let engine_lower = engine.unwrap_or("").to_lowercase();
    let backend = match engine_lower.as_str() {
        _ if !has_gpu => default_backend,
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
        .or(host.chip.as_deref().filter(|_| unified))
        .filter(|_| has_gpu)
        .map(canonical_gpu_lookup_name);

    let gpus = if has_gpu {
        vec![GpuInfo {
            name: gpu_name.clone().unwrap_or_else(|| "Host GPU".to_string()),
            vram_gb: vram,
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
        available_ram_gb: host.ceiling_gb.unwrap_or(host.memory_gb),
        total_cpu_cores: host.cpu_cores.unwrap_or(1),
        cpu_name: host
            .chip
            .clone()
            .unwrap_or_else(|| format!("{} host", host.os)),
        has_gpu,
        gpu_vram_gb: vram,
        total_gpu_vram_gb: vram,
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

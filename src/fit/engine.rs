// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::CalcConfig;
use crate::fit::DEFAULT_MIN_MEASURED_SAMPLES;
use crate::fit::DEFAULT_PLACEMENT_CONTEXT;
use crate::fit::GpuBackend;
use crate::fit::InferenceRuntime;
use crate::fit::KvQuant;
use crate::fit::LlmModel;
use crate::fit::LoadedProfile;
use crate::fit::ModelFit;
use crate::fit::ModelFormat;
use crate::fit::catalog::alnum_norm;
use crate::fit::catalog::cached_model_catalog;
use crate::fit::catalog::gguf_summary_to_llm_model;
use crate::fit::catalog::inspect_gguf_file;
use crate::fit::catalog::resolve_model_in_catalog;
use crate::fit::catalog::strip_model_suffixes;
use crate::fit::core::FitRefusal;
use crate::fit::core::FitVerdict;
use crate::fit::hardware::HostBandwidth;
use crate::fit::hardware::HostHardwareSpec;
use crate::fit::hardware::build_system_specs;
use crate::fit::hardware::check_bandwidth_gate;
use crate::fit::hardware::host_gpu_backend;
use crate::fit::hardware::resolve_host_bandwidth_with_profiles;
use crate::fit::hardware_profile_catalog;
use serde::Deserialize;
use serde::Serialize;
use std::path::PathBuf;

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

pub(super) fn engine_is_viable_for_host_and_model(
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

pub(super) fn resolve_request_model(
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

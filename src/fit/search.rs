// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::placement::suggest_initial_tier;
use crate::fit::CalcConfig;
use crate::fit::DEFAULT_PLACEMENT_CONTEXT;
use crate::fit::KvQuant;
use crate::fit::LlmModel;
use crate::fit::LoadedProfile;
use crate::fit::ModelFit;
use crate::fit::catalog::cached_model_catalog;
use crate::fit::catalog::model_match_rank;
use crate::fit::core::FitVerdict;
use crate::fit::engine::EngineSelectionRequest;
use crate::fit::engine::TpsSource;
use crate::fit::engine::rank_engines_with_catalog;
use crate::fit::hardware::HostHardwareSpec;
use crate::fit::hardware::build_system_specs;
use crate::fit::hardware::check_bandwidth_gate;
use crate::fit::hardware::resolve_host_bandwidth_with_profiles;
use crate::fit::hardware_profile_catalog;
use crate::fit::placement::SuggestedTier;
use serde::Deserialize;
use serde::Serialize;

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

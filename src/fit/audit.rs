// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::CalcConfig;
use crate::fit::DEFAULT_MIN_MEASURED_SAMPLES;
use crate::fit::DEFAULT_PLACEMENT_CONTEXT;
use crate::fit::LlmModel;
use crate::fit::LoadedProfile;
use crate::fit::ModelFit;
use crate::fit::UseCase;
use crate::fit::catalog::alnum_norm;
use crate::fit::catalog::cached_model_catalog;
use crate::fit::catalog::resolve_model_in_catalog;
use crate::fit::catalog::strip_model_suffixes;
use crate::fit::core::FitVerdict;
use crate::fit::engine::engine_is_viable_for_host_and_model;
use crate::fit::hardware::HostBandwidth;
use crate::fit::hardware::HostHardwareSpec;
use crate::fit::hardware::build_system_specs;
use crate::fit::hardware::check_bandwidth_gate;
use crate::fit::hardware::resolve_host_bandwidth_with_profiles;
use crate::fit::hardware_profile_catalog;
use crate::fit::placement::SkippedHost;
use crate::fit::preflight::resolve_placement_target_hosts;
use crate::fit::priors::telemetry_tps_for_placement;
use crate::router::telemetry::PersistedStats;
use crate::schema::Site;
use serde::Deserialize;
use serde::Serialize;
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashMap;
use std::collections::HashSet;
use crate::fit::hardware::cluster_hosts_from_site;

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

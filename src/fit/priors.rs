// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::LlmModel;
use crate::fit::LoadedProfile;
use crate::fit::catalog::cached_model_catalog;
use crate::fit::catalog::resolve_model_in_catalog;
use crate::fit::core::FitVerdict;
use crate::fit::engine::EngineSelectionRequest;
use crate::fit::engine::rank_engines_with_catalog;
use crate::fit::hardware::HostBandwidth;
use crate::fit::hardware::HostHardwareSpec;
use crate::fit::hardware::check_bandwidth_gate;
use crate::fit::hardware::resolve_host_bandwidth_with_profiles;
use crate::fit::hardware_profile_catalog;
use crate::fit::preflight::resolve_placement_target_hosts;
use crate::router::telemetry::PersistedStats;
use crate::schema::Site;
use serde::Deserialize;
use serde::Serialize;
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashMap;
use std::path::PathBuf;
use crate::fit::hardware::cluster_hosts_from_site;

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

pub(super) fn telemetry_tps_for_placement(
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

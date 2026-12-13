// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::DEFAULT_HEADROOM_GB;
use crate::fit::DEFAULT_PLACEMENT_CONTEXT;
use crate::fit::LlmModel;
use crate::fit::LoadedProfile;
use crate::fit::SOLO_MODEL_FRACTION;
use crate::fit::catalog::cached_model_catalog;
use crate::fit::catalog::resolve_model_in_catalog;
use crate::fit::core::FitRefusal;
use crate::fit::core::FitVerdict;
use crate::fit::engine::EngineSelectionRequest;
use crate::fit::engine::TpsSource;
use crate::fit::engine::rank_engines_with_catalog;
use crate::fit::engine::resolve_request_model;
use crate::fit::hardware::HostHardwareSpec;
use crate::fit::hardware_profile_catalog;
use crate::model_families::classify_family;
use crate::model_families::family_defaults;
use crate::schema::Site;
use serde::Deserialize;
use serde::Serialize;
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashMap;
use crate::fit::hardware::cluster_hosts_from_site;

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

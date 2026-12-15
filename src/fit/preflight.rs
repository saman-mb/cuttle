// Split from the original `src/fit.rs` (issue #63); bodies moved verbatim.

use crate::fit::DEFAULT_HEADROOM_GB;
use crate::fit::DEFAULT_PLACEMENT_CONTEXT;
use crate::fit::KvQuant;
use crate::fit::LlmModel;
use crate::fit::catalog::cached_model_catalog;
use crate::fit::catalog::resolve_model_in_catalog;
use crate::fit::core::FitVerdict;
use crate::fit::hardware::HostHardwareSpec;
use crate::nodes::match_hosts;
use crate::schema::Site;
use serde::Deserialize;
use serde::Serialize;
use serde_yaml_ng::Value as YamlValue;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use crate::fit::hardware::cluster_hosts_from_site;
use crate::fit::hardware::host_spec_from_site;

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
    estimated_cache_gb(
        resolve_model_in_catalog(catalog, model_query),
        declared_weights_gb,
        ctx,
    )
}

fn estimated_cache_gb(model: Option<&LlmModel>, declared_weights_gb: f64, ctx: u32) -> f64 {
    if let Some(m) = model {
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

pub(super) fn resolve_placement_target_hosts(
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

/// Resolve at most once across all context and host candidates.
pub(crate) fn placement_catalog_model(name: &str, max_context: u64) -> Option<&'static LlmModel> {
    if max_context <= u64::from(DEFAULT_PLACEMENT_CONTEXT) {
        return None;
    }
    resolve_model_in_catalog(cached_model_catalog(), name)
}

/// The additional context budget used both before downloading and before applying.
pub(crate) fn placement_kv_delta_gb(model: Option<&LlmModel>, declared_gb: f64, ctx: u32) -> f64 {
    if ctx <= DEFAULT_PLACEMENT_CONTEXT {
        return 0.0;
    }
    let base = estimated_cache_gb(model, declared_gb, DEFAULT_PLACEMENT_CONTEXT);
    (estimated_cache_gb(model, declared_gb, ctx) - base).max(0.0)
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
    let model = placement_catalog_model(model_name, u64::from(ctx));
    let kv_gb = placement_kv_delta_gb(model, declared_memory_gb, ctx);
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

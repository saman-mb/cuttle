use anyhow::{anyhow, Result};
use async_trait::async_trait;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap,
};
use ratatui::Frame;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use tokio::sync::mpsc;

use crate::schema::{load_site, Site};
use crate::tui::state::{
    build_host_profiles, llmfit_data_dir, load_llmfit_hardware_profiles, HostProfile, ViewState,
};
use crate::tui::theme::{color_or_reset, ColorDepth, Token};

pub type FitVerdict = crate::fit::FitVerdict;

trait FitVerdictUiExt {
    fn label(self) -> &'static str;
    fn token(self) -> Token;
}

impl FitVerdictUiExt for FitVerdict {
    fn label(self) -> &'static str {
        self.as_str()
    }

    fn token(self) -> Token {
        match self {
            FitVerdict::Perfect => Token::Chroma,
            FitVerdict::Good => Token::Biolume,
            FitVerdict::Marginal => Token::Gold,
            FitVerdict::TooTight => Token::Magma,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuantOption {
    pub quant: String,
    pub format: String,
    pub filename: Option<String>,
    pub size_bytes: u64,
    pub download_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogModel {
    pub id: String,
    pub provider: String,
    pub params_label: String,
    pub params_b: f64,
    pub is_moe: bool,
    pub active_params_b: Option<f64>,
    pub context_length: u64,
    pub release_date: Option<String>,
    pub downloads: Option<u64>,
    pub min_vram_gb: Option<f64>,
    pub default_quant: String,
    pub default_format: String,
    pub quants: Vec<QuantOption>,
}

impl CatalogModel {
    pub fn from_hf_summary(s: &crate::model_get::HfModelSummary) -> Option<Self> {
        if !is_generative_catalog_entry(&s.id, s.pipeline_tag.as_deref(), &s.tags) {
            return None;
        }
        let mut params_b = s
            .parameters_raw
            .map(|r| (r as f64 / 1e8).round() / 10.0)
            .or_else(|| {
                s.parameter_count
                    .as_deref()
                    .and_then(parse_params_b_fallback)
            })
            .or_else(|| parse_params_b_fallback(&s.id))
            .unwrap_or(0.0);
        let active_params_b = s
            .active_parameters
            .map(|r| (r as f64 / 1e8).round() / 10.0)
            .filter(|&a| a > 0.0);
        let fmt_str = s.format.to_string();
        let mut quants: Vec<QuantOption> = s
            .quant_variants
            .iter()
            .map(|qv| QuantOption {
                quant: qv.quant.clone(),
                format: "gguf".to_string(),
                filename: qv.files.first().map(|f| f.path.clone()),
                size_bytes: qv.total_bytes,
                download_url: None,
            })
            .collect();

        let default_quant = if let Some(first) = quants.first() {
            first.quant.clone()
        } else {
            let id_lower = s.id.to_ascii_lowercase();
            let q = match s.format {
                crate::model_get::ModelFormat::Mlx => {
                    if id_lower.contains("8bit") {
                        "8bit".to_string()
                    } else {
                        "4bit".to_string()
                    }
                }
                crate::model_get::ModelFormat::Safetensors => "BF16".to_string(),
                _ => "Q4_K_M".to_string(),
            };
            let fname = s.files.first().map(|f| f.path.clone());
            quants.push(QuantOption {
                quant: q.clone(),
                format: fmt_str.clone(),
                filename: fname,
                size_bytes: s.total_bytes.unwrap_or(0),
                download_url: None,
            });
            q
        };

        let first_bytes = quants
            .first()
            .map(|q| q.size_bytes)
            .filter(|&b| b > 0)
            .or(s.total_bytes);
        let min_vram_gb = first_bytes
            .filter(|&b| b > 0)
            .map(|b| ((b as f64 / 1024_f64.powi(3)) * 1.15 * 10.0).round() / 10.0);
        if params_b <= 0.0 {
            if let Some(vram) = min_vram_gb {
                params_b = ((vram / 0.65) * 10.0).round() / 10.0;
            }
        }
        let params_label = s.parameter_count.clone().unwrap_or_else(|| {
            if params_b > 0.0 {
                format!("{params_b:.1}B")
            } else {
                "?".into()
            }
        });

        Some(Self {
            id: s.id.clone(),
            provider: s.author.clone().unwrap_or_else(|| {
                s.id.split('/').next().unwrap_or("hf").to_string()
            }),
            params_label,
            params_b,
            is_moe: s.is_moe,
            active_params_b,
            context_length: s.context_length.unwrap_or(32_768),
            release_date: s.release_date.clone(),
            downloads: (s.downloads > 0).then_some(s.downloads),
            min_vram_gb,
            default_quant,
            default_format: fmt_str,
            quants,
        })
    }

    pub fn to_hf_summary_for(&self, quant: &str, format: &str) -> crate::model_get::HfModelSummary {
        let fmt = crate::model_get::ModelFormat::from_str(format)
            .unwrap_or(crate::model_get::ModelFormat::Gguf);
        let params_raw = (self.params_b > 0.0).then_some((self.params_b * 1e9) as u64);
        let active_parameters = self.active_params_b.map(|a| (a * 1e9) as u64);
        let matching_quants: Vec<crate::model_get::GgufQuantVariant> = if fmt == crate::model_get::ModelFormat::Gguf {
            let mut vars: Vec<crate::model_get::GgufQuantVariant> = self
                .quants
                .iter()
                .filter(|q| q.format.eq_ignore_ascii_case("gguf"))
                .map(|q| {
                    let fname = q.filename.clone().unwrap_or_else(|| {
                        let tail = self.id.rsplit('/').next().unwrap_or(&self.id);
                        format!("{tail}-{}.gguf", q.quant)
                    });
                    crate::model_get::GgufQuantVariant {
                        quant: q.quant.clone(),
                        files: vec![crate::model_get::RepoFile {
                            path: fname,
                            size_bytes: q.size_bytes,
                            sha256: None,
                        }],
                        total_bytes: q.size_bytes,
                        is_split: false,
                    }
                })
                .collect();
            if vars.is_empty() {
                let tail = self.id.rsplit('/').next().unwrap_or(&self.id);
                let sz = self
                    .quants
                    .first()
                    .map(|q| q.size_bytes)
                    .unwrap_or(0);
                vars.push(crate::model_get::GgufQuantVariant {
                    quant: quant.to_string(),
                    files: vec![crate::model_get::RepoFile {
                        path: format!("{tail}-{quant}.gguf"),
                        size_bytes: sz,
                        sha256: None,
                    }],
                    total_bytes: sz,
                    is_split: false,
                });
            }
            vars
        } else {
            Vec::new()
        };

        let files: Vec<crate::model_get::RepoFile> = if fmt == crate::model_get::ModelFormat::Gguf {
            matching_quants
                .iter()
                .flat_map(|v| v.files.iter().cloned())
                .collect()
        } else {
            let matched = self
                .quants
                .iter()
                .find(|q| q.quant.eq_ignore_ascii_case(quant))
                .or_else(|| self.quants.first());
            matched
                .map(|q| {
                    vec![crate::model_get::RepoFile {
                        path: q
                            .filename
                            .clone()
                            .unwrap_or_else(|| "model.safetensors".to_string()),
                        size_bytes: q.size_bytes,
                        sha256: None,
                    }]
                })
                .unwrap_or_default()
        };
        let total_bytes = files
            .iter()
            .map(|f| f.size_bytes)
            .sum::<u64>()
            .checked_sub(0)
            .filter(|&b| b > 0)
            .or_else(|| {
                self.min_vram_gb
                    .map(|g| ((g / 1.15) * 1024_f64.powi(3)) as u64)
            });

        crate::model_get::HfModelSummary {
            id: self.id.clone(),
            author: Some(self.provider.clone()),
            downloads: self.downloads.unwrap_or(0),
            likes: 0,
            tags: vec![fmt.to_string()],
            library_name: (fmt == crate::model_get::ModelFormat::Mlx).then_some("mlx".to_string()),
            pipeline_tag: Some("text-generation".to_string()),
            format: fmt,
            parameter_count: Some(self.params_label.clone()),
            parameters_raw: params_raw,
            is_moe: self.is_moe,
            active_parameters,
            context_length: Some(self.context_length),
            quant_variants: matching_quants,
            total_bytes,
            files,
            release_date: self.release_date.clone(),
            from_cache: true,
        }
    }
}

fn parse_params_b_fallback(text: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if tok.starts_with('a') && tok.len() > 2 {
            continue;
        }
        if let Some(num_str) = tok.strip_suffix('b') {
            if let Ok(v) = num_str.parse::<f64>() {
                if v > 0.1 && v < 5000.0 {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub enum AutoPickDecision {
    Selected {
        quant: String,
        format: String,
        engine: String,
        estimated_tps: f64,
        source: String,
    },
    RefusedFallbackBandwidth {
        reason: String,
    },
    NoViableFit {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct BrowserCandidate {
    pub catalog: CatalogModel,
    pub fit_verdict: FitVerdict,
    pub memory_gb: f64,
    pub download_gb: f64,
    pub effective_quant: String,
    pub effective_format: String,
    pub effective_engine: Option<String>,
    pub estimated_tps: Option<f64>,
    pub tps_source: String,
    pub auto_pick: AutoPickDecision,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallPlan {
    pub model_alias: String,
    pub model_id: String,
    pub target_host: String,
    pub engine: String,
    pub quant: String,
    pub format: String,
    pub dest_path: Option<PathBuf>,
    pub download_bytes: u64,
    pub disk_free_bytes: Option<u64>,
    pub estimated_memory_gb: f64,
    pub context: u64,
    pub tiers: Vec<String>,
    pub missing_engine: bool,
    pub bandwidth_refused: bool,
    pub cluster_path: Option<PathBuf>,
    pub controller_port: u16,
    pub router_port: u16,
    pub gateway_key: Option<String>,
    pub hub_plan: crate::model_get::InstallPlan,
    pub hub_config: Option<crate::model_get::HubConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: f64,
    pub status: String,
    pub phase_step: usize, // 0=download, 1=place/apply, 2=verify
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowserOutcome {
    pub ok: bool,
    pub model_alias: String,
    pub target_host: String,
    pub engine: String,
    pub message: String,
    /// True when rendered `litellm.yaml` changed and the supervised LiteLLM
    /// child was not restarted (skipped — never stopped). Install is on disk;
    /// the proxy route is not live yet.
    pub litellm_pending: bool,
    /// True when LiteLLM was stopped and failed to come back; proxy may be down.
    pub litellm_restart_failed: bool,
    pub verified: bool,
    pub sample_reply: Option<String>,
    pub measured_tps: Option<f64>,
    pub backup_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserFocus {
    SearchInput,
    Overrides,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BrowserStage {
    Search,
    PlanConfirm(Box<InstallPlan>),
    Downloading {
        plan: Box<InstallPlan>,
        progress: DownloadProgress,
    },
    Done(BrowserOutcome),
}

#[derive(Debug, Clone)]
pub enum BrowserCommand {
    Search(String),
    ConfirmInstall(Box<InstallPlan>),
    Close,
}

pub trait FitScorer: Send + Sync {
    fn score_candidate(
        &self,
        model: &CatalogModel,
        host: &HostProfile,
        engine_override: Option<&str>,
        quant_override: Option<&str>,
    ) -> BrowserCandidate;
}

#[async_trait]
pub trait ModelCatalogProvider: Send + Sync {
    async fn search(&self, query: &str, client: &reqwest::Client) -> Result<Vec<CatalogModel>>;
}

pub fn compatible_engines_for_format(
    format: &str,
    model_id: &str,
    host: &HostProfile,
    engine_override: Option<&str>,
) -> Result<Vec<String>, String> {
    let fmt = crate::model_get::ModelFormat::from_str(format)
        .unwrap_or(crate::model_get::ModelFormat::Gguf);
    if let Some(ovr) = engine_override {
        let target = crate::model_get::TargetEngine::from_str(ovr).map_err(|e| e.to_string())?;
        crate::model_get::format_engine_compatible(fmt, target).map_err(|e| e.to_string())?;
        return Ok(vec![ovr.to_string()]);
    }

    let lower_id = model_id.to_ascii_lowercase();
    let mtp_hint = lower_id.contains("mtplx") || lower_id.contains("-mtp");
    let allowed: &[&str] = match fmt {
        crate::model_get::ModelFormat::Gguf => &["llama_cpp", "llama_swap", "lmstudio"],
        crate::model_get::ModelFormat::Mlx => {
            if mtp_hint {
                &["omlx", "mtplx", "lmstudio"]
            } else {
                &["omlx", "lmstudio"]
            }
        }
        crate::model_get::ModelFormat::Safetensors => &["omlx", "vllm"],
        crate::model_get::ModelFormat::Ollama => &["ollama"],
    };

    let mut configured: Vec<String> = allowed
        .iter()
        .filter(|&&cand| {
            host.backends
                .iter()
                .any(|b| b.name.eq_ignore_ascii_case(cand))
        })
        .map(|s| (*s).to_string())
        .collect();

    if configured.is_empty() {
        match fmt {
            crate::model_get::ModelFormat::Gguf => configured.push("llama_cpp".to_string()),
            crate::model_get::ModelFormat::Mlx if host.os.eq_ignore_ascii_case("macos") => {
                configured.push("omlx".to_string());
            }
            crate::model_get::ModelFormat::Safetensors => {
                if host.os.eq_ignore_ascii_case("macos") {
                    configured.push("omlx".to_string());
                } else {
                    configured.push("vllm".to_string());
                }
            }
            crate::model_get::ModelFormat::Ollama => configured.push("ollama".to_string()),
            _ => {}
        }
    }
    if configured.is_empty() {
        return Err(format!(
            "No '{}' engine available for format '{}' on host '{}'",
            allowed.join("/"),
            format,
            host.host
        ));
    }
    Ok(configured)
}

fn infer_format_for_quant(quant: &str, default_fmt: &str) -> String {
    let ql = quant.to_ascii_lowercase();
    if ql.contains("4bit") || ql.contains("8bit") || ql.contains("mlx") {
        "mlx".into()
    } else if ql.starts_with('q') || ql.starts_with("iq") || ql.contains("gguf") {
        "gguf".into()
    } else {
        default_fmt.into()
    }
}

fn fit_rank(v: FitVerdict) -> u8 {
    match v {
        FitVerdict::Perfect => 0,
        FitVerdict::Good => 1,
        FitVerdict::Marginal => 2,
        FitVerdict::TooTight => 3,
    }
}

pub struct DefaultLlmfitScorer;

impl DefaultLlmfitScorer {
    fn eval_option(
        model: &CatalogModel,
        host_spec: &crate::fit::HostHardwareSpec,
        opt: &QuantOption,
        available_engines: Vec<String>,
        engine_override: Option<&str>,
    ) -> Result<(crate::fit::EngineCandidate, crate::fit::EngineRanking), String> {
        let fit_quant = match opt.quant.to_ascii_lowercase().as_str() {
            "4bit" => "mlx-4bit".to_string(),
            "8bit" => "mlx-8bit".to_string(),
            _ => opt.quant.clone(),
        };
        let ctx = model
            .context_length
            .min(crate::fit::DEFAULT_PLACEMENT_CONTEXT as u64) as u32;
        let spec_override = crate::fit::ModelSpecOverride {
            name: model.id.clone(),
            params_b: model.params_b.max(0.5),
            is_moe: model.is_moe,
            active_params_b: model.active_params_b,
            quant: Some(fit_quant.clone()),
            context_length: Some(ctx),
            format: Some(opt.format.clone()),
        };
        let req = crate::fit::EngineSelectionRequest {
            model_query: model.id.clone(),
            explicit_model: Some(spec_override.to_llm_model()),
            gguf_path: None,
            model_override: None,
            available_engines,
            engine_override: engine_override.map(ToString::to_string),
            context: Some(ctx),
            quant_override: Some(fit_quant),
            measured_samples: Vec::new(),
            min_measured_samples: None,
        };
        let cat = crate::fit::hardware_profile_catalog();
        crate::fit::rank_engines_with_catalog(host_spec, &req, &[], &cat.profiles)
            .map(|r| (r.chosen.clone(), r))
            .map_err(|refusal| refusal.reason)
    }
}

impl FitScorer for DefaultLlmfitScorer {
    fn score_candidate(
        &self,
        model: &CatalogModel,
        host: &HostProfile,
        engine_override: Option<&str>,
        quant_override: Option<&str>,
    ) -> BrowserCandidate {
        let host_spec = host.to_fit_spec();
        let bw = crate::fit::resolve_host_bandwidth(&host_spec);
        let bw_gate = crate::fit::check_bandwidth_gate(&bw);
        let is_fallback_host = host.bandwidth_is_fallback || bw_gate.is_err();
        let host_budget_gb = host.ceiling_gb.unwrap_or(host.memory_gb);

        let fallback_reason = if let Err(refusal) = &bw_gate {
            let bw_tag = host
                .bandwidth_gbps
                .map(|g| format!(" ({g:.1} GB/s gate)"))
                .unwrap_or_default();
            format!("{}{bw_tag}", refusal.reason)
        } else {
            format!(
                "Refused auto-pick: host '{}' bandwidth {} is fallback (153.6 GB/s gate)",
                host.host,
                host.bandwidth_gbps
                    .map(|b| format!("{b:.1} GB/s"))
                    .unwrap_or_else(|| "unknown".into())
            )
        };

        let mut scoring_spec = host_spec.clone();
        if is_fallback_host {
            scoring_spec.memory_bandwidth_gbps = Some(host.bandwidth_gbps.unwrap_or(153.6));
        }

        let eval_quants: Vec<QuantOption> = if let Some(q_ovr) = quant_override {
            let opt = model
                .quants
                .iter()
                .find(|q| q.quant.eq_ignore_ascii_case(q_ovr))
                .cloned()
                .unwrap_or_else(|| QuantOption {
                    quant: q_ovr.to_string(),
                    format: infer_format_for_quant(q_ovr, &model.default_format),
                    filename: None,
                    size_bytes: 0,
                    download_url: None,
                });
            vec![opt]
        } else if !model.quants.is_empty() {
            let mut filtered: Vec<QuantOption> = if let Some(eng) = engine_override {
                model
                    .quants
                    .iter()
                    .filter(|q| {
                        compatible_engines_for_format(&q.format, &model.id, host, Some(eng))
                            .is_ok()
                    })
                    .cloned()
                    .collect()
            } else {
                model.quants.clone()
            };
            if filtered.is_empty() {
                filtered = model.quants.clone();
            }
            filtered
        } else {
            vec![QuantOption {
                quant: model.default_quant.clone(),
                format: model.default_format.clone(),
                filename: None,
                size_bytes: 0,
                download_url: None,
            }]
        };

        struct ScoredOption {
            opt: QuantOption,
            chosen: Option<crate::fit::EngineCandidate>,
            incompat_err: Option<String>,
        }

        let mut scored: Vec<ScoredOption> = Vec::new();
        for opt in &eval_quants {
            match compatible_engines_for_format(&opt.format, &model.id, host, engine_override) {
                Ok(engines) => {
                    match Self::eval_option(model, &scoring_spec, opt, engines, engine_override) {
                        Ok((chosen, _ranking)) => scored.push(ScoredOption {
                            opt: opt.clone(),
                            chosen: Some(chosen),
                            incompat_err: None,
                        }),
                        Err(e) => scored.push(ScoredOption {
                            opt: opt.clone(),
                            chosen: None,
                            incompat_err: Some(e),
                        }),
                    }
                }
                Err(e) => scored.push(ScoredOption {
                    opt: opt.clone(),
                    chosen: None,
                    incompat_err: Some(e),
                }),
            }
        }

        scored.sort_by(|a, b| {
            let a_rank = a
                .chosen
                .as_ref()
                .map(|c| fit_rank(c.fit_level))
                .unwrap_or(9);
            let b_rank = b
                .chosen
                .as_ref()
                .map(|c| fit_rank(c.fit_level))
                .unwrap_or(9);
            a_rank
                .cmp(&b_rank)
                .then_with(|| {
                    let b_tps = b.chosen.as_ref().and_then(|c| c.effective_tps).unwrap_or(0.0);
                    let a_tps = a.chosen.as_ref().and_then(|c| c.effective_tps).unwrap_or(0.0);
                    b_tps
                        .partial_cmp(&a_tps)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    let a_mem = a.chosen.as_ref().map(|c| c.memory_required_gb).unwrap_or(f64::MAX);
                    let b_mem = b.chosen.as_ref().map(|c| c.memory_required_gb).unwrap_or(f64::MAX);
                    a_mem.partial_cmp(&b_mem).unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        let best = scored.into_iter().next().unwrap_or_else(|| ScoredOption {
            opt: eval_quants[0].clone(),
            chosen: None,
            incompat_err: Some("No compatible engine/quant found".into()),
        });

        let (fit_verdict, memory_gb, cand_engine, cand_tps, cand_source, compat_err) = match best.chosen {
            Some(c) => {
                let src = match &c.source {
                    crate::fit::TpsSource::Measured { samples, .. } => {
                        format!("measured ({samples}x)")
                    }
                    crate::fit::TpsSource::LlmfitEstimate { .. } => "llmfit estimate".to_string(),
                    crate::fit::TpsSource::ManualOverride { .. } => "manual override".to_string(),
                };
                (
                    c.fit_level,
                    (c.memory_required_gb * 100.0).round() / 100.0,
                    Some(c.engine),
                    c.effective_tps,
                    src,
                    best.incompat_err,
                )
            }
            None => {
                let fallback_mem = model.min_vram_gb.unwrap_or_else(|| (model.params_b * 0.65).max(1.0));
                let fv = if fallback_mem > host_budget_gb {
                    FitVerdict::TooTight
                } else {
                    FitVerdict::Good
                };
                (
                    fv,
                    (fallback_mem * 100.0).round() / 100.0,
                    engine_override.map(ToString::to_string),
                    None,
                    "fit estimate".to_string(),
                    best.incompat_err,
                )
            }
        };

        let download_gb = if best.opt.size_bytes > 0 {
            ((best.opt.size_bytes as f64 / 1024_f64.powi(3)) * 100.0).round() / 100.0
        } else {
            (((memory_gb * 0.85) * 100.0).round() / 100.0).max(0.1)
        };

        if is_fallback_host && (engine_override.is_none() || quant_override.is_none()) {
            return BrowserCandidate {
                catalog: model.clone(),
                fit_verdict,
                memory_gb,
                download_gb,
                effective_quant: quant_override
                    .map(ToString::to_string)
                    .unwrap_or_else(|| best.opt.quant.clone()),
                effective_format: best.opt.format.clone(),
                effective_engine: engine_override.map(ToString::to_string),
                estimated_tps: None,
                tps_source: "refused (fallback BW)".to_string(),
                auto_pick: AutoPickDecision::RefusedFallbackBandwidth {
                    reason: fallback_reason,
                },
            };
        }

        let effective_engine = engine_override.map(ToString::to_string).or(cand_engine);
        let auto_pick = if let Some(err) = compat_err {
            AutoPickDecision::NoViableFit { reason: err }
        } else if fit_verdict == FitVerdict::TooTight {
            AutoPickDecision::NoViableFit {
                reason: format!(
                    "Needs {:.1} GB > host '{}' budget {:.1} GB",
                    memory_gb, host.host, host_budget_gb
                ),
            }
        } else if let Some(ref eng) = effective_engine {
            AutoPickDecision::Selected {
                quant: best.opt.quant.clone(),
                format: best.opt.format.clone(),
                engine: eng.clone(),
                estimated_tps: cand_tps.unwrap_or(0.0),
                source: if is_fallback_host {
                    "manual override (fallback BW)".to_string()
                } else {
                    cand_source.clone()
                },
            }
        } else {
            AutoPickDecision::NoViableFit {
                reason: format!("No viable engine configured on host '{}'", host.host),
            }
        };

        BrowserCandidate {
            catalog: model.clone(),
            fit_verdict,
            memory_gb,
            download_gb,
            effective_quant: best.opt.quant,
            effective_format: best.opt.format,
            effective_engine,
            estimated_tps: cand_tps,
            tps_source: if is_fallback_host {
                "manual override (fallback BW)".to_string()
            } else {
                cand_source
            },
            auto_pick,
        }
    }
}

pub struct HybridHfCatalogProvider;

#[async_trait]
impl ModelCatalogProvider for HybridHfCatalogProvider {
    async fn search(&self, query: &str, client: &reqwest::Client) -> Result<Vec<CatalogModel>> {
        let cfg = crate::model_get::HubConfig::default();
        let hub_client = crate::model_get::hub_http_client(&cfg).unwrap_or_else(|_| client.clone());
        let summaries = crate::model_get::search_models(&hub_client, &cfg, query, 40).await?;
        Ok(summaries
            .iter()
            .filter_map(CatalogModel::from_hf_summary)
            .collect())
    }
}

#[derive(Debug, Clone)]
pub struct BrowserState {
    pub query: String,
    pub focus: BrowserFocus,
    pub stage: BrowserStage,
    pub searching: bool,
    pub search_error: Option<String>,
    pub hosts: Vec<HostProfile>,
    pub host_idx: usize,
    pub engine_override_idx: usize, // 0 = auto
    pub quant_override_idx: usize,  // 0 = auto
    pub tier_checks: Vec<(String, bool)>,
    pub catalog: Vec<CatalogModel>,
    pub summaries_by_id: HashMap<String, crate::model_get::HfModelSummary>,
    pub candidates: Vec<BrowserCandidate>,
    pub candidate_selected: usize,
    pub cluster_path: Option<PathBuf>,
    pub controller_port: u16,
    pub router_port: u16,
    pub gateway_key: Option<String>,
    pub error_banner: Option<String>,
    pub disk_free_override: Option<u64>,
    pub hub_config: Option<crate::model_get::HubConfig>,
    /// Cached on-disk scan result (#76), set by `d`/`r`; rendered in the
    /// candidates pane while `Some`.
    pub disk_scan: Option<Vec<crate::model_get::DiskScanCandidate>>,
    /// Selected index into the cached `disk_scan` list.
    pub disk_scan_selected: usize,
    /// Number of disk scans executed; lets tests assert refresh behaviour.
    pub(crate) disk_scan_scans: u32,
    /// Test-only injection point: when set, `d`/`r` call this instead of
    /// scanning the real cache roots.
    pub(crate) disk_scan_hook: Option<DiskScanHook>,
}

/// Test-only scan injection for the on-disk model browser (#76). `Clone`
/// shares the same underlying closure so tests can observe call counts.
#[derive(Clone)]
pub(crate) struct DiskScanHook(
    std::rc::Rc<std::cell::RefCell<dyn FnMut() -> Vec<crate::model_get::DiskScanCandidate>>>,
);

impl std::fmt::Debug for DiskScanHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiskScanHook(<closure>)")
    }
}

pub const ENGINE_OPTIONS: &[&str] = &[
    "auto",
    "omlx",
    "llama_swap",
    "llama_cpp",
    "ollama",
    "lmstudio",
    "mtplx",
    "vllm",
];

impl BrowserState {
    pub fn open(
        cluster_path: Option<PathBuf>,
        view: &ViewState,
        controller_port: u16,
        router_port: u16,
        gateway_key: Option<String>,
    ) -> Self {
        let site = cluster_path.as_deref().and_then(|p| load_site(p).ok());
        let hw_profiles = load_llmfit_hardware_profiles(None);
        let hosts = build_host_profiles(site.as_ref(), view, &hw_profiles);
        let tier_checks = tier_checks_from_site(site.as_ref());

        let mut summaries_by_id = HashMap::new();
        let mut initial_catalog = Vec::new();
        let llmfit_cache = llmfit_data_dir().join("hf_models_cache.json");
        if llmfit_cache.exists() {
            if let Ok(list) = crate::model_get::load_llmfit_cache(&llmfit_cache) {
                for s in list.into_iter().take(40) {
                    if let Some(cm) = CatalogModel::from_hf_summary(&s) {
                        summaries_by_id.insert(s.id.clone(), s);
                        initial_catalog.push(cm);
                    }
                }
            }
        }

        let mut state = Self {
            query: String::new(),
            focus: BrowserFocus::SearchInput,
            stage: BrowserStage::Search,
            searching: false,
            search_error: None,
            hosts,
            host_idx: 0,
            engine_override_idx: 0,
            quant_override_idx: 0,
            tier_checks,
            catalog: initial_catalog,
            summaries_by_id,
            candidates: Vec::new(),
            candidate_selected: 0,
            cluster_path,
            controller_port,
            router_port,
            gateway_key,
            error_banner: None,
            disk_free_override: None,
            hub_config: None,
            disk_scan: None,
            disk_scan_selected: 0,
            disk_scan_scans: 0,
            disk_scan_hook: None,
        };
        state.recompute_candidates(&DefaultLlmfitScorer);
        state
    }

    pub fn with_hosts_and_catalog(
        hosts: Vec<HostProfile>,
        catalog: Vec<CatalogModel>,
        cluster_path: Option<PathBuf>,
    ) -> Self {
        let mut state = Self {
            query: String::new(),
            focus: BrowserFocus::SearchInput,
            stage: BrowserStage::Search,
            searching: false,
            search_error: None,
            hosts,
            host_idx: 0,
            engine_override_idx: 0,
            quant_override_idx: 0,
            tier_checks: vec![
                ("fast".into(), false),
                ("mid".into(), true),
                ("heavy".into(), false),
            ],
            catalog,
            summaries_by_id: HashMap::new(),
            candidates: Vec::new(),
            candidate_selected: 0,
            cluster_path,
            controller_port: 8099,
            router_port: 4000,
            gateway_key: None,
            error_banner: None,
            disk_free_override: None,
            hub_config: None,
            disk_scan: None,
            disk_scan_selected: 0,
            disk_scan_scans: 0,
            disk_scan_hook: None,
        };
        state.recompute_candidates(&DefaultLlmfitScorer);
        state
    }

    pub fn current_host(&self) -> HostProfile {
        self.hosts.get(self.host_idx).cloned().unwrap_or(HostProfile {
            host: "local".into(),
            os: std::env::consts::OS.into(),
            chip: None,
            memory_gb: 64.0,
            ceiling_gb: None,
            bandwidth_gbps: None,
            bandwidth_is_fallback: true,
            bandwidth_source: "unknown (fallback 153.6 GB/s)".into(),
            backends: Vec::new(),
        })
    }

    pub fn current_engine_override(&self) -> Option<&str> {
        ENGINE_OPTIONS
            .get(self.engine_override_idx)
            .copied()
            .filter(|&e| e != "auto")
    }

    pub fn available_quant_overrides(&self) -> Vec<String> {
        let mut opts = vec!["auto".to_string()];
        if let Some(cand) = self.candidates.get(self.candidate_selected) {
            for q in &cand.catalog.quants {
                if !opts.iter().any(|existing| existing.eq_ignore_ascii_case(&q.quant)) {
                    opts.push(q.quant.clone());
                }
            }
        }
        for std_q in ["Q4_K_M", "Q5_K_M", "Q8_0", "4bit", "8bit"] {
            if !opts.iter().any(|existing| existing.eq_ignore_ascii_case(std_q)) {
                opts.push(std_q.to_string());
            }
        }
        opts
    }

    pub fn current_quant_override(&self) -> Option<String> {
        let opts = self.available_quant_overrides();
        opts.get(self.quant_override_idx)
            .cloned()
            .filter(|q| q != "auto")
    }

    pub fn set_catalog(&mut self, catalog: Vec<CatalogModel>) {
        self.catalog = catalog;
        self.searching = false;
        self.recompute_candidates(&DefaultLlmfitScorer);
    }

    pub fn set_hf_catalog(&mut self, summaries: Vec<crate::model_get::HfModelSummary>) {
        let mut catalog = Vec::new();
        for s in summaries {
            let has_size = s.total_bytes.is_some_and(|b| b > 0)
                || s.quant_variants.iter().any(|v| v.total_bytes > 0);
            let has_params = s.parameters_raw.is_some() || s.parameter_count.is_some();
            if !has_size && !has_params {
                continue;
            }
            if let Some(cm) = CatalogModel::from_hf_summary(&s) {
                self.summaries_by_id.insert(s.id.clone(), s);
                catalog.push(cm);
            }
        }
        self.catalog = catalog;
        self.searching = false;
        self.recompute_candidates(&DefaultLlmfitScorer);
    }

    pub fn recompute_candidates(&mut self, scorer: &dyn FitScorer) {
        let selected_id = self
            .candidates
            .get(self.candidate_selected)
            .map(|c| c.catalog.id.clone());
        let host = self.current_host();
        let eng_ovr = self.current_engine_override().map(ToString::to_string);
        let q_ovr = self.current_quant_override();
        let q_lower = self.query.trim().to_lowercase();

        let mut scored: Vec<BrowserCandidate> = self
            .catalog
            .iter()
            .filter(|m| {
                if q_lower.is_empty() {
                    return true;
                }
                q_lower.split_whitespace().all(|tok| {
                    m.id.to_lowercase().contains(tok)
                        || m.provider.to_lowercase().contains(tok)
                        || m.params_label.to_lowercase().contains(tok)
                        || (tok == "moe" && m.is_moe)
                })
            })
            .map(|m| scorer.score_candidate(m, &host, eng_ovr.as_deref(), q_ovr.as_deref()))
            .collect();

        scored.sort_by(|a, b| {
            fit_rank(a.fit_verdict)
                .cmp(&fit_rank(b.fit_verdict))
                .then_with(|| {
                    b.estimated_tps
                        .unwrap_or(0.0)
                        .partial_cmp(&a.estimated_tps.unwrap_or(0.0))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.catalog.id.cmp(&b.catalog.id))
        });

        self.candidates = scored;
        if self.candidates.is_empty() {
            self.candidate_selected = 0;
        } else if let Some(prev_id) = selected_id {
            self.candidate_selected = self
                .candidates
                .iter()
                .position(|c| c.catalog.id == prev_id)
                .unwrap_or_else(|| self.candidate_selected.min(self.candidates.len() - 1));
        } else {
            self.candidate_selected = self.candidate_selected.min(self.candidates.len() - 1);
        }
    }

    pub fn cycle_host(&mut self, delta: isize) {
        if self.hosts.is_empty() {
            return;
        }
        self.host_idx = (self.host_idx as isize + delta).rem_euclid(self.hosts.len() as isize) as usize;
        self.error_banner = None;
        self.recompute_candidates(&DefaultLlmfitScorer);
    }

    pub fn cycle_engine_override(&mut self, delta: isize) {
        self.engine_override_idx = (self.engine_override_idx as isize + delta)
            .rem_euclid(ENGINE_OPTIONS.len() as isize) as usize;
        self.error_banner = None;
        self.recompute_candidates(&DefaultLlmfitScorer);
    }

    pub fn cycle_quant_override(&mut self, delta: isize) {
        let len = self.available_quant_overrides().len().max(1);
        self.quant_override_idx =
            (self.quant_override_idx as isize + delta).rem_euclid(len as isize) as usize;
        self.error_banner = None;
        self.recompute_candidates(&DefaultLlmfitScorer);
    }

    pub fn toggle_tier(&mut self, idx: usize) {
        if let Some((_, checked)) = self.tier_checks.get_mut(idx) {
            *checked = !*checked;
        }
    }

    pub fn build_plan_for_selected(&self) -> Result<InstallPlan, String> {
        let Some(cand) = self.candidates.get(self.candidate_selected) else {
            return Err("No candidate model selected".into());
        };
        let host = self.current_host();
        let has_manual_engine = self.current_engine_override().is_some();
        let has_manual_quant = self.current_quant_override().is_some();

        if host.bandwidth_is_fallback && (!has_manual_engine || !has_manual_quant) {
            return Err(format!(
                "Auto-pick refused for '{}' (fallback BW). Set manual Engine [e] and Quant [q] overrides, or switch Host [h].",
                host.host
            ));
        }

        let engine = cand
            .effective_engine
            .clone()
            .ok_or_else(|| format!("No engine selected or available for host '{}'", host.host))?;

        let target_engine =
            crate::model_get::TargetEngine::from_str(&engine).map_err(|e| e.to_string())?;
        let fmt = crate::model_get::ModelFormat::from_str(&cand.effective_format)
            .map_err(|e| e.to_string())?;
        crate::model_get::format_engine_compatible(fmt, target_engine)
            .map_err(|e| e.to_string())?;

        // Refuse before any download when the placement provably cannot apply.
        let budget_gb = host.ceiling_gb.unwrap_or(host.memory_gb);
        if cand.memory_gb > budget_gb {
            return Err(format!(
                "Estimated {:.2} GiB exceeds host '{}' ceiling {:.1} GiB; pick a smaller quant [q] or another host [h].",
                cand.memory_gb, host.host, budget_gb
            ));
        }

        let site = if let Some(ref cpath) = self.cluster_path {
            if cpath.exists() {
                let s = crate::schema::load_and_validate(cpath)
                    .map_err(|e| format!("cluster.yaml invalid: {e}"))?;
                if s.host_backend(&host.host, &engine).is_none() && engine != "llama_cpp" {
                    return Err(format!(
                        "Host '{}' has no '{}' backend in cluster.yaml; add the backend or pick another host [h]/engine [e].",
                        host.host, engine
                    ));
                }
                Some(s)
            } else {
                None
            }
        } else {
            None
        };

        let mut summary = self
            .summaries_by_id
            .get(&cand.catalog.id)
            .filter(|s| s.format == fmt)
            .cloned()
            .unwrap_or_else(|| cand.catalog.to_hf_summary_for(&cand.effective_quant, &cand.effective_format));

        // If a GGUF repo summary from live HF search lacks `quant_variants`, seed a placeholder
        // for plan preview (`execute_install_plan` fetches exact files from `/api/models/{repo}`).
        if summary.format == crate::model_get::ModelFormat::Gguf && summary.quant_variants.is_empty() {
            let fallback_bytes = (cand.download_gb * 1024_f64.powi(3)) as u64;
            let tail = summary.id.rsplit('/').next().unwrap_or(&summary.id);
            let fname = format!("{tail}-{}.gguf", cand.effective_quant);
            let rf = crate::model_get::RepoFile {
                path: fname,
                size_bytes: 0,
                sha256: None,
            };
            summary.quant_variants.push(crate::model_get::GgufQuantVariant {
                quant: cand.effective_quant.clone(),
                files: vec![rf.clone()],
                total_bytes: fallback_bytes,
                is_split: false,
            });
            summary.files.push(rf);
        }

        let cfg = self.hub_config.clone().unwrap_or_default();
        let tiers: Vec<String> = self
            .tier_checks
            .iter()
            .filter(|(_, c)| *c)
            .map(|(k, _)| k.clone())
            .collect();
        let mut resolved = crate::model_get::resolved_from_summary(
            &cand.catalog.id,
            &summary,
            Some(&cand.effective_quant),
        )
        .map_err(|e| e.to_string())?;

        // The catalog window is an upper bound. Let the planner fit it to the host.
        resolved.context = cand.catalog.context_length.clamp(4096, 131_072);
        let hub_plan = crate::model_get::build_install_plan(
            &cfg,
            &resolved,
            site.as_ref(),
            &crate::model_get::PlanOptions {
                target_host: Some(host.host.clone()),
                engine: Some(target_engine),
                model_name: None,
                context: None,
                tier: tiers.first().cloned(),
            },
        )
        .map_err(|e| e.to_string())?;

        if !hub_plan.target_host_is_local
            && site
                .as_ref()
                .is_some_and(|s| s.host_backend(&host.host, &engine).is_none())
        {
            return Err(format!(
                "Host '{}' is remote and has no '{}' backend in cluster.yaml; configure it first.",
                host.host, engine
            ));
        }

        if let Some(ref missing) = hub_plan.missing_engine {
            if !missing.auto_installable
                && site
                    .as_ref()
                    .is_none_or(|s| s.host_backend(&host.host, &engine).is_none())
            {
                return Err(missing.guidance.clone());
            }
        }

        let download_bytes = if hub_plan.download_bytes > 0 {
            hub_plan.download_bytes
        } else {
            (cand.download_gb * 1024_f64.powi(3)) as u64
        };
        let disk_free_bytes = self.disk_free_override.or(hub_plan.available_disk_bytes);

        Ok(InstallPlan {
            model_alias: hub_plan.model_name.clone(),
            model_id: hub_plan.model_id.clone(),
            target_host: hub_plan.target_host.clone(),
            engine: hub_plan.backend_key.clone(),
            quant: hub_plan
                .quant
                .clone()
                .unwrap_or_else(|| cand.effective_quant.clone()),
            format: hub_plan.format.to_string(),
            dest_path: Some(hub_plan.dest_path.clone()),
            download_bytes,
            disk_free_bytes,
            estimated_memory_gb: cand.memory_gb.max(hub_plan.estimated_memory_gb),
            context: hub_plan.context,
            tiers,
            missing_engine: hub_plan.missing_engine.is_some(),
            bandwidth_refused: host.bandwidth_is_fallback,
            cluster_path: self.cluster_path.clone(),
            controller_port: self.controller_port,
            router_port: self.router_port,
            gateway_key: self.gateway_key.clone(),
            hub_plan,
            hub_config: self.hub_config.clone(),
        })
    }

    pub fn resume_download(
        cluster_path: Option<PathBuf>,
        view: &ViewState,
        controller_port: u16,
        router_port: u16,
        gateway_key: Option<String>,
        plan: Box<InstallPlan>,
        progress: DownloadProgress,
    ) -> Self {
        let mut state = Self::open(
            cluster_path,
            view,
            controller_port,
            router_port,
            gateway_key,
        );
        state.searching = false;
        state.stage = BrowserStage::Downloading { plan, progress };
        state
    }

    pub fn update_progress(&mut self, progress: DownloadProgress) {
        if let BrowserStage::Downloading { plan, .. } = &self.stage {
            self.stage = BrowserStage::Downloading {
                plan: plan.clone(),
                progress,
            };
        }
    }

    pub fn finish_install(&mut self, outcome: BrowserOutcome) {
        self.stage = BrowserStage::Done(outcome);
    }

    /// Run the on-disk model scan (#76) and cache the result. Both `d` and
    /// `r` route here; the scan runs on keypress only, never per frame.
    fn rescan_disk(&mut self) {
        let scanned = if let Some(hook) = self.disk_scan_hook.as_ref() {
            Some((hook.0.borrow_mut())())
        } else {
            self.cluster_path
                .as_deref()
                .and_then(|p| load_site(p).ok())
                .map(|site| crate::model_get::scan_disk_models(&site))
        };
        match scanned {
            Some(cands) => {
                self.disk_scan = Some(cands);
                self.disk_scan_selected = 0;
                self.disk_scan_scans += 1;
                self.error_banner = None;
            }
            None => {
                self.error_banner =
                    Some("disk scan: no cluster site loaded; cannot judge candidates".into());
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<BrowserCommand> {
        let stage = self.stage.clone();
        match stage {
            BrowserStage::Done(_) => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => Some(BrowserCommand::Close),
                KeyCode::Char('b') => {
                    self.stage = BrowserStage::Search;
                    None
                }
                _ => None,
            },
            BrowserStage::Downloading { .. } => {
                if key.code == KeyCode::Esc {
                    return Some(BrowserCommand::Close);
                }
                None
            }
            BrowserStage::PlanConfirm(plan) => match key.code {
                KeyCode::Esc | KeyCode::Char('b') => {
                    self.stage = BrowserStage::Search;
                    self.error_banner = None;
                    None
                }
                KeyCode::Char('y') | KeyCode::Enter => {
                    if let Some(free) = plan.disk_free_bytes {
                        if plan.download_bytes > free {
                            self.error_banner = Some(format!(
                                "Insufficient disk space: need {:.1} GB, only {:.1} GB free",
                                plan.download_bytes as f64 / 1024_f64.powi(3),
                                free as f64 / 1024_f64.powi(3)
                            ));
                            return None;
                        }
                    }
                    self.error_banner = None;
                    self.stage = BrowserStage::Downloading {
                        plan: plan.clone(),
                        progress: DownloadProgress {
                            downloaded_bytes: 0,
                            total_bytes: plan.download_bytes,
                            bytes_per_sec: 0.0,
                            status: "Preparing download & engine check...".into(),
                            phase_step: 0,
                        },
                    };
                    Some(BrowserCommand::ConfirmInstall(plan))
                }
                _ => None,
            },
            BrowserStage::Search => {
                if key.code == KeyCode::Esc {
                    return Some(BrowserCommand::Close);
                }
                if key.code == KeyCode::Tab {
                    self.focus = match self.focus {
                        BrowserFocus::SearchInput => BrowserFocus::Overrides,
                        BrowserFocus::Overrides => BrowserFocus::SearchInput,
                    };
                    return None;
                }
                if key.code == KeyCode::Up || key.code == KeyCode::Down {
                    if let Some(cands) = self.disk_scan.as_ref() {
                        if !cands.is_empty() {
                            self.disk_scan_selected = if key.code == KeyCode::Up {
                                self.disk_scan_selected.saturating_sub(1)
                            } else {
                                (self.disk_scan_selected + 1).min(cands.len() - 1)
                            };
                        }
                        return None;
                    }
                }
                if key.code == KeyCode::Up {
                    self.candidate_selected = self.candidate_selected.saturating_sub(1);
                    self.quant_override_idx = 0;
                    return None;
                }
                if key.code == KeyCode::Down {
                    if !self.candidates.is_empty() {
                        self.candidate_selected =
                            (self.candidate_selected + 1).min(self.candidates.len() - 1);
                        self.quant_override_idx = 0;
                    }
                    return None;
                }
                if key.code == KeyCode::Enter {
                    if let Some(cands) = self.disk_scan.as_ref() {
                        // Skip candidates are never acceptable for add (#76).
                        // The existing install path requires an HF-backed
                        // InstallPlan (no local-path ModelSource exists), so
                        // an Add candidate emits a propose line into the
                        // status banner instead of committing.
                        if let Some(c) = cands.get(self.disk_scan_selected) {
                            if matches!(c.verdict, crate::model_get::ScanVerdict::Add { .. }) {
                                let ctx = c
                                    .context
                                    .map(|n| n.to_string())
                                    .unwrap_or_else(|| "?".to_string());
                                self.error_banner = Some(format!(
                                    "propose: add {} from {} (ctx {})",
                                    c.model_id,
                                    c.path.display(),
                                    ctx
                                ));
                            }
                        }
                        return None;
                    }
                    match self.build_plan_for_selected() {
                        Ok(plan) => {
                            self.error_banner = None;
                            self.stage = BrowserStage::PlanConfirm(Box::new(plan));
                        }
                        Err(err) => {
                            self.error_banner = Some(err);
                        }
                    }
                    return None;
                }

                // Global modifier shortcuts work regardless of focus
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    match key.code {
                        KeyCode::Char('h') => {
                            self.cycle_host(1);
                            return None;
                        }
                        KeyCode::Char('e') => {
                            self.cycle_engine_override(1);
                            return None;
                        }
                        KeyCode::Char('q') => {
                            self.cycle_quant_override(1);
                            return None;
                        }
                        KeyCode::Char('u') => {
                            self.query.clear();
                            self.recompute_candidates(&DefaultLlmfitScorer);
                            return Some(BrowserCommand::Search(self.query.clone()));
                        }
                        KeyCode::Char('r') => {
                            self.searching = true;
                            return Some(BrowserCommand::Search(self.query.clone()));
                        }
                        _ => {}
                    }
                }
                if key.modifiers.contains(KeyModifiers::ALT) {
                    match key.code {
                        KeyCode::Char('1') => {
                            self.toggle_tier(0);
                            return None;
                        }
                        KeyCode::Char('2') => {
                            self.toggle_tier(1);
                            return None;
                        }
                        KeyCode::Char('3') => {
                            self.toggle_tier(2);
                            return None;
                        }
                        _ => {}
                    }
                }

                match self.focus {
                    BrowserFocus::Overrides => match key.code {
                        KeyCode::Char('h') | KeyCode::Left => {
                            self.cycle_host(if key.code == KeyCode::Left { -1 } else { 1 });
                            None
                        }
                        KeyCode::Right => {
                            self.cycle_host(1);
                            None
                        }
                        KeyCode::Char('e') => {
                            self.cycle_engine_override(1);
                            None
                        }
                        KeyCode::Char('q') => {
                            self.cycle_quant_override(1);
                            None
                        }
                        KeyCode::Char('1') => {
                            self.toggle_tier(0);
                            None
                        }
                        KeyCode::Char('2') => {
                            self.toggle_tier(1);
                            None
                        }
                        KeyCode::Char('3') => {
                            self.toggle_tier(2);
                            None
                        }
                        KeyCode::Char('/') => {
                            self.focus = BrowserFocus::SearchInput;
                            None
                        }
                        KeyCode::Char('d') => {
                            self.rescan_disk();
                            None
                        }
                        KeyCode::Char('r') => {
                            self.rescan_disk();
                            None
                        }
                        _ => None,
                    },
                    BrowserFocus::SearchInput => match key.code {
                        KeyCode::Backspace => {
                            self.query.pop();
                            self.recompute_candidates(&DefaultLlmfitScorer);
                            self.searching = true;
                            Some(BrowserCommand::Search(self.query.clone()))
                        }
                        KeyCode::Char(c)
                            if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                        {
                            self.query.push(c);
                            self.recompute_candidates(&DefaultLlmfitScorer);
                            self.searching = true;
                            Some(BrowserCommand::Search(self.query.clone()))
                        }
                        _ => None,
                    },
                }
            }
        }
    }
}

fn tier_checks_from_site(site: Option<&Site>) -> Vec<(String, bool)> {
    let tiers_map = site
        .and_then(|s| s.routing_map())
        .and_then(|r| r.get(YamlValue::from("tiers")))
        .and_then(|t| t.as_mapping());
    let has_key = |k: &str| tiers_map.is_some_and(|m| m.contains_key(YamlValue::from(k)));
    let use_legacy =
        (has_key("trivial") || has_key("normal")) && !has_key("fast") && !has_key("mid");
    if use_legacy {
        vec![
            ("trivial".to_string(), false),
            ("normal".to_string(), true),
            ("heavy".to_string(), false),
        ]
    } else {
        vec![
            ("fast".to_string(), false),
            ("mid".to_string(), true),
            ("heavy".to_string(), false),
        ]
    }
}


/// Reject non-generative / embedding / vision-encoder / LoRA entries so the
/// browser focuses on runnable chat LLMs rather than tiny helper repos whose
/// parameters happen to fit in RAM.
pub fn is_generative_catalog_entry(
    id: &str,
    pipeline_tag: Option<&str>,
    tags: &[String],
) -> bool {
    const EXCLUDE: &[&str] = &[
        "embed",
        "bge-",
        "e5-",
        "gte-",
        "cross-encoder",
        "rerank",
        "whisper",
        "wav2vec",
        "speech",
        "-clip",
        "clip-",
        "vae",
        "diffusion",
        "stable-",
        "sdxl",
        "flux-",
        "-lora",
        "lora-",
        "-adapter",
        "adapter-",
        "bert",
        "t5",
        "gpt2",
        "vit-",
        "-vit",
        "vision-encoder",
    ];
    let idl = id.to_lowercase();
    if EXCLUDE.iter().any(|p| idl.contains(p)) {
        return false;
    }
    if tags.iter().any(|t| {
        let t = t.to_lowercase();
        t == "sentence-transformers" || t == "feature-extraction" || t == "sentence-similarity"
    }) {
        return false;
    }
    match pipeline_tag {
        Some(p) => matches!(
            p,
            "text-generation"
                | "image-text-to-text"
                | "any-to-any"
                | "text2text-generation"
                | "visual-question-answering"
        ),
        None => true,
    }
}

pub fn parse_llmfit_cache_json(text: &str, query: &str, limit: usize) -> Vec<CatalogModel> {
    let Ok(summaries) = crate::model_get::parse_llmfit_cache_str(text, "llmfit-cache") else {
        return Vec::new();
    };
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = Vec::new();
    for s in summaries {
        let has_size = s.total_bytes.is_some_and(|b| b > 0)
            || s.parameters_raw.is_some()
            || s.parameter_count.is_some();
        if !has_size {
            continue;
        }
        if !tokens.is_empty() {
            let hay = format!(
                "{} {} {}",
                s.id.to_ascii_lowercase(),
                s.author.as_deref().unwrap_or("").to_ascii_lowercase(),
                s.parameter_count.as_deref().unwrap_or("").to_ascii_lowercase()
            );
            let matches_all = tokens.iter().all(|t| hay.contains(t) || (t == "moe" && s.is_moe));
            if !matches_all {
                continue;
            }
        }
        if let Some(cm) = CatalogModel::from_hf_summary(&s) {
            out.push(cm);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

pub fn parse_hf_hub_response(json: &JsonValue) -> Vec<CatalogModel> {
    crate::model_get::parse_hf_model_list(json)
        .into_iter()
        .filter(|s| {
            s.total_bytes.is_some_and(|b| b > 0)
                || s.quant_variants.iter().any(|v| v.total_bytes > 0)
        })
        .filter_map(|s| CatalogModel::from_hf_summary(&s))
        .collect()
}

pub async fn execute_install_plan(
    plan: InstallPlan,
    client: &reqwest::Client,
    progress_tx: mpsc::UnboundedSender<DownloadProgress>,
) -> Result<BrowserOutcome> {
    let cfg = plan.hub_config.clone().unwrap_or_default();
    let hub_client = if plan.hub_config.is_some() {
        crate::model_get::hub_http_client(&cfg).unwrap_or_else(|_| client.clone())
    } else {
        client.clone()
    };
    let cluster_path = plan
        .cluster_path
        .clone()
        .ok_or_else(|| anyhow!("No cluster.yaml path available to save model placement"))?;
    let site = load_site(&cluster_path).ok();

    let mut inner = plan.hub_plan.clone();
    if !matches!(inner.source, crate::model_get::ModelSource::Ollama { .. })
        && (inner.files.is_empty() || inner.files.iter().any(|f| f.size_bytes == 0))
        && !cfg.offline
    {
        if let Ok(details) =
            crate::model_get::fetch_model_details(&hub_client, &cfg, &inner.model_id).await
        {
            if let Ok(resolved) = crate::model_get::resolved_from_summary(
                &inner.model_id,
                &details,
                inner.quant.as_deref(),
            ) {
                let opts = crate::model_get::PlanOptions {
                    target_host: Some(inner.target_host.clone()),
                    engine: Some(inner.engine),
                    model_name: Some(inner.model_name.clone()),
                    context: Some(inner.context),
                    tier: inner.tier.clone(),
                };
                if let Ok(rebuilt) =
                    crate::model_get::build_install_plan(&cfg, &resolved, site.as_ref(), &opts)
                {
                    inner = rebuilt;
                }
            }
        }
    }

    let _ = progress_tx.send(DownloadProgress {
        downloaded_bytes: 0,
        total_bytes: inner.download_bytes,
        bytes_per_sec: 0.0,
        status: format!("Checking engine {}...", inner.engine),
        phase_step: 0,
    });

    let engine_outcome = crate::model_get::ensure_engine_installed(
        &hub_client,
        &cfg,
        &inner,
        site.as_ref(),
    )
    .await?;
    let engine_binary = match &engine_outcome {
        crate::model_get::EngineEnsureOutcome::Installed { path, .. } => Some(path.clone()),
        crate::model_get::EngineEnsureOutcome::AlreadyPresent { path, .. } => path.clone(),
        crate::model_get::EngineEnsureOutcome::GuidanceRequired { info } => {
            return Err(anyhow!("{}", info.guidance));
        }
    };

    let (mg_tx, mut mg_rx) = mpsc::unbounded_channel::<crate::model_get::DownloadProgress>();
    let fwd_tx = progress_tx.clone();
    let fwd = tokio::spawn(async move {
        while let Some(p) = mg_rx.recv().await {
            let _ = fwd_tx.send(DownloadProgress {
                downloaded_bytes: p.downloaded_bytes,
                total_bytes: p.total_bytes,
                bytes_per_sec: p.bytes_per_sec,
                status: format!(
                    "{} ({}/{}) · {}",
                    p.file, p.file_index, p.total_files, p.status
                ),
                phase_step: 0,
            });
        }
    });

    let dl =
        crate::model_get::download_plan_weights(&hub_client, &cfg, &inner, Some(mg_tx)).await?;
    let _ = fwd.await;

    inner.estimated_memory_gb = dl.actual_memory_gb;
    inner.context = dl.actual_context;

    let _ = progress_tx.send(DownloadProgress {
        downloaded_bytes: dl.total_bytes,
        total_bytes: dl.total_bytes,
        bytes_per_sec: 0.0,
        status: "Auto-placing model & applying cluster.yaml...".into(),
        phase_step: 1,
    });

    let ctrl_url = (plan.controller_port > 0 && crate::daemon::port_in_use(plan.controller_port))
        .then(|| format!("http://127.0.0.1:{}", plan.controller_port));
    let rtr_url = (plan.router_port > 0 && crate::daemon::port_in_use(plan.router_port))
        .then(|| format!("http://127.0.0.1:{}", plan.router_port));

    let apply_opts = crate::model_get::ApplyOptions {
        // Render once, after every cluster.yaml write, so apply can see
        // whether litellm.yaml actually changed.
        render: false,
        rendered_dir: None,
        controller_url: ctrl_url.clone(),
        router_url: rtr_url.clone(),
        supervised_port: None,
        engine_binary,
        start_supervised_if_no_controller: false,
        load_wait_ms: 15_000,
    };

    let placement =
        crate::model_get::place_and_apply(&cfg, &inner, &dl, &cluster_path, &apply_opts).await?;

    for extra_tier in plan.tiers.iter().skip(1) {
        crate::cluster_edit::set_tier(&cluster_path, extra_tier, &inner.model_name, true)?;
    }
    let report = crate::apply::apply_rendered_cluster(&cluster_path).await?;

    let _ = progress_tx.send(DownloadProgress {
        downloaded_bytes: dl.total_bytes,
        total_bytes: dl.total_bytes,
        bytes_per_sec: 0.0,
        status: "Loading model & running completion verify...".into(),
        phase_step: 2,
    });

    let updated_site = crate::schema::load_and_validate(&cluster_path)?;
    let verify = match crate::model_get::load_and_verify(
        &hub_client,
        &inner,
        &placement,
        &updated_site,
        &apply_opts,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => crate::model_get::VerifyOutcome {
            loaded: false,
            completion_ok: false,
            endpoint: rtr_url.unwrap_or_default(),
            latency_ms: 0,
            response_preview: None,
            error: Some(e.to_string()),
        },
    };

    let litellm_restart_failed = report.litellm_restart_failed;
    let litellm_pending = report.litellm_changed
        && !report.litellm_restarted
        && !report.litellm_restart_failed;
    let reloaded = placement.controller_reloaded
        || placement.router_reloaded
        || report.controller_reloaded
        || report.router_reloaded
        || report.litellm_restarted;
    let message = if litellm_restart_failed {
        format!(
            "Placed {} but LiteLLM restart failed — proxy may be down; run `cuttle apply`",
            inner.model_name
        )
    } else if litellm_pending {
        format!(
            "Placed {} but LiteLLM was not restarted — run `cuttle apply`",
            inner.model_name
        )
    } else if verify.completion_ok {
        format!("Placed, loaded, and verified {}", inner.model_name)
    } else if reloaded {
        format!(
            "Placed & applied {} (verification skipped/offline)",
            inner.model_name
        )
    } else {
        format!("Downloaded & placed {} in cluster.yaml", inner.model_name)
    };

    Ok(BrowserOutcome {
        ok: true,
        model_alias: inner.model_name,
        target_host: inner.target_host,
        engine: inner.backend_key,
        message,
        litellm_pending,
        litellm_restart_failed,
        verified: verify.completion_ok,
        sample_reply: verify.response_preview,
        measured_tps: None,
        backup_path: placement.change.backup,
    })
}

pub fn render_browser_modal(state: &BrowserState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let w = area.width.saturating_sub(4).clamp(44.min(area.width), 116);
    let h = area.height.saturating_sub(2).clamp(18.min(area.height), 36);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let title = match &state.stage {
        BrowserStage::Search => " Hugging Face Model Browser · llmfit Auto-Pick ",
        BrowserStage::PlanConfirm(_) => " Install Plan Confirmation ",
        BrowserStage::Downloading { .. } => " Downloading & Placing Model ",
        BrowserStage::Done(_) => " Model Install Result ",
    };
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Biolume, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            title,
            Style::default()
                .fg(color_or_reset(Token::Biolume, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    if inner.height < 6 || inner.width < 20 {
        return;
    }

    match &state.stage {
        BrowserStage::Search => render_search_stage(state, frame, inner, depth),
        BrowserStage::PlanConfirm(plan) => render_plan_stage(state, plan, frame, inner, depth),
        BrowserStage::Downloading { plan, progress } => {
            render_progress_stage(plan, progress, frame, inner, depth)
        }
        BrowserStage::Done(outcome) => render_done_stage(outcome, frame, inner, depth),
    }
}

fn render_search_stage(state: &BrowserState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let err_msg = state.error_banner.as_ref().or(state.search_error.as_ref());
    let err_rows: u16 = if let Some(msg) = err_msg {
        let usable = area.width.saturating_sub(4).max(16) as usize;
        let chars = format!(" ✕ {msg}").chars().count();
        chars.div_ceil(usable).clamp(1, 3) as u16
    } else {
        0
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),        // Search bar + target host/bandwidth banner
            Constraint::Length(2),        // Override controls + tier checkboxes
            Constraint::Min(5),           // Candidates + detail
            Constraint::Length(err_rows), // Wrapped error / refusal banner
            Constraint::Length(1),        // Help footer
        ])
        .split(area);

    let host = state.current_host();
    let max_badge = area.width.saturating_sub(14).max(24) as usize;
    let bw_badge = if host.bandwidth_is_fallback {
        let bw_hint = host
            .bandwidth_gbps
            .map(|b| format!("{b:.1} GB/s"))
            .unwrap_or_else(|| truncate_str(&host.bandwidth_source, max_badge.saturating_sub(24)));
        let badge_txt = truncate_str(&format!(" ! REFUSED AUTO-PICK ({bw_hint}) "), max_badge);
        Span::styled(
            badge_txt,
            Style::default()
                .fg(color_or_reset(Token::Ink, depth))
                .bg(color_or_reset(Token::Magma, depth))
                .add_modifier(Modifier::BOLD),
        )
    } else {
        let badge_txt = truncate_str(
            &format!(
                " ✓ {} {:.0} GB/s ({}) ",
                host.host,
                host.bandwidth_gbps.unwrap_or(0.0),
                host.bandwidth_source
            ),
            max_badge,
        );
        Span::styled(
            badge_txt,
            Style::default()
                .fg(color_or_reset(Token::Chroma, depth))
                .add_modifier(Modifier::BOLD),
        )
    };
    let search_cursor = if state.focus == BrowserFocus::SearchInput {
        "_"
    } else {
        ""
    };
    let spin = if state.searching { " ◐" } else { "" };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(" Search HF: ", Style::default().fg(color_or_reset(Token::Muted, depth))),
                Span::styled(
                    format!("{}{}{}", state.query, search_cursor, spin),
                    Style::default()
                        .fg(color_or_reset(Token::Text, depth))
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Target:    ", Style::default().fg(color_or_reset(Token::Muted, depth))),
                bw_badge,
            ]),
        ]),
        chunks[0],
    );

    // Overrides bar
    let ovr_active = state.focus == BrowserFocus::Overrides;
    let ovr_tok = if ovr_active { Token::Biolume } else { Token::Muted };
    let eng_lbl = state.current_engine_override().unwrap_or("auto");
    let q_lbl = state.current_quant_override().unwrap_or_else(|| "auto".into());
    let mut ovr_spans = vec![
        Span::styled(
            format!(" [h] Host:{}  [e] Eng:{}  [q] Quant:{}   Tiers:", host.host, eng_lbl, q_lbl),
            Style::default().fg(color_or_reset(ovr_tok, depth)),
        ),
    ];
    for (idx, (tname, checked)) in state.tier_checks.iter().enumerate() {
        let mark = if *checked { "x" } else { " " };
        ovr_spans.push(Span::styled(
            format!(" [{}]{}:[{}]", idx + 1, tname, mark),
            Style::default().fg(color_or_reset(
                if *checked { Token::Chroma } else { Token::Muted },
                depth,
            )),
        ));
    }
    let focus_hint = if ovr_active {
        " (Overrides active · [/] or Tab to search · [d] disk scan · [r] rescan)"
    } else {
        " (Tab for overrides · Ctrl+H/E/Q)"
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(ovr_spans),
            Line::from(Span::styled(
                focus_hint,
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )),
        ]),
        chunks[1],
    );

    // Split candidates list and right detail inspector
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
        .split(chunks[2]);

    let cand_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::BorderDim, depth)))
        .title(if state.disk_scan.is_some() {
            format!(
                " Disk scan ({}) ",
                state.disk_scan.as_ref().map(|v| v.len()).unwrap_or(0)
            )
        } else {
            format!(" Candidates ({}) ", state.candidates.len())
        });
    let cand_inner = cand_block.inner(body[0]);
    frame.render_widget(cand_block, body[0]);

    if let Some(cands) = state.disk_scan.as_ref() {
        let items: Vec<ListItem> = disk_scan_lines(cands)
            .into_iter()
            .zip(cands.iter())
            .map(|(line, c)| {
                let (prefix, tok) = match &c.verdict {
                    crate::model_get::ScanVerdict::Add { .. } => ("add  ", Token::Chroma),
                    crate::model_get::ScanVerdict::Skip { .. } => ("skip", Token::Muted),
                };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        prefix,
                        Style::default()
                            .fg(color_or_reset(tok, depth))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        line.trim_start().to_string(),
                        Style::default().fg(color_or_reset(Token::Text, depth)),
                    ),
                ]))
            })
            .collect();
        let mut lstate = ListState::default();
        lstate.select(Some(state.disk_scan_selected.min(cands.len().saturating_sub(1))));
        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("›");
        frame.render_stateful_widget(list, cand_inner, &mut lstate);
    } else if state.candidates.is_empty() {
        let msg = if state.searching {
            "  Searching Hugging Face and the local llmfit cache…"
        } else if state.search_error.is_some() {
            "  Search failed. See the error below; retry with [Enter] or check the network."
        } else {
            "  No matching models found. Try a broader query (e.g. qwen, llama, moe)."
        };
        frame.render_widget(
            Paragraph::new(msg)
                .style(Style::default().fg(color_or_reset(Token::Muted, depth)))
                .wrap(Wrap { trim: false }),
            cand_inner,
        );
    } else {
        let compact_cand = cand_inner.width < 58;
        let items: Vec<ListItem> = state
            .candidates
            .iter()
            .map(|c| {
                let id_w = if compact_cand {
                    15
                } else if c.catalog.is_moe {
                    19
                } else {
                    22
                };
                let mut spans = vec![
                    Span::styled(
                        format!("{:<8} ", c.fit_verdict.label()),
                        Style::default()
                            .fg(color_or_reset(c.fit_verdict.token(), depth))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{:<width$} ", truncate_str(&c.catalog.id, id_w), width = id_w),
                        Style::default().fg(color_or_reset(Token::Text, depth)),
                    ),
                ];
                if !compact_cand {
                    spans.push(Span::styled(
                        format!("{:>5} ", c.catalog.params_label),
                        Style::default().fg(color_or_reset(Token::Muted, depth)),
                    ));
                }
                if c.catalog.is_moe {
                    spans.push(Span::styled(
                        "MoE ",
                        Style::default()
                            .fg(color_or_reset(Token::Violet, depth))
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(
                    format!("{:>5.1}G ", c.memory_gb),
                    Style::default().fg(color_or_reset(Token::Text, depth)),
                ));
                match &c.auto_pick {
                    AutoPickDecision::Selected {
                        quant,
                        format,
                        engine,
                        estimated_tps,
                        ..
                    } => {
                        let summary = if compact_cand {
                            format!("{estimated_tps:.0}t/s {engine}")
                        } else {
                            format!("{estimated_tps:>5.1}t/s {quant} {format}·{engine}")
                        };
                        spans.push(Span::styled(
                            summary,
                            Style::default().fg(color_or_reset(Token::Chroma, depth)),
                        ));
                    }
                    AutoPickDecision::RefusedFallbackBandwidth { .. } => {
                        spans.push(Span::styled(
                            if compact_cand { "REFUSED" } else { "REFUSED(fallback BW)" },
                            Style::default()
                                .fg(color_or_reset(Token::Magma, depth))
                                .add_modifier(Modifier::BOLD),
                        ));
                    }
                    AutoPickDecision::NoViableFit { .. } => {
                        spans.push(Span::styled(
                            "NO FIT",
                            Style::default().fg(color_or_reset(Token::Magma, depth)),
                        ));
                    }
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let mut lstate = ListState::default();
        lstate.select(Some(
            state
                .candidate_selected
                .min(state.candidates.len().saturating_sub(1)),
        ));
        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("›");
        frame.render_stateful_widget(list, cand_inner, &mut lstate);
    }

    // Detail pane
    let det_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::BorderDim, depth)))
        .title(" Auto-Pick & Fit ");
    let det_inner = det_block.inner(body[1]);
    frame.render_widget(det_block, body[1]);

    if let Some(c) = state.candidates.get(state.candidate_selected) {
        let mut dlines = vec![
            Line::from(Span::styled(
                c.catalog.id.clone(),
                Style::default()
                    .fg(color_or_reset(Token::Text, depth))
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(vec![
                Span::styled("Fit: ", Style::default().fg(color_or_reset(Token::Muted, depth))),
                Span::styled(
                    c.fit_verdict.label(),
                    Style::default()
                        .fg(color_or_reset(c.fit_verdict.token(), depth))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("  Mem: {:.1} GB  DL: {:.1} GB", c.memory_gb, c.download_gb)),
            ]),
            Line::from(format!(
                "Params: {} {}  Ctx: {}k",
                c.catalog.params_label,
                if c.catalog.is_moe {
                    c.catalog
                        .active_params_b
                        .map(|a| format!("[MoE {a:.1}B act]"))
                        .unwrap_or_else(|| "[MoE]".into())
                } else {
                    "[Dense]".into()
                },
                c.catalog.context_length / 1024
            )),
        ];
        match &c.auto_pick {
            AutoPickDecision::Selected {
                quant,
                format,
                engine,
                estimated_tps,
                source,
            } => {
                dlines.push(Line::from(Span::styled(
                    format!("Auto-pick: {quant} ({format}) -> {engine}"),
                    Style::default()
                        .fg(color_or_reset(Token::Chroma, depth))
                        .add_modifier(Modifier::BOLD),
                )));
                dlines.push(Line::from(Span::styled(
                    format!("Est speed: {estimated_tps:.1} tok/s ({source})"),
                    Style::default().fg(color_or_reset(Token::Biolume, depth)),
                )));
            }
            AutoPickDecision::RefusedFallbackBandwidth { reason } => {
                dlines.push(Line::from(Span::styled(
                    "! Auto-pick REFUSED",
                    Style::default()
                        .fg(color_or_reset(Token::Magma, depth))
                        .add_modifier(Modifier::BOLD),
                )));
                dlines.push(Line::from(Span::styled(
                    reason.clone(),
                    Style::default().fg(color_or_reset(Token::Gold, depth)),
                )));
                dlines.push(Line::from(Span::styled(
                    "Override Engine [e] + Quant [q] manually or switch Host [h].",
                    Style::default().fg(color_or_reset(Token::Muted, depth)),
                )));
                if let Some(eng) = &c.effective_engine {
                    dlines.push(Line::from(Span::styled(
                        format!("Manual override: {} ({}) -> {}", c.effective_quant, c.effective_format, eng),
                        Style::default().fg(color_or_reset(Token::Biolume, depth)),
                    )));
                }
            }
            AutoPickDecision::NoViableFit { reason } => {
                dlines.push(Line::from(Span::styled(
                    format!("✕ {reason}"),
                    Style::default().fg(color_or_reset(Token::Magma, depth)),
                )));
            }
        }
        frame.render_widget(Paragraph::new(dlines).wrap(Wrap { trim: false }), det_inner);
    }

    if let Some(err) = err_msg {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" ✕ {err}"),
                Style::default()
                    .fg(color_or_reset(Token::Magma, depth))
                    .add_modifier(Modifier::BOLD),
            )))
            .wrap(Wrap { trim: false }),
            chunks[3],
        );
    }
    let help_line = if area.width >= 90 {
        " [↑/↓] Select  [Tab] Toggle Search/Overrides  [Enter] Plan & Confirm  [Esc] Close"
    } else {
        " [↑/↓] Pick  [Tab] Overrides  [Enter] Plan  [Esc] Close"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            help_line,
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        ))),
        chunks[4],
    );
}

/// One display line per on-disk scan candidate (#76). Shared by the browser
/// list and tests so the rendered text matches `render_disk_scan`'s format.
fn disk_scan_lines(cands: &[crate::model_get::DiskScanCandidate]) -> Vec<String> {
    cands
        .iter()
        .map(|c| match &c.verdict {
            crate::model_get::ScanVerdict::Add { .. } => {
                let ctx = c
                    .context
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "none".to_string());
                format!("add  {}  ({:?}, ctx {ctx})", c.model_id, c.family)
            }
            crate::model_get::ScanVerdict::Skip { reason } => {
                format!("skip {}  ({reason})", c.model_id)
            }
        })
        .collect()
}

fn render_plan_stage(
    state: &BrowserState,
    plan: &InstallPlan,
    frame: &mut Frame,
    area: Rect,
    depth: ColorDepth,
) {
    let dl_gb = plan.download_bytes as f64 / 1024_f64.powi(3);
    let disk_line = match plan.disk_free_bytes {
        Some(free) => {
            let free_gb = free as f64 / 1024_f64.powi(3);
            let ok = free >= plan.download_bytes;
            (
                format!("{free_gb:.1} GB free (need {dl_gb:.2} GB)"),
                if ok { Token::Chroma } else { Token::Magma },
            )
        }
        None => (format!("unknown (need {dl_gb:.2} GB)"), Token::Gold),
    };
    let tiers_str = if plan.tiers.is_empty() {
        "-".to_string()
    } else {
        plan.tiers.join(", ")
    };

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  Model ID:      ", Style::default().fg(color_or_reset(Token::Muted, depth))),
            Span::styled(plan.model_id.clone(), Style::default().fg(color_or_reset(Token::Text, depth)).add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            Span::styled("  Alias:         ", Style::default().fg(color_or_reset(Token::Muted, depth))),
            Span::styled(plan.model_alias.clone(), Style::default().fg(color_or_reset(Token::Biolume, depth))),
        ]),
        Line::from(vec![
            Span::styled("  Target Host:   ", Style::default().fg(color_or_reset(Token::Muted, depth))),
            Span::styled(plan.target_host.clone(), Style::default().fg(color_or_reset(Token::Text, depth))),
        ]),
        Line::from(vec![
            Span::styled("  Engine/Quant:  ", Style::default().fg(color_or_reset(Token::Muted, depth))),
            Span::styled(
                format!("{} · {} ({})", plan.engine, plan.quant, plan.format),
                Style::default().fg(color_or_reset(Token::Chroma, depth)),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Download Size: ", Style::default().fg(color_or_reset(Token::Muted, depth))),
            Span::styled(
                format!("{dl_gb:.2} GB  (runtime memory_gb: {:.1} GB · ctx {})", plan.estimated_memory_gb, plan.context),
                Style::default().fg(color_or_reset(Token::Text, depth)),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Disk Space:    ", Style::default().fg(color_or_reset(Token::Muted, depth))),
            Span::styled(disk_line.0, Style::default().fg(color_or_reset(disk_line.1, depth))),
        ]),
        Line::from(vec![
            Span::styled("  Tiers:         ", Style::default().fg(color_or_reset(Token::Muted, depth))),
            Span::styled(tiers_str, Style::default().fg(color_or_reset(Token::Text, depth))),
        ]),
    ];
    if plan.missing_engine {
        lines.push(Line::from(Span::styled(
            format!("  Engine Setup:  {} missing locally — will install safely without clobbering", plan.engine),
            Style::default().fg(color_or_reset(Token::Gold, depth)),
        )));
    }
    if let Some(err) = &state.error_banner {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("  ✕ {err}"),
            Style::default().fg(color_or_reset(Token::Magma, depth)).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        if area.width >= 82 {
            "  [y / Enter] Confirm Download -> Auto-Place & Apply -> Verify    [Esc / b] Back"
        } else {
            "  [y/Enter] Confirm & Install    [Esc/b] Back"
        },
        Style::default().fg(color_or_reset(Token::Biolume, depth)),
    )));

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

fn render_progress_stage(
    plan: &InstallPlan,
    progress: &DownloadProgress,
    frame: &mut Frame,
    area: Rect,
    depth: ColorDepth,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Length(3),
            Constraint::Min(3),
        ])
        .split(area);

    let step_glyph = |idx: usize| -> &'static str {
        if progress.phase_step > idx {
            "✓"
        } else if progress.phase_step == idx {
            "◐"
        } else {
            "○"
        }
    };

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("  Installing {} -> {}/{}", plan.model_id, plan.target_host, plan.engine),
                Style::default()
                    .fg(color_or_reset(Token::Text, depth))
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!(
                    "  {} Download   {} Auto-Place & Apply   {} Load & Verify",
                    step_glyph(0),
                    step_glyph(1),
                    step_glyph(2)
                ),
                Style::default().fg(color_or_reset(Token::Biolume, depth)),
            )),
        ]),
        chunks[0],
    );

    let ratio = if progress.total_bytes > 0 {
        (progress.downloaded_bytes as f64 / progress.total_bytes as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dl_gb = progress.downloaded_bytes as f64 / 1024_f64.powi(3);
    let tot_gb = progress.total_bytes as f64 / 1024_f64.powi(3);
    let mbps = progress.bytes_per_sec / (1024.0 * 1024.0);
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(" Transfer Progress "))
        .gauge_style(
            Style::default()
                .fg(color_or_reset(Token::Chroma, depth))
                .bg(color_or_reset(Token::Ink, depth)),
        )
        .ratio(ratio)
        .label(format!("{:.1}% · {dl_gb:.2}/{tot_gb:.2} GB · {mbps:.1} MB/s", ratio * 100.0));
    frame.render_widget(gauge, chunks[1]);

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("  Status: {}", progress.status),
                Style::default().fg(color_or_reset(Token::Gold, depth)),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "  [Esc] Hide and continue in background (reopen with f / H)",
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )),
        ]),
        chunks[2],
    );
}

fn render_done_stage(
    outcome: &BrowserOutcome,
    frame: &mut Frame,
    area: Rect,
    depth: ColorDepth,
) {
    let tok = if !outcome.ok || outcome.litellm_restart_failed {
        Token::Magma
    } else if outcome.litellm_pending {
        Token::Gold
    } else {
        Token::Chroma
    };
    let glyph = if !outcome.ok || outcome.litellm_restart_failed {
        "✕"
    } else if outcome.litellm_pending {
        "!"
    } else {
        "✓"
    };
    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  {glyph} {}", outcome.message),
            Style::default()
                .fg(color_or_reset(tok, depth))
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(format!(
            "  Placement: {}/{} ({})",
            outcome.target_host, outcome.engine, outcome.model_alias
        )),
        Line::from(format!(
            "  Verification: {}",
            if outcome.verified {
                "completion check passed"
            } else {
                "placement saved (live inference check offline/skipped)"
            }
        )),
    ];
    if let Some(tps) = outcome.measured_tps {
        lines.push(Line::from(format!("  Measured tok/s: {tps:.1} t/s")));
    }
    if let Some(ref reply) = outcome.sample_reply {
        lines.push(Line::from(format!("  Reply sample:   {reply}")));
    }
    if let Some(ref bak) = outcome.backup_path {
        lines.push(Line::from(format!("  Backup:         {}", bak.display())));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  [Enter / Esc] Close   [b] Back to browser",
        Style::default().fg(color_or_reset(Token::Muted, depth)),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let head: String = s.chars().take(max_chars - 1).collect();
        format!("{head}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_get::{DiskScanCandidate, ScanVerdict};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn candidate(id: &str, verdict: ScanVerdict) -> DiskScanCandidate {
        DiskScanCandidate {
            path: PathBuf::from(format!("/models/{id}")),
            model_id: id.to_string(),
            family: crate::model_families::Family::Llama,
            context: Some(32768),
            verdict,
        }
    }

    fn state_with(cands: Vec<DiskScanCandidate>) -> BrowserState {
        let mut state = BrowserState::with_hosts_and_catalog(Vec::new(), Vec::new(), None);
        state.disk_scan = Some(cands);
        state
    }

    #[test]
    fn disk_scan_list_renders_candidate_lines() {
        let cands = vec![
            candidate("acme/add-me", ScanVerdict::Add { reason: "fits".into() }),
            candidate(
                "acme/known",
                ScanVerdict::Skip { reason: "already registered".into() },
            ),
        ];
        let lines = disk_scan_lines(&cands);
        assert_eq!(lines[0], "add  acme/add-me  (Llama, ctx 32768)");
        assert_eq!(lines[1], "skip acme/known  (already registered)");
    }

    #[test]
    fn accepting_skip_candidate_is_no_op() {
        let mut state = state_with(vec![candidate(
            "acme/big",
            ScanVerdict::Skip { reason: "too big".into() },
        )]);
        let cmd = state.handle_key(key(KeyCode::Enter));
        assert!(cmd.is_none());
        assert!(state.error_banner.is_none());
    }

    #[test]
    fn accepting_add_candidate_proposes_into_status_line() {
        let mut state =
            state_with(vec![candidate("acme/ok", ScanVerdict::Add { reason: "fits".into() })]);
        let cmd = state.handle_key(key(KeyCode::Enter));
        assert!(cmd.is_none());
        let banner = state.error_banner.expect("propose line in status banner");
        assert!(banner.starts_with("propose: add acme/ok"), "{banner}");
        assert!(banner.contains("(ctx 32768)"), "{banner}");
    }

    #[test]
    fn d_scans_once_and_r_refreshes() {
        let mut state = BrowserState::with_hosts_and_catalog(Vec::new(), Vec::new(), None);
        state.focus = BrowserFocus::Overrides;
        let calls = std::rc::Rc::new(std::cell::Cell::new(0u32));
        {
            let calls2 = calls.clone();
            state.disk_scan_hook = Some(DiskScanHook(std::rc::Rc::new(
                std::cell::RefCell::new(move || {
                    calls2.set(calls2.get() + 1);
                    vec![candidate("acme/one", ScanVerdict::Add { reason: "fits".into() })]
                }),
            )));
        }
        assert!(state.handle_key(key(KeyCode::Char('d'))).is_none());
        assert_eq!(state.disk_scan_scans, 1);
        assert_eq!(state.disk_scan.as_ref().map(Vec::len), Some(1));
        assert!(state.handle_key(key(KeyCode::Char('r'))).is_none());
        assert_eq!(state.disk_scan_scans, 2);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn up_down_move_within_disk_list_when_scanned() {
        let mut state = state_with(vec![
            candidate("a", ScanVerdict::Add { reason: "fits".into() }),
            candidate("b", ScanVerdict::Skip { reason: "no".into() }),
        ]);
        state.handle_key(key(KeyCode::Down));
        assert_eq!(state.disk_scan_selected, 1);
        state.handle_key(key(KeyCode::Down));
        assert_eq!(state.disk_scan_selected, 1); // clamped
        state.handle_key(key(KeyCode::Up));
        assert_eq!(state.disk_scan_selected, 0);
    }
}

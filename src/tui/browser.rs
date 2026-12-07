use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap,
};
use ratatui::Frame;
use serde_json::{json, Value as JsonValue};
use serde_yaml_ng::{Mapping, Value as YamlValue};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::cluster_edit::apply_yaml_value;
use crate::engines::{engines_dir, install_llama_cpp};
use crate::proc;
use crate::schema::{load_site, Site};
use crate::tui::author::{reload_cluster_services, sanitize_alias};
use crate::tui::state::{
    build_host_profiles, llmfit_data_dir, load_llmfit_hardware_profiles, yaml_from_view,
    HostProfile, ViewState,
};
use crate::tui::theme::{color_or_reset, ColorDepth, Token};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitVerdict {
    Perfect,
    Good,
    Marginal,
    TooTight,
}

impl FitVerdict {
    pub fn label(self) -> &'static str {
        match self {
            FitVerdict::Perfect => "Perfect",
            FitVerdict::Good => "Good",
            FitVerdict::Marginal => "Marginal",
            FitVerdict::TooTight => "TooTight",
        }
    }

    pub fn token(self) -> Token {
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

#[derive(Debug, Clone, PartialEq)]
pub struct InstallPlan {
    pub model_alias: String,
    pub model_id: String,
    pub target_host: String,
    pub engine: String,
    pub quant: String,
    pub format: String,
    pub download_url: Option<String>,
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: f64,
    pub status: String,
    pub phase_step: usize, // 0=download, 1=place/apply, 2=verify
}

#[derive(Debug, Clone, PartialEq)]
pub struct BrowserOutcome {
    pub ok: bool,
    pub model_alias: String,
    pub target_host: String,
    pub engine: String,
    pub message: String,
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

pub struct DefaultLlmfitScorer;

impl FitScorer for DefaultLlmfitScorer {
    fn score_candidate(
        &self,
        model: &CatalogModel,
        host: &HostProfile,
        engine_override: Option<&str>,
        quant_override: Option<&str>,
    ) -> BrowserCandidate {
        let host_budget_gb = host.ceiling_gb.unwrap_or(host.memory_gb);
        let available_engines = effective_host_engines(host);

        let chosen_quant_opt = if let Some(q_ovr) = quant_override {
            model
                .quants
                .iter()
                .find(|q| q.quant.eq_ignore_ascii_case(q_ovr))
                .cloned()
                .unwrap_or_else(|| QuantOption {
                    quant: q_ovr.to_string(),
                    format: format_for_quant(q_ovr, &model.default_format),
                    filename: None,
                    size_bytes: estimate_bytes_for_quant(model.params_b, q_ovr),
                    download_url: None,
                })
        } else {
            pick_best_quant(model, host_budget_gb)
        };

        let memory_gb = estimate_memory_gb(model, &chosen_quant_opt.quant);
        let download_bytes = if chosen_quant_opt.size_bytes > 0 {
            chosen_quant_opt.size_bytes
        } else {
            estimate_bytes_for_quant(model.params_b, &chosen_quant_opt.quant)
        };
        let download_gb = ((download_bytes as f64 / 1024_f64.powi(3)) * 100.0).round() / 100.0;
        let fit_verdict = classify_fit(memory_gb, host_budget_gb);

        let fastest_engine = pick_fastest_engine(host, &chosen_quant_opt.format, &available_engines);

        if host.bandwidth_is_fallback {
            let reason = format!(
                "Refused auto-pick: host '{}' bandwidth {} is fallback (153.6 GB/s gate)",
                host.host,
                host.bandwidth_gbps
                    .map(|b| format!("{b:.1} GB/s"))
                    .unwrap_or_else(|| "unknown".into())
            );
            return BrowserCandidate {
                catalog: model.clone(),
                fit_verdict,
                memory_gb,
                download_gb,
                effective_quant: quant_override
                    .map(ToString::to_string)
                    .unwrap_or_else(|| chosen_quant_opt.quant.clone()),
                effective_format: chosen_quant_opt.format.clone(),
                effective_engine: engine_override.map(ToString::to_string),
                estimated_tps: None,
                tps_source: "refused (fallback BW)".to_string(),
                auto_pick: AutoPickDecision::RefusedFallbackBandwidth { reason },
            };
        }

        let effective_engine = engine_override
            .map(ToString::to_string)
            .or_else(|| fastest_engine.clone());

        let bw = host.bandwidth_gbps.unwrap_or(153.6);
        let active_b = if model.is_moe {
            model
                .active_params_b
                .unwrap_or_else(|| (model.params_b * 0.14).max(1.0))
        } else {
            model.params_b.max(0.5)
        };
        let bpp = quant_bpp(&chosen_quant_opt.quant);
        let eff = engine_efficiency(effective_engine.as_deref().unwrap_or("llama_swap"));
        let est_tps = (((bw * eff) / (active_b * bpp).max(0.4)) * 10.0).round() / 10.0;

        let auto_pick = if fit_verdict == FitVerdict::TooTight {
            AutoPickDecision::NoViableFit {
                reason: format!(
                    "Needs {:.1} GB > host '{}' budget {:.1} GB",
                    memory_gb, host.host, host_budget_gb
                ),
            }
        } else if let Some(ref eng) = effective_engine {
            AutoPickDecision::Selected {
                quant: chosen_quant_opt.quant.clone(),
                format: chosen_quant_opt.format.clone(),
                engine: eng.clone(),
                estimated_tps: est_tps,
                source: "llmfit estimate".to_string(),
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
            effective_quant: chosen_quant_opt.quant,
            effective_format: chosen_quant_opt.format,
            effective_engine,
            estimated_tps: Some(est_tps),
            tps_source: "llmfit estimate".to_string(),
            auto_pick,
        }
    }
}

pub struct HybridHfCatalogProvider;

#[async_trait]
impl ModelCatalogProvider for HybridHfCatalogProvider {
    async fn search(&self, query: &str, client: &reqwest::Client) -> Result<Vec<CatalogModel>> {
        let mut results = search_local_llmfit_cache(query);
        match fetch_hf_hub_models(query, client).await {
            Ok(remote) => {
                let mut seen: HashSet<String> =
                    results.iter().map(|m| m.id.to_lowercase()).collect();
                for item in remote {
                    if seen.insert(item.id.to_lowercase()) {
                        results.push(item);
                    }
                }
            }
            Err(err) if results.is_empty() => {
                // An empty list would read as "no such model"; say what actually
                // happened instead of hiding an unreachable Hugging Face.
                return Err(anyhow!(
                    "Hugging Face unreachable ({err}); check the network or use a local llmfit cache"
                ));
            }
            Err(_) => {}
        }
        Ok(results)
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
    pub candidates: Vec<BrowserCandidate>,
    pub candidate_selected: usize,
    pub cluster_path: Option<PathBuf>,
    pub controller_port: u16,
    pub router_port: u16,
    pub gateway_key: Option<String>,
    pub error_banner: Option<String>,
    pub disk_free_override: Option<u64>,
}

const ENGINE_OPTIONS: &[&str] = &[
    "auto",
    "omlx",
    "llama_swap",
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
        let initial_catalog = search_local_llmfit_cache("");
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
            candidates: Vec::new(),
            candidate_selected: 0,
            cluster_path,
            controller_port,
            router_port,
            gateway_key,
            error_banner: None,
            disk_free_override: None,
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
            candidates: Vec::new(),
            candidate_selected: 0,
            cluster_path,
            controller_port: 8099,
            router_port: 4000,
            gateway_key: None,
            error_banner: None,
            disk_free_override: None,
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

    pub fn recompute_candidates(&mut self, scorer: &dyn FitScorer) {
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

        // Refuse before any download when the placement provably cannot apply.
        // Mirrors `model_get::build_install_plan` so the TUI and CLI agree.
        let budget_gb = host.ceiling_gb.unwrap_or(host.memory_gb);
        if cand.memory_gb > budget_gb {
            return Err(format!(
                "Estimated {:.2} GiB exceeds host '{}' ceiling {:.1} GiB; pick a smaller quant [q] or another host [h].",
                cand.memory_gb, host.host, budget_gb
            ));
        }
        if let Some(ref cpath) = self.cluster_path {
            if cpath.exists() {
                let site = crate::schema::load_and_validate(cpath)
                    .map_err(|e| format!("cluster.yaml invalid: {e}"))?;
                if site.host_backend(&host.host, &engine).is_none() {
                    return Err(format!(
                        "Host '{}' has no '{}' backend in cluster.yaml; add the backend or pick another host [h]/engine [e].",
                        host.host, engine
                    ));
                }
            }
        }

        let matched_quant = cand
            .catalog
            .quants
            .iter()
            .find(|q| q.quant.eq_ignore_ascii_case(&cand.effective_quant));
        let download_bytes = matched_quant
            .map(|q| q.size_bytes)
            .filter(|&s| s > 0)
            .unwrap_or_else(|| estimate_bytes_for_quant(cand.catalog.params_b, &cand.effective_quant));

        let alias = sanitize_alias(&cand.catalog.id);
        let models_dir = proc::home_dir().join(".cuttle").join("models").join(&alias);
        let filename = matched_quant
            .and_then(|q| q.filename.clone())
            .unwrap_or_else(|| format!("{alias}-{}.gguf", cand.effective_quant));
        let dest_path = if matches!(engine.as_str(), "llama_swap" | "supervised") {
            Some(models_dir.join(&filename))
        } else {
            None
        };
        let download_url = matched_quant.and_then(|q| q.download_url.clone()).or_else(|| {
            if matches!(engine.as_str(), "llama_swap" | "supervised") {
                Some(format!(
                    "https://huggingface.co/{}/resolve/main/{}",
                    cand.catalog.id, filename
                ))
            } else {
                None
            }
        });

        let disk_free_bytes = self
            .disk_free_override
            .or_else(|| available_disk_bytes(&models_dir));
        let missing_engine = is_engine_missing_locally(&engine, &host);
        let tiers = self
            .tier_checks
            .iter()
            .filter(|(_, c)| *c)
            .map(|(k, _)| k.clone())
            .collect();

        Ok(InstallPlan {
            model_alias: alias,
            model_id: cand.catalog.id.clone(),
            target_host: host.host,
            engine,
            quant: cand.effective_quant.clone(),
            format: cand.effective_format.clone(),
            download_url,
            dest_path,
            download_bytes,
            disk_free_bytes,
            estimated_memory_gb: cand.memory_gb,
            context: cand.catalog.context_length.clamp(4096, 131_072),
            tiers,
            missing_engine,
            bandwidth_refused: host.bandwidth_is_fallback,
            cluster_path: self.cluster_path.clone(),
            controller_port: self.controller_port,
            router_port: self.router_port,
            gateway_key: self.gateway_key.clone(),
        })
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

fn fit_rank(v: FitVerdict) -> u8 {
    match v {
        FitVerdict::Perfect => 0,
        FitVerdict::Good => 1,
        FitVerdict::Marginal => 2,
        FitVerdict::TooTight => 3,
    }
}

fn quant_bpp(quant: &str) -> f64 {
    let q = quant.to_uppercase();
    if q.contains("IQ2") || q.contains("Q2") || q.contains("2BIT") {
        0.35
    } else if q.contains("IQ3") || q.contains("Q3") || q.contains("3BIT") {
        0.46
    } else if q.contains("Q4")
        || q.contains("IQ4")
        || q.contains("4BIT")
        || q.contains("MXFP4")
        || q.contains("NVFP4")
    {
        0.58
    } else if q.contains("Q5") || q.contains("5BIT") {
        0.70
    } else if q.contains("Q6") || q.contains("6BIT") {
        0.82
    } else if q.contains("Q8") || q.contains("8BIT") {
        1.06
    } else if q.contains("BF16") || q.contains("FP16") || q.contains("F16") {
        2.02
    } else {
        0.58
    }
}

fn format_for_quant(quant: &str, default_fmt: &str) -> String {
    let q = quant.to_lowercase();
    if q.contains("bit") || q.contains("mxfp") || q.contains("nvfp") {
        "mlx".to_string()
    } else if q.starts_with('q') || q.starts_with("iq") {
        "gguf".to_string()
    } else {
        default_fmt.to_string()
    }
}

fn estimate_bytes_for_quant(params_b: f64, quant: &str) -> u64 {
    let gb = (params_b.max(0.5) * quant_bpp(quant)).max(0.4);
    (gb * 1024_f64.powi(3)) as u64
}

fn estimate_memory_gb(model: &CatalogModel, quant: &str) -> f64 {
    let bpp = quant_bpp(quant);
    let raw = if let Some(min_vram) = model.min_vram_gb.filter(|&v| v > 0.0) {
        let base_bpp = quant_bpp(&model.default_quant).max(0.35);
        min_vram * (bpp / base_bpp)
    } else {
        model.params_b.max(0.5) * bpp * 1.18 + 0.8
    };
    ((raw * 10.0).round() / 10.0).max(0.5)
}

fn classify_fit(memory_gb: f64, host_budget_gb: f64) -> FitVerdict {
    if host_budget_gb <= 0.0 || memory_gb > host_budget_gb {
        FitVerdict::TooTight
    } else if memory_gb > host_budget_gb * 0.85 {
        FitVerdict::Marginal
    } else if memory_gb > host_budget_gb * 0.60 {
        FitVerdict::Good
    } else {
        FitVerdict::Perfect
    }
}

fn effective_host_engines(host: &HostProfile) -> Vec<String> {
    if !host.backends.is_empty() {
        return host.backends.iter().map(|b| b.name.clone()).collect();
    }
    if host.os.eq_ignore_ascii_case("macos") {
        vec![
            "omlx".into(),
            "lmstudio".into(),
            "llama_swap".into(),
            "ollama".into(),
        ]
    } else {
        vec!["llama_swap".into(), "vllm".into(), "ollama".into()]
    }
}

fn engine_efficiency(engine: &str) -> f64 {
    match engine {
        "omlx" | "mtplx" => 0.32,
        "lmstudio" => 0.29,
        "llama_swap" | "vllm" | "supervised" => 0.26,
        "ollama" => 0.24,
        _ => 0.22,
    }
}

fn pick_fastest_engine(host: &HostProfile, format: &str, available: &[String]) -> Option<String> {
    let is_mac = host.os.eq_ignore_ascii_case("macos");
    let is_mlx = format.eq_ignore_ascii_case("mlx");
    let order: &[&str] = if is_mac && is_mlx {
        &["omlx", "mtplx", "lmstudio", "llama_swap", "ollama", "vllm"]
    } else if is_mac {
        &["omlx", "lmstudio", "llama_swap", "mtplx", "ollama", "vllm"]
    } else {
        &["llama_swap", "vllm", "ollama", "lmstudio", "omlx"]
    };
    for candidate in order {
        if available.iter().any(|a| a == candidate) {
            return Some((*candidate).to_string());
        }
    }
    available.first().cloned()
}

fn pick_best_quant(model: &CatalogModel, host_budget_gb: f64) -> QuantOption {
    if !model.quants.is_empty() {
        let mut best: Option<&QuantOption> = None;
        for q in &model.quants {
            let mem = estimate_memory_gb(model, &q.quant);
            let verdict = classify_fit(mem, host_budget_gb);
            if matches!(verdict, FitVerdict::Perfect | FitVerdict::Good) {
                if let Some(cur) = best {
                    if quant_bpp(&q.quant) > quant_bpp(&cur.quant) && mem <= host_budget_gb * 0.75 {
                        best = Some(q);
                    }
                } else {
                    best = Some(q);
                }
            }
        }
        if let Some(chosen) = best {
            return chosen.clone();
        }
        return model.quants[0].clone();
    }
    QuantOption {
        quant: model.default_quant.clone(),
        format: model.default_format.clone(),
        filename: None,
        size_bytes: estimate_bytes_for_quant(model.params_b, &model.default_quant),
        download_url: None,
    }
}

fn is_engine_missing_locally(engine: &str, host: &HostProfile) -> bool {
    if host.backends.iter().any(|b| b.name == engine && !b.control_url.is_empty()) {
        return false;
    }
    match engine {
        "llama_swap" | "supervised" => {
            which::which("llama-server").is_err()
                && !engines_dir().join("llama-cpp").join("llama-server").exists()
        }
        "ollama" => which::which("ollama").is_err(),
        _ => false,
    }
}

#[cfg(unix)]
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        path.ancestors().find(|p| p.exists())?.to_path_buf()
    };
    let cstr = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cstr.as_ptr(), &mut stat) };
    if rc == 0 {
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    } else {
        None
    }
}

#[cfg(not(unix))]
pub fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

pub fn search_local_llmfit_cache(query: &str) -> Vec<CatalogModel> {
    let cache_path = llmfit_data_dir().join("hf_models_cache.json");
    let Ok(text) = std::fs::read_to_string(&cache_path) else {
        return Vec::new();
    };
    parse_llmfit_cache_json(&text, query, 40)
}

/// Conservative filter for the model browser: only standalone generative
/// models are installable picks. Embedding, reranker, speech, vision-encoder
/// and adapter repos would otherwise show up as "Perfect" fits because they
/// are small.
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
    let Ok(val) = serde_json::from_str::<JsonValue>(text) else {
        return Vec::new();
    };
    let Some(arr) = val.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let q_lower = query.trim().to_lowercase();
    let mut out = Vec::new();
    for m in arr {
        let Some(id) = m.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let provider = m
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| id.split('/').next().unwrap_or("hf"))
            .to_string();
        let params_label = m
            .get("parameter_count")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string();
        let is_moe = m.get("is_moe").and_then(|v| v.as_bool()).unwrap_or(false);
        if !is_generative_catalog_entry(id, None, &[]) {
            continue;
        }
        if !q_lower.is_empty() {
            let matches = q_lower.split_whitespace().all(|tok| {
                id.to_lowercase().contains(tok)
                    || provider.to_lowercase().contains(tok)
                    || params_label.to_lowercase().contains(tok)
                    || (tok == "moe" && is_moe)
            });
            if !matches {
                continue;
            }
        }
        let params_raw = m.get("parameters_raw").and_then(|v| v.as_u64()).unwrap_or(0);
        let min_vram_gb = m.get("min_vram_gb").and_then(|v| v.as_f64());
        let params_b = if params_raw > 0 {
            params_raw as f64 / 1_000_000_000.0
        } else if let Some(p) = parse_params_b(&params_label) {
            p
        } else if let Some(vram) = min_vram_gb {
            // Q4 weights need a little over their parameter count in GB.
            (vram / 0.75).max(0.5)
        } else {
            // Unknown size cannot be fitted or planned honestly; skip it.
            continue;
        };
        let active_params_b = m
            .get("active_parameters")
            .and_then(|v| v.as_u64())
            .filter(|&a| a > 0)
            .map(|a| a as f64 / 1_000_000_000.0);
        let default_quant = m
            .get("quantization")
            .and_then(|v| v.as_str())
            .unwrap_or("Q4_K_M")
            .to_string();
        let default_format = m
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| {
                if id.to_lowercase().contains("mlx") {
                    "mlx"
                } else {
                    "gguf"
                }
            })
            .to_string();
        let context_length = m
            .get("context_length")
            .and_then(|v| v.as_u64())
            .unwrap_or(32768);
        let release_date = m
            .get("release_date")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        let quants = vec![QuantOption {
            quant: default_quant.clone(),
            format: default_format.clone(),
            filename: None,
            size_bytes: estimate_bytes_for_quant(params_b, &default_quant),
            download_url: None,
        }];

        out.push(CatalogModel {
            id: id.to_string(),
            provider,
            params_label,
            params_b,
            is_moe,
            active_params_b,
            context_length,
            release_date,
            downloads: None,
            min_vram_gb,
            default_quant,
            default_format,
            quants,
        });
        if out.len() >= limit {
            break;
        }
    }
    out
}

pub async fn fetch_hf_hub_models(
    query: &str,
    client: &reqwest::Client,
) -> Result<Vec<CatalogModel>> {
    let q = query.trim();
    let url = if q.is_empty() {
        "https://huggingface.co/api/models?sort=downloads&direction=-1&limit=20&full=true"
            .to_string()
    } else {
        format!(
            "https://huggingface.co/api/models?search={}&sort=downloads&direction=-1&limit=20&full=true",
            urlencoding::encode(q)
        )
    };
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(6))
        .send()
        .await?
        .error_for_status()?;
    let json: JsonValue = resp.json().await?;
    Ok(parse_hf_hub_response(&json))
}

pub fn parse_hf_hub_response(json: &JsonValue) -> Vec<CatalogModel> {
    let Some(arr) = json.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let provider = id.split('/').next().unwrap_or("hf").to_string();
        let downloads = item.get("downloads").and_then(|v| v.as_u64());
        let tags: Vec<String> = item
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_lowercase()))
                    .collect()
            })
            .unwrap_or_default();
        let is_mlx = id.to_lowercase().contains("mlx") || tags.iter().any(|t| t == "mlx");
        let pipeline_tag = item.get("pipeline_tag").and_then(|v| v.as_str());
        if !is_generative_catalog_entry(id, pipeline_tag, &tags) {
            continue;
        }
        let is_moe = id.to_lowercase().contains("moe")
            || id.to_lowercase().contains("-a3b")
            || id.to_lowercase().contains("-a17b")
            || id.to_lowercase().contains("-a22b")
            || tags.iter().any(|t| t.contains("moe"));

        let sf_total = item
            .get("safetensors")
            .and_then(|s| s.get("total"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let params_b = if sf_total > 0 {
            sf_total as f64 / 1_000_000_000.0
        } else if let Some(p) = parse_params_b(id) {
            p
        } else {
            // Unknown size cannot be fitted or planned honestly; skip it.
            continue;
        };
        let params_label = format!("{params_b:.1}B");
        let active_params_b = parse_active_params_b(id);

        let mut quants = Vec::new();
        if let Some(siblings) = item.get("siblings").and_then(|v| v.as_array()) {
            for sib in siblings {
                let Some(fname) = sib.get("rfilename").and_then(|v| v.as_str()) else {
                    continue;
                };
                if fname.to_lowercase().ends_with(".gguf") {
                    let q = extract_gguf_quant(fname).unwrap_or_else(|| "Q4_K_M".into());
                    let size = sib
                        .get("size")
                        .and_then(|v| v.as_u64())
                        .or_else(|| sib.get("lfs").and_then(|l| l.get("size")).and_then(|v| v.as_u64()))
                        .unwrap_or_else(|| estimate_bytes_for_quant(params_b, &q));
                    quants.push(QuantOption {
                        quant: q,
                        format: "gguf".into(),
                        filename: Some(fname.to_string()),
                        size_bytes: size,
                        download_url: Some(format!(
                            "https://huggingface.co/{id}/resolve/main/{fname}"
                        )),
                    });
                }
            }
        }

        let default_format = if is_mlx || quants.is_empty() && id.to_lowercase().contains("4bit") {
            "mlx".to_string()
        } else {
            "gguf".to_string()
        };
        let default_quant = quants
            .first()
            .map(|q| q.quant.clone())
            .unwrap_or_else(|| {
                if is_mlx {
                    "4bit".to_string()
                } else {
                    "Q4_K_M".to_string()
                }
            });
        if quants.is_empty() {
            quants.push(QuantOption {
                quant: default_quant.clone(),
                format: default_format.clone(),
                filename: None,
                size_bytes: estimate_bytes_for_quant(params_b, &default_quant),
                download_url: None,
            });
        }

        out.push(CatalogModel {
            id: id.to_string(),
            provider,
            params_label,
            params_b,
            is_moe,
            active_params_b,
            context_length: 32768,
            release_date: None,
            downloads,
            min_vram_gb: None,
            default_quant,
            default_format,
            quants,
        });
    }
    out
}

fn parse_params_b(text: &str) -> Option<f64> {
    let lower = text.to_lowercase();
    let mut best: Option<f64> = None;
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if let Some(num) = tok.strip_suffix('b') {
            if !num.starts_with('a') {
                if let Ok(v) = num.parse::<f64>() {
                    if (0.5..=1000.0).contains(&v) {
                        best = Some(best.map_or(v, |prev| prev.max(v)));
                    }
                }
            }
        }
    }
    best
}

fn parse_active_params_b(text: &str) -> Option<f64> {
    let lower = text.to_lowercase();
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if let Some(rest) = tok.strip_prefix('a') {
            if let Some(num) = rest.strip_suffix('b') {
                if let Ok(v) = num.parse::<f64>() {
                    if (0.5..=200.0).contains(&v) {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn extract_gguf_quant(fname: &str) -> Option<String> {
    let upper = fname.to_uppercase();
    for q in [
        "IQ4_XS", "Q4_K_M", "Q4_K_S", "Q4_0", "Q5_K_M", "Q5_K_S", "Q6_K", "Q8_0", "Q3_K_M",
        "Q2_K", "BF16", "F16",
    ] {
        if upper.contains(q) {
            return Some(q.to_string());
        }
    }
    None
}

pub async fn execute_install_plan(
    plan: InstallPlan,
    client: &reqwest::Client,
    progress_tx: mpsc::UnboundedSender<DownloadProgress>,
) -> Result<BrowserOutcome> {
    // 1. Ensure engine exists without clobbering existing binaries
    if plan.missing_engine && matches!(plan.engine.as_str(), "llama_swap" | "supervised") {
        let _ = progress_tx.send(DownloadProgress {
            downloaded_bytes: 0,
            total_bytes: plan.download_bytes,
            bytes_per_sec: 0.0,
            status: "Installing llama-server (missing locally)...".into(),
            phase_step: 0,
        });
        let target = engines_dir().join("llama-cpp").join("llama-server");
        if !target.exists() && which::which("llama-server").is_err() {
            install_llama_cpp(None)
                .await
                .map_err(|e| anyhow!("engine install failed: {e}"))?;
        }
    }

    // 2. Resumable download when targeting local file (GGUF)
    if let (Some(url), Some(dest)) = (&plan.download_url, &plan.dest_path) {
        download_with_resume(client, url, dest, plan.download_bytes, &progress_tx).await?;
    } else {
        let _ = progress_tx.send(DownloadProgress {
            downloaded_bytes: plan.download_bytes,
            total_bytes: plan.download_bytes,
            bytes_per_sec: 0.0,
            status: format!("Engine {} manages weights directly", plan.engine),
            phase_step: 0,
        });
    }

    // 3. Auto-place in cluster.yaml via cluster_edit -> validate -> backup -> write
    let _ = progress_tx.send(DownloadProgress {
        downloaded_bytes: plan.download_bytes,
        total_bytes: plan.download_bytes,
        bytes_per_sec: 0.0,
        status: "Auto-placing in cluster.yaml & applying...".into(),
        phase_step: 1,
    });

    let mut backup_path = None;
    if let Some(ref cpath) = plan.cluster_path {
        if cpath.exists() {
            let text = std::fs::read_to_string(cpath)?;
            let mut raw: YamlValue = serde_yaml_ng::from_str(&text)
                .unwrap_or_else(|_| yaml_from_view(&ViewState {
                    backends: vec![],
                    models: vec![],
                    summary: crate::tui::state::FleetSummary {
                        total_backends: 0,
                        serving: 0,
                        on_demand: 0,
                        idle: 0,
                        down: 0,
                        total_loaded_gb: 0.0,
                        decisioning: "heuristic".into(),
                    },
                    telemetry: Default::default(),
                    nodes: vec![],
                    cluster_vitals: Default::default(),
                    idle_minutes: 15.0,
                    headroom_gb: 8.0,
                    error: None,
                }));
            insert_model_into_yaml(&mut raw, &plan)?;
            let change = apply_yaml_value(
                cpath,
                raw,
                format!("get {} -> {}/{}", plan.model_alias, plan.target_host, plan.engine),
            )?;
            backup_path = change.backup;
        }
    }

    let (ctl_ok, _rtr_ok) =
        reload_cluster_services(client, plan.controller_port, plan.router_port).await;

    // 4. Load & verify completion
    let _ = progress_tx.send(DownloadProgress {
        downloaded_bytes: plan.download_bytes,
        total_bytes: plan.download_bytes,
        bytes_per_sec: 0.0,
        status: "Loading model & verifying completion...".into(),
        phase_step: 2,
    });

    let mut verified = false;
    let mut sample_reply = None;
    let mut measured_tps = None;

    if ctl_ok {
        let ensure_url = format!(
            "http://127.0.0.1:{}/ensure?model={}&wait_ms=60000",
            plan.controller_port,
            urlencoding::encode(&plan.model_alias)
        );
        let ensure_ok = client
            .post(&ensure_url)
            .timeout(Duration::from_secs(65))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ensure_ok {
            let chat_url = format!("http://127.0.0.1:{}/v1/chat/completions", plan.router_port);
            let mut req = client
                .post(&chat_url)
                .timeout(Duration::from_secs(30))
                .json(&json!({
                    "model": plan.model_alias,
                    "messages": [{"role": "user", "content": "Say ok."}],
                    "max_tokens": 8,
                    "temperature": 0.0
                }));
            if let Some(ref k) = plan.gateway_key {
                req = req.header("Authorization", format!("Bearer {k}"));
            }
            let t0 = Instant::now();
            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    if let Ok(body) = resp.json::<JsonValue>().await {
                        let dt = t0.elapsed().as_secs_f64().max(0.01);
                        let content = body
                            .get("choices")
                            .and_then(|c| c.get(0))
                            .and_then(|c| c.get("message"))
                            .and_then(|m| m.get("content"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string());
                        let tokens = body
                            .get("usage")
                            .and_then(|u| u.get("completion_tokens"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(1);
                        measured_tps = Some(((tokens as f64 / dt) * 10.0).round() / 10.0);
                        sample_reply = content;
                        verified = true;
                    }
                }
            }
        }
    }

    Ok(BrowserOutcome {
        ok: true,
        model_alias: plan.model_alias.clone(),
        target_host: plan.target_host.clone(),
        engine: plan.engine.clone(),
        message: if verified {
            format!("Placed, loaded, and verified {}", plan.model_alias)
        } else if ctl_ok {
            format!("Placed & reloaded {} (verification skipped/offline)", plan.model_alias)
        } else {
            format!("Downloaded & placed {} in cluster.yaml", plan.model_alias)
        },
        verified,
        sample_reply,
        measured_tps,
        backup_path,
    })
}

pub async fn download_with_resume(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    fallback_total: u64,
    progress_tx: &mpsc::UnboundedSender<DownloadProgress>,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if dest.exists() {
        let size = std::fs::metadata(dest)?.len();
        if size > 0 {
            let _ = progress_tx.send(DownloadProgress {
                downloaded_bytes: size,
                total_bytes: size,
                bytes_per_sec: 0.0,
                status: format!("Already downloaded {}", dest.display()),
                phase_step: 0,
            });
            return Ok(());
        }
    }

    let part_path = dest.with_extension("part");
    let existing = if part_path.exists() {
        std::fs::metadata(&part_path)?.len()
    } else {
        0
    };

    let mut req = client.get(url).timeout(Duration::from_secs(3600));
    if existing > 0 {
        req = req.header("Range", format!("bytes={existing}-"));
    }
    let resp = req.send().await?.error_for_status()?;
    let resuming = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT && existing > 0;
    let content_len = resp.content_length().unwrap_or(0);
    let total_bytes = if resuming {
        existing + content_len
    } else if content_len > 0 {
        content_len
    } else {
        fallback_total
    };

    let mut file = if resuming {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(&part_path)
            .await?
    } else {
        tokio::fs::File::create(&part_path).await?
    };

    let mut downloaded = if resuming { existing } else { 0 };
    let started = Instant::now();
    let mut last_emit = Instant::now();
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        file.write_all(&bytes).await?;
        downloaded += bytes.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(80) {
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let session_bytes = downloaded.saturating_sub(if resuming { existing } else { 0 });
            let _ = progress_tx.send(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes: total_bytes.max(downloaded),
                bytes_per_sec: session_bytes as f64 / elapsed,
                status: "Downloading weights...".into(),
                phase_step: 0,
            });
            last_emit = Instant::now();
        }
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&part_path, dest).await?;
    let _ = progress_tx.send(DownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: total_bytes.max(downloaded),
        bytes_per_sec: 0.0,
        status: "Download complete".into(),
        phase_step: 0,
    });
    Ok(())
}

fn insert_model_into_yaml(raw: &mut YamlValue, plan: &InstallPlan) -> Result<()> {
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let models_val = root
        .entry(YamlValue::from("models"))
        .or_insert_with(|| YamlValue::Mapping(Mapping::new()));
    let models = models_val
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("models must be a mapping"))?;

    let mut model_map = Mapping::new();
    model_map.insert(
        YamlValue::from("memory_gb"),
        YamlValue::from(plan.estimated_memory_gb),
    );
    let mut placement = Mapping::new();
    placement.insert(
        YamlValue::from("host"),
        YamlValue::from(plan.target_host.as_str()),
    );
    placement.insert(
        YamlValue::from("backend"),
        YamlValue::from(plan.engine.as_str()),
    );
    placement.insert(
        YamlValue::from("model_id"),
        YamlValue::from(plan.model_id.as_str()),
    );
    placement.insert(YamlValue::from("context"), YamlValue::from(plan.context));
    if let Some(ref dest) = plan.dest_path {
        placement.insert(
            YamlValue::from("model_file"),
            YamlValue::from(dest.display().to_string()),
        );
    }
    model_map.insert(
        YamlValue::from("placements"),
        YamlValue::Sequence(vec![YamlValue::Mapping(placement)]),
    );
    models.insert(
        YamlValue::from(plan.model_alias.as_str()),
        YamlValue::Mapping(model_map),
    );

    if !plan.tiers.is_empty() {
        let routing = root
            .entry(YamlValue::from("routing"))
            .or_insert_with(|| YamlValue::Mapping(Mapping::new()))
            .as_mapping_mut()
            .ok_or_else(|| anyhow!("routing must be a mapping"))?;
        let tiers = routing
            .entry(YamlValue::from("tiers"))
            .or_insert_with(|| YamlValue::Mapping(Mapping::new()))
            .as_mapping_mut()
            .ok_or_else(|| anyhow!("routing.tiers must be a mapping"))?;
        for t in &plan.tiers {
            let arr = tiers
                .entry(YamlValue::from(t.as_str()))
                .or_insert_with(|| YamlValue::Sequence(Vec::new()))
                .as_sequence_mut()
                .ok_or_else(|| anyhow!("tier {t} must be a sequence"))?;
            if !arr.iter().any(|v| v.as_str() == Some(plan.model_alias.as_str())) {
                arr.push(YamlValue::from(plan.model_alias.as_str()));
            }
        }
    }
    Ok(())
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
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Search bar + target host/bandwidth banner
            Constraint::Length(2), // Override controls + tier checkboxes
            Constraint::Min(5),    // Candidates + detail
            Constraint::Length(2), // Error / help footer
        ])
        .split(area);

    let host = state.current_host();
    let bw_badge = if host.bandwidth_is_fallback {
        let src = if host.bandwidth_source.to_lowercase().contains("fallback") {
            host.bandwidth_source.clone()
        } else {
            format!("fallback BW {}", host.bandwidth_source)
        };
        Span::styled(
            format!(" ! REFUSED AUTO-PICK ({src}) "),
            Style::default()
                .fg(color_or_reset(Token::Ink, depth))
                .bg(color_or_reset(Token::Magma, depth))
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            format!(
                " ✓ {} {:.0} GB/s ({}) ",
                host.host,
                host.bandwidth_gbps.unwrap_or(0.0),
                host.bandwidth_source
            ),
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
        " (Overrides active · [/] or Tab to search)"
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
        .title(format!(" Candidates ({}) ", state.candidates.len()));
    let cand_inner = cand_block.inner(body[0]);
    frame.render_widget(cand_block, body[0]);

    if state.candidates.is_empty() {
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

    let err_line = if let Some(err) = state.error_banner.as_ref().or(state.search_error.as_ref()) {
        Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default()
                .fg(color_or_reset(Token::Magma, depth))
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        Line::from("")
    };
    let help_line = if area.width >= 90 {
        " [↑/↓] Select  [Tab] Toggle Search/Overrides  [Enter] Plan & Confirm  [Esc] Close"
    } else {
        " [↑/↓] Pick  [Tab] Overrides  [Enter] Plan  [Esc] Close"
    };
    frame.render_widget(
        Paragraph::new(vec![
            err_line,
            Line::from(Span::styled(
                help_line,
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )),
        ]),
        chunks[3],
    );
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
    let tok = if outcome.ok { Token::Chroma } else { Token::Magma };
    let glyph = if outcome.ok { "✓" } else { "✕" };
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

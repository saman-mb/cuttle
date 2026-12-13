use anyhow::Result;
use chrono::Local;
use futures_util::StreamExt;
use ratatui::crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Sparkline,
    Table, TableState, Wrap,
};
use ratatui::{Frame, Terminal};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::stdout;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

use crate::daemon::{cluster_ports, load_env_file, resolve_cluster_path};
use crate::tui::author::{
    self, discover_untracked_models, execute_save_to_disk, AuthorApplyOutcome, AuthorCommand,
    AuthorFocus, AuthorStage, AuthorState, DiscoveredModel,
};
use crate::tui::browser::{
    self, execute_install_plan, BrowserCommand, BrowserOutcome, BrowserState, DownloadProgress,
    InstallPlan,
};
use crate::tui::chromatophore::ChromatophoreRibbon;
use crate::tui::decisions::{default_log_path, read_recent_decisions, DecisionEntry};
use crate::tui::effects::EffectsEngine;
use crate::tui::metrics;
use crate::tui::swarm;
use crate::tui::palette;
use crate::tui::state::{
    apply_telemetry, summarize, BackendRow, ModelRow, RecentRequestRow, ViewState,
};
use crate::tui::theme::{
    color_or_reset, detect_depth, state_glyph, state_token, ColorDepth, Token,
};

const RAIL_MIN_WIDTH: u16 = 100;
const DOUBLE_CLICK_MS: u64 = 400;
/// Cadence of the controller `/state` poll. Also the staleness baseline for
/// the header data-age line: a view whose last successful poll is older than
/// 2x this is marked stale.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Models,
    Fleet,
    Drawer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerTab {
    Inspector,
    Decisions,
    Events,
    Live,
    Nodes,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AppAction {
    Load(String),
    Unload(String),
    ForceUnload(String),
    Sweep,
    UnloadAll,
    Probe,
    Reload,
    Bench(String),
    RouteTest(String),
    OpenGateway,
    OpenDashboard,
    ToggleLocalOnly(bool),
    DiscoverModels,
    AuthorSaveApply {
        cluster_path: PathBuf,
        draft_value: serde_yaml_ng::Value,
        summary: String,
    },
    BrowserSearch(String),
    BrowserInstall(Box<InstallPlan>),
}

#[derive(Debug, Clone)]
pub struct BenchResult {
    pub model: String,
    pub ttft_ms: Option<f64>,
    pub tps: Option<f64>,
    pub tokens: u64,
    pub ok: bool,
    pub error: Option<String>,
    pub time_str: String,
}

#[derive(Debug, Clone)]
pub struct RouteTestResult {
    pub prompt: String,
    pub tier: String,
    pub confidence: f64,
    pub model: Option<String>,
    pub wait_ms: u64,
    pub fallbacks: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Ok,
    Warn,
    Err,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub level: ToastLevel,
    pub msg: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
pub enum Modal {
    Palette {
        query: String,
        selected: usize,
    },
    ConfirmUnloadAll,
    RouteTest {
        query: String,
        pending: bool,
        result: Option<RouteTestResult>,
        error: Option<String>,
    },
    Author(Box<AuthorState>),
    Browser(Box<BrowserState>),
    Help,
}

#[derive(Debug, Default, Clone)]
pub struct LayoutCache {
    pub fleet_body: Rect,
    pub models_body: Rect,
    pub drawer_tabs: Vec<(DrawerTab, Rect)>,
    pub action_buttons: Vec<(AppAction, Rect)>,
}

pub enum AppEvent {
    PollResult {
        ctl: Value,
        health: Value,
        decisions: Vec<DecisionEntry>,
    },
    TelemetryResult(Value),
    ActionDone {
        work_id: u64,
        level: ToastLevel,
        log_msg: String,
        toast_msg: String,
        unloaded_model: Option<String>,
        trigger_refresh: bool,
    },
    BenchDone {
        work_id: u64,
        result: BenchResult,
    },
    RouteTestDone {
        work_id: u64,
        result: Result<RouteTestResult, String>,
    },
    AuthorDiscovered {
        work_id: u64,
        items: Vec<DiscoveredModel>,
    },
    AuthorApplied {
        work_id: u64,
        result: Result<AuthorApplyOutcome, String>,
    },
    BrowserSearchDone {
        work_id: u64,
        query: String,
        result: Result<Vec<crate::model_get::HfModelSummary>, String>,
    },
    BrowserProgress {
        work_id: u64,
        progress: DownloadProgress,
    },
    BrowserInstallDone {
        work_id: u64,
        result: Result<BrowserOutcome, String>,
    },
}

pub struct ActiveDownload {
    pub work_id: Option<u64>,
    pub plan: Box<InstallPlan>,
    pub progress: DownloadProgress,
}

pub struct CuttleApp {
    pub cluster_name: String,
    pub depth: ColorDepth,
    pub reduced_motion: bool,
    pub view: ViewState,
    pub focus: FocusPane,
    pub drawer_tab: DrawerTab,
    pub narrow_drawer_open: bool,

    pub fleet_state: TableState,
    pub models_state: TableState,
    pub selected_backend_key: Option<String>,
    pub selected_model_key: Option<(String, String)>,

    pub events: Vec<String>,
    pub decisions: Vec<DecisionEntry>,
    pub drawer_scroll: usize,
    pub prev_backend_states: HashMap<String, String>,
    pub last_telemetry: Value,
    pub last_bench: HashMap<String, BenchResult>,
    pub pulse_phase: f32,
    pub booted: bool,
    /// Epoch seconds of the last successful `/state` poll; None until one lands.
    pub last_poll_ok_epoch: Option<f64>,
    /// The `ts` field of the last successful snapshot — the controller's own
    /// stamp for the payload this view renders.
    pub last_snapshot_ts: Option<f64>,
    /// Error from the most recent failed poll; None while polls succeed. While
    /// set, the header shows "reconnecting" instead of a data age.
    pub poll_error: Option<String>,

    pub ribbon: ChromatophoreRibbon,
    pub effects: EffectsEngine,
    pub modal: Option<Modal>,
    pub active_download: Option<ActiveDownload>,
    pub toast: Option<Toast>,
    pub last_unloaded: Option<(String, Instant)>,
    pub last_click: Option<(usize, Instant)>,
    pub layout: LayoutCache,
    pub should_quit: bool,

    pub metrics_mode: bool,
    pub metrics_target_idx: usize,
    pub metrics_display_tps: f64,
    pub swarm_mode: bool,
    pub swarm: crate::tui::swarm::SwarmState,

    pub cluster_path: Option<PathBuf>,
    /// Cached host -> routing-tiers map for the fleet fit catalog (#64).
    /// Loaded lazily from cluster.yaml so the render path never does file
    /// I/O; cleared on cluster-context change and after author saves.
    pub fleet_tier_cache: Option<HashMap<String, Vec<String>>>,
    pub controller_port: u16,
    pub router_port: u16,
    pub gateway_key: Option<String>,
    pub worker: bool,
    pub coordinator_label: Option<String>,
}

impl CuttleApp {
    pub fn new(cluster_name: impl Into<String>, reduced_motion: bool) -> Self {
        Self {
            cluster_name: cluster_name.into(),
            depth: detect_depth(),
            reduced_motion,
            view: summarize(&json!({}), &json!({})),
            focus: FocusPane::Models,
            drawer_tab: DrawerTab::Inspector,
            narrow_drawer_open: false,
            fleet_state: TableState::default(),
            models_state: TableState::default(),
            selected_backend_key: None,
            selected_model_key: None,
            events: Vec::new(),
            decisions: Vec::new(),
            drawer_scroll: 0,
            prev_backend_states: HashMap::new(),
            last_telemetry: json!({}),
            last_bench: HashMap::new(),
            pulse_phase: 0.0,
            booted: false,
            last_poll_ok_epoch: None,
            last_snapshot_ts: None,
            poll_error: None,
            ribbon: ChromatophoreRibbon::new(reduced_motion),
            effects: EffectsEngine::new(reduced_motion),
            modal: None,
            active_download: None,
            toast: None,
            last_unloaded: None,
            last_click: None,
            layout: LayoutCache::default(),
            should_quit: false,
            metrics_mode: false,
            metrics_target_idx: 0,
            metrics_display_tps: 0.0,
            swarm_mode: false,
            swarm: crate::tui::swarm::SwarmState::new(reduced_motion),
            cluster_path: None,
            fleet_tier_cache: None,
            controller_port: 8099,
            router_port: 4000,
            gateway_key: None,
            worker: false,
            coordinator_label: None,
        }
    }

    pub fn set_cluster_context(
        &mut self,
        cluster_path: Option<PathBuf>,
        controller_port: u16,
        router_port: u16,
        gateway_key: Option<String>,
    ) {
        self.cluster_path = cluster_path;
        self.fleet_tier_cache = None;
        self.controller_port = controller_port;
        self.router_port = router_port;
        self.gateway_key = gateway_key;
    }

    pub fn open_author_modal(&mut self, initial_focus: AuthorFocus) -> Option<AppAction> {
        let selected = if initial_focus == AuthorFocus::Discovered {
            None
        } else {
            self.selected_model().map(|m| m.name.clone())
        };
        let mut state = AuthorState::open(
            self.cluster_path.clone(),
            &self.view,
            selected.as_deref(),
            initial_focus,
        );
        state.loading_discovery = true;
        self.modal = Some(Modal::Author(Box::new(state)));
        Some(AppAction::DiscoverModels)
    }

    pub fn open_browser_modal(&mut self) -> Option<AppAction> {
        if let Some(dl) = &self.active_download {
            let state = BrowserState::resume_download(
                self.cluster_path.clone(),
                &self.view,
                self.controller_port,
                self.router_port,
                self.gateway_key.clone(),
                dl.plan.clone(),
                dl.progress.clone(),
            );
            self.modal = Some(Modal::Browser(Box::new(state)));
            return None;
        }
        let mut state = BrowserState::open(
            self.cluster_path.clone(),
            &self.view,
            self.controller_port,
            self.router_port,
            self.gateway_key.clone(),
        );
        state.searching = true;
        self.modal = Some(Modal::Browser(Box::new(state)));
        Some(AppAction::BrowserSearch(String::new()))
    }

    pub fn handle_browser_progress(&mut self, work_id: u64, progress: DownloadProgress) {
        if let Some(dl) = &mut self.active_download {
            if dl.work_id.is_none() || dl.work_id == Some(work_id) {
                dl.progress = progress.clone();
                let label = match progress.phase_step {
                    0 if progress.total_bytes > 0 => {
                        let pct = ((progress.downloaded_bytes as f64 / progress.total_bytes as f64)
                            * 100.0)
                            .clamp(0.0, 100.0);
                        format!("installing {} ({pct:.0}%)", dl.plan.model_alias)
                    }
                    1 => format!("placing {}", dl.plan.model_alias),
                    2 => format!("verifying {}", dl.plan.model_alias),
                    _ => format!("installing {}", dl.plan.model_alias),
                };
                self.ribbon.update_label(work_id, label);
            }
        }
        if let Some(Modal::Browser(state)) = &mut self.modal {
            state.update_progress(progress);
        }
    }

    pub fn clear_active_download(&mut self, work_id: u64) {
        if let Some(dl) = &self.active_download {
            if dl.work_id.is_none() || dl.work_id == Some(work_id) {
                self.active_download = None;
            }
        }
    }

    fn toggle_metrics(&mut self) {
        self.metrics_mode = !self.metrics_mode;
    }

    fn toggle_swarm(&mut self) {
        self.swarm_mode = !self.swarm_mode;
        if self.swarm_mode {
            self.metrics_mode = false;
        }
    }

    fn cycle_metrics_target(&mut self, delta: isize) {
        let n = metrics::target_count(self) as isize;
        let cur = (self.metrics_target_idx as isize).min(n - 1);
        self.metrics_target_idx = (cur + delta).rem_euclid(n) as usize;
    }

    pub fn push_event(&mut self, msg: impl Into<String>) {
        let stamp = Local::now().format("%H:%M:%S");
        self.events.push(format!("{stamp}  {}", msg.into()));
        if self.events.len() > 200 {
            self.events.remove(0);
        }
    }

    pub fn set_toast(&mut self, level: ToastLevel, msg: impl Into<String>) {
        self.toast = Some(Toast {
            level,
            msg: msg.into(),
            expires_at: Instant::now() + Duration::from_secs(4),
        });
    }

    pub fn tick(&mut self, dt: Duration) {
        self.ribbon.tick(dt.as_secs_f32());
        self.swarm.tick(dt);
        let ms = dt.as_secs_f64() * 1000.0;
        self.swarm.frame_ms_ema = if self.swarm.frame_ms_ema <= 0.0 {
            ms
        } else {
            self.swarm.frame_ms_ema * 0.9 + ms * 0.1
        };
        if !self.reduced_motion {
            self.pulse_phase =
                (self.pulse_phase + dt.as_secs_f32() * 3.0) % std::f32::consts::TAU;
        }
        if let Some(t) = &self.toast {
            if Instant::now() >= t.expires_at {
                self.toast = None;
            }
        }
        if self.metrics_target_idx >= metrics::target_count(self) {
            self.metrics_target_idx = 0;
        }
        let target = metrics::spotlight(self).live_tps.max(0.0);
        let diff = target - self.metrics_display_tps;
        if self.reduced_motion || diff.abs() < 0.2 {
            self.metrics_display_tps = target;
        } else {
            let alpha = 1.0 - (-dt.as_secs_f64() * 6.0).exp();
            self.metrics_display_tps += diff * alpha;
        }
    }

    pub fn apply_telemetry_json(&mut self, telemetry: Value) {
        if telemetry.as_object().is_some_and(|o| !o.is_empty()) {
            self.last_telemetry = telemetry;
            apply_telemetry(&mut self.view, &self.last_telemetry);
        }
    }

    pub fn apply_poll(&mut self, ctl: Value, health: Value, decisions: Vec<DecisionEntry>) {
        // A failed poll must not replace the last good view with an empty one;
        // keep the numbers on screen and surface "reconnecting" in the header.
        if let Some(err) = ctl.get("error").and_then(|v| v.as_str()) {
            if self.poll_error.is_none() {
                self.push_event(format!("controller unreachable — reconnecting ({err})"));
            }
            self.poll_error = Some(err.to_string());
            return;
        }
        self.poll_error = None;
        self.last_poll_ok_epoch = Some(now_epoch_secs());
        if let Some(ts) = ctl.get("ts").and_then(|v| v.as_f64()) {
            self.last_snapshot_ts = Some(ts);
        }

        let mut new_view = summarize(&ctl, &health);
        if self.last_telemetry.as_object().is_some_and(|o| !o.is_empty()) {
            apply_telemetry(&mut new_view, &self.last_telemetry);
        }
        self.decisions = decisions;

        for (idx, b) in new_view.backends.iter().enumerate() {
            if let Some(before) = self.prev_backend_states.get(&b.key) {
                if before != &b.state_word {
                    self.push_event(format!("{}: {} → {}", b.key, before, b.state_word));
                    if self.layout.fleet_body.height > 1 {
                        let row_y = self.layout.fleet_body.y + 1 + idx as u16;
                        if row_y < self.layout.fleet_body.y + self.layout.fleet_body.height {
                            let row_rect = Rect::new(
                                self.layout.fleet_body.x,
                                row_y,
                                self.layout.fleet_body.width,
                                1,
                            );
                            let c = color_or_reset(state_token(&b.state_word), self.depth);
                            self.effects.fire_row_flash(row_rect, c);
                        }
                    }
                }
            }
            self.prev_backend_states
                .insert(b.key.clone(), b.state_word.clone());
        }

        if !self.booted {
            self.booted = true;
            self.push_event(format!(
                "watching {} backends · decisioning {}",
                new_view.summary.total_backends, new_view.summary.decisioning
            ));
        }

        let swarm_rows: Vec<RecentRequestRow> = new_view.telemetry.recent_requests.clone();
        self.view = new_view;
        self.restore_selections();
        self.swarm.ingest(&swarm_rows);
    }

    fn restore_selections(&mut self) {
        if self.view.models.is_empty() {
            self.models_state.select(None);
            self.selected_model_key = None;
        } else {
            let idx = self
                .selected_model_key
                .as_ref()
                .and_then(|k| self.view.models.iter().position(|m| &m.key == k))
                .unwrap_or_else(|| {
                    self.models_state
                        .selected()
                        .unwrap_or(0)
                        .min(self.view.models.len() - 1)
                });
            self.models_state.select(Some(idx));
            self.selected_model_key = Some(self.view.models[idx].key.clone());
        }

        if self.view.backends.is_empty() {
            self.fleet_state.select(None);
            self.selected_backend_key = None;
        } else {
            let idx = self
                .selected_backend_key
                .as_ref()
                .and_then(|k| self.view.backends.iter().position(|b| &b.key == k))
                .unwrap_or_else(|| {
                    self.fleet_state
                        .selected()
                        .unwrap_or(0)
                        .min(self.view.backends.len() - 1)
                });
            self.fleet_state.select(Some(idx));
            self.selected_backend_key = Some(self.view.backends[idx].key.clone());
        }
    }

    pub fn selected_model(&self) -> Option<&ModelRow> {
        let idx = self.models_state.selected()?;
        self.view.models.get(idx)
    }

    pub fn selected_backend(&self) -> Option<&BackendRow> {
        let idx = self.fleet_state.selected()?;
        self.view.backends.get(idx)
    }

    /// One `HostHardwareSpec` per live fleet host, from controller backend
    /// rows plus node vitals (#64). `memory_gb` is the host's usable budget:
    /// node RAM total when known, else the largest backend `max_gb`. Hosts
    /// only appear when the controller reports backends for them.
    fn fleet_host_specs(&self) -> Vec<crate::fit::HostHardwareSpec> {
        let mut names: Vec<String> = Vec::new();
        for b in &self.view.backends {
            if b.host != "cloud" && !names.iter().any(|n| n == &b.host) {
                names.push(b.host.clone());
            }
        }
        names
            .into_iter()
            .map(|host| {
                let backends: Vec<String> = self
                    .view
                    .backends
                    .iter()
                    .filter(|b| b.host == host)
                    .map(|b| b.backend.clone())
                    .collect();
                let budget_gb = self
                    .view
                    .backends
                    .iter()
                    .filter(|b| b.host == host)
                    .filter_map(|b| b.max_gb)
                    .fold(0.0f64, f64::max);
                let node = self.view.nodes.iter().find(|n| n.host == host);
                crate::fit::HostHardwareSpec {
                    name: host,
                    os: node.map(|n| n.os.clone()).unwrap_or_default(),
                    chip: node.and_then(|n| n.chip.clone().or_else(|| n.gpu_name.clone())),
                    gpu: node.and_then(|n| n.gpu_name.clone()),
                    memory_gb: node
                        .and_then(|n| n.mem_total_gb)
                        .filter(|v| *v > 0.0)
                        .unwrap_or(budget_gb),
                    ceiling_gb: None,
                    memory_bandwidth_gbps: None,
                    hardware_profile: None,
                    backends,
                    unified_memory: None,
                    gpu_backend: None,
                }
            })
            .collect()
    }

    /// host -> routing tiers that host's models already serve, in cluster
    /// tier order (#64). Derived from cluster.yaml `routing.tiers` crossed
    /// with live model placements; empty without a cluster file.
    fn load_fleet_tier_map(&self) -> HashMap<String, Vec<String>> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        let Some(path) = self.cluster_path.as_deref() else {
            return map;
        };
        let Ok(site) = crate::schema::load_site(path) else {
            return map;
        };
        let Some(tiers) = site
            .routing_map()
            .and_then(|r| r.get(serde_yaml_ng::Value::from("tiers")))
            .and_then(|v| v.as_mapping())
        else {
            return map;
        };
        // (model name, tier) pairs in cluster tier order.
        let mut tiered_models: Vec<(String, String)> = Vec::new();
        for (tier_key, models) in tiers {
            let Some(tier_name) = tier_key.as_str() else { continue };
            let Some(seq) = models.as_sequence() else { continue };
            for m in seq {
                if let Some(name) = m.as_str() {
                    tiered_models.push((name.to_string(), tier_name.to_string()));
                }
            }
        }
        for row in &self.view.models {
            for (model_name, tier_name) in &tiered_models {
                if row.name == *model_name || row.model_id == *model_name {
                    let entry = map.entry(row.host.clone()).or_default();
                    if !entry.iter().any(|t| t == tier_name) {
                        entry.push(tier_name.clone());
                    }
                }
            }
        }
        map
    }

    /// Fleet fit recommendations for the selected model (#64): one entry per
    /// host, ranked by usable memory. Empty when no model is selected, its
    /// size is unknown, no hosts are live, or a modal covers the list.
    fn fleet_fit_recommendations(&mut self) -> Vec<crate::fit::FleetFitRecommendation> {
        if self.modal.is_some() {
            return Vec::new();
        }
        let (model_id, size_gb) = match self.selected_model() {
            Some(m) => (m.model_id.clone(), m.memory_gb),
            None => return Vec::new(),
        };
        let Some(size_gb) = size_gb else {
            return Vec::new();
        };
        let hosts = self.fleet_host_specs();
        if hosts.is_empty() {
            return Vec::new();
        }
        let tiers = if let Some(cached) = &self.fleet_tier_cache {
            cached.clone()
        } else {
            let map = self.load_fleet_tier_map();
            self.fleet_tier_cache = Some(map.clone());
            map
        };
        crate::fit::recommend_fleet_fits(&model_id, size_gb, &hosts, &tiers)
    }

    /// Render fleet fit recommendations as one truncated line per host for
    /// the models pane footer (#64).
    fn fleet_fit_lines(&mut self, width: u16) -> Vec<Line<'static>> {
        let recs = self.fleet_fit_recommendations();
        if recs.is_empty() || width < 8 {
            return Vec::new();
        }
        let d = self.depth;
        recs.iter()
            .map(|r| {
                let tier_txt = if r.tier.is_empty() { "—" } else { r.tier.as_str() };
                let glyph = if r.fits { "✓" } else { "✗" };
                let mut line = format!("fit ▸ {} [{}] {} {}", r.host, tier_txt, glyph, r.reason);
                if line.chars().count() > width as usize {
                    line = format!(
                        "{}…",
                        line.chars().take(width.saturating_sub(1) as usize).collect::<String>()
                    );
                }
                Line::from(Span::styled(
                    line,
                    Style::default().fg(color_or_reset(
                        if r.fits { Token::Text } else { Token::Gold },
                        d,
                    )),
                ))
            })
            .collect()
    }

    fn move_models(&mut self, delta: isize) {
        let len = self.view.models.len();
        if len == 0 {
            return;
        }
        let cur = self.models_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
        self.models_state.select(Some(next));
        self.selected_model_key = Some(self.view.models[next].key.clone());
    }

    fn move_fleet(&mut self, delta: isize) {
        let len = self.view.backends.len();
        if len == 0 {
            return;
        }
        let cur = self.fleet_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
        self.fleet_state.select(Some(next));
        self.selected_backend_key = Some(self.view.backends[next].key.clone());
    }

    fn move_focused(&mut self, delta: isize) {
        match self.focus {
            FocusPane::Models => self.move_models(delta),
            FocusPane::Fleet => self.move_fleet(delta),
            FocusPane::Drawer => {
                let next = (self.drawer_scroll as isize + delta).max(0) as usize;
                self.drawer_scroll = next;
            }
        }
    }

    fn execute_palette_cmd(&mut self, name: &str) -> Option<AppAction> {
        if self.worker
            && matches!(
                name,
                "reload"
                    | "bench"
                    | "route"
                    | "discover"
                    | "author"
                    | "browse"
                    | "get"
                    | "dashboard"
                    | "gateway"
                    | "local-toggle"
                    | "local-on"
                    | "local-off"
            )
        {
            self.set_toast(
                ToastLevel::Warn,
                "not available from a worker — run it on the coordinator",
            );
            return None;
        }
        match name {
            "load" => self.request_load_selected(),
            "unload" => self.request_unload_selected(false),
            "force-unload" => self.request_unload_selected(true),
            "sweep" => Some(AppAction::Sweep),
            "probe" => Some(AppAction::Probe),
            "unload-all" => {
                self.modal = Some(Modal::ConfirmUnloadAll);
                None
            }
            "reload" => Some(AppAction::Reload),
            "inspector" => {
                self.set_drawer_tab(DrawerTab::Inspector, false);
                None
            }
            "decisions" => {
                self.set_drawer_tab(DrawerTab::Decisions, true);
                None
            }
            "events" => {
                self.set_drawer_tab(DrawerTab::Events, true);
                None
            }
            "live" => {
                self.set_drawer_tab(DrawerTab::Live, true);
                None
            }
            "nodes" => {
                self.set_drawer_tab(DrawerTab::Nodes, true);
                None
            }
            "bench" => self.selected_model().map(|m| AppAction::Bench(m.name.clone())),
            "route" => {
                self.modal = Some(Modal::RouteTest {
                    query: String::new(),
                    pending: false,
                    result: None,
                    error: None,
                });
                None
            }
            "discover" => self.open_author_modal(AuthorFocus::Discovered),
            "author" => self.open_author_modal(AuthorFocus::Tiers),
            "browse" | "get" => self.open_browser_modal(),
            "dashboard" => Some(AppAction::OpenDashboard),
            "gateway" => Some(AppAction::OpenGateway),
            "local-toggle" => Some(AppAction::ToggleLocalOnly(!self.view.local_only)),
            "local-on" => Some(AppAction::ToggleLocalOnly(true)),
            "local-off" => Some(AppAction::ToggleLocalOnly(false)),
            "metrics" => {
                self.toggle_metrics();
                if self.metrics_mode {
                    self.swarm_mode = false;
                }
                None
            }
            "swarm" => {
                self.toggle_swarm();
                None
            }
            "help" => {
                self.modal = Some(Modal::Help);
                None
            }
            "quit" => {
                self.should_quit = true;
                None
            }
            _ => None,
        }
    }

    fn set_drawer_tab(&mut self, tab: DrawerTab, open_narrow: bool) {
        if self.drawer_tab != tab {
            self.drawer_tab = tab;
            self.drawer_scroll = 0;
        }
        if open_narrow {
            self.narrow_drawer_open = true;
        }
    }

    fn request_load_selected(&mut self) -> Option<AppAction> {
        let Some(m) = self.selected_model().cloned() else {
            self.set_toast(ToastLevel::Warn, "no model selected");
            return None;
        };
        if m.backend == "cloud" {
            self.set_toast(ToastLevel::Ok, "cloud models are always available (b to bench)");
            return None;
        }
        Some(AppAction::Load(m.name))
    }

    fn request_unload_selected(&mut self, force: bool) -> Option<AppAction> {
        let Some(m) = self.selected_model().cloned() else {
            self.set_toast(ToastLevel::Warn, "no model selected");
            return None;
        };
        if m.backend == "cloud" {
            self.set_toast(ToastLevel::Warn, "cloud models cannot be unloaded locally");
            return None;
        }
        if force {
            Some(AppAction::ForceUnload(m.name))
        } else {
            Some(AppAction::Unload(m.name))
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return None;
        }

        if let Some(modal) = self.modal.take() {
            match modal {
                Modal::Help => match key.code {
                    KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter => {
                        return None;
                    }
                    _ => {
                        self.modal = Some(Modal::Help);
                        return None;
                    }
                },
                Modal::ConfirmUnloadAll => match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                        return Some(AppAction::UnloadAll);
                    }
                    _ => return None,
                },
                Modal::RouteTest {
                    mut query,
                    pending,
                    result,
                    error,
                } => match key.code {
                    KeyCode::Esc => return None,
                    KeyCode::Backspace => {
                        if !pending {
                            query.pop();
                        }
                        self.modal = Some(Modal::RouteTest {
                            query,
                            pending,
                            result,
                            error,
                        });
                        return None;
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if !pending {
                            query.clear();
                        }
                        self.modal = Some(Modal::RouteTest {
                            query,
                            pending,
                            result,
                            error,
                        });
                        return None;
                    }
                    KeyCode::Char(c)
                        if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        if !pending {
                            query.push(c);
                        }
                        self.modal = Some(Modal::RouteTest {
                            query,
                            pending,
                            result,
                            error,
                        });
                        return None;
                    }
                    KeyCode::Enter => {
                        if !pending && !query.trim().is_empty() {
                            let q = query.clone();
                            self.modal = Some(Modal::RouteTest {
                                query,
                                pending: true,
                                result: None,
                                error: None,
                            });
                            return Some(AppAction::RouteTest(q));
                        }
                        self.modal = Some(Modal::RouteTest {
                            query,
                            pending,
                            result,
                            error,
                        });
                        return None;
                    }
                    _ => {
                        self.modal = Some(Modal::RouteTest {
                            query,
                            pending,
                            result,
                            error,
                        });
                        return None;
                    }
                },
                Modal::Palette { mut query, mut selected } => match key.code {
                    KeyCode::Esc => return None,
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        self.modal = Some(Modal::Palette { query, selected });
                        return None;
                    }
                    KeyCode::Down => {
                        let hits = palette::fuzzy(&query);
                        if !hits.is_empty() {
                            selected = (selected + 1).min(hits.len() - 1);
                        }
                        self.modal = Some(Modal::Palette { query, selected });
                        return None;
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        self.modal = Some(Modal::Palette { query, selected: 0 });
                        return None;
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        query.clear();
                        self.modal = Some(Modal::Palette { query, selected: 0 });
                        return None;
                    }
                    KeyCode::Char(c)
                        if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        query.push(c);
                        self.modal = Some(Modal::Palette { query, selected: 0 });
                        return None;
                    }
                    KeyCode::Enter => {
                        let hits = palette::fuzzy(&query);
                        if let Some(cmd) = hits.get(selected) {
                            let cname = cmd.name;
                            return self.execute_palette_cmd(cname);
                        }
                        return None;
                    }
                    _ => {
                        self.modal = Some(Modal::Palette { query, selected });
                        return None;
                    }
                },
                Modal::Author(mut state) => {
                    let cmd = state.handle_key(key);
                    match cmd {
                        Some(AuthorCommand::Close) => return None,
                        Some(AuthorCommand::RefreshDiscovery) => {
                            self.modal = Some(Modal::Author(state));
                            return Some(AppAction::DiscoverModels);
                        }
                        Some(AuthorCommand::SaveAndApply {
                            cluster_path,
                            draft_value,
                            summary,
                        }) => {
                            self.modal = Some(Modal::Author(state));
                            return Some(AppAction::AuthorSaveApply {
                                cluster_path,
                                draft_value,
                                summary,
                            });
                        }
                        None => {
                            self.modal = Some(Modal::Author(state));
                            return None;
                        }
                    }
                }
                Modal::Browser(mut state) => {
                    let cmd = state.handle_key(key);
                    match cmd {
                        Some(BrowserCommand::Close) => return None,
                        Some(BrowserCommand::Search(q)) => {
                            self.modal = Some(Modal::Browser(state));
                            return Some(AppAction::BrowserSearch(q));
                        }
                        Some(BrowserCommand::ConfirmInstall(plan)) => {
                            self.active_download = Some(ActiveDownload {
                                work_id: None,
                                plan: plan.clone(),
                                progress: DownloadProgress {
                                    downloaded_bytes: 0,
                                    total_bytes: plan.download_bytes,
                                    bytes_per_sec: 0.0,
                                    status: "Preparing download & engine check...".into(),
                                    phase_step: 0,
                                },
                            });
                            self.modal = Some(Modal::Browser(state));
                            return Some(AppAction::BrowserInstall(plan));
                        }
                        None => {
                            self.modal = Some(Modal::Browser(state));
                            return None;
                        }
                    }
                }
            }
        }

        if key.code == KeyCode::Char('m') {
            self.toggle_metrics();
            if self.metrics_mode {
                self.swarm_mode = false;
            }
            return None;
        }
        if key.code == KeyCode::Char('s') && !self.modal.is_some() {
            self.toggle_swarm();
            return None;
        }
        if self.swarm_mode {
            if key.code == KeyCode::Esc {
                self.swarm_mode = false;
                return None;
            }
            return None;
        }
        if self.metrics_mode {
            match key.code {
                KeyCode::Esc => {
                    self.metrics_mode = false;
                    return None;
                }
                KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('[') => {
                    self.cycle_metrics_target(-1);
                    return None;
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Char(']') => {
                    self.cycle_metrics_target(1);
                    return None;
                }
                KeyCode::Char('b') => {
                    return match metrics::bench_target(self) {
                        Some(m) => Some(AppAction::Bench(m)),
                        None => {
                            self.set_toast(ToastLevel::Warn, "no local model to bench");
                            None
                        }
                    };
                }
                KeyCode::Char('q')
                | KeyCode::Char('t')
                | KeyCode::Char('p')
                | KeyCode::Char('s')
                | KeyCode::Char('r')
                | KeyCode::Char(':')
                | KeyCode::Char('?') => {}
                _ => return None,
            }
        }

        if self.worker {
            let blocked = match key.code {
                KeyCode::Char('b') => Some("bench"),
                KeyCode::Char('t') => Some("route test"),
                KeyCode::Char('r') => Some("reload"),
                KeyCode::Char('O') => Some("local-only mode"),
                KeyCode::Char('D') => Some("discover"),
                KeyCode::Char('a') => Some("authoring"),
                KeyCode::Char('f') | KeyCode::Char('H') => Some("model downloads"),
                _ => None,
            };
            if let Some(what) = blocked {
                self.set_toast(
                    ToastLevel::Warn,
                    format!("{what} is not available from a worker — run it on the coordinator"),
                );
                return None;
            }
        }

        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                None
            }
            KeyCode::Tab => {
                self.focus = match self.focus {
                    FocusPane::Models => FocusPane::Fleet,
                    FocusPane::Fleet => FocusPane::Drawer,
                    FocusPane::Drawer => FocusPane::Models,
                };
                None
            }
            KeyCode::BackTab => {
                self.focus = match self.focus {
                    FocusPane::Models => FocusPane::Drawer,
                    FocusPane::Fleet => FocusPane::Models,
                    FocusPane::Drawer => FocusPane::Fleet,
                };
                None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_focused(-1);
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_focused(1);
                None
            }
            KeyCode::Home | KeyCode::Char('g') => {
                match self.focus {
                    FocusPane::Models => self.move_models(-(self.view.models.len() as isize)),
                    FocusPane::Fleet => self.move_fleet(-(self.view.backends.len() as isize)),
                    FocusPane::Drawer => self.drawer_scroll = 0,
                }
                None
            }
            KeyCode::End | KeyCode::Char('G') => {
                match self.focus {
                    FocusPane::Models => self.move_models(self.view.models.len() as isize),
                    FocusPane::Fleet => self.move_fleet(self.view.backends.len() as isize),
                    FocusPane::Drawer => self.drawer_scroll = usize::MAX / 2,
                }
                None
            }
            KeyCode::Char('1') => {
                self.set_drawer_tab(DrawerTab::Inspector, false);
                None
            }
            KeyCode::Char('2') => {
                self.set_drawer_tab(DrawerTab::Decisions, true);
                None
            }
            KeyCode::Char('3') => {
                self.set_drawer_tab(DrawerTab::Events, true);
                None
            }
            KeyCode::Char('4') => {
                self.set_drawer_tab(DrawerTab::Live, true);
                None
            }
            KeyCode::Char('5') => {
                self.set_drawer_tab(DrawerTab::Nodes, true);
                None
            }
            KeyCode::Char('b') => match self.selected_model() {
                Some(m) => Some(AppAction::Bench(m.name.clone())),
                None => {
                    self.set_toast(ToastLevel::Warn, "no model selected");
                    None
                }
            },
            KeyCode::Char('t') => {
                self.modal = Some(Modal::RouteTest {
                    query: String::new(),
                    pending: false,
                    result: None,
                    error: None,
                });
                None
            }
            KeyCode::Char('d') => {
                if self.drawer_tab == DrawerTab::Decisions && self.narrow_drawer_open {
                    self.narrow_drawer_open = false;
                    self.set_drawer_tab(DrawerTab::Inspector, false);
                } else {
                    self.set_drawer_tab(DrawerTab::Decisions, true);
                }
                None
            }
            KeyCode::Enter => {
                if self.focus == FocusPane::Models {
                    if let Some(m) = self.selected_model().cloned() {
                        if m.backend == "cloud" {
                            self.set_toast(
                                ToastLevel::Ok,
                                "cloud models are always available (b to bench)",
                            );
                            return None;
                        }
                        if m.is_loaded {
                            self.set_toast(ToastLevel::Ok, format!("{} already loaded", m.name));
                            return None;
                        }
                        return Some(AppAction::Load(m.name));
                    }
                } else if self.focus == FocusPane::Fleet {
                    return Some(AppAction::Probe);
                }
                None
            }
            KeyCode::Char('l') => self.request_load_selected(),
            KeyCode::Char('u') => self.request_unload_selected(false),
            KeyCode::Char('U') => self.request_unload_selected(true),
            KeyCode::Char('z') => {
                let Some((model, ts)) = self.last_unloaded.take() else {
                    self.set_toast(ToastLevel::Warn, "nothing to undo");
                    return None;
                };
                if ts.elapsed() > Duration::from_secs(5) {
                    self.set_toast(ToastLevel::Warn, "undo window expired");
                    return None;
                }
                Some(AppAction::Load(model))
            }
            KeyCode::Char('s') => Some(AppAction::Sweep),
            KeyCode::Char('p') => Some(AppAction::Probe),
            KeyCode::Char('r') => Some(AppAction::Reload),
            KeyCode::Char('O') => Some(AppAction::ToggleLocalOnly(!self.view.local_only)),
            KeyCode::Char('D') => self.open_author_modal(AuthorFocus::Discovered),
            KeyCode::Char('a') => self.open_author_modal(AuthorFocus::Tiers),
            KeyCode::Char('f') | KeyCode::Char('H') => self.open_browser_modal(),
            KeyCode::Char(':') => {
                self.modal = Some(Modal::Palette {
                    query: String::new(),
                    selected: 0,
                });
                None
            }
            KeyCode::Char('?') => {
                self.modal = Some(Modal::Help);
                None
            }
            _ => None,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        if self.modal.is_some() || self.metrics_mode || self.swarm_mode {
            return None;
        }
        let col = mouse.column;
        let row = mouse.row;
        let in_rect = |r: Rect| {
            col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
        };

        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if in_rect(self.layout.models_body) {
                    self.move_models(-1);
                } else if in_rect(self.layout.fleet_body) {
                    self.move_fleet(-1);
                } else {
                    self.drawer_scroll = self.drawer_scroll.saturating_sub(1);
                }
                None
            }
            MouseEventKind::ScrollDown => {
                if in_rect(self.layout.models_body) {
                    self.move_models(1);
                } else if in_rect(self.layout.fleet_body) {
                    self.move_fleet(1);
                } else {
                    self.drawer_scroll = self.drawer_scroll.saturating_add(1);
                }
                None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Drawer tabs
                for &(tab, rect) in &self.layout.drawer_tabs {
                    if in_rect(rect) {
                        self.set_drawer_tab(tab, false);
                        self.focus = FocusPane::Drawer;
                        return None;
                    }
                }
                // Inspector action buttons
                for (action, rect) in &self.layout.action_buttons {
                    if in_rect(*rect) {
                        return Some(action.clone());
                    }
                }
                // Fleet table rows (header row is at y)
                let fb = self.layout.fleet_body;
                if in_rect(fb) && row > fb.y {
                    self.focus = FocusPane::Fleet;
                    let idx = self.fleet_state.offset() + (row - (fb.y + 1)) as usize;
                    if idx < self.view.backends.len() {
                        self.fleet_state.select(Some(idx));
                        self.selected_backend_key = Some(self.view.backends[idx].key.clone());
                    }
                    return None;
                }
                // Models table rows (header row is at y)
                let mb = self.layout.models_body;
                if in_rect(mb) && row > mb.y {
                    self.focus = FocusPane::Models;
                    let idx = self.models_state.offset() + (row - (mb.y + 1)) as usize;
                    if idx < self.view.models.len() {
                        self.models_state.select(Some(idx));
                        let m = self.view.models[idx].clone();
                        self.selected_model_key = Some(m.key.clone());

                        let now = Instant::now();
                        if let Some((prev_idx, prev_ts)) = self.last_click {
                            if prev_idx == idx
                                && now.duration_since(prev_ts)
                                    <= Duration::from_millis(DOUBLE_CLICK_MS)
                            {
                                self.last_click = None;
                                if m.backend == "cloud" {
                                    self.set_toast(
                                        ToastLevel::Ok,
                                        "cloud models are always available (b to bench)",
                                    );
                                    return None;
                                }
                                return if m.is_loaded {
                                    Some(AppAction::Unload(m.name))
                                } else {
                                    Some(AppAction::Load(m.name))
                                };
                            }
                        }
                        self.last_click = Some((idx, now));
                    }
                    return None;
                }
                None
            }
            _ => None,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, elapsed: Duration) {
        let area = frame.area();
        let d = self.depth;
        let bg = color_or_reset(Token::Ink, d);
        frame.render_widget(Block::default().style(Style::default().bg(bg)), area);

        if self.swarm_mode {
            swarm::render_colony(self, frame, area);
            if self.modal.is_some() {
                self.render_modal(frame, area);
            }
            if let Some(toast) = &self.toast {
                self.render_toast(frame, area, toast.clone());
            }
            return;
        }

        if self.metrics_mode {
            metrics::render_cockpit(self, frame, area);
            if self.modal.is_some() {
                self.render_modal(frame, area);
            }
            if let Some(toast) = &self.toast {
                self.render_toast(frame, area, toast.clone());
            }
            return;
        }

        let fleet_height = (self.view.backends.len() as u16 + 3).clamp(4, 8);
        let narrow = area.width < RAIL_MIN_WIDTH;

        let mut v_constraints = vec![
            Constraint::Length(1),
            Constraint::Length(fleet_height),
            Constraint::Min(6),
        ];
        if narrow && self.narrow_drawer_open {
            v_constraints.push(Constraint::Length(8));
        }
        v_constraints.push(Constraint::Length(1));

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(v_constraints)
            .split(area);

        self.render_header(frame, chunks[0]);
        self.render_fleet(frame, chunks[1]);

        self.layout.drawer_tabs.clear();
        self.layout.action_buttons.clear();

        if narrow {
            self.render_models(frame, chunks[2]);
            if self.narrow_drawer_open {
                self.render_drawer(frame, chunks[3]);
                self.render_footer(frame, chunks[4]);
            } else {
                self.render_footer(frame, chunks[3]);
            }
        } else {
            let body = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
                .split(chunks[2]);

            let models_needed = (self.view.models.len() as u16 + 3).clamp(6, body[0].height);
            let has_cluster_data = !self.view.nodes.is_empty()
                || self.view.cluster_vitals.mem_total_gb > 0.0
                || !self.view.telemetry.cluster_tps_history.is_empty();
            if body[0].height >= models_needed + 8 && has_cluster_data {
                let left_parts = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(models_needed.min(body[0].height.saturating_sub(8))),
                        Constraint::Min(8),
                    ])
                    .split(body[0]);
                self.render_models(frame, left_parts[0]);
                self.render_cluster_vitals_pane(frame, left_parts[1]);
            } else {
                self.render_models(frame, body[0]);
            }

            if self.drawer_tab == DrawerTab::Inspector && body[1].height >= 28 {
                let live_h = (body[1].height.saturating_sub(19)).clamp(7, 13);
                let right_parts = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Min(19), Constraint::Length(live_h)])
                    .split(body[1]);
                self.render_drawer(frame, right_parts[0]);
                self.render_live_mini_pane(frame, right_parts[1]);
            } else {
                self.render_drawer(frame, body[1]);
            }
            self.render_footer(frame, chunks[3]);
        }

        self.effects.process(elapsed, frame.buffer_mut(), area);

        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
        if let Some(toast) = &self.toast {
            self.render_toast(frame, area, toast.clone());
        }
    }

    fn border_style(&self, pane: FocusPane) -> Style {
        let tok = if self.focus == pane {
            Token::BorderFocus
        } else {
            Token::BorderDim
        };
        Style::default().fg(color_or_reset(tok, self.depth))
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let mut left_spans = vec![
            Span::styled(
                " cuttle",
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" · {} ", self.cluster_name),
                Style::default().fg(color_or_reset(Token::Muted, d)),
            ),
        ];
        if self.view.local_only {
            left_spans.push(Span::styled(
                "[local-only · cloud disabled]  ",
                Style::default()
                    .fg(color_or_reset(Token::Gold, d))
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            left_spans.push(Span::raw("  "));
        }
        left_spans.extend(self.ribbon.render_spans(d));

        let t = &self.view.telemetry;
        let spark_tail = &t.cluster_tps_history[t.cluster_tps_history.len().saturating_sub(10)..];
        let has_recent_spark = spark_tail.iter().any(|&v| v > 0);
        let mut right_spans = Vec::new();
        if area.width >= 95 && (t.active_count > 0 || has_recent_spark) {
            let spark = sparkline_str(spark_tail, 10);
            if t.active_count > 0 {
                right_spans.push(Span::styled(
                    format!("⚡{} · {:.0} t/s {spark} · ", t.active_count, t.cluster_live_tps),
                    Style::default()
                        .fg(color_or_reset(Token::Chroma, d))
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                right_spans.push(Span::styled(
                    format!("{spark} · "),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ));
            }
        }

        let cv = &self.view.cluster_vitals;
        if area.width >= 115 && cv.mem_total_gb > 0.0 {
            let gpu_part = cv
                .avg_gpu_pct
                .map(|g| format!(" · GPU {g:.0}%"))
                .unwrap_or_default();
            let vram_tok = if cv.avg_gpu_pct.is_some_and(|g| g >= 50.0) {
                Token::Chroma
            } else {
                Token::Biolume
            };
            right_spans.push(Span::styled(
                format!("RAM {:.0}/{:.0}G{gpu_part} · ", cv.mem_used_gb, cv.mem_total_gb),
                Style::default().fg(color_or_reset(vram_tok, d)),
            ));
        }

        right_spans.extend(self.poll_status_spans());

        let sum = &self.view.summary;
        let dec_color = color_or_reset(state_token(&sum.decisioning), d);
        right_spans.push(Span::styled(
            format!(
                "{}/{} serving · {:.1} GB · decisioning: ",
                sum.serving, sum.total_backends, sum.total_loaded_gb
            ),
            Style::default().fg(color_or_reset(Token::Text, d)),
        ));
        right_spans.push(Span::styled(
            format!("{} ", sum.decisioning),
            Style::default().fg(dec_color).add_modifier(Modifier::BOLD),
        ));
        let right_line = Line::from(right_spans);

        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(20), Constraint::Length(right_line.width() as u16 + 1)])
            .split(area);

        frame.render_widget(
            Paragraph::new(Line::from(left_spans))
                .style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            cols[0],
        );
        frame.render_widget(
            Paragraph::new(right_line)
                .alignment(Alignment::Right)
                .style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            cols[1],
        );
    }

    /// Header spans describing how fresh the rendered snapshot is: the data
    /// age from the snapshot's own `ts`, a `(stale)` marker once the last
    /// successful poll is older than 2x the poll interval, or "reconnecting"
    /// while the latest poll is failing.
    fn poll_status_spans(&self) -> Vec<Span<'_>> {
        let d = self.depth;
        if self.poll_error.is_some() {
            return vec![Span::styled(
                "⟳ reconnecting · ".to_string(),
                Style::default()
                    .fg(color_or_reset(Token::Magma, d))
                    .add_modifier(Modifier::BOLD),
            )];
        }
        let Some(ts) = self.last_snapshot_ts else {
            return Vec::new();
        };
        let now = now_epoch_secs();
        let age = snapshot_age_secs(ts, now);
        let stale = poll_stale(self.last_poll_ok_epoch, now, POLL_INTERVAL.as_secs_f64());
        vec![Span::styled(
            format!(
                "{}{} · ",
                snapshot_age_label(age),
                if stale { " (stale)" } else { "" }
            ),
            Style::default().fg(color_or_reset(
                if stale { Token::Gold } else { Token::Muted },
                d,
            )),
        )]
    }

    fn memory_bar(&self, b: &BackendRow) -> String {
        let used = b.used_gb.unwrap_or(b.loaded_gb);
        if let Some(max) = b.max_gb.filter(|m| *m > 0.0) {
            let ratio = (used / max).clamp(0.0, 1.0);
            let filled = (ratio * 10.0).round() as usize;
            let bar: String = (0..10)
                .map(|i| if i < filled { '█' } else { '░' })
                .collect();
            format!("[{bar}] {used:.1}/{max:.0} GB")
        } else {
            let filled = if b.loaded_gb > 0.0 { 4 } else { 0 };
            let bar: String = (0..8)
                .map(|i| if i < filled { '█' } else { '░' })
                .collect();
            format!("[{bar}] {:.1} GB", b.loaded_gb)
        }
    }

    fn render_fleet(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let title = format!(" Backends ({}) ", self.view.backends.len());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.border_style(FocusPane::Fleet))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(
                        if self.focus == FocusPane::Fleet {
                            Token::Biolume
                        } else {
                            Token::Text
                        },
                        d,
                    ))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        self.layout.fleet_body = inner;

        let header = Row::new(["BACKEND", "STATE", "MEMORY", "REQ", "LOADED", "PID"])
            .style(
                Style::default()
                    .fg(color_or_reset(Token::Muted, d))
                    .bg(color_or_reset(Token::Abyss, d))
                    .add_modifier(Modifier::BOLD),
            );

        let rows: Vec<Row> = self
            .view
            .backends
            .iter()
            .map(|b| {
                let st_col = color_or_reset(state_token(&b.state_word), d);
                let glyph = state_glyph(&b.state_word);
                let bar = self.memory_bar(b);
                let loaded_str = if b.loaded_models.is_empty() {
                    "-".to_string()
                } else {
                    b.loaded_models.join(", ")
                };
                let pid_str = b
                    .pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string());
                Row::new(vec![
                    Cell::from(b.key.clone()).style(Style::default().fg(color_or_reset(Token::Text, d))),
                    Cell::from(format!("{glyph} {}", b.state_word)).style(Style::default().fg(st_col)),
                    Cell::from(bar).style(Style::default().fg(color_or_reset(Token::Biolume, d))),
                    Cell::from(b.active_requests.to_string())
                        .style(Style::default().fg(color_or_reset(Token::Muted, d))),
                    Cell::from(loaded_str).style(Style::default().fg(color_or_reset(Token::Text, d))),
                    Cell::from(pid_str).style(Style::default().fg(color_or_reset(Token::Muted, d))),
                ])
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(22),
                Constraint::Length(12),
                Constraint::Length(24),
                Constraint::Length(5),
                Constraint::Min(12),
                Constraint::Length(7),
            ],
        )
        .header(header)
        .block(block)
        .row_highlight_style(
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, d))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("› ");

        frame.render_stateful_widget(table, area, &mut self.fleet_state);
    }

    /// Issue #19: measured tok/s window for one model placement, read from
    /// the `/telemetry` snapshot's `measured` array (node keys are
    /// `host/backend` or bare `host`, mirroring fit.rs's placement keys).
    /// Returns `(tps_mean, samples, last_ts)`; None when the placement has
    /// no samples so callers never present a zero as a measurement.
    fn measured_window_for(
        &self,
        model: &str,
        host: &str,
        backend: &str,
    ) -> Option<(f64, usize, f64)> {
        let entries = self.last_telemetry.get("measured")?.as_array()?;
        entries
            .iter()
            .filter(|e| e.get("model").and_then(Value::as_str) == Some(model))
            .filter(|e| {
                e.get("node")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n == host || n == format!("{host}/{backend}"))
            })
            .filter_map(|e| {
                let mean = e.get("tps_mean")?.as_f64()?;
                let samples = e.get("samples")?.as_array()?.len();
                let last_ts = e.get("last_ts").and_then(Value::as_f64).unwrap_or(0.0);
                (samples > 0).then_some((mean, samples, last_ts))
            })
            .max_by(|a, b| a.2.total_cmp(&b.2))
    }

    fn render_models(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let title = format!(" Models ({}) ", self.view.models.len());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.border_style(FocusPane::Models))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(
                        if self.focus == FocusPane::Models {
                            Token::Biolume
                        } else {
                            Token::Text
                        },
                        d,
                    ))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        self.layout.models_body = inner;

        // Fleet fit lines (#64) for the selected model, inline under the table.
        let fit_lines = self.fleet_fit_lines(inner.width);
        let footer_h = (fit_lines.len() as u16).min(inner.height.saturating_sub(4));
        let body = if footer_h > 0 {
            Rect::new(inner.x, inner.y, inner.width, inner.height - footer_h)
        } else {
            inner
        };

        let w = inner.width;
        let show_node = w >= 76;
        let show_peak = w >= 65;
        let show_kv = w >= 90;
        let show_idle = w >= 90;

        let mut hdr_cells = vec!["", "MODEL"];
        if show_node {
            hdr_cells.push("NODE");
        }
        hdr_cells.extend(["SIZE", "BACKEND", "TOK/S"]);
        if show_peak {
            hdr_cells.push("PEAK");
        }
        if show_kv {
            hdr_cells.push("KV%");
        }
        if show_idle {
            hdr_cells.push("IDLE");
        }
        hdr_cells.push("STATUS");

        let header = Row::new(hdr_cells).style(
            Style::default()
                .fg(color_or_reset(Token::Muted, d))
                .bg(color_or_reset(Token::Abyss, d))
                .add_modifier(Modifier::BOLD),
        );

        let pulse_alt = !self.reduced_motion && ((self.pulse_phase as i32) % 2 == 1);
        let rows: Vec<Row> = self
            .view
            .models
            .iter()
            .map(|m| {
                let is_active = m.telemetry.active_streams > 0;
                let st_tok = if is_active {
                    if m.telemetry.live_tps.is_some_and(|t| t > 0.0) {
                        Token::Chroma
                    } else {
                        Token::Gold
                    }
                } else if m.is_loaded {
                    Token::Chroma
                } else {
                    state_token(&m.backend_state)
                };
                let st_col = color_or_reset(st_tok, d);
                let dot = if is_active {
                    if pulse_alt { "◉" } else { "●" }
                } else if m.is_loaded {
                    "●"
                } else {
                    state_glyph(&m.backend_state)
                };
                let mem_str = m
                    .memory_gb
                    .map(|g| format!("{g:.1} GB"))
                    .unwrap_or_else(|| "-".to_string());

                let (tps_text, tps_style) = if is_active {
                    if let Some(live) = m.telemetry.live_tps.filter(|&v| v > 0.0) {
                        let glyph = if pulse_alt { "✦" } else { "⚡" };
                        (
                            format!("{glyph} {live:.1}"),
                            Style::default()
                                .fg(color_or_reset(Token::Chroma, d))
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        (
                            "… prefill".to_string(),
                            Style::default()
                                .fg(color_or_reset(Token::Gold, d))
                                .add_modifier(Modifier::BOLD),
                        )
                    }
                } else if let Some((mean, samples, _)) =
                    self.measured_window_for(&m.name, &m.host, &m.backend)
                {
                    // Issue #19: rolling measured window, labelled with its
                    // sample count; historic averages keep the plain `~` form.
                    let tok = if m.is_loaded { Token::Biolume } else { Token::Muted };
                    (
                        format!("⚡{mean:.0}·{samples}"),
                        Style::default().fg(color_or_reset(tok, d)),
                    )
                } else if let Some(avg) = m.telemetry.avg_tps {
                    let tok = if m.is_loaded { Token::Biolume } else { Token::Muted };
                    (
                        format!("~{avg:.0}"),
                        Style::default().fg(color_or_reset(tok, d)),
                    )
                } else {
                    ("-".to_string(), Style::default().fg(color_or_reset(Token::Muted, d)))
                };

                let status_str = if is_active {
                    format!("serving ({})", m.telemetry.active_streams)
                } else {
                    m.backend_state.clone()
                };

                let mut cells = vec![
                    Cell::from(dot).style(Style::default().fg(st_col)),
                    Cell::from(m.name.clone()).style(Style::default().fg(color_or_reset(Token::Text, d))),
                ];
                if show_node {
                    let is_coordinator = self.view.coordinator.as_deref() == Some(m.host.as_str());
                    let node_text = if is_coordinator {
                        format!("{} ◆", m.host)
                    } else {
                        m.host.clone()
                    };
                    cells.push(
                        Cell::from(node_text).style(Style::default().fg(color_or_reset(
                            if is_active { Token::Text } else { Token::Muted },
                            d,
                        ))),
                    );
                }
                cells.push(Cell::from(mem_str).style(Style::default().fg(color_or_reset(Token::Muted, d))));
                cells.push(
                    Cell::from(m.backend.clone())
                        .style(Style::default().fg(color_or_reset(Token::Biolume, d))),
                );
                cells.push(Cell::from(tps_text).style(tps_style));
                if show_peak {
                    let pk = m
                        .telemetry
                        .max_tps
                        .map(|v| format!("↑{v:.0}"))
                        .unwrap_or_else(|| "-".to_string());
                    let pk_tok = if m.telemetry.max_tps.is_some() {
                        Token::Violet
                    } else {
                        Token::Muted
                    };
                    cells.push(Cell::from(pk).style(Style::default().fg(color_or_reset(pk_tok, d))));
                }
                if show_kv {
                    let kv = m
                        .telemetry
                        .cache_hit_pct
                        .map(|v| format!("{v:.0}%"))
                        .unwrap_or_else(|| "-".to_string());
                    cells.push(
                        Cell::from(kv).style(Style::default().fg(color_or_reset(
                            if m.telemetry.cache_hit_pct.is_some() {
                                Token::Biolume
                            } else {
                                Token::Muted
                            },
                            d,
                        ))),
                    );
                }
                if show_idle {
                    let (idle_txt, idle_tok) = if m.is_loaded {
                        match m.telemetry.eviction_remaining_s {
                            Some(rem) => (
                                format_duration_short(rem),
                                if rem < 120.0 { Token::Gold } else { Token::Muted },
                            ),
                            None => ("-".to_string(), Token::Muted),
                        }
                    } else {
                        ("-".to_string(), Token::Muted)
                    };
                    cells.push(
                        Cell::from(idle_txt).style(Style::default().fg(color_or_reset(idle_tok, d))),
                    );
                }
                cells.push(Cell::from(status_str).style(Style::default().fg(st_col)));
                Row::new(cells)
            })
            .collect();

        let mut constraints = vec![Constraint::Length(2), Constraint::Min(15)];
        if show_node {
            constraints.push(Constraint::Length(9));
        }
        constraints.extend([
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(10),
        ]);
        if show_peak {
            constraints.push(Constraint::Length(7));
        }
        if show_kv {
            constraints.push(Constraint::Length(5));
        }
        if show_idle {
            constraints.push(Constraint::Length(7));
        }
        constraints.push(Constraint::Length(11));

        frame.render_widget(block, area);
        let table = Table::new(rows, constraints)
        .header(header)
        .row_highlight_style(
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, d))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("›");

        frame.render_stateful_widget(table, body, &mut self.models_state);
        if footer_h > 0 {
            let footer_area = Rect::new(inner.x, body.y + body.height, inner.width, footer_h);
            frame.render_widget(Paragraph::new(fit_lines), footer_area);
        }
    }

    fn render_drawer(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.border_style(FocusPane::Drawer));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 2 || inner.width < 10 {
            return;
        }

        let tab_bar = Rect::new(inner.x, inner.y, inner.width, 1);
        let content = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);

        let live_cnt = self.view.telemetry.active_count;
        let compact = inner.width < 66;
        let live_label = if live_cnt > 0 {
            if compact {
                format!("[4]Live({live_cnt})")
            } else {
                format!("[4] Live ({live_cnt})")
            }
        } else if compact {
            "[4]Live".to_string()
        } else {
            "[4] Live".to_string()
        };
        let tabs: Vec<(DrawerTab, String)> = if compact {
            vec![
                (DrawerTab::Inspector, "[1] Inspector".to_string()),
                (DrawerTab::Decisions, "[2]Dec".to_string()),
                (DrawerTab::Events, "[3]Evt".to_string()),
                (DrawerTab::Live, live_label),
                (DrawerTab::Nodes, "[5]Node".to_string()),
            ]
        } else {
            vec![
                (DrawerTab::Inspector, "[1] Inspector".to_string()),
                (DrawerTab::Decisions, "[2] Decisions".to_string()),
                (DrawerTab::Events, "[3] Events".to_string()),
                (DrawerTab::Live, live_label),
                (DrawerTab::Nodes, "[5] Nodes".to_string()),
            ]
        };
        let mut x = tab_bar.x;
        let mut tab_spans = Vec::new();
        for (tab, label) in tabs {
            let active = self.drawer_tab == tab;
            let style = if active {
                Style::default()
                    .fg(color_or_reset(Token::Ink, d))
                    .bg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD)
            } else if tab == DrawerTab::Live && live_cnt > 0 {
                Style::default()
                    .fg(color_or_reset(Token::Chroma, d))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Muted, d))
            };
            let padded_lbl = if !compact || active {
                format!(" {label} ")
            } else {
                label
            };
            let w = padded_lbl.chars().count() as u16;
            let rect = Rect::new(x, tab_bar.y, w.min(tab_bar.right().saturating_sub(x)), 1);
            self.layout.drawer_tabs.push((tab, rect));
            tab_spans.push(Span::styled(padded_lbl, style));
            tab_spans.push(Span::raw(" "));
            x = x.saturating_add(w + 1);
        }
        frame.render_widget(
            Paragraph::new(Line::from(tab_spans))
                .style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            tab_bar,
        );

        match self.drawer_tab {
            DrawerTab::Inspector => self.render_inspector(frame, content),
            DrawerTab::Decisions => self.render_decisions(frame, content),
            DrawerTab::Events => self.render_events(frame, content),
            DrawerTab::Live => self.render_live(frame, content),
            DrawerTab::Nodes => self.render_nodes(frame, content),
        }
    }

    fn render_inspector(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let padded = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            area.height.saturating_sub(1),
        );
        if padded.height < 3 || padded.width < 10 {
            return;
        }

        let mut lines = Vec::new();
        let selected_model = self.selected_model().cloned();
        let selected_backend = self.selected_backend().cloned();
        let fleet_mode = self.focus == FocusPane::Fleet && selected_backend.is_some();

        if let (true, Some(b)) = (fleet_mode, selected_backend.as_ref()) {
            let st_col = color_or_reset(state_token(&b.state_word), d);
            lines.push(Line::from(vec![
                Span::styled(
                    b.key.clone(),
                    Style::default()
                        .fg(color_or_reset(Token::Text, d))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    format!("{} {}", state_glyph(&b.state_word), b.state_word),
                    Style::default().fg(st_col),
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("Host:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("{} ({})", b.host, b.backend),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Memory:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(self.memory_bar(b), Style::default().fg(color_or_reset(Token::Text, d))),
            ]));
            if b.headroom_gb.is_some() || b.pressure.is_some() || b.soft_gb.is_some() {
                let mut vram_parts = Vec::new();
                if let Some(p) = &b.pressure {
                    vram_parts.push(format!("pressure {p}"));
                }
                if let Some(h) = b.headroom_gb {
                    vram_parts.push(format!("{h:.1} GB free"));
                }
                if let (Some(soft), Some(hard)) = (b.soft_gb, b.hard_gb) {
                    vram_parts.push(format!("soft {soft:.0}/hard {hard:.0} GB"));
                }
                lines.push(Line::from(vec![
                    Span::styled("Headroom:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        vram_parts.join(" · "),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }
            lines.push(Line::from(vec![
                Span::styled("Active:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    if b.live_tps > 0.0 {
                        format!("{} reqs · ⚡ {:.1} t/s", b.active_requests, b.live_tps)
                    } else {
                        format!("{} reqs", b.active_requests)
                    },
                    Style::default().fg(color_or_reset(
                        if b.active_requests > 0 { Token::Chroma } else { Token::Text },
                        d,
                    )),
                ),
            ]));
            if !b.loaded_models.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled("Loaded:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        b.loaded_models.join(", "),
                        Style::default().fg(color_or_reset(Token::Biolume, d)),
                    ),
                ]));
            }
            if let Some(pid) = b.pid {
                lines.push(Line::from(vec![
                    Span::styled("PID:       ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        pid.to_string(),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }
            if let Some(nv) = self.view.nodes.iter().find(|n| n.host == b.host) {
                if let Some(chip) = nv.chip.as_deref().or(nv.gpu_name.as_deref()) {
                    lines.push(Line::from(vec![
                        Span::styled("Silicon:   ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            chip.to_string(),
                            Style::default().fg(color_or_reset(Token::Biolume, d)),
                        ),
                    ]));
                }
                if nv.online {
                    let mut gpu_parts = Vec::new();
                    if let Some(gpu) = nv.gpu_util_pct {
                        gpu_parts.push(format!("{gpu:.0}%"));
                    }
                    if let (Some(gu), Some(gt)) = (nv.gpu_mem_used_gb, nv.gpu_mem_total_gb.filter(|&x| x > 0.0)) {
                        gpu_parts.push(format!("{gu:.1}/{gt:.0}G"));
                    }
                    if let Some(temp) = nv.gpu_temp_c {
                        gpu_parts.push(format!("{temp:.0}°C"));
                    }
                    if let Some(pwr) = nv.gpu_power_w {
                        gpu_parts.push(format!("{pwr:.1}W"));
                    }
                    if !gpu_parts.is_empty() {
                        lines.push(Line::from(vec![
                            Span::styled("Node GPU:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                            Span::styled(
                                gpu_parts.join(" · "),
                                Style::default().fg(color_or_reset(Token::Text, d)),
                            ),
                        ]));
                    }
                    let mut sys_parts = Vec::new();
                    if let Some(cpu) = nv.cpu_pct {
                        sys_parts.push(format!("CPU {cpu:.0}%"));
                    }
                    if let (Some(mu), Some(mt)) = (nv.mem_used_gb, nv.mem_total_gb.filter(|&x| x > 0.0)) {
                        sys_parts.push(format!("RAM {mu:.1}/{mt:.0}G"));
                    }
                    if let Some(load) = nv.load_1m {
                        sys_parts.push(format!("ld {load:.2}"));
                    }
                    if !sys_parts.is_empty() {
                        lines.push(Line::from(vec![
                            Span::styled("Node Sys:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                            Span::styled(
                                sys_parts.join(" · "),
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                        ]));
                    }
                }
            }
            if let Some(err) = b.error.as_deref().filter(|e| !e.is_empty()) {
                let err_tok = if b.state_word == "on demand" {
                    Token::Biolume
                } else {
                    Token::Magma
                };
                lines.push(Line::from(""));
                lines.push(Line::from(vec![
                    Span::styled("Error:     ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(err.to_string(), Style::default().fg(color_or_reset(err_tok, d))),
                ]));
                lines.push(Line::from(vec![
                    Span::styled("Hint:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        diagnose_backend_error(b),
                        Style::default().fg(color_or_reset(Token::Gold, d)),
                    ),
                ]));
            }
        } else if let Some(m) = &selected_model {
            let st_col = color_or_reset(
                if m.is_loaded {
                    Token::Chroma
                } else {
                    state_token(&m.backend_state)
                },
                d,
            );
            lines.push(Line::from(vec![
                Span::styled(
                    m.name.clone(),
                    Style::default()
                        .fg(color_or_reset(Token::Text, d))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    format!("{} {}", state_glyph(&m.backend_state), m.backend_state),
                    Style::default().fg(st_col),
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("Host:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("{} / {}", m.host, m.backend),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Memory:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    m.memory_gb
                        .map(|g| format!("{g:.1} GB"))
                        .unwrap_or_else(|| "-".into()),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Placement: ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    m.placement_kind.clone(),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Model ID:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    m.model_id.clone(),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ),
            ]));

            let tel = &m.telemetry;
            if tel.active_streams > 0 {
                let phase_str = tel.phase.as_deref().unwrap_or("active");
                let live_txt = match tel.live_tps.filter(|&v| v > 0.0) {
                    Some(t) => format!("⚡ {t:.1} t/s ({phase_str} · {} req)", tel.active_streams),
                    None => format!("{phase_str} ({} req)", tel.active_streams),
                };
                lines.push(Line::from(vec![
                    Span::styled("Live:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        live_txt,
                        Style::default()
                            .fg(color_or_reset(Token::Chroma, d))
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            }

            // Issue #19: measured tok/s window from the stats store, only
            // when samples exist — never presented as a zero or as live.
            if let Some((mean, samples, _)) =
                self.measured_window_for(&m.name, &m.host, &m.backend)
            {
                lines.push(Line::from(vec![
                    Span::styled(
                        "Measured:  ",
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    ),
                    Span::styled(
                        format!("~{mean:.1} t/s (measured, n={samples})"),
                        Style::default().fg(color_or_reset(Token::Biolume, d)),
                    ),
                ]));
            }

            if tel.avg_tps.is_some() || tel.max_tps.is_some() {
                let mut h_parts = Vec::new();
                if let Some(avg) = tel.avg_tps {
                    h_parts.push(format!("avg {avg:.1}"));
                }
                if let Some(max) = tel.max_tps {
                    match &tel.max_tps_node {
                        Some(n) => h_parts.push(format!("max {max:.1} ({n})")),
                        None => h_parts.push(format!("max {max:.1}")),
                    }
                }
                lines.push(Line::from(vec![
                    Span::styled("Historic:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        h_parts.join(" · "),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }

            for n in &tel.by_node {
                let avg_s = n
                    .avg_tps
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "-".to_string());
                let max_s = n
                    .max_tps
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "-".to_string());
                lines.push(Line::from(vec![
                    Span::styled("  node     ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        format!("{:<9} {avg_s}/{max_s} t/s ({})", n.node, n.requests),
                        Style::default().fg(color_or_reset(Token::Biolume, d)),
                    ),
                ]));
            }

            if tel.ttft_p50_ms.is_some() || tel.cache_hit_pct.is_some() {
                let mut l_parts = Vec::new();
                if let Some(p50) = tel.ttft_p50_ms {
                    if let Some(p95) = tel.ttft_p95_ms.filter(|&v| (v - p50).abs() > 1.0) {
                        l_parts.push(format!("TTFT {p50:.0}/{p95:.0}ms"));
                    } else {
                        l_parts.push(format!("TTFT {p50:.0}ms"));
                    }
                }
                if let Some(kv) = tel.cache_hit_pct {
                    l_parts.push(format!("KV {kv:.1}%"));
                }
                lines.push(Line::from(vec![
                    Span::styled("Latency:   ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        l_parts.join(" · "),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }

            if m.is_loaded {
                if let (Some(idle_s), Some(rem_s)) = (tel.idle_seconds, tel.eviction_remaining_s) {
                    let ttl_s = (self.view.idle_minutes * 60.0).max(1.0);
                    let filled = ((idle_s / ttl_s).clamp(0.0, 1.0) * 6.0).round() as usize;
                    let bar: String = (0..6).map(|i| if i < filled { '▓' } else { '░' }).collect();
                    let col = if rem_s < 120.0 { Token::Gold } else { Token::Muted };
                    lines.push(Line::from(vec![
                        Span::styled("Idle:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!(
                                "[{bar}] {} / {:.0}m (evicts {})",
                                format_duration_short(idle_s),
                                self.view.idle_minutes,
                                format_duration_short(rem_s)
                            ),
                            Style::default().fg(color_or_reset(col, d)),
                        ),
                    ]));
                }
            }

            if let Some(b) = self.last_bench.get(&m.name) {
                let (txt, tok) = if b.ok {
                    let tps_s = b
                        .tps
                        .map(|t| format!("{t:.1} t/s"))
                        .unwrap_or_else(|| "-".into());
                    let ttft_s = b
                        .ttft_ms
                        .map(|ms| format!("TTFT {ms:.0}ms"))
                        .unwrap_or_else(|| "TTFT -".into());
                    (format!("{tps_s} · {ttft_s} ({})", b.time_str), Token::Violet)
                } else {
                    (
                        format!(
                            "failed: {}",
                            b.error.as_deref().unwrap_or("error")
                        ),
                        Token::Magma,
                    )
                };
                lines.push(Line::from(vec![
                    Span::styled("Bench:     ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(txt, Style::default().fg(color_or_reset(tok, d))),
                ]));
            }

            let backend_key = format!("{}/{}", m.host, m.backend);
            if let Some(b) = self.view.backends.iter().find(|b| b.key == backend_key) {
                if b.state_word == "down" {
                    if let Some(err) = b.error.as_deref().filter(|e| !e.is_empty()) {
                        lines.push(Line::from(""));
                        lines.push(Line::from(vec![
                            Span::styled(
                                "Error:     ",
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                            Span::styled(
                                err.to_string(),
                                Style::default().fg(color_or_reset(Token::Magma, d)),
                            ),
                        ]));
                        lines.push(Line::from(vec![
                            Span::styled(
                                "Hint:      ",
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                            Span::styled(
                                diagnose_backend_error(b),
                                Style::default().fg(color_or_reset(Token::Gold, d)),
                            ),
                        ]));
                    }
                }
            }
        } else {
            lines.push(Line::from(Span::styled(
                "No model selected",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        }

        let buttons: Vec<(AppAction, &str, Token)> = if fleet_mode {
            vec![
                (AppAction::Probe, "[p] Probe", Token::Biolume),
                (AppAction::Sweep, "[s] Sweep", Token::Chroma),
                (AppAction::Reload, "[r] Reload", Token::Muted),
            ]
        } else if let Some(m) = selected_model.as_ref() {
            if m.backend == "cloud" {
                vec![
                    (AppAction::Bench(m.name.clone()), "[b] Bench", Token::Violet),
                    (AppAction::Probe, "[p] Probe", Token::Biolume),
                    (AppAction::Sweep, "[s] Sweep", Token::Biolume),
                    (AppAction::Reload, "[r] Reload", Token::Muted),
                ]
            } else {
                vec![
                    (AppAction::Load(m.name.clone()), "[l] Load", Token::Chroma),
                    (AppAction::Unload(m.name.clone()), "[u] Unload", Token::Gold),
                    (AppAction::Bench(m.name.clone()), "[b] Bench", Token::Violet),
                    (AppAction::Probe, "[p] Probe", Token::Biolume),
                    (AppAction::Sweep, "[s] Sweep", Token::Biolume),
                    (AppAction::Reload, "[r] Reload", Token::Muted),
                ]
            }
        } else {
            vec![
                (AppAction::Probe, "[p] Probe", Token::Biolume),
                (AppAction::Sweep, "[s] Sweep", Token::Biolume),
                (AppAction::Reload, "[r] Reload", Token::Muted),
            ]
        };

        let btn_row_count = count_button_rows(&buttons, padded.x, padded.right());
        let reserve_bottom = btn_row_count + 1;
        let spark_data = selected_model
            .as_ref()
            .filter(|_| !fleet_mode)
            .map(|m| m.telemetry.tps_history.as_slice())
            .unwrap_or(&[]);

        let eff_w = padded.width.saturating_sub(2).max(1);
        let wrapped_rows: u16 = lines
            .iter()
            .map(|l| (l.width() as u16).div_ceil(eff_w).max(1))
            .sum();

        let spark_height: u16 =
            if !spark_data.is_empty() && padded.height >= wrapped_rows + reserve_bottom + 4 {
                3
            } else {
                0
            };
        let max_info_h = padded
            .height
            .saturating_sub(reserve_bottom + spark_height)
            .max(1);
        let info_height = wrapped_rows.min(max_info_h);
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            Rect::new(padded.x, padded.y, padded.width, info_height),
        );

        if spark_height == 3 {
            let sy = padded.y + info_height + 1;
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "Throughput trend (tok/s)",
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ))),
                Rect::new(padded.x, sy, padded.width, 1),
            );
            let spark_widget = Sparkline::default()
                .data(spark_data)
                .style(Style::default().fg(color_or_reset(Token::Biolume, d)));
            frame.render_widget(
                spark_widget,
                Rect::new(padded.x, sy + 1, padded.width, 1),
            );
        }

        let btn_y = padded.y + info_height + spark_height + 1;
        if btn_y < padded.y + padded.height {
            let mut bx = padded.x;
            let mut by = btn_y;
            let mut rows: Vec<(u16, Vec<Span<'static>>)> = vec![(by, Vec::new())];
            for (act, label, tok) in buttons {
                let w = label.len() as u16 + 2;
                if bx > padded.x && bx.saturating_add(w) > padded.right() {
                    by = by.saturating_add(1);
                    if by >= padded.y + padded.height {
                        break;
                    }
                    bx = padded.x;
                    rows.push((by, Vec::new()));
                }
                let avail_w = w.min(padded.right().saturating_sub(bx));
                if avail_w == 0 {
                    continue;
                }
                let rect = Rect::new(bx, by, avail_w, 1);
                self.layout.action_buttons.push((act, rect));
                if let Some((_, spans)) = rows.last_mut() {
                    spans.push(Span::styled(
                        format!(" {label} "),
                        Style::default()
                            .fg(color_or_reset(tok, d))
                            .bg(color_or_reset(Token::Abyss, d))
                            .add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::raw(" "));
                }
                bx = bx.saturating_add(w + 1);
            }
            for (ry, spans) in rows {
                if !spans.is_empty() && ry < padded.y + padded.height {
                    frame.render_widget(
                        Paragraph::new(Line::from(spans)),
                        Rect::new(padded.x, ry, padded.width, 1),
                    );
                }
            }
        }
    }

    fn render_decisions(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        if self.decisions.is_empty() {
            frame.render_widget(
                Paragraph::new(" No routing decisions logged yet.\n Send a request with model=\"auto\" to see live decisions.")
                    .style(Style::default().fg(color_or_reset(Token::Muted, d))),
                area,
            );
            return;
        }
        let max_rows = area.height as usize;
        let start = self.drawer_scroll.min(self.decisions.len().saturating_sub(1));
        let lines: Vec<Line> = self
            .decisions
            .iter()
            .skip(start)
            .take(max_rows)
            .map(|dec| {
                let tier_tok = match dec.tier.as_str() {
                    "trivial" => Token::Chroma,
                    "normal" => Token::Biolume,
                    "heavy" => Token::Gold,
                    _ => Token::Magma,
                };
                Line::from(vec![
                    Span::styled(
                        format!(" {} ", dec.time_str),
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    ),
                    Span::styled(
                        format!("{:<8}", dec.tier),
                        Style::default()
                            .fg(color_or_reset(tier_tok, d))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" {} ", dec.model),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                    Span::styled(
                        format!("({})", dec.preflight),
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    ),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn render_events(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        if self.events.is_empty() {
            frame.render_widget(
                Paragraph::new(" No events recorded yet.")
                    .style(Style::default().fg(color_or_reset(Token::Muted, d))),
                area,
            );
            return;
        }
        let max_rows = area.height as usize;
        let start = self.drawer_scroll.min(self.events.len().saturating_sub(1));
        let lines: Vec<Line> = self
            .events
            .iter()
            .rev()
            .skip(start)
            .take(max_rows)
            .map(|e| {
                Line::from(Span::styled(
                    format!(" {e}"),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn render_live(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let tel = &self.view.telemetry;
        let mut lines = Vec::new();
        let pulse_alt = !self.reduced_motion && ((self.pulse_phase as i32) % 2 == 1);
        let glyph = if pulse_alt { "✦" } else { "⚡" };

        lines.push(Line::from(vec![
            Span::styled(
                " In-flight: ",
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{} active · {:.1} t/s cluster", tel.active_count, tel.cluster_live_tps),
                Style::default().fg(color_or_reset(
                    if tel.active_count > 0 { Token::Chroma } else { Token::Muted },
                    d,
                )),
            ),
        ]));

        if tel.active_streams.is_empty() {
            lines.push(Line::from(Span::styled(
                "   (idle — waiting for requests)",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            self.append_active_stream_lines(&mut lines, glyph, d);
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " Recent completions:",
            Style::default()
                .fg(color_or_reset(Token::Biolume, d))
                .add_modifier(Modifier::BOLD),
        )));
        if tel.recent_requests.is_empty() {
            lines.push(Line::from(Span::styled(
                "   No completed requests recorded yet.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            self.append_recent_request_lines(&mut lines, d, usize::MAX);
        }

        let start = self.drawer_scroll.min(lines.len().saturating_sub(1));
        let visible: Vec<Line> = lines.into_iter().skip(start).collect();
        frame.render_widget(Paragraph::new(visible).wrap(Wrap { trim: false }), area);
    }

    fn append_active_stream_lines(&self, lines: &mut Vec<Line<'static>>, glyph: &str, d: ColorDepth) {
        for s in &self.view.telemetry.active_streams {
            let tps_s = s
                .live_tps
                .map(|t| format!("{t:.1} t/s"))
                .unwrap_or_else(|| s.phase.clone());
            let tier_s = s
                .tier
                .as_deref()
                .map(|t| format!(" [{t}]"))
                .unwrap_or_default();
            let ttft_s = s
                .ttft_ms
                .map(|ms| format!(" TTFT {ms:.0}ms"))
                .unwrap_or_default();
            let tok = if s.phase == "streaming" {
                Token::Chroma
            } else {
                Token::Gold
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {glyph} "),
                    Style::default()
                        .fg(color_or_reset(tok, d))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}@{} ", s.model, s.node),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
                Span::styled(
                    format!("{tps_s} · {} tok{ttft_s}{tier_s}", s.completion_tokens),
                    Style::default().fg(color_or_reset(tok, d)),
                ),
            ]));
        }
    }

    fn append_recent_request_lines(
        &self,
        lines: &mut Vec<Line<'static>>,
        d: ColorDepth,
        limit: usize,
    ) {
        for r in self.view.telemetry.recent_requests.iter().take(limit) {
            let tps_s = r
                .tps
                .map(|t| format!("{t:.1} t/s"))
                .unwrap_or_else(|| format!("{:.0}ms", r.duration_ms));
            let kv_s = r
                .cache_hit_pct
                .filter(|&p| p > 0.0)
                .map(|p| format!(" KV {p:.0}%"))
                .unwrap_or_default();
            let status_tok = if r.status < 400 {
                Token::Text
            } else {
                Token::Magma
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {} ", r.time_str),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ),
                Span::styled(
                    format!("{}@{} ", r.model, r.node),
                    Style::default().fg(color_or_reset(status_tok, d)),
                ),
                Span::styled(
                    format!("{tps_s} ({}t){kv_s}", r.completion_tokens),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ),
            ]));
        }
    }

    fn render_live_mini_pane(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let tel = &self.view.telemetry;
        let title = if self.worker {
            " Live Traffic · worker view ".to_string()
        } else if tel.active_count > 0 {
            format!(
                " Live Traffic · ⚡{} active · {:.1} t/s ",
                tel.active_count, tel.cluster_live_tps
            )
        } else {
            " Live Traffic · idle ".to_string()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(color_or_reset(
                if tel.active_count > 0 {
                    Token::Chroma
                } else {
                    Token::BorderDim
                },
                d,
            )))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(
                        if tel.active_count > 0 {
                            Token::Chroma
                        } else {
                            Token::Text
                        },
                        d,
                    ))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 2 || inner.width < 10 {
            return;
        }
        let pulse_alt = !self.reduced_motion && ((self.pulse_phase as i32) % 2 == 1);
        let glyph = if pulse_alt { "✦" } else { "⚡" };
        let mut lines = Vec::new();
        if self.worker {
            lines.push(Line::from(Span::styled(
                " Worker view — live traffic and routing run on the coordinator.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
            lines.push(Line::from(Span::styled(
                " Load, unload, sweep and probe work from here.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            return;
        }
        if !tel.active_streams.is_empty() {
            self.append_active_stream_lines(&mut lines, glyph, d);
        }
        if tel.recent_requests.is_empty() && tel.active_streams.is_empty() {
            lines.push(Line::from(Span::styled(
                " No recent requests — press b to bench or t to route-test.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            self.append_recent_request_lines(&mut lines, d, inner.height as usize);
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    fn node_card_lines(&self, nv: &crate::vitals::NodeVitals, d: ColorDepth) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let (glyph, col, state_txt) = if nv.online {
            ("●", Token::Chroma, nv.source.as_str())
        } else {
            ("○", Token::Magma, "offline")
        };
        let chip_s = nv
            .chip
            .as_deref()
            .or(nv.gpu_name.as_deref())
            .unwrap_or(&nv.os);
        let is_coordinator = self.view.coordinator.as_deref() == Some(nv.host.as_str());
        let role_txt = if is_coordinator {
            "coordinator".to_string()
        } else {
            state_txt.to_string()
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {glyph} "), Style::default().fg(color_or_reset(col, d))),
            Span::styled(
                format!("{:<10} ", nv.host),
                Style::default()
                    .fg(color_or_reset(Token::Text, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{chip_s} ({role_txt})"),
                Style::default().fg(color_or_reset(
                    if is_coordinator { Token::Gold } else { Token::Biolume },
                    d,
                )),
            ),
        ]));
        if !nv.online {
            if let Some(mem) = nv.mem_total_gb {
                lines.push(Line::from(Span::styled(
                    format!("   configured {:.0} GB · {} · offline", mem, nv.os),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                )));
            }
            return lines;
        }
        if nv.gpu_util_pct.is_some() || nv.gpu_mem_total_gb.is_some() {
            let gp = nv.gpu_util_pct.unwrap_or(0.0);
            let bar = ratio_bar(gp, 100.0, 6);
            let mem_s = match (nv.gpu_mem_used_gb, nv.gpu_mem_total_gb) {
                (Some(u), Some(t)) if t > 0.0 => format!(" · {u:.1}/{t:.0}G"),
                (Some(u), None) => format!(" · {u:.1}G"),
                _ => String::new(),
            };
            let therm = match (nv.gpu_temp_c, nv.gpu_power_w) {
                (Some(tc), Some(pw)) => format!(" · {tc:.0}°C · {pw:.1}W"),
                (Some(tc), None) => format!(" · {tc:.0}°C"),
                (None, Some(pw)) => format!(" · {pw:.1}W"),
                _ => String::new(),
            };
            lines.push(Line::from(vec![
                Span::styled("   GPU ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{bar}] {gp:>3.0}%{mem_s}{therm}"),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
        }
        if let (Some(u), Some(t)) = (nv.mem_used_gb, nv.mem_total_gb.filter(|&x| x > 0.0)) {
            let bar = ratio_bar(u, t, 6);
            let swap_s = nv
                .swap_used_gb
                .filter(|&s| s > 0.0)
                .map(|s| format!(" · swp {s:.1}G"))
                .unwrap_or_default();
            let pres_s = nv
                .mem_pressure
                .as_deref()
                .map(|p| format!(" · {p}"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled("   RAM ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{bar}] {u:.1}/{t:.0}G{swap_s}{pres_s}"),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
        }
        if nv.cpu_pct.is_some() || nv.load_1m.is_some() {
            let cp = nv.cpu_pct.unwrap_or(0.0);
            let bar = ratio_bar(cp, 100.0, 6);
            let load_s = nv
                .load_1m
                .map(|l| format!(" · ld {l:.2}"))
                .unwrap_or_default();
            let core_s = nv
                .cpu_cores
                .map(|c| format!(" · {c}c"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled("   CPU ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{bar}] {cp:>3.0}%{load_s}{core_s}"),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ),
            ]));
        }
        lines
    }

    fn render_cluster_vitals_pane(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let cv = &self.view.cluster_vitals;
        let tel = &self.view.telemetry;
        let gpu_hdr = cv
            .avg_gpu_pct
            .map(|g| format!(" · GPU {g:.0}%"))
            .unwrap_or_default();
        let title = if cv.mem_total_gb > 0.0 {
            format!(
                " Machines ({}/{}) · Cluster · RAM {:.0}/{:.0}G{gpu_hdr} ",
                cv.nodes_online, cv.nodes_total, cv.mem_used_gb, cv.mem_total_gb
            )
        } else {
            format!(" Machines ({}/{}) · Cluster ", cv.nodes_online, cv.nodes_total)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(color_or_reset(Token::BorderDim, d)))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 4 || inner.width < 20 {
            return;
        }

        let has_spark = !tel.cluster_tps_history.is_empty() && inner.height >= 10;
        let top_rows: u16 = if has_spark { 3 } else { 1 };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(top_rows), Constraint::Min(3)])
            .split(inner);

        if has_spark {
            let sub = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Length(2)])
                .split(chunks[0]);
            let pwr_s = cv
                .total_gpu_power_w
                .map(|w| format!(" · GPU {w:.1}W"))
                .unwrap_or_default();
            let tps_lbl = if tel.active_count > 0 {
                format!(" ⚡ {} active · {:.1} t/s cluster{pwr_s}", tel.active_count, tel.cluster_live_tps)
            } else {
                format!(
                    " Cluster GPU {:.1}/{:.0} GB · CPU {:.0}%{pwr_s}",
                    cv.gpu_mem_used_gb,
                    cv.gpu_mem_total_gb,
                    cv.avg_cpu_pct.unwrap_or(0.0)
                )
            };
            frame.render_widget(
                Paragraph::new(Span::styled(
                    tps_lbl,
                    Style::default().fg(color_or_reset(
                        if tel.active_count > 0 { Token::Chroma } else { Token::Muted },
                        d,
                    )),
                )),
                sub[0],
            );
            frame.render_widget(
                Sparkline::default()
                    .data(&tel.cluster_tps_history)
                    .style(Style::default().fg(color_or_reset(Token::Biolume, d))),
                sub[1],
            );
        } else {
            let summary = format!(
                " RAM {:.1}/{:.0} GB · GPU {:.1}/{:.0} GB · CPU {:.0}%",
                cv.mem_used_gb,
                cv.mem_total_gb,
                cv.gpu_mem_used_gb,
                cv.gpu_mem_total_gb,
                cv.avg_cpu_pct.unwrap_or(0.0)
            );
            frame.render_widget(
                Paragraph::new(Span::styled(
                    summary,
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                )),
                chunks[0],
            );
        }

        let nodes_area = chunks[1];
        if self.view.nodes.is_empty() {
            return;
        }
        if inner.width >= 66 && self.view.nodes.len() >= 2 {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(nodes_area);
            for (i, nv) in self.view.nodes.iter().take(2).enumerate() {
                let card = self.node_card_lines(nv, d);
                frame.render_widget(Paragraph::new(card).wrap(Wrap { trim: false }), cols[i]);
            }
        } else {
            let mut card_lines = Vec::new();
            for nv in &self.view.nodes {
                card_lines.extend(self.node_card_lines(nv, d));
            }
            frame.render_widget(
                Paragraph::new(card_lines).wrap(Wrap { trim: false }),
                nodes_area,
            );
        }
    }

    fn render_nodes(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let cv = &self.view.cluster_vitals;
        let mut lines = Vec::new();

        lines.push(Line::from(vec![
            Span::styled(
                " Cluster: ",
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{}/{} nodes online", cv.nodes_online, cv.nodes_total),
                Style::default().fg(color_or_reset(
                    if cv.nodes_online == cv.nodes_total && cv.nodes_total > 0 {
                        Token::Chroma
                    } else if cv.nodes_online > 0 {
                        Token::Gold
                    } else {
                        Token::Magma
                    },
                    d,
                )),
            ),
            Span::styled(
                match &self.view.coordinator {
                    Some(c) => format!(" · coordinator {c}"),
                    None => " · no coordinator".to_string(),
                },
                Style::default().fg(color_or_reset(Token::Gold, d)),
            ),
        ]));

        if cv.mem_total_gb > 0.0 {
            let ram_bar = ratio_bar(cv.mem_used_gb, cv.mem_total_gb, 8);
            lines.push(Line::from(vec![
                Span::styled("   RAM  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{ram_bar}] {:.1}/{:.0} GB", cv.mem_used_gb, cv.mem_total_gb),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
        }
        if cv.gpu_mem_total_gb > 0.0 || cv.avg_gpu_pct.is_some() {
            let mut gparts = Vec::new();
            if let Some(avg_g) = cv.avg_gpu_pct {
                let gbar = ratio_bar(avg_g, 100.0, 8);
                let peak = cv
                    .max_gpu_pct
                    .filter(|&m| (m - avg_g).abs() > 1.0)
                    .map(|m| format!(" (pk {m:.0}%)"))
                    .unwrap_or_default();
                gparts.push(format!("[{gbar}] {avg_g:.0}%{peak}"));
            }
            if cv.gpu_mem_total_gb > 0.0 {
                gparts.push(format!("{:.1}/{:.0} GB", cv.gpu_mem_used_gb, cv.gpu_mem_total_gb));
            }
            lines.push(Line::from(vec![
                Span::styled("   GPU  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    gparts.join(" · "),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ),
            ]));
        }
        if cv.avg_cpu_pct.is_some() || cv.total_gpu_power_w.is_some() {
            let mut sparts = Vec::new();
            if let Some(c) = cv.avg_cpu_pct {
                sparts.push(format!("CPU {c:.0}%"));
            }
            if let Some(w) = cv.total_gpu_power_w {
                sparts.push(format!("GPU power {w:.1}W"));
            }
            lines.push(Line::from(vec![
                Span::styled("   Sys  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    sparts.join(" · "),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ),
            ]));
        }

        if self.view.nodes.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " No node vitals collected yet.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            for nv in &self.view.nodes {
                lines.push(Line::from(""));
                lines.extend(self.node_card_lines(nv, d));
            }
        }

        let start = self.drawer_scroll.min(lines.len().saturating_sub(1));
        let visible: Vec<Line> = lines.into_iter().skip(start).collect();
        frame.render_widget(Paragraph::new(visible).wrap(Wrap { trim: false }), area);
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let text = if self.worker {
            " ↑↓ sel · Tab focus · l/u load · s sweep · p probe · m metrics · : cmd · ? help · q"
        } else if area.width >= 120 {
            " ↑↓ sel · Tab focus · l/u load · b bench · D discover · a author · f/H hf-get · t route · m metrics · p probe · : cmd · ? help · q"
        } else {
            " ↑↓ · l/u · b bench · D disc · a author · f/H hf-get · t route · m · p · : cmd · ? · q"
        };
        let line = Line::from(Span::styled(
            text,
            Style::default().fg(color_or_reset(Token::Muted, d)),
        ));
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            area,
        );
    }

    fn render_modal(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let Some(modal) = &self.modal else { return };
        if let Modal::Author(state) = modal {
            author::render_author_modal(state, frame, area, d);
            return;
        }
        if let Modal::Browser(state) = modal {
            browser::render_browser_modal(state, frame, area, d);
            return;
        }
        let w = area.width.clamp(30.min(area.width), 70);
        let h = match modal {
            Modal::Palette { .. } => 16.min(area.height.saturating_sub(2)),
            Modal::ConfirmUnloadAll => 7,
            Modal::RouteTest { .. } => 13.min(area.height.saturating_sub(2)),
            Modal::Help => 18.min(area.height.saturating_sub(2)),
            Modal::Author(_) | Modal::Browser(_) => unreachable!(),
        };
        let popup = Rect::new(
            area.x + area.width.saturating_sub(w) / 2,
            area.y + area.height.saturating_sub(h) / 2,
            w,
            h,
        );
        frame.render_widget(Clear, popup);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(color_or_reset(Token::Biolume, d)))
            .style(Style::default().bg(color_or_reset(Token::Abyss, d)));

        match modal {
            Modal::Help => {
                let b = block.title(" Shortcuts & Mouse ");
                let text = vec![
                    Line::from("  ↑/↓ or j/k    Move selection in focused pane"),
                    Line::from("  Tab           Cycle focus (Models → Backends → Drawer)"),
                    Line::from("  1..5          Inspector / Decisions / Events / Live / Nodes"),
                    Line::from("  ◆             Coordinator node (runs cuttled) · others are workers"),
                    Line::from("  Enter / l     Load selected model"),
                    Line::from("  u / U / z     Unload / Force unload / Undo within 5s"),
                    Line::from("  b / t         Bench selected model tok/s / Route test"),
                    Line::from("  s / p / r     Sweep idle / Probe backends / Reload config"),
                    Line::from("  O             Toggle local-only mode (disable/enable cloud)"),
                    Line::from("  D / a         Discover untracked models / Author cluster.yaml"),
                    Line::from("  f / H         Hugging Face model browser + llmfit auto-pick"),
                    Line::from("  d             Toggle Routing Decisions tab"),
                    Line::from("  m             Fullscreen metrics cockpit (↑↓ spotlight)"),
                    Line::from("  :             Fuzzy command palette"),
                    Line::from("  Mouse         Click row, double-click load/unload, scroll"),
                    Line::from(""),
                    Line::from("  Press Esc or ? to close"),
                ];
                frame.render_widget(Paragraph::new(text).block(b), popup);
            }
            Modal::RouteTest {
                query,
                pending,
                result,
                error,
            } => {
                let b = block.title(" Route Test (POST /route) ");
                let mut lines = vec![
                    Line::from(vec![
                        Span::styled(" Prompt: ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!("{query}_"),
                            Style::default().fg(color_or_reset(Token::Text, d)),
                        ),
                    ]),
                    Line::from(""),
                ];
                if *pending {
                    lines.push(Line::from(Span::styled(
                        " ◐ Classifying & checking preflight...",
                        Style::default().fg(color_or_reset(Token::Gold, d)),
                    )));
                } else if let Some(err) = error {
                    lines.push(Line::from(Span::styled(
                        format!(" ✕ {err}"),
                        Style::default().fg(color_or_reset(Token::Magma, d)),
                    )));
                } else if let Some(res) = result {
                    let tier_tok = match res.tier.as_str() {
                        "trivial" => Token::Chroma,
                        "normal" => Token::Biolume,
                        "heavy" => Token::Gold,
                        _ => Token::Magma,
                    };
                    lines.push(Line::from(vec![
                        Span::styled(" Tier:       ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!("{} ({:.0}%)", res.tier, res.confidence * 100.0),
                            Style::default()
                                .fg(color_or_reset(tier_tok, d))
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled(" Model:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            res.model.as_deref().unwrap_or("none").to_string(),
                            Style::default()
                                .fg(color_or_reset(Token::Chroma, d))
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled(" Wait/Retry: ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!(
                                "{}ms · fallbacks: {}",
                                res.wait_ms,
                                if res.fallbacks.is_empty() {
                                    "-".to_string()
                                } else {
                                    res.fallbacks.join(", ")
                                }
                            ),
                            Style::default().fg(color_or_reset(Token::Text, d)),
                        ),
                    ]));
                } else {
                    lines.push(Line::from(Span::styled(
                        " Type a sample prompt and press Enter to dry-run /route.",
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    )));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    " [Enter] Run route   [Esc] Close",
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                )));
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(b), popup);
            }
            Modal::ConfirmUnloadAll => {
                let b = block
                    .border_style(Style::default().fg(color_or_reset(Token::Magma, d)))
                    .title(" Confirm Unload All ");
                let text = vec![
                    Line::from(""),
                    Line::from("  Unload every evictable model across all backends?"),
                    Line::from("  (Busy and pinned oMLX models remain loaded)"),
                    Line::from(""),
                    Line::from("  [y] Yes, unload all     [n / Esc] Cancel"),
                ];
                frame.render_widget(Paragraph::new(text).block(b), popup);
            }
            Modal::Palette { query, selected } => {
                let b = block.title(" Commands (:) ");
                let inner = b.inner(popup);
                frame.render_widget(b, popup);
                let parts = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(1), Constraint::Min(1)])
                    .split(inner);
                frame.render_widget(
                    Paragraph::new(format!("> {query}_"))
                        .style(Style::default().fg(color_or_reset(Token::Text, d))),
                    parts[0],
                );
                let hits = palette::fuzzy(query);
                let items: Vec<ListItem> = hits
                    .iter()
                    .map(|c| {
                        ListItem::new(Line::from(vec![
                            Span::styled(
                                format!("{:<12}", c.name),
                                Style::default()
                                    .fg(color_or_reset(Token::Biolume, d))
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                c.description,
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                        ]))
                    })
                    .collect();
                let mut lstate = ListState::default();
                if !hits.is_empty() {
                    lstate.select(Some((*selected).min(hits.len() - 1)));
                }
                let list = List::new(items).highlight_style(
                    Style::default()
                        .bg(color_or_reset(Token::RowHighlightBg, d))
                        .add_modifier(Modifier::BOLD),
                );
                frame.render_stateful_widget(list, parts[1], &mut lstate);
            }
            Modal::Author(_) | Modal::Browser(_) => {}
        }
    }

    fn render_toast(&self, frame: &mut Frame, area: Rect, toast: Toast) {
        let d = self.depth;
        if area.height == 0 || area.width < 8 {
            return;
        }
        let (glyph, tok) = match toast.level {
            ToastLevel::Ok => ("✓", Token::Chroma),
            ToastLevel::Warn => ("⚠", Token::Gold),
            ToastLevel::Err => ("✕", Token::Magma),
        };
        let text = format!(" {glyph} {} ", toast.msg);
        let w = (text.chars().count() as u16).min(area.width.saturating_sub(2));
        let y = area.bottom().saturating_sub(1);
        let rect = Rect::new(area.x + area.width.saturating_sub(w), y, w, 1);
        frame.render_widget(Clear, rect);
        let pill = Paragraph::new(Line::from(vec![Span::styled(
            text,
            Style::default()
                .fg(color_or_reset(tok, d))
                .bg(color_or_reset(Token::Abyss, d))
                .add_modifier(Modifier::BOLD),
        )]));
        frame.render_widget(pill, rect);
    }
}

async fn fetch_state(
    client: &reqwest::Client,
    host: &str,
    controller_port: u16,
    router_port: u16,
    fetch_health: bool,
) -> (Value, Value) {
    let ctl = match client
        .get(format!("{}/state", api_base(host, controller_port)))
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        Ok(r) => r.json::<Value>().await.unwrap_or_else(|e| {
            json!({"backends": {}, "models": {}, "error": e.to_string()})
        }),
        Err(e) => json!({"backends": {}, "models": {}, "error": e.to_string()}),
    };

    if !fetch_health {
        return (ctl, json!({}));
    }

    let health = match client
        .get(format!("{}/healthz", api_base(host, router_port)))
        .timeout(Duration::from_secs(4))
        .send()
        .await
    {
        Ok(r) => r.json::<Value>().await.unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    };

    (ctl, health)
}

/// Current wall-clock time in epoch seconds, for snapshot-age math.
fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Age in seconds of a snapshot stamped at `snapshot_ts` epoch seconds.
fn snapshot_age_secs(snapshot_ts: f64, now_epoch: f64) -> f64 {
    (now_epoch - snapshot_ts).max(0.0)
}

/// Header label for a snapshot age, e.g. `as of 3s` or `as of 1m30s`.
fn snapshot_age_label(age_secs: f64) -> String {
    let secs = age_secs as u64;
    if secs < 60 {
        format!("as of {secs}s")
    } else {
        format!("as of {}m{:02}s", secs / 60, secs % 60)
    }
}

/// True when the last successful poll is missing or older than 2x the poll
/// interval — the view is showing numbers the controller has not confirmed
/// for at least one full poll cycle.
fn poll_stale(
    last_poll_ok_epoch: Option<f64>,
    now_epoch: f64,
    poll_interval_secs: f64,
) -> bool {
    match last_poll_ok_epoch {
        None => true,
        Some(t) => now_epoch - t > 2.0 * poll_interval_secs,
    }
}

/// Base URL for a coordinator service. A TUI running on a worker node points at
/// the coordinator's address; everything else stays on loopback.
fn api_base(host: &str, port: u16) -> String {
    format!("http://{host}:{port}")
}

/// Extract the host from a coordinator URL, tolerating a missing scheme, a
/// trailing path, or an IPv6 literal in brackets.
pub fn parse_coordinator_host(url: &str) -> String {
    parse_coordinator_endpoint(url).0
}

/// Extract the host and optional port from a coordinator URL. The port is
/// authoritative when present; callers fall back to the cluster/default port
/// only when the URL omits it.
pub fn parse_coordinator_endpoint(url: &str) -> (String, Option<u16>) {
    let s = url.trim();
    let s = s.split("://").nth(1).unwrap_or(s);
    let s = s.split('/').next().unwrap_or(s);
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            let port = after.strip_prefix(':').and_then(|p| p.parse().ok());
            if !host.is_empty() {
                return (format!("[{host}]"), port);
            }
        }
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            match p.parse() {
                Ok(port) => (h.to_string(), Some(port)),
                Err(_) => (h.to_string(), None),
            }
        }
        _ => {
            if s.is_empty() {
                ("127.0.0.1".to_string(), None)
            } else {
                (s.to_string(), None)
            }
        }
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Where the console should read the fleet from and how it should label itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleTarget {
    pub host: String,
    pub controller_port: u16,
    pub router_port: u16,
    pub cluster_path: Option<PathBuf>,
    pub cluster_name: String,
    pub worker: bool,
    pub coordinator_label: Option<String>,
}

fn cluster_dir_name(path: Option<&Path>) -> Option<String> {
    path.and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(str::to_string)
}

/// Resolve the console target. Priority: an explicit coordinator URL, then an
/// enrolled worker's `node.json`, then a local `cluster.yaml`. A machine that
/// is none of those gets an actionable error instead of an empty dashboard.
pub fn resolve_console_target(coordinator: Option<&str>) -> Result<ConsoleTarget, String> {
    resolve_console_target_with(
        coordinator,
        resolve_cluster_path(),
        crate::agent::load_enrollment_for_status(),
    )
}

pub fn resolve_console_target_with(
    coordinator: Option<&str>,
    cluster: Option<PathBuf>,
    enrollment: Option<crate::agent::NodeEnrollment>,
) -> Result<ConsoleTarget, String> {
    if let Some(raw) = coordinator {
        let (host, port) = parse_coordinator_endpoint(raw);
        if host.is_empty() {
            return Err(format!("invalid coordinator URL: {raw}"));
        }
        let controller_port = port.unwrap_or(8099);
        let router_port = 4000;
        let name = cluster_dir_name(cluster.as_deref());
        let cluster_name = match &name {
            Some(n) => format!("{n} → {host}:{controller_port}"),
            None => format!("worker → {host}:{controller_port}"),
        };
        return Ok(ConsoleTarget {
            worker: !is_loopback(&host),
            host,
            controller_port,
            router_port,
            cluster_path: cluster,
            cluster_name,
            coordinator_label: Some(raw.trim().to_string()),
        });
    }

    if let Some(enrollment) = enrollment {
        let (host, port) = parse_coordinator_endpoint(&enrollment.coordinator_url);
        let controller_port = port.unwrap_or(8099);
        let node = if enrollment.node_name.trim().is_empty() {
            "worker".to_string()
        } else {
            enrollment.node_name.trim().to_string()
        };
        return Ok(ConsoleTarget {
            worker: true,
            host: host.clone(),
            controller_port,
            router_port: 4000,
            cluster_path: None,
            cluster_name: format!("worker {node} → {host}:{controller_port}"),
            coordinator_label: Some(enrollment.coordinator_url),
        });
    }

    if let Some(path) = cluster {
        if path.exists() {
            let (router_port, controller_port, _) = cluster_ports(Some(&path));
            let cluster_name =
                cluster_dir_name(Some(&path)).unwrap_or_else(|| "cluster".to_string());
            return Ok(ConsoleTarget {
                worker: false,
                host: "127.0.0.1".to_string(),
                controller_port,
                router_port,
                cluster_path: Some(path),
                cluster_name,
                coordinator_label: None,
            });
        }
    }

    Err("this machine is not part of a cluster.\nrun `cuttle join <code>` with a code from `cuttle node add` on the coordinator,\nor `cuttle up --init` to start a cluster here.".to_string())
}

async fn fetch_telemetry(client: &reqwest::Client, host: &str, router_port: u16) -> Value {
    match client
        .get(format!("{}/telemetry", api_base(host, router_port)))
        .timeout(Duration::from_millis(1500))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r.json::<Value>().await.unwrap_or_else(|_| json!({})),
        _ => json!({}),
    }
}

pub fn resolve_gateway_key(cluster: Option<&Path>) -> Option<String> {
    for env_key in ["CUTTLE_MASTER_KEY", "LITELLM_MASTER_KEY"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    let path = cluster?;
    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(doc) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&text) {
            if let Some(mk) = doc
                .get("gateway")
                .and_then(|g| g.get("master_key"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(mk.to_string());
            }
        }
    }
    if let Some(dir) = path.parent() {
        let env_map = load_env_file(dir.join(".env"));
        if let Some(mk) = env_map
            .get("LITELLM_MASTER_KEY")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return Some(mk.to_string());
        }
    }
    None
}

pub async fn run_bench_request(
    client: &reqwest::Client,
    host: &str,
    controller_port: u16,
    router_port: u16,
    api_key: Option<&str>,
    model: &str,
) -> BenchResult {
    let time_str = Local::now().format("%H:%M:%S").to_string();
    if controller_port > 0 {
        let ensure_url = format!(
            "{}/ensure?model={}&wait_ms=60000",
            api_base(host, controller_port),
            urlencoding::encode(model)
        );
        if let Ok(er) = client
            .post(&ensure_url)
            .timeout(Duration::from_secs(65))
            .send()
            .await
        {
            if !er.status().is_success() && er.status().as_u16() != 404 {
                let err_msg = er
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(ToString::to_string))
                    .unwrap_or_else(|| "ensure failed".into());
                return BenchResult {
                    model: model.to_string(),
                    ttft_ms: None,
                    tps: None,
                    tokens: 0,
                    ok: false,
                    error: Some(err_msg),
                    time_str,
                };
            }
        }
    }

    let url = format!("{}/v1/chat/completions", api_base(host, router_port));
    let start = Instant::now();
    let mut req = client
        .post(&url)
        .timeout(Duration::from_secs(75))
        .json(&json!({
            "model": model,
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_tokens": 64,
            "temperature": 0,
            "messages": [{"role": "user", "content": "Count from 1 to 20 separated by commas."}],
        }));
    if let Some(k) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("Authorization", format!("Bearer {k}"));
    }
    let resp = req.send().await;

    let resp = match resp {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            return BenchResult {
                model: model.to_string(),
                ttft_ms: None,
                tps: None,
                tokens: 0,
                ok: false,
                error: Some(format!("HTTP {}", r.status())),
                time_str,
            };
        }
        Err(e) => {
            return BenchResult {
                model: model.to_string(),
                ttft_ms: None,
                tps: None,
                tokens: 0,
                ok: false,
                error: Some(e.to_string()),
                time_str,
            };
        }
    };

    let mut stream = resp.bytes_stream();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut first_token: Option<Instant> = None;
    let mut tokens: u64 = 0;

    while let Some(chunk_res) = stream.next().await {
        let Ok(chunk) = chunk_res else {
            return BenchResult {
                model: model.to_string(),
                ttft_ms: first_token.map(|ft| ft.duration_since(start).as_secs_f64() * 1000.0),
                tps: None,
                tokens,
                ok: false,
                error: Some("stream read failed".into()),
                time_str,
            };
        };
        line_buf.extend_from_slice(&chunk);
        while let Some(pos) = line_buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = line_buf.drain(..=pos).collect();
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            let Ok(s) = std::str::from_utf8(&line) else {
                continue;
            };
            let Some(payload) = s.trim().strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            if let Some(delta) = val.get("choices").and_then(|c| c.get(0)).and_then(|c| c.get("delta")) {
                let text_chars = delta
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(|s| s.chars().count())
                    .unwrap_or(0)
                    + delta
                        .get("reasoning_content")
                        .and_then(|v| v.as_str())
                        .map(|s| s.chars().count())
                        .unwrap_or(0);
                if text_chars > 0 {
                    first_token.get_or_insert_with(Instant::now);
                    tokens += if text_chars <= 8 {
                        1
                    } else {
                        (text_chars as u64).div_ceil(4)
                    };
                } else if delta
                    .get("tool_calls")
                    .and_then(|t| t.as_array())
                    .is_some_and(|a| !a.is_empty())
                {
                    first_token.get_or_insert_with(Instant::now);
                    tokens += 1;
                }
            }
            if let Some(comp) = val.get("usage").and_then(|u| u.get("completion_tokens")).and_then(|v| v.as_u64()) {
                tokens = comp;
                if comp > 0 {
                    first_token.get_or_insert_with(Instant::now);
                }
            }
        }
    }

    let ttft_ms = first_token.map(|ft| (ft.duration_since(start).as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
    let decode_secs = first_token
        .map(|ft| ft.elapsed().as_secs_f64())
        .filter(|&s| s >= 0.02)
        .unwrap_or_else(|| start.elapsed().as_secs_f64());
    let tps = if tokens > 0 && decode_secs >= 0.02 {
        Some(((tokens as f64 / decode_secs) * 10.0).round() / 10.0)
    } else {
        None
    };

    BenchResult {
        model: model.to_string(),
        ttft_ms,
        tps,
        tokens,
        ok: true,
        error: None,
        time_str,
    }
}

async fn run_route_test(
    client: &reqwest::Client,
    host: &str,
    router_port: u16,
    prompt: &str,
) -> Result<RouteTestResult, String> {
    let url = format!("{}/route", api_base(host, router_port));
    let resp = client
        .post(&url)
        .timeout(Duration::from_secs(12))
        .json(&json!({ "prompt": prompt }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok(RouteTestResult {
        prompt: prompt.to_string(),
        tier: body
            .get("tier")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        confidence: body
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        model: body
            .get("model")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        wait_ms: body.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(0),
        fallbacks: body
            .get("fallbacks")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

struct ActionContext<'a> {
    client: &'a reqwest::Client,
    host: &'a str,
    controller_port: u16,
    router_port: u16,
    api_key: Option<&'a str>,
    cluster_path: Option<&'a Path>,
    view: &'a ViewState,
    worker: bool,
}

/// Polls a controller-owned download job, forwarding progress into the TUI
/// event stream and returning the final install event. Tolerates transient
/// poll errors (controller busy/restarting) but gives up after several in a
/// row so the TUI never hangs on a dead daemon.
async fn poll_controller_download(
    client: &reqwest::Client,
    base: &str,
    job_id: &str,
    work_id: u64,
    tx: mpsc::Sender<AppEvent>,
) -> AppEvent {
    let url = format!("{base}/downloads/{job_id}");
    let mut last_progress: Option<crate::tui::browser::DownloadProgress> = None;
    let mut consecutive_errors = 0u32;
    loop {
        tokio::time::sleep(Duration::from_millis(600)).await;
        match client.get(&url).send().await {
            Ok(r) if r.status().is_success() => {
                consecutive_errors = 0;
                let job: serde_json::Value = match r.json().await {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(progress) = job
                    .get("progress")
                    .filter(|p| !p.is_null())
                    .and_then(|p| serde_json::from_value(p.clone()).ok())
                {
                    let progress: crate::tui::browser::DownloadProgress = progress;
                    let changed = last_progress
                        .as_ref()
                        .map(|last| last.downloaded_bytes != progress.downloaded_bytes
                            || last.phase_step != progress.phase_step
                            || last.status != progress.status)
                        .unwrap_or(true);
                    if changed {
                        let _ = tx
                            .send(AppEvent::BrowserProgress { work_id, progress: progress.clone() })
                            .await;
                        last_progress = Some(progress);
                    }
                }
                match job.get("status").and_then(|s| s.as_str()) {
                    Some("done") | Some("failed") => {
                        let result = if job.get("status").and_then(|s| s.as_str()) == Some("done") {
                            job.get("outcome")
                                .filter(|o| !o.is_null())
                                .and_then(|o| serde_json::from_value(o.clone()).ok())
                                .map(Ok)
                                .unwrap_or_else(|| {
                                    Err("controller download finished without an outcome".into())
                                })
                        } else {
                            Err(job
                                .get("error")
                                .and_then(|e| e.as_str())
                                .unwrap_or("download failed on the controller")
                                .to_string())
                        };
                        return AppEvent::BrowserInstallDone { work_id, result };
                    }
                    _ => {}
                }
            }
            _ => {
                consecutive_errors += 1;
                if consecutive_errors >= 10 {
                    return AppEvent::BrowserInstallDone {
                        work_id,
                        result: Err("lost contact with the controller while downloading".into()),
                    };
                }
            }
        }
    }
}

async fn run_action(
    ctx: ActionContext<'_>,
    action: AppAction,
    work_id: u64,
    tx: mpsc::Sender<AppEvent>,
) {
    let client = ctx.client;
    let host = ctx.host.to_string();
    let controller_port = ctx.controller_port;
    let router_port = ctx.router_port;
    let api_key = ctx.api_key;
    let cluster_path = ctx.cluster_path;
    let view = ctx.view;
    let base = api_base(&host, controller_port);
    if ctx.worker
        && matches!(
            &action,
            AppAction::Bench(_)
                | AppAction::RouteTest(_)
                | AppAction::OpenGateway
                | AppAction::OpenDashboard
                | AppAction::ToggleLocalOnly(_)
                | AppAction::Reload
                | AppAction::DiscoverModels
                | AppAction::AuthorSaveApply { .. }
                | AppAction::BrowserSearch(_)
                | AppAction::BrowserInstall(_)
        )
    {
        let _ = tx
            .send(AppEvent::ActionDone {
                work_id,
                level: ToastLevel::Warn,
                log_msg: "not available from a worker (run it on the coordinator)".into(),
                toast_msg: "not available from a worker".into(),
                unloaded_model: None,
                trigger_refresh: false,
            })
            .await;
        return;
    }
    let ev = match action {
        AppAction::Load(model) => {
            let url = format!(
                "{base}/ensure?model={}&wait_ms=60000",
                urlencoding::encode(&model)
            );
            match client.post(&url).timeout(Duration::from_secs(65)).send().await {
                Ok(r) => {
                    let ok = r.status().is_success();
                    let body: Value = r.json().await.unwrap_or_else(|_| json!({}));
                    let st = body
                        .get("status")
                        .and_then(|v| v.as_str())
                        .or_else(|| body.get("error").and_then(|v| v.as_str()))
                        .unwrap_or("done")
                        .to_string();
                    AppEvent::ActionDone {
                        work_id,
                        level: if ok { ToastLevel::Ok } else { ToastLevel::Err },
                        log_msg: format!("ensure {model}: {st}"),
                        toast_msg: format!("{model}: {st}"),
                        unloaded_model: None,
                        trigger_refresh: true,
                    }
                }
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("ensure {model} failed: {e}"),
                    toast_msg: format!("ensure {model} failed"),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::Unload(model) => {
            send_unload_request(client, &base, &model, false, work_id).await
        }
        AppAction::ForceUnload(model) => {
            send_unload_request(client, &base, &model, true, work_id).await
        }
        AppAction::Sweep => {
            let url = format!("{base}/sweep");
            match client.post(&url).timeout(Duration::from_secs(60)).send().await {
                Ok(r) => {
                    let body: Value = r.json().await.unwrap_or_else(|_| json!({}));
                    let n = body
                        .get("unloaded")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    AppEvent::ActionDone {
                        work_id,
                        level: ToastLevel::Ok,
                        log_msg: format!("sweep: {n} evicted"),
                        toast_msg: format!("sweep: {n} evicted"),
                        unloaded_model: None,
                        trigger_refresh: true,
                    }
                }
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("sweep failed: {e}"),
                    toast_msg: "sweep failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::UnloadAll => {
            let url = format!("{base}/unload-all");
            match client.post(&url).timeout(Duration::from_secs(60)).send().await {
                Ok(r) => {
                    let body: Value = r.json().await.unwrap_or_else(|_| json!({}));
                    let n = body
                        .get("unloaded")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    let freed = body.get("freed_gb").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    AppEvent::ActionDone {
                        work_id,
                        level: ToastLevel::Ok,
                        log_msg: format!("unload-all: {n} unloaded ({freed:.1} GB)"),
                        toast_msg: format!("unloaded {n} models ({freed:.1} GB)"),
                        unloaded_model: None,
                        trigger_refresh: true,
                    }
                }
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("unload-all failed: {e}"),
                    toast_msg: "unload-all failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::Probe => {
            let url = format!("{base}/state");
            match client.get(&url).timeout(Duration::from_secs(12)).send().await {
                Ok(r) if r.status().is_success() => {
                    let body: Value = r.json().await.unwrap_or(Value::Null);
                    let mut down = Vec::new();
                    if let Some(bmap) = body.get("backends").and_then(|v| v.as_object()) {
                        for (key, entry) in bmap {
                            let supervise = entry
                                .get("capabilities")
                                .and_then(|c| c.get("supervise"))
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let err = entry
                                .get("error")
                                .filter(|v| !v.is_null())
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty());
                            if err.is_some() && !supervise {
                                down.push(key.clone());
                            }
                        }
                    }
                    down.sort();
                    if down.is_empty() {
                        AppEvent::ActionDone {
                            work_id,
                            level: ToastLevel::Ok,
                            log_msg: "probe: all backends reachable".into(),
                            toast_msg: "probe: all backends reachable".into(),
                            unloaded_model: None,
                            trigger_refresh: true,
                        }
                    } else {
                        let list = down.join(", ");
                        AppEvent::ActionDone {
                            work_id,
                            level: ToastLevel::Warn,
                            log_msg: format!("probe: {} down ({list})", down.len()),
                            toast_msg: format!("probe: {} down ({list})", down.len()),
                            unloaded_model: None,
                            trigger_refresh: true,
                        }
                    }
                }
                Ok(r) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("probe failed: HTTP {}", r.status()),
                    toast_msg: format!("probe failed (HTTP {})", r.status()),
                    unloaded_model: None,
                    trigger_refresh: true,
                },
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("probe failed: {e}"),
                    toast_msg: "probe failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::Reload => {
            let url = format!("{base}/reload");
            match client.post(&url).timeout(Duration::from_secs(15)).send().await {
                Ok(r) => {
                    let ok = r.status().is_success();
                    AppEvent::ActionDone {
                        work_id,
                        level: if ok { ToastLevel::Ok } else { ToastLevel::Err },
                        log_msg: if ok { "reload: ok".into() } else { "reload: failed".into() },
                        toast_msg: if ok { "config reloaded".into() } else { "reload failed".into() },
                        unloaded_model: None,
                        trigger_refresh: true,
                    }
                }
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("reload failed: {e}"),
                    toast_msg: "reload failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::Bench(model) => {
            let result =
                run_bench_request(client, &host, controller_port, router_port, api_key, &model).await;
            AppEvent::BenchDone { work_id, result }
        }
        AppAction::RouteTest(prompt) => {
            let result = run_route_test(client, &host, router_port, &prompt).await;
            AppEvent::RouteTestDone { work_id, result }
        }
        AppAction::OpenGateway => {
            let url = format!("{}/docs", api_base(&host, router_port));
            match crate::cli::open_in_browser(&url) {
                Ok(()) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Ok,
                    log_msg: format!("opened gateway docs {url}"),
                    toast_msg: format!("opened {url}"),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("gateway open failed: {e}"),
                    toast_msg: "browser launch failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::OpenDashboard => {
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "cuttle".to_string());
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("dashboard")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            match cmd.spawn() {
                Ok(_) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Ok,
                    log_msg: "opened dashboard".to_string(),
                    toast_msg: "opened dashboard".to_string(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("dashboard launch failed: {e}"),
                    toast_msg: "dashboard launch failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::ToggleLocalOnly(enabled) => {
            let Some(cp) = cluster_path.map(Path::to_path_buf) else {
                let _ = tx
                    .send(AppEvent::ActionDone {
                        work_id,
                        level: ToastLevel::Err,
                        log_msg: "local-only toggle failed: no cluster.yaml path".to_string(),
                        toast_msg: "no cluster.yaml path".into(),
                        unloaded_model: None,
                        trigger_refresh: false,
                    })
                    .await;
                return;
            };
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "cuttle".to_string());
            let sub = if enabled { "on" } else { "off" };
            let out = tokio::task::spawn_blocking(move || {
                std::process::Command::new(exe)
                    .args(["local", sub, "--cluster"])
                    .arg(&cp)
                    .stdin(std::process::Stdio::null())
                    .output()
            })
            .await;
            match out {
                Ok(Ok(o)) if o.status.success() => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Ok,
                    log_msg: format!("local-only {sub} applied"),
                    toast_msg: if enabled {
                        "local-only ON (cloud disabled)".into()
                    } else {
                        "local-only OFF (cloud enabled)".into()
                    },
                    unloaded_model: None,
                    trigger_refresh: true,
                },
                Ok(Ok(o)) => {
                    let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    let err_msg = if msg.is_empty() {
                        format!("exit {}", o.status)
                    } else {
                        msg
                    };
                    AppEvent::ActionDone {
                        work_id,
                        level: ToastLevel::Err,
                        log_msg: format!("local-only {sub} failed: {err_msg}"),
                        toast_msg: format!("local-only {sub} failed"),
                        unloaded_model: None,
                        trigger_refresh: false,
                    }
                }
                Ok(Err(e)) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("local-only {sub} failed: {e}"),
                    toast_msg: "local-only toggle failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("local-only {sub} task error: {e}"),
                    toast_msg: "local-only toggle failed".into(),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
        }
        AppAction::DiscoverModels => {
            let items = discover_untracked_models(cluster_path, view, client).await;
            AppEvent::AuthorDiscovered { work_id, items }
        }
        AppAction::AuthorSaveApply {
            cluster_path,
            draft_value,
            summary,
        } => {
            let res = match execute_save_to_disk(&cluster_path, draft_value, &summary) {
                Ok((path, backup, summary)) => {
                    match crate::apply::apply_rendered_cluster(&cluster_path).await {
                        Ok(report) => Ok(AuthorApplyOutcome {
                            path,
                            backup,
                            summary,
                            reloaded_controller: report.controller_reloaded,
                            reloaded_router: report.router_reloaded,
                            litellm_changed: report.litellm_changed,
                            litellm_restarted: report.litellm_restarted,
                            litellm_restart_failed: report.litellm_restart_failed,
                        }),
                        Err(e) => Err(format!(
                            "saved {}, but apply failed: {e}",
                            path.display()
                        )),
                    }
                }
                Err(e) => Err(e.to_string()),
            };
            AppEvent::AuthorApplied {
                work_id,
                result: res,
            }
        }
        AppAction::BrowserSearch(query) => {
            let cfg = crate::model_get::HubConfig::default();
            let res = match crate::model_get::hub_http_client(&cfg) {
                Ok(hub_client) => {
                    crate::model_get::search_models(&hub_client, &cfg, &query, 40)
                        .await
                        .map_err(|e| e.to_string())
                }
                Err(e) => Err(e.to_string()),
            };
            AppEvent::BrowserSearchDone {
                work_id,
                query,
                result: res,
            }
        }
        AppAction::BrowserInstall(plan) => {
            // Prefer the controller daemon: the download then outlives the
            // TUI, and reopening the browser resumes polling instead of
            // restarting. Fall back to in-process execution when the
            // controller is unreachable (standalone / controller down).
            let submit_url = format!("{base}/downloads");
            let submit = client
                .post(&submit_url)
                .json(&*plan)
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            match submit {
                Ok(r) if r.status().is_success() => {
                    let job_id: Option<String> = r
                        .json::<serde_json::Value>()
                        .await
                        .ok()
                        .and_then(|v| {
                            v.get("job_id")
                                .and_then(|s| s.as_str())
                                .map(|s| s.to_string())
                        });
                    if let Some(job_id) = job_id {
                        poll_controller_download(client, &base, &job_id, work_id, tx.clone()).await
                    } else {
                        AppEvent::BrowserInstallDone {
                            work_id,
                            result: Err(
                                "controller accepted the download but returned no job id".into(),
                            ),
                        }
                    }
                }
                Ok(r) if r.status() == reqwest::StatusCode::CONFLICT => {
                    let body: serde_json::Value = r.json().await.unwrap_or_else(|_| json!({}));
                    let msg = body
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("a download job is already running on the controller")
                        .to_string();
                    AppEvent::BrowserInstallDone {
                        work_id,
                        result: Err(msg),
                    }
                }
                _ => {
                    // Controller unreachable (or submit failed): run locally.
                    let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel();
                    let fwd_tx = tx.clone();
                    let fwd = tokio::spawn(async move {
                        while let Some(progress) = prx.recv().await {
                            let _ = fwd_tx
                                .send(AppEvent::BrowserProgress { work_id, progress })
                                .await;
                        }
                    });
                    let res = execute_install_plan(*plan, client, ptx)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = fwd.await;
                    AppEvent::BrowserInstallDone {
                        work_id,
                        result: res,
                    }
                }
            }
        }
    };
    let _ = tx.send(ev).await;
}

async fn send_unload_request(
    client: &reqwest::Client,
    base: &str,
    model: &str,
    force: bool,
    work_id: u64,
) -> AppEvent {
    let qs = if force { "&force=true" } else { "" };
    let url = format!("{base}/unload?model={}{qs}", urlencoding::encode(model));
    let verb = if force { "force unload" } else { "unload" };
    match client.post(&url).timeout(Duration::from_secs(60)).send().await {
        Ok(r) => {
            let ok = r.status().is_success();
            let body: Value = r.json().await.unwrap_or_else(|_| json!({}));
            let st = body
                .get("status")
                .and_then(|v| v.as_str())
                .or_else(|| body.get("error").and_then(|v| v.as_str()))
                .unwrap_or("done")
                .to_string();
            let unloaded_model = if st == "unloaded" {
                Some(model.to_string())
            } else {
                None
            };
            let toast_msg = if unloaded_model.is_some() {
                if force {
                    format!("force unloaded {model}")
                } else {
                    format!("unloaded {model} (z to undo)")
                }
            } else {
                format!("{verb} {model}: {st}")
            };
            AppEvent::ActionDone {
                work_id,
                level: if ok { ToastLevel::Ok } else { ToastLevel::Warn },
                log_msg: format!("{verb} {model}: {st}"),
                toast_msg,
                unloaded_model,
                trigger_refresh: true,
            }
        }
        Err(e) => AppEvent::ActionDone {
            work_id,
            level: ToastLevel::Err,
            log_msg: format!("{verb} {model} failed: {e}"),
            toast_msg: format!("{verb} {model} failed"),
            unloaded_model: None,
            trigger_refresh: false,
        },
    }
}

fn action_label(action: &AppAction) -> String {
    match action {
        AppAction::Load(m) => format!("loading {m}"),
        AppAction::Unload(m) => format!("unloading {m}"),
        AppAction::ForceUnload(m) => format!("force unloading {m}"),
        AppAction::Sweep => "sweeping idle models".to_string(),
        AppAction::UnloadAll => "unloading all models".to_string(),
        AppAction::Probe => "probing backends".to_string(),
        AppAction::Reload => "reloading config".to_string(),
        AppAction::Bench(m) => format!("benching {m}"),
        AppAction::RouteTest(_) => "testing route".to_string(),
        AppAction::OpenGateway => "opening gateway docs".to_string(),
        AppAction::OpenDashboard => "opening dashboard".to_string(),
        AppAction::ToggleLocalOnly(true) => "enabling local-only".to_string(),
        AppAction::ToggleLocalOnly(false) => "disabling local-only".to_string(),
        AppAction::DiscoverModels => "discovering engine models".to_string(),
        AppAction::AuthorSaveApply { .. } => "saving & applying cluster.yaml".to_string(),
        AppAction::BrowserSearch(q) => {
            if q.trim().is_empty() {
                "searching HF catalog".to_string()
            } else {
                format!("searching HF: {q}")
            }
        }
        AppAction::BrowserInstall(plan) => format!("installing {}", plan.model_alias),
    }
}

fn ratio_bar(val: f64, max: f64, width: usize) -> String {
    let ratio = if max > 0.0 {
        (val / max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = (ratio * width as f64).round() as usize;
    (0..width)
        .map(|i| if i < filled { '█' } else { '░' })
        .collect()
}

fn sparkline_str(vals: &[u64], width: usize) -> String {
    const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if vals.is_empty() || width == 0 {
        return String::new();
    }
    let slice = if vals.len() > width {
        &vals[vals.len() - width..]
    } else {
        vals
    };
    let max_val = slice.iter().copied().max().unwrap_or(0).max(1);
    slice
        .iter()
        .map(|&v| {
            if v == 0 {
                BARS[0]
            } else {
                let idx = ((v as f64 / max_val as f64) * 7.0).round() as usize + 1;
                BARS[idx.min(8)]
            }
        })
        .collect()
}

fn format_duration_short(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let mins = total / 60;
    let rem_s = total % 60;
    if mins > 0 {
        format!("{mins}m{rem_s:02}s")
    } else {
        format!("{rem_s}s")
    }
}

fn count_button_rows(buttons: &[(AppAction, &str, Token)], start_x: u16, right_x: u16) -> u16 {
    let mut bx = start_x;
    let mut rows = 1_u16;
    for (_, label, _) in buttons {
        let w = label.len() as u16 + 2;
        if bx > start_x && bx.saturating_add(w) > right_x {
            rows = rows.saturating_add(1);
            bx = start_x;
        }
        bx = bx.saturating_add(w + 1);
    }
    rows
}

fn diagnose_backend_error(b: &BackendRow) -> &'static str {
    if b.state_word == "on demand" {
        return "Supervised backend — starts on first request";
    }
    let err = b.error.as_deref().unwrap_or("");
    if err.contains("refused") || err.contains("Couldn't connect") {
        "Host reachable, engine stopped — start engine on host or check port"
    } else if err.contains("Host is down")
        || err.contains("No route")
        || err.contains("unreachable")
        || err.contains("error sending request")
    {
        "Host unreachable — verify power/LAN IP, Tailscale, or update cluster.yaml"
    } else if err.contains("timed out") || err.contains("timeout") {
        "Timed out — check firewall, Tailscale, or host load"
    } else {
        "Run cuttle doctor or inspect engine logs"
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, DisableMouseCapture);
}

pub async fn run_top() -> Result<i32> {
    run_top_with_options(false, false, None).await
}

pub async fn run_top_with_options(
    start_metrics: bool,
    start_swarm: bool,
    coordinator: Option<&str>,
) -> Result<i32> {
    let target = match resolve_console_target(coordinator) {
        Ok(target) => target,
        Err(err) => {
            eprintln!("{err}");
            return Ok(1);
        }
    };
    let api_key = resolve_gateway_key(target.cluster_path.as_deref());
    let reduced = std::env::var("CUTTLE_NO_MOTION")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let mut app = CuttleApp::new(target.cluster_name.clone(), reduced);
    app.metrics_mode = start_metrics && !start_swarm;
    app.swarm_mode = start_swarm;
    // Crown label: the bound planner from ~/.cuttle/swarm-roles.json, if set.
    if let Ok(txt) = std::fs::read_to_string(
        crate::proc::home_dir().join(".cuttle").join("swarm-roles.json"),
    ) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            if let Some(p) = v.get("planner").and_then(|p| p.as_str()) {
                app.swarm.planner_label = p.to_string();
            }
        }
    }
    app.set_cluster_context(
        target.cluster_path.clone(),
        target.controller_port,
        target.router_port,
        api_key.clone(),
    );
    app.worker = target.worker;
    app.coordinator_label = target.coordinator_label.clone();

    let client = reqwest::Client::builder().no_proxy().build()?;
    if target.worker {
        let (ctl, _) = fetch_state(
            &client,
            &target.host,
            target.controller_port,
            target.router_port,
            false,
        )
        .await;
        if let Some(err) = ctl.get("error").and_then(|v| v.as_str()) {
            eprintln!(
                "coordinator unreachable at {}:{} ({err})\nrun `cuttle netcheck` on this machine to diagnose",
                target.host, target.controller_port
            );
            return Ok(1);
        }
    }

    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        orig_hook(info);
    }));

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = ratatui::backend::CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let host = target.host.clone();
    let controller_port = target.controller_port;
    let router_port = target.router_port;
    let worker = target.worker;
    let log_path = default_log_path();
    let (tx, mut rx) = mpsc::channel::<AppEvent>(32);

    // Initial immediate poll & telemetry
    let tx_init = tx.clone();
    let c_init = client.clone();
    let lp_init = log_path.clone();
    let host_1 = host.clone();
    tokio::spawn(async move {
        let (ctl, health) = fetch_state(&c_init, &host_1, controller_port, router_port, !worker).await;
        let decisions = read_recent_decisions(&lp_init, 30);
        let _ = tx_init
            .send(AppEvent::PollResult {
                ctl,
                health,
                decisions,
            })
            .await;
        if !worker {
            let tel = fetch_telemetry(&c_init, &host_1, router_port).await;
            let _ = tx_init.send(AppEvent::TelemetryResult(tel)).await;
        }
    });

    let mut events = EventStream::new();
    let mut poll_tick = tokio::time::interval(POLL_INTERVAL);
    let poll_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let mut telemetry_tick = tokio::time::interval(Duration::from_millis(250));
    let telemetry_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    // The colony animates at ~60fps; every other screen at ~30. Ratatui's
    // buffer diff makes a frame cost only the cells that changed.
    let mut fast_frames = app.swarm_mode;
    let mut frame_tick = tokio::time::interval(Duration::from_millis(if fast_frames {
        16
    } else {
        33
    }));
    let mut last_frame = Instant::now();

    loop {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(last_frame);
        last_frame = now;
        app.tick(elapsed);
        if app.swarm_mode != fast_frames {
            fast_frames = app.swarm_mode;
            frame_tick = tokio::time::interval(Duration::from_millis(if fast_frames {
                16
            } else {
                33
            }));
        }
        terminal.draw(|f| app.render(f, elapsed))?;

        if app.should_quit {
            break;
        }

        tokio::select! {
            _ = frame_tick.tick() => {}
            _ = poll_tick.tick() => {
                if let Ok(permit) = poll_sem.clone().try_acquire_owned() {
                    let tx_p = tx.clone();
                    let c_p = client.clone();
                    let lp_p = log_path.clone();
    let host_2 = host.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let (ctl, health) = fetch_state(&c_p, &host_2, controller_port, router_port, !worker).await;
                        let decisions = read_recent_decisions(&lp_p, 30);
                        let _ = tx_p.send(AppEvent::PollResult { ctl, health, decisions }).await;
                    });
                }
            }
            _ = telemetry_tick.tick() => {
                if !worker {
                    if let Ok(permit) = telemetry_sem.clone().try_acquire_owned() {
                        let tx_t = tx.clone();
                        let c_t = client.clone();
                        let host_3 = host.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let tel = fetch_telemetry(&c_t, &host_3, router_port).await;
                            let _ = tx_t.send(AppEvent::TelemetryResult(tel)).await;
                        });
                    }
                }
            }
            Some(ev) = rx.recv() => {
                match ev {
                    AppEvent::PollResult { ctl, health, decisions } => {
                        app.apply_poll(ctl, health, decisions);
                    }
                    AppEvent::TelemetryResult(tel) => {
                        app.apply_telemetry_json(tel);
                    }
                    AppEvent::BenchDone { work_id, result } => {
                        app.ribbon.remove(work_id);
                        if result.ok {
                            let tps_s = result.tps.map(|t| format!("{t:.1} t/s")).unwrap_or_else(|| "-".into());
                            let ttft_s = result.ttft_ms.map(|m| format!("{m:.0}ms")).unwrap_or_else(|| "-".into());
                            app.push_event(format!("bench {}: {tps_s} · TTFT {ttft_s} ({} tok)", result.model, result.tokens));
                            app.set_toast(ToastLevel::Ok, format!("{}: {tps_s} · TTFT {ttft_s}", result.model));
                        } else {
                            let err = result.error.as_deref().unwrap_or("failed");
                            app.push_event(format!("bench {} failed: {err}", result.model));
                            app.set_toast(ToastLevel::Err, format!("bench {} failed", result.model));
                        }
                        app.last_bench.insert(result.model.clone(), result);
                        let tx_r = tx.clone();
                        let c_r = client.clone();
                        let lp_r = log_path.clone();
    let host_4 = host.clone();
                        tokio::spawn(async move {
                            let tel = fetch_telemetry(&c_r, &host_4, router_port).await;
                            let _ = tx_r.send(AppEvent::TelemetryResult(tel)).await;
                            let (ctl, health) = fetch_state(&c_r, &host_4, controller_port, router_port, !worker).await;
                            let decisions = read_recent_decisions(&lp_r, 30);
                            let _ = tx_r.send(AppEvent::PollResult { ctl, health, decisions }).await;
                        });
                    }
                    AppEvent::RouteTestDone { work_id, result } => {
                        app.ribbon.remove(work_id);
                        match result {
                            Ok(res) => {
                                let chosen = res.model.as_deref().unwrap_or("none").to_string();
                                app.push_event(format!("route [{}] -> {chosen}", res.tier));
                                if let Some(ref model_name) = res.model {
                                    if let Some(idx) = app.view.models.iter().position(|m| &m.name == model_name) {
                                        app.models_state.select(Some(idx));
                                        app.selected_model_key = Some(app.view.models[idx].key.clone());
                                    }
                                }
                                if let Some(Modal::RouteTest { query, .. }) = &app.modal {
                                    app.modal = Some(Modal::RouteTest {
                                        query: query.clone(),
                                        pending: false,
                                        result: Some(res),
                                        error: None,
                                    });
                                }
                            }
                            Err(err) => {
                                app.push_event(format!("route test failed: {err}"));
                                if let Some(Modal::RouteTest { query, .. }) = &app.modal {
                                    app.modal = Some(Modal::RouteTest {
                                        query: query.clone(),
                                        pending: false,
                                        result: None,
                                        error: Some(err),
                                    });
                                }
                            }
                        }
                    }
                    AppEvent::ActionDone { work_id, level, log_msg, toast_msg, unloaded_model, trigger_refresh } => {
                        app.ribbon.remove(work_id);
                        app.push_event(log_msg);
                        app.set_toast(level, toast_msg);
                        if let Some(m) = unloaded_model {
                            app.last_unloaded = Some((m, Instant::now()));
                        }
                        if trigger_refresh {
                            let tx_r = tx.clone();
                            let c_r = client.clone();
                            let lp_r = log_path.clone();
    let host_5 = host.clone();
                            tokio::spawn(async move {
                                let (ctl, health) = fetch_state(&c_r, &host_5, controller_port, router_port, !worker).await;
                                let decisions = read_recent_decisions(&lp_r, 30);
                                let _ = tx_r.send(AppEvent::PollResult { ctl, health, decisions }).await;
                            });
                        }
                    }
                    AppEvent::AuthorDiscovered { work_id, items } => {
                        app.ribbon.remove(work_id);
                        let count = items.len();
                        if let Some(Modal::Author(state)) = &mut app.modal {
                            state.set_discovered(items);
                        }
                        app.push_event(format!("discovered {count} untracked model(s)"));
                    }
                    AppEvent::AuthorApplied { work_id, result } => {
                        app.ribbon.remove(work_id);
                        match result {
                            Ok(outcome) => {
                                let litellm_pending = outcome.litellm_changed
                                    && !outcome.litellm_restarted
                                    && !outcome.litellm_restart_failed;
                                let control_reloaded =
                                    outcome.reloaded_controller && outcome.reloaded_router;
                                app.push_event(format!(
                                    "saved {}: {}",
                                    outcome.path.display(),
                                    outcome.summary
                                ));
                                if outcome.litellm_restart_failed {
                                    app.push_event(
                                        "LiteLLM was stopped and failed to restart — proxy may be down"
                                            .to_string(),
                                    );
                                    app.set_toast(
                                        ToastLevel::Err,
                                        "LiteLLM restart failed — run `cuttle apply`",
                                    );
                                } else if litellm_pending {
                                    app.push_event(
                                        "LiteLLM config changed and the supervised process was not restarted"
                                            .to_string(),
                                    );
                                    app.set_toast(
                                        ToastLevel::Warn,
                                        "saved, but LiteLLM was not restarted",
                                    );
                                } else if !control_reloaded {
                                    app.set_toast(
                                        ToastLevel::Warn,
                                        "saved on disk; control plane did not reload",
                                    );
                                } else {
                                    app.set_toast(
                                        ToastLevel::Ok,
                                        format!("saved & applied {}", outcome.summary),
                                    );
                                }
                                // cluster.yaml may have changed: refresh the
                                // fleet fit tier cache on next render (#64).
                                app.fleet_tier_cache = None;
                                if let Some(Modal::Author(state)) = &mut app.modal {
                                    state.original_yaml = state.draft_yaml();
                                    state.apply_outcome = Some(outcome);
                                    state.stage = AuthorStage::Saved;
                                }
                                let tx_r = tx.clone();
                                let c_r = client.clone();
                                let lp_r = log_path.clone();
    let host_6 = host.clone();
                                tokio::spawn(async move {
                                    let (ctl, health) = fetch_state(&c_r, &host_6, controller_port, router_port, !worker).await;
                                    let decisions = read_recent_decisions(&lp_r, 30);
                                    let _ = tx_r.send(AppEvent::PollResult { ctl, health, decisions }).await;
                                });
                            }
                            Err(err) => {
                                app.push_event(format!("author save failed: {err}"));
                                app.set_toast(ToastLevel::Err, "author save failed");
                                if let Some(Modal::Author(state)) = &mut app.modal {
                                    state.save_error = Some(err);
                                    state.stage = AuthorStage::DiffPreview;
                                }
                            }
                        }
                    }
                    AppEvent::BrowserSearchDone { work_id, query, result } => {
                        app.ribbon.remove(work_id);
                        if let Some(Modal::Browser(state)) = &mut app.modal {
                            if state.query == query {
                                match result {
                                    Ok(summaries) => {
                                        state.search_error = None;
                                        state.set_hf_catalog(summaries);
                                    }
                                    Err(err) => {
                                        state.searching = false;
                                        state.search_error = Some(err);
                                    }
                                }
                            } else {
                                state.searching = false;
                            }
                        }
                    }
                    AppEvent::BrowserProgress { work_id, progress } => {
                        app.handle_browser_progress(work_id, progress);
                    }
                    AppEvent::BrowserInstallDone { work_id, result } => {
                        app.ribbon.remove(work_id);
                        app.clear_active_download(work_id);
                        match result {
                            Ok(outcome) => {
                                app.push_event(outcome.message.clone());
                                let level = if outcome.litellm_restart_failed {
                                    ToastLevel::Err
                                } else if outcome.litellm_pending {
                                    ToastLevel::Warn
                                } else {
                                    ToastLevel::Ok
                                };
                                app.set_toast(level, outcome.message.clone());
                                if let Some(Modal::Browser(state)) = &mut app.modal {
                                    state.finish_install(outcome);
                                }
                                let tx_r = tx.clone();
                                let c_r = client.clone();
                                let lp_r = log_path.clone();
    let host_7 = host.clone();
                                tokio::spawn(async move {
                                    let (ctl, health) = fetch_state(&c_r, &host_7, controller_port, router_port, !worker).await;
                                    let decisions = read_recent_decisions(&lp_r, 30);
                                    let _ = tx_r.send(AppEvent::PollResult { ctl, health, decisions }).await;
                                });
                            }
                            Err(err) => {
                                app.push_event(format!("install failed: {err}"));
                                app.set_toast(ToastLevel::Err, "model install failed");
                                if let Some(Modal::Browser(state)) = &mut app.modal {
                                    state.finish_install(BrowserOutcome {
                                        ok: false,
                                        model_alias: String::new(),
                                        target_host: state.current_host().host,
                                        engine: state
                                            .current_engine_override()
                                            .unwrap_or("auto")
                                            .to_string(),
                                        message: err,
                                        litellm_pending: false,
                                        litellm_restart_failed: false,
                                        verified: false,
                                        sample_reply: None,
                                        measured_tps: None,
                                        backup_path: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            maybe_ev = events.next() => {
                let Some(Ok(ev)) = maybe_ev else {
                    break;
                };
                let dispatched = match ev {
                    Event::Key(k) => app.handle_key(k),
                    Event::Mouse(m) => app.handle_mouse(m),
                    _ => None,
                };
                if let Some(action) = dispatched {
                    let work_id = app.ribbon.push(action_label(&action));
                    if matches!(action, AppAction::BrowserInstall(_)) {
                        if let Some(dl) = &mut app.active_download {
                            dl.work_id = Some(work_id);
                        }
                    }
                    let owned_ctx = OwnedActionContext {
                        client: client.clone(),
                        host: host.clone(),
                        controller_port,
                        router_port,
                        api_key: api_key.clone(),
                        cluster_path: app.cluster_path.clone(),
                        view: app.view.clone(),
                        worker: app.worker,
                    };
                    tokio::spawn(run_action_task(owned_ctx, action, work_id, tx.clone()));
                }
            }
        }
    }

    restore_terminal();
    Ok(0)
}

struct OwnedActionContext {
    client: reqwest::Client,
    host: String,
    controller_port: u16,
    router_port: u16,
    api_key: Option<String>,
    cluster_path: Option<PathBuf>,
    view: ViewState,
    worker: bool,
}

async fn run_action_task(
    owned: OwnedActionContext,
    action: AppAction,
    work_id: u64,
    tx: mpsc::Sender<AppEvent>,
) {
    let ctx = ActionContext {
        client: &owned.client,
        host: &owned.host,
        controller_port: owned.controller_port,
        router_port: owned.router_port,
        api_key: owned.api_key.as_deref(),
        cluster_path: owned.cluster_path.as_deref(),
        view: &owned.view,
        worker: owned.worker,
    };
    run_action(ctx, action, work_id, tx).await;
}

pub async fn print_plain(coordinator: Option<&str>) -> Result<i32> {
    let target = match resolve_console_target(coordinator) {
        Ok(target) => target,
        Err(err) => {
            println!("{err}");
            return Ok(1);
        }
    };
    let client = reqwest::Client::builder().no_proxy().build()?;
    let (ctl, health) = fetch_state(
        &client,
        &target.host,
        target.controller_port,
        target.router_port,
        !target.worker,
    )
    .await;
    if target.worker {
        if let Some(err) = ctl.get("error").and_then(|v| v.as_str()) {
            println!(
                "coordinator unreachable at {}:{} ({err})",
                target.host, target.controller_port
            );
            println!("run `cuttle netcheck` on this machine to diagnose");
            return Ok(1);
        }
    }
    let view = summarize(&ctl, &health);
    match &target.cluster_path {
        Some(path) => println!("cuttle · cluster {}", path.display()),
        None => println!("cuttle · {}", target.cluster_name),
    }
    println!("decisioning: {}", view.summary.decisioning);
    for row in &view.backends {
        let pid_str = row
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "  {:<28} {:<10} {:>7.1} GB  pid {}",
            row.key, row.state_word, row.loaded_gb, pid_str
        );
    }
    Ok(0)
}

#[cfg(test)]
mod console_tests {
    use super::*;
    use crate::agent::NodeEnrollment;

    fn enrollment(url: &str, node: &str) -> NodeEnrollment {
        NodeEnrollment {
            coordinator_url: url.to_string(),
            node_name: node.to_string(),
            agent_token: "test-token".to_string(),
            agent_host: "0.0.0.0".to_string(),
            agent_port: 8100,
            advertise_url: None,
            discovery_method: None,
            joined_at: None,
        }
    }

    #[test]
    fn explicit_coordinator_honors_url_port() {
        let target =
            resolve_console_target_with(Some("http://10.0.0.30:9099"), None, None).unwrap();
        assert_eq!(target.host, "10.0.0.30");
        assert_eq!(target.controller_port, 9099);
        assert_eq!(target.router_port, 4000);
        assert!(target.worker);
        assert!(target.cluster_name.contains("10.0.0.30:9099"));
    }

    #[test]
    fn coordinator_without_port_uses_default() {
        let target = resolve_console_target_with(Some("10.0.0.30"), None, None).unwrap();
        assert_eq!(target.controller_port, 8099);
        assert_eq!(target.host, "10.0.0.30");
    }

    #[test]
    fn enrolled_worker_needs_no_cluster_file() {
        let target = resolve_console_target_with(
            None,
            None,
            Some(enrollment("http://10.0.0.30:8099", "framework")),
        )
        .unwrap();
        assert_eq!(target.host, "10.0.0.30");
        assert_eq!(target.controller_port, 8099);
        assert!(target.worker);
        assert_eq!(target.cluster_name, "worker framework → 10.0.0.30:8099");
        assert!(target.cluster_path.is_none());
    }

    #[test]
    fn local_cluster_is_preserved() {
        let dir = std::env::temp_dir().join(format!("cuttle-console-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cluster = dir.join("cluster.yaml");
        std::fs::write(&cluster, "version: 2\n").unwrap();
        let target = resolve_console_target_with(None, Some(cluster.clone()), None).unwrap();
        assert!(!target.worker);
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.cluster_path, Some(cluster));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_resolvable_is_an_actionable_error() {
        let err = resolve_console_target_with(None, None, None).unwrap_err();
        assert!(err.contains("cuttle join"));
        assert!(err.contains("cuttle up --init"));
    }

    #[test]
    fn parse_endpoint_handles_scheme_path_and_ipv6() {
        assert_eq!(
            parse_coordinator_endpoint("http://host:1234/foo"),
            ("host".to_string(), Some(1234))
        );
        assert_eq!(
            parse_coordinator_endpoint("[::1]:8099"),
            ("[::1]".to_string(), Some(8099))
        );
        assert_eq!(
            parse_coordinator_endpoint("host"),
            ("host".to_string(), None)
        );
    }
}

#[cfg(test)]
mod poll_age_tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn render_text(app: &mut CuttleApp, width: u16, height: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.render(f, Duration::from_millis(16))).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn sample_backend_ctl(ts: f64) -> Value {
        json!({
            "ts": ts,
            "backends": {
                "studio/omlx": {
                    "host": "studio",
                    "backend": "omlx",
                    "models": [],
                    "used_gb": 0.0,
                    "max_gb": 256.0,
                    "active_requests": 0,
                    "error": null,
                    "capabilities": {"load": true, "unload": true},
                }
            },
            "models": {},
        })
    }

    #[test]
    fn fresh_snapshot_renders_age_line_without_degraded_marker() {
        let mut app = CuttleApp::new("t", true);
        let now = now_epoch_secs();
        app.apply_poll(sample_backend_ctl(now), json!({}), vec![]);
        assert!(app.poll_error.is_none());
        assert!(!poll_stale(
            app.last_poll_ok_epoch,
            now_epoch_secs(),
            POLL_INTERVAL.as_secs_f64()
        ));
        let text = render_text(&mut app, 120, 30);
        assert!(text.contains("as of"));
        assert!(!text.contains("(stale)"));
        assert!(!text.contains("reconnecting"));
    }

    #[test]
    fn stale_snapshot_renders_degraded_marker_and_age() {
        let mut app = CuttleApp::new("t", true);
        let now = now_epoch_secs();
        app.apply_poll(sample_backend_ctl(now - 90.0), json!({}), vec![]);
        // Backdate the last successful poll: polls stopped landing 90s ago.
        app.last_poll_ok_epoch = Some(now - 90.0);
        let text = render_text(&mut app, 120, 30);
        assert!(text.contains("as of 1m30s"));
        assert!(text.contains("(stale)"));
    }

    #[test]
    fn failed_poll_keeps_last_good_view_and_shows_reconnecting() {
        let mut app = CuttleApp::new("t", true);
        app.apply_poll(
            sample_backend_ctl(now_epoch_secs()),
            json!({"decisioning": "up"}),
            vec![],
        );
        let backends_before = app.view.backends.len();
        assert_eq!(backends_before, 1);

        app.apply_poll(
            json!({"backends": {}, "models": {}, "error": "connection refused"}),
            json!({}),
            vec![],
        );
        assert_eq!(app.poll_error.as_deref(), Some("connection refused"));
        // Last good numbers stay on screen instead of being blanked.
        assert_eq!(app.view.backends.len(), 1);

        let text = render_text(&mut app, 120, 30);
        assert!(text.contains("reconnecting"));
        assert!(!text.contains("(stale)"));
    }

    #[test]
    fn age_helpers_format_seconds_and_minutes() {
        assert_eq!(snapshot_age_label(snapshot_age_secs(97.0, 100.0)), "as of 3s");
        assert_eq!(
            snapshot_age_label(snapshot_age_secs(10.0, 100.0)),
            "as of 1m30s"
        );
        assert_eq!(snapshot_age_secs(200.0, 100.0), 0.0);
        assert!(poll_stale(None, 100.0, 2.0));
        assert!(poll_stale(Some(95.0), 100.0, 2.0));
        assert!(!poll_stale(Some(99.0), 100.0, 2.0));
    }
}

#[cfg(test)]
mod measured_window_tests {
    use super::*;

    /// Issue #19: the measured window lookup reads the `/telemetry`
    /// snapshot's `measured` array, matches (model, host, backend) via the
    /// `host/backend` or bare `host` node key, and never yields a zero.
    #[test]
    fn measured_window_for_reads_snapshot_measured_array() {
        let mut app = CuttleApp::new("t", true);
        app.apply_telemetry_json(json!({
            "measured": [
                {"model": "qwen3:14b", "node": "studio/omlx", "samples": [42.0, 48.0],
                 "tps_mean": 45.0, "tps_p50": 45.0, "last_ts": 100.0},
                {"model": "qwen3:14b", "node": "mini/omlx", "samples": [10.0],
                 "tps_mean": 10.0, "tps_p50": 10.0, "last_ts": 90.0},
                {"model": "ghost:7b", "node": "studio/omlx", "samples": [],
                 "tps_mean": 0.0, "tps_p50": 0.0, "last_ts": 0.0},
            ]
        }));
        assert_eq!(
            app.measured_window_for("qwen3:14b", "studio", "omlx"),
            Some((45.0, 2, 100.0))
        );
        assert_eq!(
            app.measured_window_for("qwen3:14b", "mini", "omlx"),
            Some((10.0, 1, 90.0))
        );
        // Unmeasured: unknown model, or an empty sample window.
        assert!(app.measured_window_for("ghost:7b", "studio", "omlx").is_none());
        assert!(app.measured_window_for("unmeasured:7b", "studio", "omlx").is_none());
        // A bare-host node key matches too.
        app.apply_telemetry_json(json!({
            "measured": [
                {"model": "llama", "node": "mini", "samples": [20.0],
                 "tps_mean": 20.0, "tps_p50": 20.0, "last_ts": 80.0},
            ]
        }));
        assert_eq!(
            app.measured_window_for("llama", "mini", "omlx"),
            Some((20.0, 1, 80.0))
        );
    }
}

#[cfg(test)]
mod fleet_fit_tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn render_text(app: &mut CuttleApp, width: u16, height: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.render(f, Duration::from_millis(16))).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Two hosts: studio (240 GB budget) has room for an 8 GB model,
    /// mini (12 GB) does not (8 + 8 headroom = 16 GB needed).
    fn two_host_poll(ts: f64) -> Value {
        json!({
            "ts": ts,
            "backends": {
                "studio/omlx": {
                    "host": "studio", "backend": "omlx", "models": [],
                    "used_gb": 0.0, "max_gb": 240.0,
                    "active_requests": 0, "error": null,
                    "capabilities": {"load": true, "unload": true},
                },
                "mini/ollama": {
                    "host": "mini", "backend": "ollama", "models": [],
                    "used_gb": 0.0, "max_gb": 12.0,
                    "active_requests": 0, "error": null,
                    "capabilities": {"load": true, "unload": true},
                }
            },
            "models": {
                "qwen9-999b-fictional": {
                    "memory_gb": 8.0,
                    "placements": [{"host": "studio", "backend": "omlx"}],
                }
            },
        })
    }

    #[test]
    fn selected_model_gets_one_fit_line_per_host_ranked_by_memory() {
        let mut app = CuttleApp::new("t", true);
        app.apply_poll(two_host_poll(now_epoch_secs()), json!({}), vec![]);
        let text = render_text(&mut app, 240, 30);
        assert!(text.contains("fit ▸"), "no fleet fit footer rendered");
        // Usable memory descending: studio before mini.
        let studio_pos = text.find("fit ▸ studio").expect("studio fit line");
        let mini_pos = text.find("fit ▸ mini").expect("mini fit line");
        assert!(studio_pos < mini_pos, "studio must rank above mini");
        // mini cannot hold 8 GB + 8 GB headroom in 12 GB: reason names the GB gap.
        assert!(text.contains("short by 4.0 GB"), "text: {text}");
        // Known-family id with no llmfit row carries the family context floor.
        assert!(text.contains("262144"), "text: {text}");
    }

    #[test]
    fn no_fit_lines_without_a_selected_model() {
        let mut app = CuttleApp::new("t", true);
        app.apply_poll(two_host_poll(now_epoch_secs()), json!({}), vec![]);
        app.models_state.select(None);
        app.selected_model_key = None;
        let text = render_text(&mut app, 240, 30);
        assert!(!text.contains("fit ▸"), "text: {text}");
    }
}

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
use crate::schema::load_and_validate;
use crate::tui::admin;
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
use crate::tui::vitals::{HostState, MissTracker};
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
    SetMode(&'static str),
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
    /// Admin screen (`A`): harness sync panel + gateway key management (#115).
    pub admin_mode: bool,
    /// Whether the gateway key pane shows the unmasked key.
    pub admin_key_revealed: bool,
    /// Selected harness card index in the admin sync pane.
    pub admin_harness_idx: usize,

    pub active_mode: String,
    pub cluster_path: Option<PathBuf>,
    /// Cached host -> routing-tiers map for the fleet fit catalog (#64).
    /// Loaded lazily from cluster.yaml so the render path never does file
    /// I/O; cleared on cluster-context change and after author saves.
    pub controller_port: u16,
    pub router_port: u16,
    pub gateway_key: Option<String>,
    pub worker: bool,
    pub coordinator_label: Option<String>,
    /// Hysteresis for node vitals (#97/#102): a single missed sample marks a
    /// host degraded; only consecutive misses past the threshold flip it offline.
    pub vitals_misses: MissTracker,
    /// Hosts recorded by `vitals_misses` in previous rounds, so a host that
    /// vanished from view.nodes still counts as a missed sample. MissTracker
    /// does not expose its key set (vitals.rs is read-only for this change).
    pub vitals_known_hosts: Vec<String>,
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
            admin_mode: false,
            admin_key_revealed: false,
            admin_harness_idx: 0,
            active_mode: String::new(),
            cluster_path: None,
            controller_port: 8099,
            router_port: 4000,
            gateway_key: None,
            worker: false,
            coordinator_label: None,
            vitals_misses: MissTracker::new(),
            vitals_known_hosts: Vec::new(),
        }
    }

    fn refresh_mode(&mut self) {
        self.active_mode=self.cluster_path.as_deref().and_then(|p|crate::modes::current(p).ok()).unwrap_or_default();
    }

    pub fn set_cluster_context(
        &mut self,
        cluster_path: Option<PathBuf>,
        controller_port: u16,
        router_port: u16,
        gateway_key: Option<String>,
    ) {
        self.cluster_path = cluster_path;
        self.refresh_mode();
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

    fn toggle_admin(&mut self) {
        self.admin_mode = !self.admin_mode;
        if self.admin_mode {
            self.metrics_mode = false;
            self.swarm_mode = false;
        }
    }

    /// Sync the selected harness: rewrite only its rendered slice (never the
    /// litellm/controller files) and toast the result.
    fn sync_selected_harness(&mut self) {
        let Some(cluster_path) = self.cluster_path.clone() else {
            self.set_toast(ToastLevel::Warn, "no cluster context — sync unavailable");
            return;
        };
        let harness = crate::tui::admin::Harness::ALL
            .get(self.admin_harness_idx)
            .copied()
            .unwrap_or(crate::tui::admin::Harness::Pi);
        let site = match load_and_validate(&cluster_path) {
            Ok(site) => site,
            Err(err) => {
                self.set_toast(ToastLevel::Err, format!("cluster.yaml invalid: {err}"));
                return;
            }
        };
        match crate::tui::admin::sync_harness(
            &site,
            harness,
            &crate::tui::admin::rendered_dir(&cluster_path),
        ) {
            Ok(path) => self.set_toast(
                ToastLevel::Ok,
                format!("synced {} → {}", harness.name(), path.display()),
            ),
            Err(err) => self.set_toast(
                ToastLevel::Err,
                format!("sync {} failed: {err}", harness.name()),
            ),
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
            self.record_vitals_samples();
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
        self.refresh_mode();
        self.view = new_view;
        self.restore_selections();
        self.swarm.ingest(&swarm_rows);
        self.record_vitals_samples();
    }

    /// Feed every view refresh into the vitals miss tracker (#97): each node's
    /// controller-reported online flag is one sample, and a tracked host that
    /// vanished from this round's nodes counts as a missed sample.
    fn record_vitals_samples(&mut self) {
        for n in &self.view.nodes {
            self.vitals_misses.record(&n.host, n.online);
            if !self.vitals_known_hosts.contains(&n.host) {
                self.vitals_known_hosts.push(n.host.clone());
            }
        }
        // Hosts tracked but absent this round missed their sample.
        let absent: Vec<String> = self
            .vitals_known_hosts
            .iter()
            .filter(|host| !self.view.nodes.iter().any(|n| &n.host == *host))
            .cloned()
            .collect();
        for host in absent {
            self.vitals_misses.record(&host, false);
        }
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
            "mode-speed" => Some(AppAction::SetMode("speed")),
            "mode-intelligence" => Some(AppAction::SetMode("intelligence")),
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

        if key.code == KeyCode::Char('A') {
            self.toggle_admin();
            return None;
        }
        if self.admin_mode {
            match key.code {
                KeyCode::Esc => {
                    self.admin_mode = false;
                    return None;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.admin_harness_idx = self.admin_harness_idx.saturating_sub(1);
                    return None;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let n = crate::tui::admin::Harness::ALL.len();
                    self.admin_harness_idx = (self.admin_harness_idx + 1) % n;
                    return None;
                }
                KeyCode::Char('s') => {
                    self.sync_selected_harness();
                    return None;
                }
                KeyCode::Char('v') => {
                    self.admin_key_revealed = !self.admin_key_revealed;
                    return None;
                }
                _ => return None,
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
        if self.modal.is_some() || self.metrics_mode || self.swarm_mode || self.admin_mode {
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
                | AppAction::SetMode(_)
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
        AppAction::SetMode(mode) => {
            let result = match cluster_path {
                Some(cp) => crate::modes::switch(cp,mode,false).await,
                None => Err(anyhow::anyhow!("missing cluster path")),
            };
            let ok=result.is_ok();
            let msg=result.unwrap_or_else(|err|err.to_string());
            AppEvent::ActionDone {
                work_id,level: if ok {ToastLevel::Ok} else {ToastLevel::Err},
                log_msg:msg.clone(),toast_msg:msg,unloaded_model:None,trigger_refresh:ok,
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
        AppAction::SetMode(mode) => format!("switching to {mode}"),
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

fn diagnose_backend_error(b: &BackendRow) -> &str {
    if b.state_word == "on demand" {
        return "Supervised backend — starts on first request";
    }
    if let Some(hint) = b.hint.as_deref().filter(|h| !h.is_empty()) {
        return hint;
    }
    let lower = b.error.as_deref().unwrap_or("").to_ascii_lowercase();
    if lower.contains("refused") || lower.contains("couldn't connect") {
        "Host reachable, engine not listening — starting up or stopped (auto-retrying)"
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "Connection timed out — host booting, Wi-Fi flapping, or firewall (auto-retrying)"
    } else if lower.contains("operation not permitted") || lower.contains("permission denied") {
        "Permission denied — check macOS Local Network privacy or firewall"
    } else if lower.contains("host is down")
        || lower.contains("no route")
        || lower.contains("unreachable")
        || lower.contains("error sending request")
    {
        "Host unreachable — verify power/LAN IP, Tailscale, or update cluster.yaml (auto-retrying)"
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

pub(crate) fn format_capacity_lines(cap: &Value) -> Vec<String> {
    let Some(pools) = cap.get("pools").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    if pools.is_empty() {
        return Vec::new();
    }
    let mut names: Vec<&String> = pools.keys().collect();
    names.sort();
    let mut lines = vec!["pools:".to_string()];
    for name in names {
        let pool = &pools[name];
        let hw_slots = pool.get("hardware_slots").and_then(|v| v.as_u64()).unwrap_or(0);
        let active = pool.get("active_leases").and_then(|v| v.as_u64()).unwrap_or(0);
        lines.push(format!(
            "  pool/{:<23} hardware_slots={:<3} active={}",
            name, hw_slots, active
        ));
    }
    lines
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
    let cap_url = format!("http://{}:{}/capacity", target.host, target.router_port);
    if let Ok(resp) = client
        .get(&cap_url)
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
    {
        if let Ok(cap) = resp.json::<Value>().await {
            for line in format_capacity_lines(&cap) {
                println!("{line}");
            }
        }
    }
    Ok(0)
}


mod render;

#[cfg(test)]
mod admin_tests;
#[cfg(test)]
mod tests;

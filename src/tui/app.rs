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
    Block, BorderType, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table,
    TableState, Wrap,
};
use ratatui::{Frame, Terminal};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::stdout;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::daemon::{cluster_ports, resolve_cluster_path};
use crate::tui::chromatophore::ChromatophoreRibbon;
use crate::tui::decisions::{default_log_path, read_recent_decisions, DecisionEntry};
use crate::tui::effects::EffectsEngine;
use crate::tui::palette;
use crate::tui::state::{summarize, BackendRow, ModelRow, ViewState};
use crate::tui::theme::{
    color_or_reset, detect_depth, state_glyph, state_token, ColorDepth, Token,
};

const RAIL_MIN_WIDTH: u16 = 100;
const DOUBLE_CLICK_MS: u64 = 400;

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    Load(String),
    Unload(String),
    Sweep,
    UnloadAll,
    Probe,
    Reload,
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
    ActionDone {
        work_id: u64,
        level: ToastLevel,
        log_msg: String,
        toast_msg: String,
        unloaded_model: Option<String>,
        trigger_refresh: bool,
    },
}

pub struct CuttleApp {
    pub cluster_name: String,
    pub depth: ColorDepth,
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
    pub booted: bool,

    pub ribbon: ChromatophoreRibbon,
    pub effects: EffectsEngine,
    pub modal: Option<Modal>,
    pub toast: Option<Toast>,
    pub last_unloaded: Option<(String, Instant)>,
    pub last_click: Option<(usize, Instant)>,
    pub layout: LayoutCache,
    pub should_quit: bool,
}

impl CuttleApp {
    pub fn new(cluster_name: impl Into<String>, reduced_motion: bool) -> Self {
        Self {
            cluster_name: cluster_name.into(),
            depth: detect_depth(),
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
            booted: false,
            ribbon: ChromatophoreRibbon::new(reduced_motion),
            effects: EffectsEngine::new(reduced_motion),
            modal: None,
            toast: None,
            last_unloaded: None,
            last_click: None,
            layout: LayoutCache::default(),
            should_quit: false,
        }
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
        if let Some(t) = &self.toast {
            if Instant::now() >= t.expires_at {
                self.toast = None;
            }
        }
    }

    pub fn apply_poll(&mut self, ctl: Value, health: Value, decisions: Vec<DecisionEntry>) {
        let new_view = summarize(&ctl, &health);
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

        self.view = new_view;
        self.restore_selections();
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
        match name {
            "load" => self.selected_model().map(|m| AppAction::Load(m.name.clone())),
            "unload" => self
                .selected_model()
                .map(|m| AppAction::Unload(m.name.clone())),
            "sweep" => Some(AppAction::Sweep),
            "probe" => Some(AppAction::Probe),
            "unload-all" => {
                self.modal = Some(Modal::ConfirmUnloadAll);
                None
            }
            "reload" => Some(AppAction::Reload),
            "inspector" => {
                self.drawer_tab = DrawerTab::Inspector;
                None
            }
            "decisions" => {
                self.drawer_tab = DrawerTab::Decisions;
                self.narrow_drawer_open = true;
                None
            }
            "events" => {
                self.drawer_tab = DrawerTab::Events;
                self.narrow_drawer_open = true;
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
                    KeyCode::Char(c) => {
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
                self.drawer_tab = DrawerTab::Inspector;
                None
            }
            KeyCode::Char('2') => {
                self.drawer_tab = DrawerTab::Decisions;
                self.narrow_drawer_open = true;
                None
            }
            KeyCode::Char('3') => {
                self.drawer_tab = DrawerTab::Events;
                self.narrow_drawer_open = true;
                None
            }
            KeyCode::Char('d') => {
                if self.drawer_tab == DrawerTab::Decisions && self.narrow_drawer_open {
                    self.narrow_drawer_open = false;
                    self.drawer_tab = DrawerTab::Inspector;
                } else {
                    self.drawer_tab = DrawerTab::Decisions;
                    self.narrow_drawer_open = true;
                }
                None
            }
            KeyCode::Enter => {
                if self.focus == FocusPane::Models {
                    if let Some(m) = self.selected_model().cloned() {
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
            KeyCode::Char('l') => match self.selected_model() {
                Some(m) => Some(AppAction::Load(m.name.clone())),
                None => {
                    self.set_toast(ToastLevel::Warn, "no model selected");
                    None
                }
            },
            KeyCode::Char('u') => match self.selected_model() {
                Some(m) => Some(AppAction::Unload(m.name.clone())),
                None => {
                    self.set_toast(ToastLevel::Warn, "no model selected");
                    None
                }
            },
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
        if self.modal.is_some() {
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
                        self.drawer_tab = tab;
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
                .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
                .split(chunks[2]);
            self.render_models(frame, body[0]);
            self.render_drawer(frame, body[1]);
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
                format!(" · {}   ", self.cluster_name),
                Style::default().fg(color_or_reset(Token::Muted, d)),
            ),
        ];
        left_spans.extend(self.ribbon.render_spans(d));

        let sum = &self.view.summary;
        let dec_color = color_or_reset(state_token(&sum.decisioning), d);
        let right_line = Line::from(vec![
            Span::styled(
                format!(
                    "{}/{} serving · {:.1} GB · decisioning: ",
                    sum.serving, sum.total_backends, sum.total_loaded_gb
                ),
                Style::default().fg(color_or_reset(Token::Text, d)),
            ),
            Span::styled(
                format!("{} ", sum.decisioning),
                Style::default().fg(dec_color).add_modifier(Modifier::BOLD),
            ),
        ]);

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
        let title = format!(" Fleet ({}) ", self.view.backends.len());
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

        let header = Row::new(["", "MODEL", "SIZE", "BACKEND", "STATUS"]).style(
            Style::default()
                .fg(color_or_reset(Token::Muted, d))
                .bg(color_or_reset(Token::Abyss, d))
                .add_modifier(Modifier::BOLD),
        );

        let rows: Vec<Row> = self
            .view
            .models
            .iter()
            .map(|m| {
                let st_tok = if m.is_loaded {
                    Token::Chroma
                } else {
                    state_token(&m.backend_state)
                };
                let st_col = color_or_reset(st_tok, d);
                let dot = if m.is_loaded {
                    "●"
                } else {
                    state_glyph(&m.backend_state)
                };
                let mem_str = m
                    .memory_gb
                    .map(|g| format!("{g:.1} GB"))
                    .unwrap_or_else(|| "-".to_string());
                Row::new(vec![
                    Cell::from(dot).style(Style::default().fg(st_col)),
                    Cell::from(m.name.clone()).style(Style::default().fg(color_or_reset(Token::Text, d))),
                    Cell::from(mem_str).style(Style::default().fg(color_or_reset(Token::Muted, d))),
                    Cell::from(m.backend.clone())
                        .style(Style::default().fg(color_or_reset(Token::Biolume, d))),
                    Cell::from(m.backend_state.clone()).style(Style::default().fg(st_col)),
                ])
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Min(18),
                Constraint::Length(9),
                Constraint::Length(12),
                Constraint::Length(11),
            ],
        )
        .header(header)
        .block(block)
        .row_highlight_style(
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, d))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("›");

        frame.render_stateful_widget(table, area, &mut self.models_state);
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

        let tabs = [
            (DrawerTab::Inspector, "[1] Inspector"),
            (DrawerTab::Decisions, "[2] Decisions"),
            (DrawerTab::Events, "[3] Events"),
        ];
        let mut x = tab_bar.x;
        let mut tab_spans = Vec::new();
        for (tab, label) in tabs {
            let active = self.drawer_tab == tab;
            let style = if active {
                Style::default()
                    .fg(color_or_reset(Token::Ink, d))
                    .bg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Muted, d))
            };
            let w = label.len() as u16 + 2;
            let rect = Rect::new(x, tab_bar.y, w.min(tab_bar.right().saturating_sub(x)), 1);
            self.layout.drawer_tabs.push((tab, rect));
            tab_spans.push(Span::styled(format!(" {label} "), style));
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
            lines.push(Line::from(vec![
                Span::styled("Active:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("{} reqs", b.active_requests),
                    Style::default().fg(color_or_reset(Token::Text, d)),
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

        let eff_w = padded.width.saturating_sub(2).max(1);
        let wrapped_rows: u16 = lines
            .iter()
            .map(|l| (l.width() as u16).div_ceil(eff_w).max(1))
            .sum();
        let info_height = wrapped_rows.min(padded.height.saturating_sub(3));
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            Rect::new(padded.x, padded.y, padded.width, info_height),
        );

        let btn_y = padded.y + info_height + 1;
        if btn_y < padded.y + padded.height {
            let model_name = selected_model
                .as_ref()
                .map(|m| m.name.clone())
                .unwrap_or_default();
            let buttons: Vec<(AppAction, &str, Token)> = if fleet_mode {
                vec![
                    (AppAction::Probe, "[p] Probe", Token::Biolume),
                    (AppAction::Sweep, "[s] Sweep", Token::Chroma),
                    (AppAction::Reload, "[r] Reload", Token::Muted),
                ]
            } else {
                vec![
                    (AppAction::Load(model_name.clone()), "[l] Load", Token::Chroma),
                    (AppAction::Unload(model_name), "[u] Unload", Token::Gold),
                    (AppAction::Probe, "[p] Probe", Token::Biolume),
                    (AppAction::Sweep, "[s] Sweep", Token::Biolume),
                    (AppAction::Reload, "[r] Reload", Token::Muted),
                ]
            };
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
        let max_rows = area.height as usize;
        let total = self.events.len();
        let skip = total.saturating_sub(max_rows);
        let lines: Vec<Line> = self
            .events
            .iter()
            .skip(skip)
            .map(|e| {
                Line::from(Span::styled(
                    format!(" {e}"),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let line = Line::from(Span::styled(
            " ↑↓/jk select · Tab focus · Enter/l load · u unload · p probe · s sweep · d decisions · : palette · ? help · q quit",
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
        let w = area.width.clamp(30.min(area.width), 68);
        let h = match modal {
            Modal::Palette { .. } => 15.min(area.height.saturating_sub(2)),
            Modal::ConfirmUnloadAll => 7,
            Modal::Help => 14.min(area.height.saturating_sub(2)),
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
                    Line::from("  Tab           Cycle focus (Models → Fleet → Drawer)"),
                    Line::from("  1 / 2 / 3     Switch Inspector / Decisions / Events"),
                    Line::from("  Enter / l     Load selected model"),
                    Line::from("  u / z         Unload model / Undo within 5s"),
                    Line::from("  s / p / r     Sweep idle models / Probe fleet / Reload config"),
                    Line::from("  d             Toggle Routing Decisions tab"),
                    Line::from("  :             Fuzzy command palette"),
                    Line::from("  Mouse         Click row, double-click load/unload, wheel scroll"),
                    Line::from(""),
                    Line::from("  Press Esc or ? to close"),
                ];
                frame.render_widget(Paragraph::new(text).block(b), popup);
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

async fn fetch_state(client: &reqwest::Client, controller_port: u16, router_port: u16) -> (Value, Value) {
    let ctl = match client
        .get(format!("http://127.0.0.1:{controller_port}/state"))
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        Ok(r) => r.json::<Value>().await.unwrap_or_else(|e| {
            json!({"backends": {}, "models": {}, "error": e.to_string()})
        }),
        Err(e) => json!({"backends": {}, "models": {}, "error": e.to_string()}),
    };

    let health = match client
        .get(format!("http://127.0.0.1:{router_port}/healthz"))
        .timeout(Duration::from_secs(4))
        .send()
        .await
    {
        Ok(r) => r.json::<Value>().await.unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    };

    (ctl, health)
}

async fn run_action(
    client: &reqwest::Client,
    controller_port: u16,
    action: AppAction,
    work_id: u64,
    tx: mpsc::Sender<AppEvent>,
) {
    let base = format!("http://127.0.0.1:{controller_port}");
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
            let url = format!("{base}/unload?model={}", urlencoding::encode(&model));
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
                        Some(model.clone())
                    } else {
                        None
                    };
                    let toast_msg = if unloaded_model.is_some() {
                        format!("unloaded {model} (z to undo)")
                    } else {
                        format!("unload {model}: {st}")
                    };
                    AppEvent::ActionDone {
                        work_id,
                        level: if ok { ToastLevel::Ok } else { ToastLevel::Warn },
                        log_msg: format!("unload {model}: {st}"),
                        toast_msg,
                        unloaded_model,
                        trigger_refresh: true,
                    }
                }
                Err(e) => AppEvent::ActionDone {
                    work_id,
                    level: ToastLevel::Err,
                    log_msg: format!("unload {model} failed: {e}"),
                    toast_msg: format!("unload {model} failed"),
                    unloaded_model: None,
                    trigger_refresh: false,
                },
            }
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
    };
    let _ = tx.send(ev).await;
}

fn action_label(action: &AppAction) -> String {
    match action {
        AppAction::Load(m) => format!("loading {m}"),
        AppAction::Unload(m) => format!("unloading {m}"),
        AppAction::Sweep => "sweeping idle models".to_string(),
        AppAction::UnloadAll => "unloading all models".to_string(),
        AppAction::Probe => "probing fleet".to_string(),
        AppAction::Reload => "reloading config".to_string(),
    }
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
    let cluster = resolve_cluster_path().unwrap_or_else(|| PathBuf::from("cluster.yaml"));
    let (router_port, controller_port, _) = cluster_ports(Some(&cluster));
    let cluster_name = cluster
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("cluster")
        .to_string();

    let reduced = std::env::var("CUTTLE_NO_MOTION")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let mut app = CuttleApp::new(cluster_name, reduced);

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

    let client = reqwest::Client::builder().no_proxy().build()?;
    let log_path = default_log_path();
    let (tx, mut rx) = mpsc::channel::<AppEvent>(32);

    // Initial immediate poll
    let tx_init = tx.clone();
    let c_init = client.clone();
    let lp_init = log_path.clone();
    tokio::spawn(async move {
        let (ctl, health) = fetch_state(&c_init, controller_port, router_port).await;
        let decisions = read_recent_decisions(&lp_init, 30);
        let _ = tx_init
            .send(AppEvent::PollResult {
                ctl,
                health,
                decisions,
            })
            .await;
    });

    let mut events = EventStream::new();
    let mut poll_tick = tokio::time::interval(Duration::from_secs(2));
    let mut frame_tick = tokio::time::interval(Duration::from_millis(33));
    let mut last_frame = Instant::now();

    loop {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(last_frame);
        last_frame = now;
        terminal.draw(|f| app.render(f, elapsed))?;

        if app.should_quit {
            break;
        }

        tokio::select! {
            _ = frame_tick.tick() => {
                app.tick(Duration::from_millis(33));
            }
            _ = poll_tick.tick() => {
                let tx_p = tx.clone();
                let c_p = client.clone();
                let lp_p = log_path.clone();
                tokio::spawn(async move {
                    let (ctl, health) = fetch_state(&c_p, controller_port, router_port).await;
                    let decisions = read_recent_decisions(&lp_p, 30);
                    let _ = tx_p.send(AppEvent::PollResult { ctl, health, decisions }).await;
                });
            }
            Some(ev) = rx.recv() => {
                match ev {
                    AppEvent::PollResult { ctl, health, decisions } => {
                        app.apply_poll(ctl, health, decisions);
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
                            tokio::spawn(async move {
                                let (ctl, health) = fetch_state(&c_r, controller_port, router_port).await;
                                let decisions = read_recent_decisions(&lp_r, 30);
                                let _ = tx_r.send(AppEvent::PollResult { ctl, health, decisions }).await;
                            });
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
                    let tx_a = tx.clone();
                    let c_a = client.clone();
                    tokio::spawn(run_action_task(c_a, controller_port, action, work_id, tx_a));
                }
            }
        }
    }

    restore_terminal();
    Ok(0)
}

async fn run_action_task(
    client: reqwest::Client,
    controller_port: u16,
    action: AppAction,
    work_id: u64,
    tx: mpsc::Sender<AppEvent>,
) {
    run_action(&client, controller_port, action, work_id, tx).await;
}

pub async fn print_plain() -> Result<i32> {
    let Some(cluster) = resolve_cluster_path() else {
        println!("error: no cluster.yaml here and none recorded");
        return Ok(1);
    };
    let (router_port, controller_port, _) = cluster_ports(Some(&cluster));
    let client = reqwest::Client::builder().no_proxy().build()?;
    let (ctl, health) = fetch_state(&client, controller_port, router_port).await;
    let view = summarize(&ctl, &health);
    println!("cuttle · cluster {}", cluster.display());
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

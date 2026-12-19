//! Colony follows a session queue. Only explicitly tagged streams belong to workers.
use super::{
    app::CuttleApp,
    state::ViewState,
    theme::{color_or_reset, ColorDepth, Token},
};
use crossterm::event::KeyCode;
use ratatui::{
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

mod draw;
#[cfg(test)]
mod tests;

#[derive(Default, Clone, Deserialize)]
#[serde(default)]
struct Task {
    id: String,
    title: Option<String>,
    objective: Option<String>,
    task: String,
    state: String,
    worker: Option<String>,
    attempts: u32,
    started_ms: Option<u64>,
    ended_ms: Option<u64>,
    evidence: Option<String>,
    after: Vec<String>,
}
impl Task {
    fn label(&self) -> String {
        let label = self
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.task.lines().find(|s| !s.trim().is_empty()))
            .unwrap_or(&self.id);
        clean(label)
    }
    fn active(&self) -> bool {
        matches!(self.state.as_str(), "running" | "launching")
    }
    fn tint(&self) -> Token {
        match self.state.as_str() {
            "verified" => Token::Chroma,
            "review" => Token::Gold,
            "running" => Token::Biolume,
            "launching" => Token::Violet,
            "failed" => Token::Magma,
            "blocked" => Token::Gold,
            _ => Token::Muted,
        }
    }
}
#[derive(Default, Clone, Deserialize)]
struct Queue {
    pool: String,
    slots: usize,
    tasks: Vec<Task>,
    #[serde(default)]
    paused: bool,
}
impl Queue {
    fn finished(&self) -> bool {
        !self.paused
            && !self.tasks.is_empty()
            && self
                .tasks
                .iter()
                .all(|t| matches!(t.state.as_str(), "verified" | "failed" | "blocked"))
    }
}
#[derive(Default, Clone, Deserialize)]
#[serde(default)]
struct Worker {
    replaces: Option<String>,
    steer_requested_ms: Option<u64>,
    steer_delivered_ms: Option<u64>,
    activity: Option<String>,
    updated_ms: Option<u64>,
    model: Option<String>,
    node: Option<String>,
    context_used: Option<u64>,
    context_limit: Option<u64>,
    history: Vec<String>,
    started_ms: Option<u64>,
}
#[derive(Default, Clone, Deserialize)]
#[serde(default)]
struct Session {
    run: String,
    brain: String,
    updated_ms: u64,
    context_used: Option<u64>,
    context_limit: Option<u64>,
    workers: HashMap<String, Worker>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Map {
    Neural,
    Halftone,
    Ascii,
    #[default]
    Bioluminescence,
}

impl Map {
    fn dots(self) -> bool {
        matches!(self, Self::Halftone | Self::Ascii | Self::Bioluminescence)
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Mantle {
    #[default]
    Idle,
    Active,
    Busy,
    Waiting,
    Attention,
    Complete,
}

impl Mantle {
    fn for_queue(q: &Queue, stale: bool) -> Self {
        if q.tasks.is_empty() {
            return Self::Idle;
        }
        if q.tasks.iter().all(|t| t.state == "verified") {
            return Self::Complete;
        }
        if !q.finished() && (stale || q.paused) {
            return Self::Waiting;
        }
        if q.tasks.iter().any(|t| matches!(t.state.as_str(), "failed" | "blocked")) {
            return Self::Attention;
        }
        let running = q.tasks.iter().filter(|t| t.active()).count();
        if running == 0 {
            Self::Waiting
        } else if q.slots > 0 && running >= q.slots {
            Self::Busy
        } else {
            Self::Active
        }
    }

    fn speed(self) -> f64 {
        match self {
            Self::Idle => 0.52,
            Self::Active => 1.,
            Self::Busy => 1.32,
            Self::Waiting => 0.25,
            Self::Attention => 0.65,
            Self::Complete => 0.38,
        }
    }
}

#[derive(Default)]
pub struct SwarmState {
    run: String,
    runs: Vec<String>,
    queue: Queue,
    live: Session,
    stale: bool,
    // Issue #141: authoritative colony snapshot from the controller /state
    // poll, plus when we last heard from the controller at all.
    controller: Option<ControllerFeed>,
    controller_contact_ms: u64,
    selected: usize,
    control: bool,
    // Control doubles as the history overlay. Remember which map H returns to.
    map: Map,
    history_pin: bool,
    focus: bool,
    inspect: bool,
    compact: std::cell::Cell<bool>,
    positions: std::cell::RefCell<draw::Motion>,
    orbit: std::cell::RefCell<draw::Orbit>,
    awakening: Option<f64>,
    completion: Option<f64>,
    scroll: u16,
    scroll_limit: std::cell::Cell<u16>,
    pinned: Option<String>,
    frozen: Option<Box<ViewState>>,
    now: u64,
    phase: f64,
    refresh_phase: f64,
    mantle_phase: f64,
    mantle: Mantle,
    reduced: bool,
}

/// Issue #141: how long a controller swarm feed stays authoritative before
/// the view falls back to the local ledger copy and marks itself stale.
/// The TUI polls the controller every ~2s; 5s tolerates two missed polls.
const CONTROLLER_FRESH_MS: u64 = 5_000;

/// Issue #141: the authoritative worker list as reported by a controller
/// `/state` poll. While fresh it replaces the local `.cuttle/swarm` ledger
/// copy in [`SwarmState::refresh`]; the ledger is only a fallback and the
/// view says so once the controller stops reporting.
#[derive(Clone)]
struct ControllerFeed {
    run: String,
    queue: Queue,
    live: Option<Session>,
    received_ms: u64,
}

fn clean(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(char::is_control, "")
}
// Project only a fresh, unambiguous replacement onto the in-memory view.
// The saved task state and the attempt budget belong to the queue.
fn project_replacements(q: &mut Queue, live: &mut Option<Session>, report: Session) {
    let mut by_original = HashMap::new();
    for (id, worker) in report.workers {
        let Some(original) = worker.replaces.clone() else { continue };
        if original.is_empty() || id.is_empty() || original == id {
            continue;
        }
        by_original.entry(original).and_modify(|v| *v = None).or_insert(Some((id, worker)));
    }
    for task in &mut q.tasks {
        if task.state != "failed" {
            continue;
        }
        let Some((id, worker)) = task.worker.as_ref().and_then(|old| by_original.remove(old)).flatten() else {
            continue;
        };
        let session = live.get_or_insert_with(Session::default);
        session.updated_ms = session.updated_ms.max(report.updated_ms);
        task.worker = Some(id.clone());
        task.started_ms = worker.started_ms;
        task.ended_ms = None;
        task.state = "running".into();
        session.workers.insert(id, worker);
    }
}

fn read<T: serde::de::DeserializeOwned>(p: &Path) -> Option<T> {
    let meta = p.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
        return None;
    }
    serde_json::from_slice(&fs::read(p).ok()?).ok()
}
fn modified(p: &Path) -> u64 {
    p.symlink_metadata()
        .ok()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}
impl SwarmState {
    pub fn new(reduced: bool) -> Self {
        Self {
            reduced,
            ..Self::default()
        }
    }
    pub fn tick(&mut self, dt: Duration) {
        if !self.reduced && self.frozen.is_none() {
            self.phase += dt.as_secs_f64();
            self.mantle_phase += dt.as_secs_f64() * self.mantle.speed();
        }
    }

    /// Issue #141: ingest one controller `/state` poll. When the payload
    /// carries a `swarm` section (`run`, `queue`, `live`) it is the
    /// authoritative worker list until it ages out. A poll without the
    /// section still proves the controller is reachable, so the ledger
    /// fallback is marked as potentially diverged instead of silently
    /// pretending to be current.
    pub fn apply_controller_state(&mut self, ctl: &serde_json::Value, now: u64) {
        self.controller_contact_ms = now;
        let Some(swarm) = ctl.get("swarm").filter(|v| v.is_object()) else {
            self.controller = None;
            return;
        };
        let mut run = swarm
            .get("run")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let queue = swarm
            .get("queue")
            .and_then(|v| serde_json::from_value::<Queue>(v.clone()).ok())
            .unwrap_or_default();
        let live = swarm
            .get("live")
            .and_then(|v| serde_json::from_value::<Session>(v.clone()).ok())
            .filter(|s| run.is_empty() || s.run == run);
        if run.is_empty() {
            run = live.as_ref().map_or(String::new(), |s| s.run.clone());
        }
        self.controller = Some(ControllerFeed {
            run,
            queue,
            live,
            received_ms: now,
        });
    }
    pub fn refresh(&mut self, dir: &Path, now: u64) {
        if self.frozen.is_some() {
            return;
        }
        self.now = now;
        self.refresh_phase = self.phase;
        let mut files = vec![];
        if !dir.is_symlink() {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = entry.path();
                let Some(name) = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_suffix(".json"))
                else {
                    continue;
                };
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    continue;
                }
                let ts = modified(&p);
                if ts > 0 {
                    // A fresh session report takes precedence over a queue alone,
                    // including on filesystems with coarse modification times.
                    let beat = modified(&dir.join(format!("{name}.live.json")))
                        .max(modified(&dir.join(format!("{name}.replacements.json"))));
                    let reporting = beat > 0 && now.saturating_sub(beat) <= 60_000;
                    files.push((reporting, ts.max(beat), name.to_string()));
                }
            }
        }
        files.sort_unstable_by(|a, b| b.cmp(a));
        self.runs = files.iter().map(|(_, _, s)| s.clone()).collect();
        // Issue #141: the controller's run belongs in history even when the
        // ledger copy has not caught up (or never existed).
        if let Some(f) = self.controller.as_ref() {
            if !f.run.is_empty() && !self.runs.contains(&f.run) {
                self.runs.push(f.run.clone());
            }
        }
        // Simultaneous sessions update their live files independently. Stay on
        // the current live run even if a different heartbeat is newer.
        let following = self.queue.tasks.iter().any(Task::active)
            && self.live.run == self.run
            && !self.run.is_empty()
            && now.saturating_sub(self.live.updated_ms) <= 60_000;
        if self
            .pinned
            .as_ref()
            .is_some_and(|id| !self.runs.contains(id))
        {
            self.pinned = None;
        }
        let lock = self
            .pinned
            .as_deref()
            .or_else(|| (self.inspect || following).then_some(self.run.as_str()));
        let choice = files
            .iter()
            .filter(|(_, ts, id)| match lock {
                Some(sel) => sel == id,
                None => now.saturating_sub(*ts) < 900_000 || id == &self.run,
            })
            .find_map(|(_, ts, id)| {
                let mut q = read::<Queue>(&dir.join(format!("{id}.json")))?;
                let mut live = read::<Session>(&dir.join(format!("{id}.live.json")))
                    .filter(|s| s.run == *id);
                if let Some(report) = read::<Session>(&dir.join(format!("{id}.replacements.json")))
                    .filter(|r| r.run == *id && r.updated_ms <= now && now - r.updated_ms <= 15_000)
                {
                    project_replacements(&mut q, &mut live, report);
                }
                // A paused session may keep heartbeating after all workers drain.
                // Keep its ledger in history without masking another live run.
                if q.paused
                    && !q.tasks.iter().any(Task::active)
                    && self.pinned.is_none()
                    && !self.inspect
                    && !self.control
                {
                    return None;
                }
                // A coordinator can report its model before assigning the first task.
                let reporting = live.as_ref().is_some_and(|s| {
                    !s.brain.is_empty() && now.saturating_sub(s.updated_ms) <= 60_000
                });
                (reporting || !q.tasks.is_empty()).then_some((*ts, id.clone(), q, live))
            });
        // Expire by the ledger write, even when a coordinator keeps heartbeating.
        let choice = choice.filter(|(_, id, q, _)| {
            self.pinned.is_some()
                || self.inspect
                || self.control
                || !q.finished()
                || now.saturating_sub(modified(&dir.join(format!("{id}.json")))) < 8000
        });
        // Issue #141: while the controller feed is fresh it is the
        // authoritative worker list; the local ledger copy is only a
        // fallback. Pins and history inspection still win — those are
        // explicit user choices of a ledger run.
        let feed = self
            .controller
            .as_ref()
            .filter(|f| now.saturating_sub(f.received_ms) <= CONTROLLER_FRESH_MS);
        let choice = if let (Some(f), true) = (feed, self.pinned.is_none() && !self.inspect) {
            let mut live = f.live.clone();
            if let Some(s) = &mut live {
                // The controller poll is itself the heartbeat: a fresh feed
                // must not be marked stale by an old ledger timestamp.
                s.updated_ms = s.updated_ms.max(f.received_ms);
            }
            let id = if f.run.is_empty() {
                live.as_ref().map_or(String::new(), |s| s.run.clone())
            } else {
                f.run.clone()
            };
            Some((f.received_ms, id, f.queue.clone(), live))
        } else {
            choice
        };
        let (stamp, id, queue, live) = choice.unwrap_or_default();
        if id != self.run {
            self.positions.get_mut().reset();
            *self.orbit.get_mut() = draw::Orbit::default();
            self.awakening = None;
            self.completion = None;
            self.selected = queue.tasks.iter().position(Task::active).unwrap_or(0);
            self.inspect = false;
            self.scroll = 0;
        }
        // Issue #141: once the controller has been heard from, a missing or
        // aged-out feed means the ledger copy may have diverged (revived
        // workers, new ids). Fall back to the files but show the view as
        // last-known instead of pretending it is current.
        let fallback = feed.is_none() && self.controller_contact_ms > 0;
        self.stale = fallback
            || now.saturating_sub(live.as_ref().map_or(stamp, |s| s.updated_ms)) > 60_000;
        self.live = live.filter(|_| !self.stale).unwrap_or_default();
        let next = Mantle::for_queue(&queue, self.stale);
        // Observe transitions on the run ledger. A gap between batches, a
        // heartbeat, or opening a completed run in history is not a finale.
        if self.reduced || self.pinned.is_some() || self.stale || queue.paused {
            self.awakening = None;
            self.completion = None;
        } else if next == Mantle::Complete {
            if self.run == id && self.mantle != Mantle::Complete && !self.queue.tasks.is_empty() {
                self.completion = Some(self.phase);
            }
            self.awakening = None;
        } else {
            self.completion = None;
            if self.awakening.is_none() && queue.tasks.iter().any(Task::active) {
                if let Some(first) = queue.tasks.iter().filter_map(|t| t.started_ms).min() {
                    let age = now.saturating_sub(first);
                    if age < 2_000 {
                        self.awakening = Some(self.phase - age as f64 / 1000.);
                    }
                }
            }
        }
        self.run = id;
        self.mantle = next;
        self.queue = queue;
        self.normalize();
    }
    fn visible(&self) -> Vec<usize> {
        if self.control || self.compact.get() {
            let mut ids: Vec<_> = (0..self.queue.tasks.len()).collect();
            ids.sort_by_key(|&i| match self.queue.tasks[i].state.as_str() {
                "running" | "launching" => 0,
                "queued" => 2,
                "verified" => 3,
                _ => 1,
            });
            return ids;
        }
        if self.queue.finished() {
            return Vec::new();
        }
        self.queue
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.state != "verified")
            .map(|(id, _)| id)
            .collect()
    }
    fn normalize(&mut self) {
        let v = self.visible();
        if !self.inspect && !v.contains(&self.selected) {
            self.selected = v.first().copied().unwrap_or_default();
        }
    }
    fn shift(&mut self, delta: isize) {
        let v = self.visible();
        if !v.is_empty() {
            let pos = v.iter().position(|&i| i == self.selected).unwrap_or(0);
            self.selected = v[(pos as isize + delta).rem_euclid(v.len() as isize) as usize];
            self.scroll = 0;
        }
    }
    pub fn handle(&mut self, k: KeyCode, view: &ViewState, depth: ColorDepth) -> bool {
        use KeyCode::*;
        match k {
            Esc if self.inspect => {
                self.inspect = false;
                self.normalize();
            }
            Esc | Char('m' | 's') => {
                self.inspect = false;
                self.frozen = None;
                return true;
            }
            Char('f' | 'F') if !self.inspect && !self.control && !self.compact.get() => {
                self.focus = !self.focus
            }
            Char(' ') => {
                if self.frozen.take().is_none() {
                    self.frozen = Some(Box::new(view.clone()));
                }
            }
            Up | Char('k') if self.inspect => self.scroll = self.scroll.saturating_sub(1),
            Down | Char('j') if self.inspect => {
                self.scroll = self.scroll.saturating_add(1).min(self.scroll_limit.get())
            }
            Up | Char('k') | Left => self.shift(-1),
            Down | Char('j') | Right => self.shift(1),
            Enter if !self.visible().is_empty() => {
                self.inspect = true;
                self.scroll = 0;
            }
            Char('H' | 'h') if self.run.is_empty() && !self.runs.is_empty() => {
                self.control = true;
                self.pinned = Some(self.runs[0].clone());
                self.history_pin = true;
            }
            Char('d' | 'D') if depth == ColorDepth::Mono => {}
            Tab | BackTab | Char('H' | 'h' | 'd' | 'D') => {
                if self.history_pin {
                    self.history_pin = false;
                    self.pinned = None;
                }
                use Map::*;
                let target = match k {
                    Tab | BackTab if depth == ColorDepth::Mono => None,
                    Tab if self.control => Some(Bioluminescence),
                    Tab if self.map.dots() => Some(Neural),
                    BackTab if self.control => Some(Neural),
                    BackTab if self.map == Neural => Some(Bioluminescence),
                    Char('d' | 'D') if !self.control && self.map == Halftone => Some(Ascii),
                    Char('d' | 'D') if !self.control && self.map == Ascii => Some(Bioluminescence),
                    Char('d' | 'D') => Some(Halftone),
                    _ => None,
                };
                if let Some(map) = target {
                    self.map = map;
                    self.control = false;
                } else {
                    self.control = !self.control;
                }
                self.normalize();
            }
            Char('[' | ']') if !self.inspect && self.frozen.is_none() && !self.runs.is_empty() => {
                let current = self.pinned.as_ref().unwrap_or(&self.run);
                let i = self
                    .runs
                    .iter()
                    .position(|s| s == current)
                    .unwrap_or(if k == Char(']') {
                        self.runs.len() - 1
                    } else {
                        0
                    });
                let next = if k == Char(']') {
                    (i + 1) % self.runs.len()
                } else {
                    i.checked_sub(1).unwrap_or(self.runs.len() - 1)
                };
                self.history_pin = false;
                self.pinned = Some(self.runs[next].clone());
            }
            Char('a') => self.pinned = None,
            _ => {}
        }
        false
    }
    fn report(&self, t: &Task) -> Option<&Worker> {
        self.live.workers.get(t.worker.as_ref()?)
    }
    fn brain(&self) -> String {
        if self.queue.finished() && self.queue.tasks.iter().any(|t| t.state != "verified") {
            "Run ended".into()
        } else if self.live.brain.is_empty()
            && !self.queue.tasks.is_empty()
            && self.queue.tasks.iter().all(|t| t.state == "verified")
        {
            "Session complete".into()
        } else if self.live.brain.is_empty() {
            "Awaiting coordinator".into()
        } else {
            clean(&self.live.brain)
        }
    }
}

pub fn render_colony(app: &CuttleApp, f: &mut Frame, area: Rect) {
    let state = &app.swarm;
    let view = state.frozen.as_deref().unwrap_or(&app.view);
    draw::render(state, view, app.depth, f, area);
}

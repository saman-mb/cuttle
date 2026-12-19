//! Bioluminescence motion uses the same clock as the orbital projection.
use super::*;

#[derive(Default)]
pub(in crate::tui::swarm) struct Orbit {
    area: Rect,
    last: f64,
    pub(super) gaze: gaze::Gaze,
    previous: HashMap<usize, (Node, Point)>,
    pub(super) returns: Vec<(Node, f64)>,
    pulses: Vec<Pulse>,
    observed: HashMap<usize, (u64, bool)>,
    pub(super) last_return: f64,
}

struct Pulse {
    id: usize,
    at: u64,
    event: Signal,
    start: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Glow {
    Plain,
    Prefill,
    Streaming(Option<f64>),
    Working,
    Review,
    Error,
}

impl Glow {
    pub(super) fn caption(self) -> Option<String> {
        Some(match self {
            Self::Streaming(Some(rate)) => format!("{rate:.1} tok/s"),
            Self::Streaming(None) => "STREAMING".into(),
            Self::Prefill => "PREFILL".into(),
            Self::Error => "ERROR".into(),
            Self::Review => "REVIEW".into(),
            _ => return None,
        })
    }

    fn for_task(task: &Task, view: &ViewState) -> Self {
        match task.state.as_str() {
            "review" => Self::Review,
            "failed" => Self::Error,
            "running" => {
                let Some(worker) = task.worker.as_deref().filter(|id| !id.is_empty()) else {
                    return Self::Working;
                };
                let mut glow = Self::Working;
                for stream in &view.telemetry.active_streams {
                    if stream.worker.as_deref() != Some(worker) {
                        continue;
                    }
                    match stream.phase.as_str() {
                        "streaming" => return Self::Streaming(stream.live_tps),
                        "prefill" => glow = Self::Prefill,
                        _ => {}
                    }
                }
                glow
            }
            _ => Self::Plain,
        }
    }

    // Light is evaluated on the spherical surface, never on the caption.
    pub(super) fn light(self, u: f64, v: f64, w: f64, phase: f64) -> f64 {
        match self {
            Self::Streaming(_) => {
                let angle = u.atan2(w);
                let tilt = 1.5 * (phase * 0.6).sin();
                let crest = (angle * 2.6 + v * tilt - phase * 1.8).cos();
                0.08 + 0.49 * (0.5 + 0.5 * crest).powi(3) + 0.07 * (phase * 2.).sin()
            }
            Self::Prefill => {
                let y = 1.35 - 2.7 * (phase / 2.2).rem_euclid(1.);
                0.72 * (1. - (v - y).abs() / 0.56).max(0.)
            }
            Self::Working => 0.06 * phase.sin(),
            Self::Review => 0.38 * (1. - w) * (0.5 + 0.5 * (v.atan2(u) - phase).cos()),
            Self::Error => {
                let age = phase.rem_euclid(6.5);
                0.63 * (1. - (age - 0.18 - 0.48 * (1. - w)).abs() / 0.18).max(0.)
            }
            Self::Plain => 0.,
        }
    }
}

pub(super) const RETURN_TIME: f64 = 1.2;

impl Node {
    pub(super) fn returning(self, origin: Point, age: f64) -> Self {
        let u = (age / RETURN_TIME).clamp(0., 1.);
        let progress = u * u * (3. - 2. * u);
        let (dx, dy) = (origin.0 - self.pos.0, origin.1 - self.pos.1);
        let bend = 0.52 * progress * (1. - progress);
        Self {
            pos: (
                self.pos.0 + progress * dx - bend * dy,
                self.pos.1 + progress * dy + bend * dx,
            ),
            size: self.size * self.expansion * (1. - progress),
            expansion: 1.,
            color: mix(self.color, MINT, (u * 4.).min(1.)),
            depth: self.depth * (1. - progress) - progress,
            glow: Glow::Plain,
            signal: None,
            ..self
        }
    }
}

impl Orbit {
    // Only newly visible workers take a vacant slot. A page can span
    // non-contiguous task IDs when earlier tasks have been verified.
    pub(super) fn slots(&self, ids: &[usize], capacity: usize) -> Vec<usize> {
        let mut used = vec![false; capacity];
        let slots: Vec<_> =
            ids.iter()
                .map(|id| {
                    self.previous.get(id).map(|(n, _)| n.slot).filter(|&slot| {
                        slot < capacity && !std::mem::replace(&mut used[slot], true)
                    })
                })
                .collect();
        let mut free = used
            .iter()
            .enumerate()
            .filter_map(|(i, &taken)| (!taken).then_some(i));
        slots
            .into_iter()
            .map(|slot| slot.unwrap_or_else(|| free.next().expect("page fits orbit")))
            .collect()
    }

    // Reserve a path for each admitted event until it arrives. Never swap
    // an older pulse for a newer one in the middle of a crossing.
    fn observe(&mut self, s: &SwarmState, id: usize) {
        let task = &s.queue.tasks[id];
        let Some((event, at)) = last_signal(s, task) else {
            return;
        };
        let Some((_, age)) = recent(s, task) else {
            return;
        };
        let key = (at, event.incoming());
        if let Some(previous) = self.observed.insert(id, key) {
            if previous == key {
                return;
            }
            // A corrected snapshot of the same instant supersedes the old direction.
            if previous.0 == at {
                self.pulses.retain(|p| p.id != id || p.at != at);
            }
        }
        if self.pulses.len() < 8 && age < halftone::TRAVEL {
            self.pulses.push(Pulse {
                id,
                at,
                event,
                start: s.phase - age,
            });
        }
    }

    pub(super) fn links(&self, phase: f64) -> impl Iterator<Item = Node> + '_ {
        self.pulses.iter().filter_map(move |p| {
            let mut node = self.previous.get(&p.id).map(|(n, _)| *n).or_else(|| {
                self.returns
                    .iter()
                    .find(|(n, _)| n.id == p.id)
                    .map(|(n, _)| *n)
            })?;
            node.signal = Some((p.event, phase - p.start));
            Some(node)
        })
    }

    pub(super) fn project(
        &mut self,
        s: &SwarmState,
        view: &ViewState,
        area: Rect,
        origin: Point,
        nodes: &mut [Node],
    ) {
        let animate = !s.reduced && !s.stale && s.pinned.is_none() && !s.queue.paused;
        let dt = (s.phase - self.last).max(0.);
        if area != self.area || !animate || dt > 1. {
            self.gaze = gaze::Gaze::default();
            self.previous.clear();
            self.returns.clear();
            self.observed.clear();
            self.pulses.clear();
            self.last_return = 0.;
        }
        self.pulses.retain(|p| s.phase - p.start < halftone::TRAVEL);
        self.last = s.phase;
        self.area = area;
        let mut old = std::mem::take(&mut self.previous);
        for node in nodes.iter_mut() {
            let task = &s.queue.tasks[node.id];
            if s.stale || s.pinned.is_some() {
                continue;
            }
            node.glow = Glow::for_task(task, view);
            node.color = match node.glow {
                Glow::Streaming(_) => 0x23ec90,
                Glow::Prefill => PURPLE,
                Glow::Working => CYAN,
                Glow::Review => GOLD,
                Glow::Error => 0xff394e,
                Glow::Plain => node.color,
            };
            if !animate {
                continue;
            }
            let steer = node.signal.is_some_and(|(event, _)| matches!(event, Signal::SteerRequested))
                && last_signal(s, task).is_some_and(|(_, at)| self.observed.get(&node.id) != Some(&(at, false)));
            self.gaze.notice(node, old.get(&node.id).map(|(n, _)| n.glow), steer);
            self.observe(s, node.id);
            let speed = match node.glow {
                Glow::Streaming(rate) => 1.8 + (rate.unwrap_or_default().max(0.) / 24.).ln_1p().min(3.5),
                Glow::Working => 1.6,
                _ => 1.,
            };
            // Integrate the rate so telemetry changes never jump the highlight.
            if let Some((prev, target)) = old.remove(&node.id) {
                node.spin = prev.spin + dt * speed;
                // A batch can change every orbit slot. Ease the destination,
                // separately from the launch, so existing workers never respawn.
                let follow = 1. - (-dt * 4.5).exp();
                node.pos.0 = target.0 + follow * (node.pos.0 - target.0);
                node.pos.1 = target.1 + follow * (node.pos.1 - target.1);
                node.size = prev.size + follow * (node.size - prev.size);
                node.depth = prev.depth + follow * (node.depth - prev.depth);
            } else {
                node.spin = node.id as f64 * 2.4;
            }
            let target = node.pos;
            if task.active() {
                if let Some(start) = task.started_ms {
                    let age =
                        s.now.saturating_sub(start) as f64 / 1000. + s.phase - s.refresh_phase;
                    let u = ((age - (node.id % 6) as f64 * 0.08) / 1.15).clamp(0., 1.);
                    let k = u * u * (3. - 2. * u);
                    node.expansion = k;
                    let (dx, dy) = (node.pos.0 - origin.0, node.pos.1 - origin.1);
                    let bend = 0.42 * k * (1. - k);
                    node.pos = (origin.0 + k * dx - bend * dy, origin.1 + k * dy + bend * dx);
                }
            }
            self.previous.insert(node.id, (*node, target));
        }
        if animate {
            self.gaze.update(s.phase, origin, nodes);
        }
        for (id, (node, _)) in old {
            if s.queue.tasks.get(id).is_some_and(|t| t.state == "verified") {
                self.observe(s, id);
                let depart = self
                    .pulses
                    .iter()
                    .filter(|p| p.id == id)
                    .map(|p| p.start + halftone::TRAVEL)
                    .fold(s.phase, f64::max);
                self.last_return = self.last_return.max(depart + RETURN_TIME);
                self.returns.push((node, depart));
            }
        }
        self.returns.retain(|(_, at)| s.phase - at < RETURN_TIME);
    }
}

#[test]
fn phases_match_only_the_exact_worker_even_on_a_shared_model() {
    let mut view = CuttleApp::new("demo", false).view;
    crate::tui::state::apply_telemetry(
        &mut view,
        &serde_json::json!({"active_streams":[
            {"id":1,"model":"shared","worker":"a","phase":"prefill"},
            {"id":2,"model":"shared","worker":"b","phase":"streaming","live_tps":42.0}
        ]}),
    );
    let mut task = Task {
        state: "running".into(),
        ..Task::default()
    };
    for (id, expected) in [
        ("a", Glow::Prefill),
        ("b", Glow::Streaming(Some(42.))),
        ("c", Glow::Working),
    ] {
        task.worker = Some(id.into());
        assert_eq!(Glow::for_task(&task, &view), expected);
    }
    assert!(Glow::Error.light(0., 0., 1., 0.18) > 0.);
    assert_eq!(Glow::Error.light(0., 0., 1., 3.), 0.);
}

#[test]
fn existing_workers_ease_to_new_slots_then_shrink_from_their_last_position() {
    let mut app = CuttleApp::new("demo", false);
    app.swarm.reduced = false;
    app.swarm.queue.tasks.push(Task {
        state: "review".into(),
        ..Task::default()
    });
    let mut orbit = Orbit::default();
    let area = Rect::new(0, 0, 160, 48);
    let hub = (80., 48.);
    let mut nodes = [Node {
        slot: 0,
        id: 0,
        pos: (140., 48.),
        size: 6.,
        depth: 0.,
        live: false,
        color: GOLD,
        signal: None,
        glow: Glow::Plain,
        spin: 0.,
        expansion: 1.,
    }];
    orbit.project(&app.swarm, &app.view, area, hub, &mut nodes);
    app.swarm.phase = 0.02;
    nodes[0].pos = (96., 20.);
    orbit.project(&app.swarm, &app.view, area, hub, &mut nodes);
    assert!((135. ..140.).contains(&nodes[0].pos.0));
    app.swarm.queue.tasks[0].state = "verified".into();
    orbit.project(&app.swarm, &app.view, area, hub, &mut []);
    let (source, _) = orbit.returns[0];
    assert_eq!(source.returning(hub, 0.).pos, nodes[0].pos);
    let mid = source.returning(hub, RETURN_TIME / 2.);
    assert_eq!(mid.size, 3.);
    assert!(mid.pos.0 > hub.0 && mid.pos.0 < source.pos.0);
    let end = source.returning(hub, RETURN_TIME);
    assert_eq!(end.pos, hub);
    assert_eq!(end.size, 0.);
    app.swarm.phase += 0.7;
    orbit.project(&app.swarm, &app.view, area, hub, &mut []);
    assert_eq!(orbit.returns.len(), 1);
    app.swarm.phase += 0.7;
    orbit.project(&app.swarm, &app.view, area, hub, &mut []);
    assert!(orbit.returns.is_empty());
}

#[test]
fn finishing_workers_leave_the_remaining_orbits_intact() {
    use ratatui::{backend::TestBackend, Terminal};
    let mut app = CuttleApp::new("demo", false);
    app.depth = ColorDepth::TrueColor;
    app.swarm.map = Map::Bioluminescence;
    app.swarm.reduced = false;
    app.swarm.queue.tasks = (0..15)
        .map(|i| Task {
            id: i.to_string(),
            state: "review".into(),
            ..Task::default()
        })
        .collect();
    let mut term = Terminal::new(TestBackend::new(176, 47)).unwrap();
    let mut observe = |app: &CuttleApp| {
        term.draw(|f| render_colony(app, f, f.area())).unwrap();
        let orbit = app.swarm.orbit.borrow();
        let (node, _) = orbit.previous[&14];
        (node.slot, node.pos, node.size)
    };
    let initial = observe(&app);
    let page = app.swarm.orbit.borrow().slots(&[20, 4, 2, 1, 17], 5);
    assert_eq!(page, [0, 4, 2, 1, 3]);
    for i in 0..14 {
        app.swarm.queue.tasks[i].state = "verified".into();
        app.swarm.phase += 0.05;
        let (slot, pos, size) = observe(&app);
        assert_eq!(slot, initial.0);
        assert!((pos.0 - initial.1 .0).hypot(pos.1 - initial.1 .1) < 6.);
        assert!((size - initial.2).abs() < 0.3);
    }
}

#[test]
fn steering_and_verification_do_not_interrupt_in_flight_messages() {
    let mut app = CuttleApp::new("demo", false);
    let s = &mut app.swarm;
    s.reduced = false;
    s.now = 1000;
    s.queue.tasks.push(Task {
        state: "running".into(),
        worker: Some("x".into()),
        started_ms: Some(1000),
        ..Task::default()
    });
    let mut orbit = Orbit::default();
    let area = Rect::new(0, 0, 160, 48);
    let hub = (80., 48.);
    let mut nodes = [Node {
        slot: 0,
        id: 0,
        pos: (140., 48.),
        size: 6.,
        depth: 0.,
        live: true,
        color: CYAN,
        signal: None,
        glow: Glow::Plain,
        spin: 0.,
        expansion: 1.,
    }];
    orbit.project(s, &app.view, area, hub, &mut nodes);
    s.phase = 0.9;
    s.now = 1900;
    s.refresh_phase = s.phase;
    s.live.workers.insert(
        "x".into(),
        Worker {
            steer_requested_ms: Some(1900),
            ..Worker::default()
        },
    );
    nodes[0].pos = (140., 48.);
    orbit.project(s, &app.view, area, hub, &mut nodes);
    assert_eq!(orbit.links(s.phase).count(), 2);
    s.phase = 1.8;
    s.now = 2800;
    s.refresh_phase = s.phase;
    s.queue.tasks[0].state = "verified".into();
    s.queue.tasks[0].ended_ms = Some(2800);
    orbit.project(s, &app.view, area, hub, &mut []);
    assert_eq!(orbit.links(s.phase).count(), 3);
    let departure = orbit.returns[0].1;
    assert_eq!(departure, s.phase + halftone::TRAVEL);
    assert_eq!(orbit.last_return, departure + RETURN_TIME);
    for _ in 0..6 {
        s.phase += 0.5;
        orbit.project(s, &app.view, area, hub, &mut []);
    }
    assert_eq!(orbit.links(s.phase).count(), 1);
    assert_eq!(orbit.returns.len(), 1);
    s.phase += 0.2;
    orbit.project(s, &app.view, area, hub, &mut []);
    assert_eq!(orbit.links(s.phase).count(), 0);
    assert_eq!(orbit.returns.len(), 1);
}

#[test]
fn eyes_lead_rear_turn_then_settle_without_replaying_errors() {
    let mut app = CuttleApp::new("demo", false);
    let s = &mut app.swarm;
    s.reduced = false;
    for state in ["review", "failed"] {
        s.queue.tasks.push(Task { state: state.into(), ..Task::default() });
    }
    let mut orbit = Orbit::default();
    let mut nodes = [0, 1].map(|id| Node {
        id, slot: id, pos: (110. - 60. * id as f64, 28.), size: 5., depth: -0.6,
        live: false, color: CYAN, signal: None, glow: Glow::Plain, spin: 0., expansion: 1.,
    });
    let mut prev = 0.;
    for frame in 0..100 {
        s.phase = frame as f64 / 20.;
        orbit.project(s, &app.view, Rect::new(0, 0, 160, 48), (80., 48.), &mut nodes);
        let motion = orbit.gaze.pose(s.phase);
        assert!((motion.yaw - prev).abs() < 0.3);
        prev = motion.yaw;
        if frame == 3 {
            assert!(motion.eyes.0 < -0.5 && motion.yaw.abs() < 0.1);
        }
        if frame == 24 {
            assert!(motion.yaw < -2. && motion.wave > 0.9);
        }
        if frame >= 65 {
            assert_eq!(motion.yaw, 0.);
        }
    }
    s.reduced = true;
    orbit.project(s, &app.view, Rect::new(0, 0, 160, 48), (80., 48.), &mut nodes);
    assert_eq!(orbit.gaze.pose(s.phase).wave, 0.);
}

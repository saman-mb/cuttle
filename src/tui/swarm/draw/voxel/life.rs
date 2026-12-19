//! Bioluminescence motion uses the same clock as the orbital projection.
use super::*;

#[derive(Default)]
pub(in crate::tui::swarm) struct Orbit {
    area: Rect,
    last: f64,
    previous: HashMap<usize, (Point, f64)>,
    pub(super) returns: Vec<(Point, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Glow {
    Plain,
    Prefill,
    Streaming(f64),
    Working,
    Review,
    Error,
}

impl Glow {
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
                        "streaming" => return Self::Streaming(stream.live_tps.unwrap_or(0.)),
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
                let crest = (angle * 2. + v * 3.6 - phase).cos();
                0.38 * (0.5 + 0.5 * crest).powi(4)
            }
            Self::Prefill => {
                let y = 1.35 - 2.7 * (phase / 2.2).rem_euclid(1.);
                0.42 * (1. - (v - y).abs() / 0.46).max(0.)
            }
            Self::Working => 0.06 * phase.sin(),
            Self::Review => 0.38 * (1. - w) * (0.5 + 0.5 * (v.atan2(u) - phase).cos()),
            Self::Error => {
                let age = phase.rem_euclid(6.5);
                0.36 * (1. - (age - 0.18 - 0.48 * (1. - w)).abs() / 0.18).max(0.)
            }
            Self::Plain => 0.,
        }
    }
}

impl Orbit {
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
            self.previous.clear();
            self.returns.clear();
        }
        self.last = s.phase;
        self.area = area;
        let mut old = std::mem::take(&mut self.previous);
        for node in nodes {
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
                node.glow = Glow::Plain;
                continue;
            }
            let speed = match node.glow {
                Glow::Streaming(rate) => 1.8 + (rate.max(0.) / 24.).ln_1p().min(3.5),
                Glow::Working => 1.6,
                _ => 1.,
            };
            // Integrate the rate so telemetry changes never jump the highlight.
            node.spin = old
                .remove(&node.id)
                .map_or(node.id as f64 * 2.4, |(_, p)| p + dt * speed);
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
            self.previous.insert(node.id, (node.pos, node.spin));
        }
        for (id, (point, _)) in old {
            if s.queue.tasks.get(id).is_some_and(|t| t.state == "verified") {
                self.returns.push((point, s.phase));
            }
        }
        self.returns.retain(|(_, at)| s.phase - at < 1.25);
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
        ("b", Glow::Streaming(42.)),
        ("c", Glow::Working),
    ] {
        task.worker = Some(id.into());
        assert_eq!(Glow::for_task(&task, &view), expected);
    }
    assert!(Glow::Error.light(0., 0., 1., 0.18) > 0.);
    assert_eq!(Glow::Error.light(0., 0., 1., 3.), 0.);
}

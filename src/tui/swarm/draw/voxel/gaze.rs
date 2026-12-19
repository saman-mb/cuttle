//! One glance at a time. Sample the direction once so a crossing worker
//! cannot flip the turn from left to right at the back of the orbit.
use super::*;

#[derive(Default)]
pub(super) struct Gaze {
    turn: Option<Turn>,
    pending: Option<(u8, usize)>,
    next_scan: Option<f64>,
}

struct Turn {
    start: f64,
    yaw: f64,
    eyes: Point,
    colour: Option<Rgb>,
}

#[derive(Default)]
pub(super) struct Pose {
    pub yaw: f64,
    pub eyes: Point,
    pub attention: f64,
    pub wave: f64,
    pub colour: Option<Rgb>,
}

fn ease(x: f64) -> f64 {
    let u = x.clamp(0., 1.);
    u * u * (3. - 2. * u)
}

impl Gaze {
    pub fn notice(&mut self, node: &Node, previous: Option<Glow>, steer: bool) {
        let priority = match node.glow {
            Glow::Error if previous != Some(Glow::Error) => 3,
            Glow::Review if previous != Some(Glow::Review) => 2,
            _ if steer => 1,
            _ => return,
        };
        if self.pending.is_none_or(|(rank, _)| priority > rank) {
            self.pending = Some((priority, node.id));
        }
    }

    pub fn update(&mut self, now: f64, origin: Point, nodes: &[Node]) {
        let next = *self.next_scan.get_or_insert(now + 12.);
        if self
            .turn
            .as_ref()
            .is_some_and(|turn| now - turn.start < 4.8)
        {
            return;
        }
        let request = self.pending.take().and_then(|(priority, id)| {
            nodes.iter().find(|n| {
                n.id == id
                    && match priority {
                        3 => n.glow == Glow::Error,
                        2 => n.glow == Glow::Review,
                        _ => n.live,
                    }
            })
        });
        let target = request.or_else(|| {
            if now < next {
                return None;
            }
            nodes
                .iter()
                .filter(|n| n.live && n.depth < -0.35 && n.expansion > 0.9)
                .min_by(|a, b| a.depth.total_cmp(&b.depth))
        });
        let Some(n) = target else { return };
        let x = (n.pos.0 - origin.0) / origin.0;
        let y = (n.pos.1 - origin.1) / origin.1;
        let yaw = if n.depth < -0.12 {
            x.atan2(n.depth * 1.6)
        } else {
            x.atan2(0.55 + n.depth).clamp(-0.98, 0.98)
        };
        self.turn = Some(Turn {
            start: now,
            yaw,
            eyes: ((x * 3.).clamp(-1., 1.), (y * 2.).clamp(-1., 1.)),
            colour: request.map(|n| {
                if n.glow == Glow::Error {
                    0xffac4f
                } else {
                    GOLD
                }
            }),
        });
        self.next_scan = Some(now + 14. + 0.4 * (n.id % 9) as f64);
    }

    pub fn pose(&self, now: f64) -> Pose {
        let Some(turn) = &self.turn else {
            return Pose::default();
        };
        let t = now - turn.start;
        let look = ease(t / 0.2) * ease((2.18 - t) / 0.56);
        let attention = ease((t - 0.14) / 0.94) * ease((2.98 - t) / 1.24);
        Pose {
            yaw: turn.yaw * attention,
            eyes: (turn.eyes.0 * look, turn.eyes.1 * look),
            attention,
            wave: ease(t / 0.45) * ease((2.9 - t) / 0.85),
            colour: turn.colour,
        }
    }
}

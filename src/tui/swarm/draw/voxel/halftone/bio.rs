//! Event-driven light over a faint, distorted orbital field.
use super::*;

pub(in super::super) const TRAVEL: f64 = 3.1;

fn tint(event: Signal) -> Rgb {
    pigment(event.map_tint(Map::Bioluminescence))
}

fn envelope(age: f64, peak: f64) -> f64 {
    (1. - (age - peak).abs() / 0.65).max(0.).powi(2)
}

pub(super) fn arrival(node: &Node) -> f64 {
    match node.signal {
        Some((event, age)) if !event.incoming() => envelope(age, TRAVEL),
        _ => 0.,
    }
}

pub(super) fn skin(s: &SwarmState) -> (Rgb, Rgb, f64) {
    let (body, edge) = match s.mantle {
        Mantle::Idle => (0x6656ed, 0x4df6fc),
        Mantle::Active => (0x059adf, MINT),
        Mantle::Busy => (0x5864fc, 0x22f9e8),
        Mantle::Waiting => (0x9263ea, 0xffbf70),
        Mantle::Attention => (0xed636f, 0xffc076),
        Mantle::Complete => (0xf49e36, 0xffffac),
    };
    if s.reduced {
        return (body, edge, 0.);
    }
    if let Some(age) = s.awakening.map(|at| s.phase - at).filter(|age| *age < 1.8) {
        let rise = (age / 1.2).clamp(0., 1.);
        let beat = envelope(age, 0.55).max(0.6 * envelope(age, 1.18));
        return (mix(0x6656ed, body, rise), mix(edge, WHITE, beat * 0.8), beat);
    }
    if let Some(at) = s.completion {
        let beat = envelope(s.phase, (at + life::RETURN_TIME).max(s.orbit.borrow().last_return));
        return (mix(body, WHITE, beat * 0.55), edge, beat);
    }
    // Use only the strongest accent so a batch never amplifies the flash.
    let accent = s
        .queue
        .tasks
        .iter()
        .filter_map(|task| {
            let (event, age) = recent(s, task)?;
            let power = if event.incoming() {
                envelope(age, TRAVEL)
            } else {
                envelope(age, 0.12).max(0.72 * envelope(age, 0.72))
            };
            (power > 0.).then_some((power, event))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let breath = 0.5 + 0.5 * (s.mantle_phase * 2.1).sin();
    if let Some((power, event)) = accent {
        (
            mix(body, tint(event), power),
            mix(edge, WHITE, power * 0.6),
            power,
        )
    } else {
        (mix(body, edge, 0.20 * breath), edge, 0.22 * breath)
    }
}

impl Scene<'_> {
    pub(super) fn transitions(&mut self, layout: &Layout, s: &SwarmState) {
        let (cx, cy) = layout.origin;
        for &(source, at) in &s.orbit.borrow().returns {
            let age = s.phase - at;
            if age < 0. {
                if source.expansion > 0.12 {
                    self.sphere(&Node { signal: None, ..source }, source.size * source.expansion, s.phase);
                }
                continue;
            }
            let node = source.returning(layout.origin, age);
            // Keep the last rendered sphere and draw its wake behind it.
            for i in (1..=9).rev() {
                let trail = source.returning(layout.origin, age - f64::from(i) * 0.023);
                self.point(trail.pos, 20., (0.84 - 0.08 * f64::from(i)) * (1. - age / life::RETURN_TIME), MINT, None);
            }
            if node.size > 0.35 {
                self.sphere(&node, node.size, s.phase);
            }
        }
        let Some(at) = s.completion else { return };
        let arrival = (at + life::RETURN_TIME).max(s.orbit.borrow().last_return);
        let u = (s.phase - arrival) / 2.3;
        if !(0. ..1.).contains(&u) {
            return;
        }
        let r = 0.08 + 1.36 * u;
        let path = (0..=128).map(|i| {
            let (sn, cs) = (TAU * f64::from(i) / 128.).sin_cos();
            (cx + cx * r * cs, cy + cy * r * (sn - 0.17 * cs))
        });
        waves::stroke(path, |p, glyph| {
            self.point(p, -50., 0.78 * (1. - u * u), GOLD, Some(glyph));
        });
    }

    // Sample the field at a fixed number of vertices per ring. Interpolate
    // between them at braille resolution, independent of the worker count.
    pub(super) fn contours(&mut self, layout: &Layout, nodes: &[Node], t: f64) {
        let (cx, cy) = layout.origin;
        let tilt = -0.19 + 0.07 * (t * 0.24).sin();
        let density = if nodes.len() > 40 { 5 } else { 8 };
        for ring in 0..density {
            let r = 0.25 + 0.92 * f64::from(ring) / f64::from(density - 1);
            let path = (0..=96).map(|i| {
                let angle = TAU * f64::from(i) / 96.;
                let (sn, cs) = angle.sin_cos();
                let x = cx * r * cs;
                let y = cy
                    * r
                    * (0.68 * sn + tilt * cs + 0.042 * (3. * angle - 0.42 * t + r * 4.).sin());
                let mut pull = (0., 0.);
                for node in nodes {
                    let dx = node.pos.0 - cx - x;
                    let dy = node.pos.1 - cy - y;
                    let distance = dx * dx + dy * dy;
                    if distance < 625. {
                        let force = if node.live { 0.85 } else { 0.34 };
                        let weight = force * (1. - distance / 625.).powi(3);
                        pull.0 += weight * dx;
                        pull.1 += weight * dy;
                    }
                }
                let damp = 1. + (pull.0 * pull.0 + pull.1 * pull.1).sqrt() / 7.;
                (cx + x + pull.0 / damp, cy + y + pull.1 / damp)
            });
            waves::stroke(path, |pos, glyph| {
                let light = (0.09 + 0.055 * pos.1 / cy) * if nodes.len() > 40 { 0.74 } else { 1. };
                self.point(pos, -150., light, 0x509acf, Some(glyph));
            });
        }
    }

    pub(super) fn pulse(
        &mut self,
        origin: Point,
        node: &Node,
        t: f64,
        steps: i32,
        signal: Option<(i32, i32, char, Signal)>,
    ) {
        let (dx, dy) = (node.pos.0 - origin.0, node.pos.1 - origin.1);
        let point = |u: f64| {
            let bend = 2.2 * (u * PI).sin() * (t * 0.65 + node.id as f64 + 4. * u).sin();
            (origin.0 + dx * u + 0.38 * bend, origin.1 + dy * u + bend)
        };
        let path = (0..=steps).map(|i| point(f64::from(i) / f64::from(steps)));
        waves::stroke(path, |pos, glyph| {
            let mut light = if node.live { 0.17 } else { 0.09 };
            let mut hue = MINT;
            if let Some((tip, sign, _, event)) = signal {
                let progress = if dx.abs() >= dy.abs() * 0.5 {
                    (pos.0 - origin.0) / dx
                } else {
                    (pos.1 - origin.1) / dy
                };
                let behind = (tip - (progress * f64::from(steps)).round() as i32) * sign;
                hue = tint(event);
                if (0..=10).contains(&behind) {
                    light = 0.23 + 0.70 * (1. - f64::from(behind) / 11.).powi(2);
                    if matches!(event, Signal::SteerDelivered | Signal::SteerRequested)
                        && behind == 5
                    {
                        light = 0.9;
                    }
                }
            }
            self.point(pos, -100. + light, light, hue, Some(glyph));
        });
        // Sample the curve directly. Rounded braille cells can skip the
        // exact index of the leading edge, especially on diagonal links.
        if let (Some((_, _, arrow, event)), Some((_, age))) = (signal, node.signal) {
            let u = (age / TRAVEL).clamp(0., 1.);
            let pos = point(if event.incoming() { 1. - u } else { u });
            self.point(pos, -98., 1., tint(event), Some(arrow));
        }
    }

    // Combine signed wave heights before shading. A batch of simultaneous
    // assignments has one source at the hub, regardless of the queue size.
    pub(super) fn ripples(&mut self, layout: &Layout, nodes: &[Node]) {
        let mut sources = Vec::new();
        for node in nodes {
            let Some((event, age)) = node.signal else {
                continue;
            };
            if age >= TRAVEL {
                continue;
            }
            let pos = if event.incoming() {
                node.pos
            } else {
                layout.origin
            };
            sources.push((pos, age));
        }
        sources.sort_by(|a, b| a.1.total_cmp(&b.1));
        let mut hub = false;
        sources.retain(|(pos, _)| {
            if *pos != layout.origin {
                return true;
            }
            let first = !hub;
            hub = true;
            first
        });
        sources.truncate(3);
        if sources.is_empty() {
            return;
        }
        let range = layout.origin.0.min(layout.origin.1 * 1.5);
        for y in 0..self.area.height {
            for x in 0..self.area.width {
                let pos = (f64::from(x), 2. * f64::from(y));
                let mut sum = 0.;
                for &((cx, cy), age) in &sources {
                    let dist = ((cx - pos.0).powi(2) + ((cy - pos.1) * 1.45).powi(2)).sqrt();
                    let u = age / TRAVEL;
                    let delta = dist - u * range;
                    if delta.abs() < 12. {
                        sum += (delta * 0.65).cos() * (1. - delta.abs() / 12.) * (PI * u).sin();
                    }
                }
                let power = sum.abs().min(1.5);
                if power > 0.22 {
                    let hue = if sum > 0. { MINT } else { PURPLE };
                    let glyph = if power > 0.85 { '⠂' } else { '·' };
                    self.point(pos, -160., power * 0.22, hue, Some(glyph));
                }
            }
        }
    }
}

#[test]
fn simultaneous_dispatches_share_a_wave_and_returns_interfere() {
    let area = Rect::new(0, 0, 140, 46);
    let layout = Layout::new(area, 2, 0., true);
    let draw = |events: &[Signal]| {
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        let mut scene = Scene {
            buffer: &mut buffer,
            area,
            depth: vec![f64::NEG_INFINITY; area.area() as usize],
            colors: ColorDepth::TrueColor,
            ascii: false,
            bio: true,
        };
        let nodes: Vec<_> = events
            .iter()
            .enumerate()
            .map(|(id, &event)| Node {
                slot: id,
                glow: Glow::Plain,
                spin: 0.,
                expansion: 1.,
                id,
                pos: (95., 40.),
                size: 3.,
                depth: 0.,
                live: true,
                color: CYAN,
                signal: Some((event, TRAVEL * 0.5)),
            })
            .collect();
        scene.ripples(&layout, &nodes);
        buffer
    };
    let one = draw(&[Signal::Dispatch]);
    assert_ne!(one, draw(&[]));
    assert!(one == draw(&[Signal::Dispatch, Signal::Dispatch]));
    assert_ne!(one, draw(&[Signal::Dispatch, Signal::Result]));
}

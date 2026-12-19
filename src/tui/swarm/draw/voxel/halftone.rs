//! Depth-tested character shading. One character cell spans two vertical units.
mod bio;
pub(super) use bio::TRAVEL;
use super::*;
use std::f64::consts::{FRAC_PI_2, TAU};

const DOTS: [char; 10] = ['·', '·', '∶', '⠢', '⠕', '⡪', '⢕', '⣗', '⣷', '⣿'];
const ASCII: [char; 10] = ['.', ',', ':', ';', '=', '+', '*', '#', '%', '@'];

// Blend two neighbouring hues through the breathing cycle. Only a real
// message can add a transient highlight to the mantle.
fn palette(s: &SwarmState) -> (Rgb, Rgb) {
    let (base, edge) = match s.mantle {
        Mantle::Idle => (0x569aff, CYAN),
        Mantle::Active => (CYAN, MINT),
        Mantle::Busy => (0x00edee, 0x787bff),
        Mantle::Waiting => (0xeb9952, 0xffda80),
        Mantle::Attention => (0xff6975, 0xffad72),
        Mantle::Complete => (0x30d895, 0x9cffe0),
    };
    if s.reduced {
        return (base, edge);
    }
    let cycle = 0.5 + 0.5 * (s.mantle_phase * 1.3).sin();
    let mut body = mix(base, edge, cycle * 0.48);
    if matches!(s.mantle, Mantle::Active | Mantle::Busy | Mantle::Complete) {
        let pulse = s
            .queue
            .tasks
            .iter()
            .filter_map(|task| {
                let (event, age) = recent(s, task)?;
                let peak = if event.incoming() { 2.7 } else { 0.8 };
                let strength = 1. - ((age - peak) / 1.2).abs();
                (strength > 0.).then_some((strength, event))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((strength, event)) = pulse {
            body = mix(body, pigment(event.tint()), strength * 0.72);
        }
    }
    (body, mix(edge, base, cycle * 0.25))
}

pub(super) fn scale(layout: &Layout) -> f64 {
    let max = if layout.orbit {
        1.
    } else if layout.small {
        0.68
    } else {
        0.88
    };
    ((layout.height as f64 - 6.) / 28.).min(max)
}

struct Scene<'a> {
    buffer: &'a mut ratatui::buffer::Buffer,
    area: Rect,
    depth: Vec<f64>,
    colors: ColorDepth,
    ascii: bool,
    bio: bool,
}

impl Scene<'_> {
    fn point(&mut self, (x, y): Point, z: f64, light: f64, hue: Rgb, glyph: Option<char>) {
        let x = x.round() as i32;
        let y = (y * 0.5).round() as i32;
        if x < 0 || y < 0 || x >= self.area.width as i32 || y >= self.area.height as i32 {
            return;
        }
        let depth = &mut self.depth[y as usize * self.area.width as usize + x as usize];
        if z < *depth {
            return;
        }
        *depth = z;
        let ramp = if self.ascii { ASCII } else { DOTS };
        let ch = glyph.unwrap_or(ramp[((light * 10.) as usize).min(9)]);
        let rgb = if light < 0.65 {
            mix(BG, hue, light / 0.65)
        } else {
            mix(hue, WHITE, (light - 0.65) * 2.5)
        };
        self.buffer[(self.area.x + x as u16, self.area.y + y as u16)]
            .set_char(ch)
            .set_fg(color(rgb, self.colors));
    }

    fn sphere(&mut self, node: &Node, r: f64, t: f64) {
        let (x, y) = node.pos;
        let extent = r.ceil() as i32;
        let flash = if self.bio { bio::arrival(node) } else { 0. };
        let phase = if node.live { t } else { 0. };
        for j in -extent / 2..=extent / 2 {
            for i in -extent..=extent {
                let (u, v) = (f64::from(i) / r, f64::from(2 * j) / r);
                let zz = 1. - u * u - v * v;
                if zz < 0. {
                    continue;
                }
                let w = zz.sqrt();
                let light = (-0.58 * u - 0.61 * v + 0.54 * w).max(0.);
                let band = (9. * v + 2. * (u.atan2(w) * 3. + phase + node.id as f64).sin()).sin();
                let shade = 0.19 + 0.72 * light + 0.24 * (1. - w).powi(3) + 0.13 * band * light;
                let pulse = node.glow.light(u, v, w, node.spin);
                let surface = shade * (0.91 + 0.27 * node.depth);
                let (light, hue) = if matches!(node.glow, Glow::Streaming(_)) {
                    // Keep the rolling crest mint-green even on the lit hemisphere.
                    (0.65 * surface + pulse, mix(0x04b570, 0x38ff83, 2. * pulse))
                } else {
                    (surface + pulse, node.color)
                };
                self.point(
                    (x + f64::from(i), y + f64::from(2 * j)),
                    60. + node.depth * 35. + w * r,
                    light + flash * 0.45,
                    hue,
                    None,
                );
            }
        }
    }

    fn stream(&mut self, origin: Point, node: &Node, t: f64) {
        let (dx, dy) = (node.pos.0 - origin.0, node.pos.1 - origin.1);
        // Measure in cells, so the fading tail stays short on long links.
        let steps = dx.abs().max(dy.abs() * 0.5).ceil().max(1.) as i32;
        let base = if self.ascii { '.' } else { '·' };
        let signal = node.signal.map(|(event, age)| {
            let sign = if event.incoming() { -1 } else { 1 };
            let duration = if self.bio { bio::TRAVEL } else { 3.5 };
            let travel = (age / duration * f64::from(steps)).round() as i32;
            let tip = if event.incoming() {
                steps - travel
            } else {
                travel
            };
            let arrow = match (dx.abs() >= dy.abs(), self.ascii) {
                (true, true) => {
                    if dx * f64::from(sign) > 0. {
                        '>'
                    } else {
                        '<'
                    }
                }
                (false, true) => {
                    if dy * f64::from(sign) > 0. {
                        'v'
                    } else {
                        '^'
                    }
                }
                (true, false) => {
                    if dx * f64::from(sign) > 0. {
                        '▸'
                    } else {
                        '◂'
                    }
                }
                (false, false) => {
                    if dy * f64::from(sign) > 0. {
                        '▾'
                    } else {
                        '▴'
                    }
                }
            };
            (tip, sign, arrow, event)
        });
        if self.bio {
            self.pulse(origin, node, t, steps, signal);
            return;
        }
        for i in 0..steps {
            let u = f64::from(i) / f64::from(steps);
            let offset = (u * PI).sin()
                * (3. * (t * 0.65 + node.id as f64).sin() + 3. * (u * 6. + node.id as f64).sin());
            let pos = (
                origin.0 + dx * u + 0.38 * offset,
                origin.1 + dy * u + offset,
            );
            let mut light = if node.live { 0.28 } else { 0.13 };
            let mut glyph = base;
            let mut hue = MINT;
            if let Some((tip, sign, arrow, event)) = signal {
                let behind = (tip - i) * sign;
                if (0..=7).contains(&behind) {
                    hue = pigment(event.tint());
                    light = 0.96 - 0.085 * f64::from(behind);
                    glyph = match behind {
                        0 => arrow,
                        1..=3 if self.ascii => '*',
                        1..=3 => '•',
                        _ => base,
                    };
                }
            }
            // Keep the brightest sample at crossings, beneath the 3D objects.
            self.point(pos, -100. + light, light, hue, Some(glyph));
        }
    }

    fn brain(&mut self, layout: &Layout, s: &SwarmState) {
        let t = s.mantle_phase;
        let bio = self.bio;
        let (body, edge, beat) = if bio {
            bio::skin(s)
        } else {
            let (body, edge) = palette(s);
            (body, edge, 0.)
        };
        let settled = matches!(s.mantle, Mantle::Complete | Mantle::Waiting);
        let sway = if settled { 0.45 } else { 1. };
        let orbit = s.orbit.borrow();
        let pose_at = |time| {
            if bio { orbit.gaze.pose(time) } else { gaze::Pose::default() }
        };
        let pose = pose_at(s.phase);
        let scan = 0.45 * sway * (t * 0.69).sin();
        let yaw = scan * (1. - pose.attention) + pose.yaw;
        let (sn, cs) = yaw.sin_cos();
        let dart = if bio && !s.reduced {
            (1. - pose.wave) * (1.7 * (t * 0.93 + 0.5).sin() + 0.5 * (t * 2.7).sin())
        } else {
            0.
        };
        let pitch = 0.14 * pose.eyes.1;
        let (ps, pc) = pitch.sin_cos();
        let trailing = pose_at(s.phase - 0.25);
        let lag = yaw - scan * (1. - trailing.attention) - trailing.yaw;
        let size = scale(layout) * (1. + 0.055 * beat);
        let (cx, cy) = layout.origin;
        let lift = -3. + 1.15 * sway * (t * 2.1).sin();
        let eye = if self.ascii {
            'o'
        } else if t % 5. < 4.82 {
            '●'
        } else {
            '─'
        };
        let mut project = |x: f64, y: f64, z: f64, light, hue, ch| {
            let depth = z * cs - x * sn;
            let tilt = if bio { depth * (0.1 + ps) } else { 0.1 * z };
            let xy = (
                cx + size * (x * cs + z * sn),
                cy + size * (y * pc + lift + tilt),
            );
            self.point(xy, 60. + depth * pc - y * ps, light, hue, ch);
        };
        for i in 0..10 {
            let a = TAU * f64::from(i) / 10.;
            for j in 0..62 {
                let u = f64::from(j) / 61.;
                let x =
                    a.cos() * (9. + u * 5.) + u * 4. * sway * (t * 2.1 - 6. * u + a * 0.8).sin();
                let y = 6.
                    + u * (15. + 7. * (3. * a).sin() + 1.6 * (t * 2.1).cos())
                    + u * 2. * (a + u * 5. + t).cos();
                let z = 6. * (a + u * 0.85).sin() + u * 3. * (5. * u - t).cos();
                let lum =
                    (0.57 + 0.16 * a.sin() + 0.18 * (u * 10. - t * 2.).cos()) * (1. - 0.42 * u);
                // The arm tips follow the turn later than the mantle.
                let (ls, lc) = (lag * u * u).sin_cos();
                project(x * lc - z * ls, y, z * lc + x * ls, lum,
                    if i % 2 == 0 { body } else { edge }, None);
            }
        }
        for side in [-1., 1.] {
            for i in 0..64 {
                let u = f64::from(i) / 63.;
                let (wave, fin) = (11. * u - 2.7 * t + side * lag).sin_cos();
                let curve = (PI * u).sin().powf(0.58);
                for j in 0..18 {
                    let f = f64::from(j) / 17.;
                    let x = side * (6. + curve * (7. + f * (5. + 1.5 * sway * fin)));
                    project(
                        x,
                        -14. + 22. * u,
                        f * 3. * wave,
                        0.15 + 0.41 * f + 0.19 * f * fin,
                        mix(body, edge, f),
                        None,
                    );
                }
            }
        }
        // Sample a rippling ellipsoid. The rim brightens at grazing angles.
        for j in 0..59 {
            let lat = -FRAC_PI_2 + f64::from(j) * PI * 0.635 / 58.;
            let (v, ring) = lat.sin_cos();
            for i in 0..115 {
                let lon = TAU * f64::from(i) / 115.;
                let (u, w) = (ring * lon.sin(), ring * lon.cos());
                let x = u * (13. + 0.52 * (t * 2.1).cos());
                let y = 16. * v + 1.5 + (5. * lon + t).sin() * v.max(0.) * 1.8;
                let rim = (1. - (w * cs - u * sn).abs()).powi(2);
                let glow = 0.5 + 0.5 * (17. * lat + 2. * (lon * 3.).sin() + t * 2.1).cos();
                let wave = if pose.wave > 0. {
                    let phase = 12. * lat - 6. * s.phase + 0.8 * lon.sin();
                    (0.5 + 0.5 * phase.cos()).powi(2) * pose.wave
                } else {
                    0.
                };
                let lum = 0.18
                    + 0.62 * rim
                    + 0.32 * (-u * 0.55 - v * 0.65 + w * 0.45).max(0.)
                    + 0.29 * glow + beat * 0.13 + wave * 0.13;
                project(
                    x,
                    y,
                    w * 11.,
                    if j == 58 { 0.97 } else { lum },
                    if bio && j < 51 {
                        let base = mix(body, edge, glow.powi(3));
                        mix(base, pose.colour.unwrap_or(edge), wave * 0.95)
                    } else if j < 51 {
                        body
                    } else {
                        edge
                    },
                    None,
                );
            }
        }
        for side in [-1., 1.] {
            let x = side * 6. + dart + 2.6 * pose.eyes.0;
            let z = if bio { 11.9 * (1. - (x / 13.).powi(2)).sqrt() } else { 11. };
            if !bio || z * cs - x * sn > 1. {
                project(x, 3. + 1.8 * pose.eyes.1, z, 0.85, GOLD, Some(eye));
            }
        }
    }
}

pub(super) fn render<'a>(
    s: &SwarmState,
    d: ColorDepth,
    f: &mut Frame,
    a: Rect,
    layout: &Layout,
    nodes: &[Node],
    links: impl Iterator<Item = &'a Node>,
) {
    neural::erase(f, a, d);
    let mut scene = Scene {
        buffer: f.buffer_mut(),
        area: a,
        depth: vec![f64::NEG_INFINITY; a.width as usize * a.height as usize],
        colors: d,
        ascii: s.map == Map::Ascii,
        bio: s.map == Map::Bioluminescence,
    };
    let t = s.phase;
    let mut seed = 122_u32;
    for i in 0..a.area() / 27 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let pos = (
            f64::from(seed as u16 % a.width),
            f64::from((seed >> 16) as u16 % a.height) * 2.,
        );
        scene.point(
            pos,
            -200.,
            0.08 + 0.04 * (t + f64::from(i)).sin(),
            CYAN,
            Some('.'),
        );
    }
    if scene.bio {
        scene.contours(layout, nodes, t);
        scene.ripples(layout, nodes);
        scene.transitions(layout, s);
    }
    if scene.bio {
        for node in links.filter(|n| n.id == s.selected || nodes.len() <= 8) {
            scene.stream(layout.origin, &Node { signal: None, ..*node }, t);
        }
        for node in s.orbit.borrow().links(t) {
            scene.stream(layout.origin, &node, t);
        }
    } else {
        for node in links {
            scene.stream(layout.origin, node, t);
        }
    }
    for node in nodes {
        if node.expansion > 0.12 {
            scene.sphere(node, node.size * node.expansion, t);
        }
    }
    scene.brain(layout, s);
}

#[test]
fn mantle_tracks_state_and_respects_reduced_motion() {
    let mut s = SwarmState::default();
    let idle = palette(&s);
    s.mantle = Mantle::Active;
    let active = palette(&s);
    assert_ne!(idle, active);
    s.tick(Duration::from_secs(1));
    assert_ne!(active, palette(&s));
    let phase = s.mantle_phase;
    s.mantle = Mantle::Busy;
    s.tick(Duration::from_secs(1));
    assert!(s.mantle_phase - phase > 1.);
    s.reduced = true;
    let fixed = palette(&s);
    s.tick(Duration::from_secs(2));
    assert_eq!(fixed, palette(&s));
    s.mantle = Mantle::Attention;
    assert_ne!(fixed, palette(&s));
}

#[test]
fn mantle_uses_slots_and_terminal_states() {
    let mut q = Queue::default();
    assert_eq!(Mantle::for_queue(&q, true), Mantle::Idle);
    q.slots = 1;
    q.tasks.push(Task {
        state: "running".into(),
        ..Task::default()
    });
    assert_eq!(Mantle::for_queue(&q, false), Mantle::Busy);
    assert_eq!(Mantle::for_queue(&q, true), Mantle::Waiting);
    q.slots = 2;
    assert_eq!(Mantle::for_queue(&q, false), Mantle::Active);
    q.tasks[0].state = "failed".into();
    assert_eq!(Mantle::for_queue(&q, false), Mantle::Attention);
    q.tasks[0].state = "verified".into();
    assert_eq!(Mantle::for_queue(&q, false), Mantle::Complete);
}

#[test]
fn worker_animation_changes_only_the_original_sphere_surface() {
    let area = Rect::new(0, 0, 25, 13);
    let draw = |glow, spin| {
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        let mut scene = Scene {
            buffer: &mut buffer, area, depth: vec![f64::NEG_INFINITY; area.area() as usize],
            colors: ColorDepth::TrueColor, ascii: false, bio: true,
        };
        let node = Node {
            id: 0, slot: 0, pos: (12., 12.), size: 5., depth: 0., live: true,
            color: MINT, signal: None, glow, spin, expansion: 1.,
        };
        scene.sphere(&node, node.size, 0.);
        let mask: Vec<_> = scene.depth.iter().map(|d| d.is_finite()).collect();
        (mask, buffer)
    };
    let original = draw(Glow::Plain, 0.).0;
    for glow in [Glow::Prefill, Glow::Streaming(Some(42.)), Glow::Error] {
        let (mask, start) = draw(glow, 0.18);
        assert!(mask == original);
        let (mask, later) = draw(glow, 1.1);
        assert!(mask == original && start != later);
    }
}

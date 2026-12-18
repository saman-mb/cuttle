//! Depth-tested character shading. One character cell spans two vertical units.
use super::*;
use std::f64::consts::{FRAC_PI_2, TAU};

const DOTS: [char; 10] = ['·', '·', '∶', '⠢', '⠕', '⡪', '⢕', '⣗', '⣷', '⣿'];
const ASCII: [char; 10] = ['.', ',', ':', ';', '=', '+', '*', '#', '%', '@'];

pub(super) fn scale(layout: &Layout) -> f64 {
    ((layout.height as f64 - 6.) / 28.).min(if layout.orbit { 1. } else { 0.88 })
}

pub(super) fn radius(layout: &Layout, node: &Node) -> f64 {
    if layout.orbit {
        6.8 + 1.45 * (node.pos.1 - layout.origin.1) / (layout.height as f64 - 12.)
    } else if layout.small {
        2.8
    } else {
        5.3
    }
}

struct Scene<'a> {
    buffer: &'a mut ratatui::buffer::Buffer,
    area: Rect,
    depth: Vec<f64>,
    colors: ColorDepth,
    ascii: bool,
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
                self.point(
                    (x + f64::from(i), y + f64::from(2 * j)),
                    w * r,
                    shade,
                    node.color,
                    None,
                );
            }
        }
    }

    fn stream(&mut self, origin: Point, node: &Node, t: f64) {
        let (dx, dy) = (node.pos.0 - origin.0, node.pos.1 - origin.1);
        let steps = (dx.abs().max(dy.abs()) * 2.).ceil() as usize;
        for i in 0..steps {
            let u = i as f64 / steps as f64;
            let offset = (u * PI).sin()
                * (3. * (t * 0.65 + node.id as f64).sin() + 3. * (u * 6. + node.id as f64).sin());
            let pos = (
                origin.0 + dx * u + 0.38 * offset,
                origin.1 + dy * u + offset,
            );
            let (hue, wave) = node.signal.map_or((MINT, 0.), |(event, age)| {
                let f = if event.incoming() { 1. - u } else { u };
                (
                    pigment(event.tint()),
                    (-((f - age / 3.5) / 0.155).powi(2)).exp(),
                )
            });
            let light = if node.live || node.signal.is_some() {
                0.23 + 0.75 * wave
            } else {
                0.13
            };
            let ch = if wave < 0.12 {
                '.'
            } else if self.ascii {
                '*'
            } else {
                '•'
            };
            self.point(pos, -100. + wave, light, hue, Some(ch));
        }
    }

    fn brain(&mut self, layout: &Layout, t: f64) {
        let (sn, cs) = (0.45 * (t * 0.69).sin()).sin_cos();
        let size = scale(layout);
        let (cx, cy) = layout.origin;
        let lift = -3. + 1.15 * (t * 2.1).sin();
        let eye = if self.ascii {
            'o'
        } else if t % 5. < 4.82 {
            '●'
        } else {
            '─'
        };
        let mut project = |x: f64, y: f64, z: f64, light, hue, ch| {
            let xy = (
                cx + size * (x * cs + z * sn),
                cy + size * (y + lift + 0.1 * z),
            );
            self.point(xy, 60. + z * cs - x * sn, light, hue, ch);
        };
        for i in 0..10 {
            let a = TAU * f64::from(i) / 10.;
            for j in 0..62 {
                let u = f64::from(j) / 61.;
                let x = a.cos() * (9. + u * 5.) + u * 4. * (t * 2.1 - 6. * u + a * 0.8).sin();
                let y = 6.
                    + u * (15. + 7. * (3. * a).sin() + 1.6 * (t * 2.1).cos())
                    + u * 2. * (a + u * 5. + t).cos();
                let z = 6. * (a + u * 0.85).sin() + u * 3. * (5. * u - t).cos();
                let lum =
                    (0.57 + 0.16 * a.sin() + 0.18 * (u * 10. - t * 2.).cos()) * (1. - 0.42 * u);
                project(x, y, z, lum, if i % 2 == 0 { CYAN } else { MINT }, None);
            }
        }
        for side in [-1., 1.] {
            for i in 0..64 {
                let u = f64::from(i) / 63.;
                let (wave, fin) = (11. * u - 2.7 * t).sin_cos();
                let curve = (PI * u).sin().powf(0.58);
                for j in 0..18 {
                    let f = f64::from(j) / 17.;
                    let x = side * (6. + curve * (7. + f * (5. + 1.5 * fin)));
                    project(
                        x,
                        -14. + 22. * u,
                        f * 3. * wave,
                        0.15 + 0.41 * f + 0.19 * f * fin,
                        CYAN,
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
                let lum = 0.18
                    + 0.62 * rim
                    + 0.32 * (-u * 0.55 - v * 0.65 + w * 0.45).max(0.)
                    + 0.29 * glow;
                project(
                    x,
                    y,
                    w * 11.,
                    if j == 58 { 0.97 } else { lum },
                    if j < 51 { CYAN } else { MINT },
                    None,
                );
            }
        }
        for side in [-1., 1.] {
            project(side * 6., 3., 11., 0.85, GOLD, Some(eye));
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
    for node in links {
        scene.stream(layout.origin, node, t);
    }
    for node in nodes {
        scene.sphere(node, radius(layout, node), t);
    }
    scene.brain(layout, t);
}

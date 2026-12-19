//! Isometric Colony map. Text stays on the cell grid above the projected scene.
mod gaze;
mod halftone;
mod life;
pub(in crate::tui::swarm) use life::Orbit;
use life::Glow;
mod pixels;
mod shells;
mod waves;
use super::*;
use pixels::{color, mix, Camera, Canvas as Grid, Point, Rgb, BG, WHITE};
use std::f64::consts::{FRAC_PI_4, PI};

const CYAN: Rgb = 0x3bd9ff;
const GOLD: Rgb = 0xffbc42;
const MINT: Rgb = 0x46f6ba;
const PURPLE: Rgb = 0xbc91ff;

// Reserve a clear centre for the coordinator. Dense layouts keep the camera
// steady so worker IDs and labels stay aligned as status and traffic change.
struct Layout {
    origin: Point,
    yaw: f64,
    cols: usize,
    rows: usize,
    small: bool,
    orbit: bool,
    width: usize,
    height: usize,
}

impl Layout {
    fn new(area: Rect, count: usize, t: f64, dots: bool) -> Self {
        let (width, height) = (area.width as usize, area.height as usize);
        let orbit = count <= 8 && width >= 132 && height >= 36;
        let col_width = if dots { 14 } else { 16 };
        let max_cols = ((width - 36) / (2 * col_width)).max(1);
        let small = !orbit && count > max_cols * 2 * (height / 10);
        let max_rows = (height
            / if small && dots {
                5
            } else if small {
                7
            } else {
                10
            })
        .max(1);
        // Aim for a square group on either side before paging. Packing rows
        // first would leave two isolated workers in the last row at fifty.
        let square = (count as f64 / 2.).sqrt().round() as usize;
        let cols = square.max(count.div_ceil(2 * max_rows)).clamp(1, max_cols);
        let rows = count.div_ceil(2 * cols).clamp(1, max_rows);
        Self {
            origin: ((width / 2) as f64, height as f64 + 2.),
            yaw: if orbit || count == 0 {
                0.10 * (t * PI / 8.).sin()
            } else {
                0.
            },
            cols,
            rows,
            small,
            orbit,
            width,
            height,
        }
    }

    fn position(&self, index: usize, count: usize) -> Point {
        let (cx, cy) = self.origin;
        if self.orbit {
            let angle = if count == 1 {
                0.
            } else {
                (index as f64 + if count >= 4 { 0.5 } else { 0. }) * 2. * PI / count as f64
                    + self.yaw
            };
            return (
                cx + (cx - 12.) * angle.cos(),
                cy + (self.height as f64 - 12.) * angle.sin(),
            );
        }
        let row = index / (2 * self.cols);
        let slots = (count - row * 2 * self.cols).min(2 * self.cols);
        let col = index % (2 * self.cols);
        let side = if col < slots.div_ceil(2) { -1. } else { 1. };
        let from_edge = col.min(slots - 1 - col);
        let stride = (cx - 18.) / self.cols as f64;
        let radius =
            cx - stride * (from_edge as f64 + 0.5) + if row.is_multiple_of(2) { -1. } else { 1. };
        let y = (2 * row + 1) * self.height / self.rows + if self.small { 1 } else { 3 };
        (cx + side * radius, y as f64)
    }
}

pub(super) fn render(s: &SwarmState, view: &ViewState, d: ColorDepth, f: &mut Frame, a: Rect) {
    let t = s.phase;
    let count = s.visible().len();
    let dots = s.map.dots();
    // Keep the same rings and camera through verification, even when the
    // number of visible workers drops below the small-orbit threshold.
    let bio = s.map == Map::Bioluminescence;
    let population = if bio { s.queue.tasks.len() } else { count };
    let layout = Layout::new(a, population, t, dots);
    let cap = if layout.orbit {
        8
    } else {
        2 * layout.rows * layout.cols
    };
    let (ids, start, total) = window(s, cap);
    let slots = if bio { population.min(cap) } else { ids.len() };
    let positions = (bio && population > cap).then(|| s.orbit.borrow().slots(&ids, slots));
    let mut nodes: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            let task = &s.queue.tasks[id];
            let signal = recent(s, task);
            let slot = positions.as_ref().map_or(if bio { id } else { i }, |slots| slots[i]);
            Node {
                slot,
                glow: Glow::Plain,
                spin: 0.,
                expansion: 1.,
                size: 0.,
                depth: 0.,
                id,
                pos: if dots && !layout.orbit {
                    (0., 0.) // Assigned together by shells::place.
                } else {
                    let (x, y) = layout.position(slot, slots);
                    if dots {
                        (x.round(), ((y - 2.) / 2.).round() * 2.)
                    } else {
                        (x, y)
                    }
                },
                live: task.active() && !s.stale,
                color: pigment(signal.map_or_else(|| tint(s, task), |(event, _)| event.map_tint(s.map))),
                signal: signal.filter(|_| !s.reduced),
            }
        })
        .collect();
    let shells = dots && !layout.orbit;
    if shells {
        shells::place(&layout, &mut nodes, slots, t, s.selected);
    }
    if layout.orbit && dots {
        for node in &mut nodes {
            if bio {
                node.depth = (node.pos.1 - layout.origin.1) / (layout.height as f64 - 12.);
            }
            node.size = 6.8 + 1.45 * (node.pos.1 - layout.origin.1) / (layout.height as f64 - 12.);
        }
    }
    if bio {
        s.orbit.borrow_mut().project(s, view, a, layout.origin, &mut nodes);
    }
    // Keep simultaneous dispatches from obscuring the dense map. All workers
    // still show their own event colour, even when their link isn't drawn.
    let mut links: Vec<_> = nodes
        .iter()
        .filter(|n| count <= 8 || n.id == s.selected || n.signal.is_some())
        .collect();
    links.sort_by(|a, b| {
        let age = |n: &Node| {
            if n.id == s.selected {
                -1.
            } else {
                n.signal.map_or(f64::INFINITY, |(_, age)| age)
            }
        };
        age(a).total_cmp(&age(b))
    });
    let links = links.into_iter().take(8).rev();
    let (cx, cy) = layout.origin;
    if dots {
        halftone::render(s, d, f, a, &layout, &nodes, links);
    } else {
        let mut grid = Grid::new(a);
        let (cx, cy) = layout.origin;
        if layout.orbit || count == 0 {
            let (sn, cs) = layout.yaw.sin_cos();
            let range = (a.width as i32 / 10 + a.height as i32 / 5) + 2;
            for i in -range..=range {
                for j in -range..=range {
                    let (x, y) = ((i - j) as f64 * 5., (i + j) as f64 * 5.);
                    grid.dot(
                        (cx + x * cs - y * sn).round() as i32,
                        (cy + 0.47 * (x * sn + y * cs)).round() as i32,
                        0x101c31,
                    );
                }
            }
        }
        for node in links {
            node.link(&mut grid, layout.origin, node.id == s.selected);
        }
        platform(
            &mut grid,
            &Camera::new(layout.origin, FRAC_PI_4 + layout.yaw, 0.47),
            21.,
            CYAN,
            0.85,
        );
        mini(&mut grid, layout.origin, t, layout.yaw);
        for node in &nodes {
            node.draw(
                &mut grid,
                layout.small,
                layout.yaw,
                t,
                node.id == s.selected,
            );
        }
        grid.paint(f, a, d);
    }
    let title_y = if dots {
        cy + halftone::scale(&layout) * 27.
    } else {
        cy + 10.
    };
    let mut label = |x: f64, y: f64, width: usize, line: Line<'static>| {
        let w = width.min(line.width() + 2).min(layout.width) as u16;
        let left = (x.round() as u16).saturating_sub(w / 2).min(a.width - w);
        let top = ((y / 2.).floor() as u16).min(a.height - 1);
        let area = Rect::new(a.x + left, a.y + top, w, 1);
        f.render_widget(
            Paragraph::new(line)
                .alignment(Alignment::Center)
                .style(Style::default().bg(color(BG, d))),
            area,
        );
    };
    let brain = s.brain();
    let name = brain.rsplit('/').next().unwrap_or(&brain);
    label(
        cx,
        title_y,
        32,
        Line::from(strong(Gold, d, clip(name, 28))),
    );
    if total > cap {
        label(
            cx,
            title_y + 2.,
            32,
            Line::from(text(
                Muted,
                d,
                format!("{}–{} of {total}", start + 1, start + ids.len()),
            )),
        );
    } else if s.queue.finished() {
        label(
            cx,
            title_y + 2.,
            36,
            Line::from(text(Muted, d, neural::summary(&s.queue))),
        );
    }
    let mut captions = shells.then(|| shells::Captions::new(&layout, &nodes, title_y));
    for node in &nodes {
        if node.expansion < 0.85 {
            continue;
        }
        let (mut x, y) = node.pos;
        let top = y + if dots {
            2. * ((node.size / 2.).floor() + 1.)
        } else if layout.small {
            4.
        } else {
            6.
        };
        if !dots && layout.orbit && y < cy - 0.45 * layout.height as f64 {
            x += if x >= cx { 9. } else { -9. };
        }
        let width = if layout.orbit {
            20
        } else {
            ((layout.width - 36) / (layout.cols * 2)).min(26)
        };
        let worker = format!("W{:02} ", node.id + 1);
        let budget = width.saturating_sub(worker.len() + 2);
        let mut job = neural::job(&s.queue.tasks[node.id]);
        if Line::from(job.as_str()).width() > budget {
            if let Some((first, second)) = job.split_once(' ') {
                job = match first.to_ascii_lowercase().as_str() {
                    "fix" | "check" | "test" | "review" | "verify" | "update" | "add" => second,
                    _ => first,
                }
                .to_owned();
            }
            job = clip(&job, budget);
        }
        let selected = node.id == s.selected;
        let id = Span::styled(
            worker,
            Style::default()
                .fg(color(if selected { GOLD } else { node.color }, d))
                .add_modifier(Modifier::BOLD),
        );
        let status = node.glow.caption();
        let (x, top) = if let Some(captions) = &mut captions {
            captions.place(
                x,
                top,
                width.min((id.width() + Line::from(job.as_str()).width())
                    .max(status.as_ref().map_or(0, String::len)) + 2),
                1 + usize::from(status.is_some()),
            )
        } else {
            (x, top.min(2. * (layout.height - 2) as f64))
        };
        if let Some(status) = status {
            label(x, top + 2., width, Line::from(Span::styled(
                status, Style::default().fg(color(node.color, d)).add_modifier(Modifier::BOLD),
            )));
        }
        label(
            x,
            top,
            width,
            Line::from(vec![
                id,
                if selected {
                    strong(Text, d, job)
                } else {
                    text(Text, d, job)
                },
            ]),
        );
    }
}

fn pigment(t: Token) -> Rgb {
    match t {
        Biolume => CYAN,
        Irid | Chroma => MINT,
        Gold => GOLD,
        Violet => PURPLE,
        Magma => 0xff606b,
        _ => 0x899fbe,
    }
}

fn mini(grid: &mut Grid, origin: Point, t: f64, yaw: f64) {
    let cam = Camera::new(origin, 0.32 + yaw + 0.07 * (t * PI / 4.).sin(), 0.29);
    let base = 6.7 + 0.7 * (t * PI * 0.75).sin();
    let mut parts = Vec::with_capacity(20);
    for (i, (w, d, c)) in [
        (14., 10., 0x119baf),
        (17., 12., 0x1ccee0),
        (17., 12., 0x28deda),
        (15., 11., 0x43ebdc),
        (12., 9., 0x64f6e2),
        (8., 6., 0x9affeb),
    ]
    .into_iter()
    .enumerate()
    {
        parts.push(([0., 0., base + 5. + 2. * i as f64], [w, d, 2.], c));
    }
    for side in [-1., 1.] {
        let z = base + 6. + (t * PI).sin();
        parts.push(([9.4 * side, -1., z], [3., 6., 4.], 0x119cca));
        parts.push(([11. * side, -1., z + 1.], [1.5, 3., 2.], 0x56e5f0));
    }
    for arm in -2..=2 {
        let x = arm as f64 * 3.;
        let (wave, lift) = (t * PI + arm as f64).sin_cos();
        parts.push(([x, 2., base + 2.1], [2., 3., 3.], 0x10c3ce));
        parts.push((
            [x + wave, 2.6, base + 0.5 + 0.6 * lift],
            [2., 2.5, 2.1],
            0x70fce2,
        ));
    }
    parts.sort_by(|a, b| cam.depth(a.0).total_cmp(&cam.depth(b.0)));
    for (p, size, c) in parts {
        cam.cuboid(grid, p, size, [mix(c, WHITE, 0.25), c, mix(BG, c, 0.57)]);
    }
    // Snap the tiny eyes to the grid to keep their size stable during a blink.
    for side in [-1., 1.] {
        let (x, y) = cam.project(side * 3.5, 6., base + 9.);
        let (x, y) = (x.round() as i32, y.round() as i32);
        for col in [x - 1, x] {
            grid.dot(col, y, 0x083957);
            if t % 4. < 3.86 {
                grid.dot(col, y - 1, if col < x { GOLD } else { 0x083957 });
            }
        }
    }
}

fn platform(grid: &mut Grid, cam: &Camera, width: f64, c: Rgb, power: f64) {
    let mut layer = |z, w, h, colors| cam.cuboid(grid, [0., 0., z], [w, w, h], colors);
    if width < 8. {
        layer(0., 6., 1.4, [0x1d354f, mix(BG, c, 0.50), mix(BG, c, 0.32)]);
        layer(1.4, 4.7, 0.14, [0x0d1c33; 3]);
        return;
    }
    layer(0., width, 1.5, [0x21334c, 0x14223e, 0x101934]);
    layer(
        1.5,
        width,
        1.05,
        [
            mix(BG, c, 0.4),
            mix(BG, c, 0.5 + power * 0.5),
            mix(BG, c, 0.26 + power * 0.4),
        ],
    );
    layer(2.55, width, 1.25, [0x243857, 0x182b49, 0x10213c]);
    layer(3.8, width * 0.84, 0.1, [0x101e34; 3]);
    layer(3.9, width * 0.59, 0.1, [mix(BG, c, 0.28 + power * 0.18); 3]);
    layer(4., width * 0.47, 0.1, [mix(BG, c, 0.12); 3]);
}

#[derive(Clone, Copy)]
struct Node {
    slot: usize,
    glow: Glow,
    spin: f64,
    expansion: f64,
    size: f64,
    depth: f64,
    id: usize,
    pos: Point,
    color: Rgb,
    live: bool,
    signal: Option<(Signal, f64)>,
}

impl Node {
    fn draw(&self, grid: &mut Grid, small: bool, yaw: f64, t: f64, selected: bool) {
        let phase = t * PI * 0.75 + self.id as f64;
        let lift = if self.live { phase.sin() } else { 0. };
        let power = if selected {
            1.
        } else if self.live {
            0.5 + 0.45 * phase.cos()
        } else {
            0.
        };
        let cam = Camera::new(self.pos, FRAC_PI_4 + yaw, 0.47);
        platform(
            grid,
            &cam,
            if small { 6. } else { 10. },
            if selected { GOLD } else { self.color },
            power,
        );
        let (w, z) = if small {
            (3.7, 2.4 + lift * 0.4)
        } else {
            (5.6, 5.5 + lift * 0.64)
        };
        let c = self.color;
        cam.cuboid(
            grid,
            [0., 0., z],
            [w, w, w],
            [mix(c, WHITE, 0.52), mix(BG, c, 0.86), mix(BG, c, 0.53)],
        );
        if !small {
            cam.cuboid(grid, [0., 0., z + w], [3.4, 3.4, 0.12], [c; 3]);
            cam.cuboid(grid, [0., 0., z + w + 0.12], [1.65, 1.65, 0.12], [WHITE; 3]);
        }
    }

    fn link(&self, grid: &mut Grid, origin: Point, selected: bool) {
        let (dx, dy) = (self.pos.0 - origin.0, self.pos.1 - origin.1);
        let steps = dx.abs().max(dy.abs()).ceil() as usize;
        let base = if self.live {
            mix(BG, MINT, if selected { 0.55 } else { 0.23 })
        } else {
            0x24324a
        };
        for i in 0..steps {
            let f = i as f64 / steps as f64;
            let mut c = base;
            if let Some((event, age)) = self.signal {
                let progress = if event.incoming() { 1. - f } else { f };
                let wave = (progress - age / 3.5).abs();
                c = mix(base, pigment(event.tint()), 1. - wave * 4.);
            }
            let x = origin.0 + dx * f;
            let y = origin.1 + dy * f - 2.;
            // Blend only the two nearest samples across the thin signal path.
            let steep = dy.abs() > dx.abs();
            let offset = if steep { x } else { y };
            let part = offset - offset.floor();
            for (step, alpha) in [(0, 1. - part), (1, part)] {
                let (x, y) = if steep {
                    (x.floor() as i32 + step, y.round() as i32)
                } else {
                    (x.round() as i32, y.floor() as i32 + step)
                };
                if alpha > 0. {
                    grid.dot(x, y, mix(BG, c, alpha));
                }
            }
        }
    }
}

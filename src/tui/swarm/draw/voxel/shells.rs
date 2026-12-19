//! Project tilted rings, then separate close neighbours in screen space.
//! Coordinates are measured in half cells vertically, like the sphere renderer.
use super::*;
use std::f64::consts::TAU;

pub(super) fn place(layout: &Layout, nodes: &mut [Node], count: usize, t: f64, selected: usize) {
    let rings = match count {
        0..=22 => 2,
        23..=54 => 3,
        _ => 5,
    };
    let (cx, cy) = (layout.width as f64 / 2., layout.height as f64 - 1.);
    let zoom = (20. / count as f64).sqrt().clamp(0.4, 1.);
    let base = (4.6 * zoom).min(cy / 7.).max(1.5);
    let mut start = 0;
    for layer in 0..rings {
        // Give outer orbits more workers in proportion to their circumference.
        let fraction = (layer + 1) as f64 / rings as f64;
        let end = (count as f64 * (0.55 * fraction + 0.45 * fraction * fraction)).round() as usize;
        let radius = 0.37 + 0.63 * fraction;
        let tilt = if layer % 2 == 0 { 0.48 } else { -0.52 };
        let inclination = 0.62 + 0.17 * (layer % 3) as f64;
        let (sn, cs) = (tilt + 0.10 * (t * 0.09).sin()).sin_cos();
        for node in nodes.iter_mut().filter(|n| (start..end).contains(&n.slot)) {
            let i = node.slot - start;
            let angle = TAU * (i as f64 + 0.35) / (end - start) as f64
                + layer as f64 * 1.24
                + t * (0.065 - 0.007 * layer as f64);
            let (y, x) = angle.sin_cos();
            let z = y * inclination.sin();
            let y = y * inclination.cos();
            let perspective = radius * (1. + 0.09 * z);
            node.pos = (
                cx + (cx - 10.) * perspective * (cs * x - sn * y),
                cy + (cy - 6.) * perspective * (sn * x + cs * y),
            );
            node.depth = z;
            node.size = base * (1. + 0.28 * if node.id == selected { 1. } else { z });
        }
        start = end;
    }
    // Separate neighbouring workers, but let their orbits cross the hub.
    for _ in 0..8 {
        for i in 0..nodes.len() {
            let (prev, rest) = nodes.split_at_mut(i);
            let a = &mut rest[0];
            for b in prev {
                let dx = a.pos.0 - b.pos.0;
                let dy = a.pos.1 - b.pos.1;
                let gap = a.size + b.size + 2.;
                if dx * dx + dy * dy >= gap * gap {
                    continue;
                }
                let dist = (dx * dx + dy * dy).sqrt().max(0.01);
                let push = 0.5 * (gap / dist - 1.);
                a.pos.0 += dx * push;
                a.pos.1 += dy * push;
                b.pos.0 -= dx * push;
                b.pos.1 -= dy * push;
            }
            a.pos.0 = a.pos.0.clamp(7., 2. * cx - 7.);
            a.pos.1 = a.pos.1.clamp(a.size.ceil(), 2. * cy - a.size.ceil() - 1.);
        }
    }
    for node in nodes {
        node.pos.0 = node.pos.0.round();
        node.pos.1 = (node.pos.1 / 2.).round() * 2.;
    }
}

// Keep captions upright. Search outward from below each sphere, preferring
// rows clear of artwork. Worker captions can cross the brain title.
pub(super) struct Captions {
    occupied: Vec<Vec<bool>>,
    art: Vec<Vec<bool>>,
}
impl Captions {
    pub(super) fn new(layout: &Layout, nodes: &[Node], title_y: f64) -> Self {
        let (w, h) = (layout.width, layout.height);
        let occupied = vec![vec![false; w]; h];
        let mut art = occupied.clone();
        for row in art
            .iter_mut()
            .take((h / 2 + 11).min((title_y / 2.) as usize))
            .skip((h / 2).saturating_sub(10))
        {
            row[w / 2 - 16..w / 2 + 16].fill(true);
        }
        for node in nodes {
            let x = node.pos.0 as usize;
            let y = node.pos.1 as usize / 2;
            let r = node.size as usize;
            for row in art
                .iter_mut()
                .skip(y.saturating_sub(r / 2))
                .take(2 * (r / 2) + 1)
            {
                row[x.saturating_sub(r)..(x + r + 1).min(w)].fill(true);
            }
        }
        Self { occupied, art }
    }
    pub(super) fn place(&mut self, x: f64, top: f64, width: usize, rows: usize) -> Point {
        let w = self.occupied[0].len();
        let h = self.occupied.len();
        let x = (x as usize).saturating_sub(width / 2).min(w - width);
        let y = ((top / 2.) as usize).min(h - rows);
        let mut best = (usize::MAX, 0, 0);
        for dy in 0..h {
            if 3 * dy >= best.0 {
                break;
            }
            for row in [y.wrapping_sub(dy), y + dy] {
                if row + rows > h {
                    continue;
                }
                for dx in 0..w {
                    if 3 * dy + dx >= best.0 {
                        break;
                    }
                    for col in [x.wrapping_sub(dx), x + dx] {
                        if col > w - width || self.occupied[row..row + rows].iter().any(|line| line[col..col + width].contains(&true)) {
                            continue;
                        }
                        let cost = 3 * dy
                            + dx
                            + usize::from(self.art[row..row + rows].iter().any(|line| line[col..col + width].contains(&true))) * 30;
                        if cost < best.0 {
                            best = (cost, row, col);
                        }
                    }
                }
            }
        }
        let (_, row, col) = best;
        for line in &mut self.occupied[row..row + rows] {
            line[col..col + width].fill(true);
        }
        ((col + width / 2) as f64, (row * 2) as f64)
    }
}

#[test]
fn workers_cross_the_model_label_without_being_pushed_around_it() {
    let layout = Layout::new(Rect::new(0, 0, 130, 32), 1, 0., true);
    let title = layout.origin.1 + halftone::scale(&layout) * 27.;
    let mut captions = Captions::new(&layout, &[], title);
    assert_eq!(captions.place(65., title, 12, 1), (65., (title / 2.).floor() * 2.));

    let mut nodes = [Node {
        id: 0, slot: 0, pos: (0., 0.), size: 0., depth: 0., live: true,
        color: CYAN, signal: None, glow: Glow::Plain, spin: 0., expansion: 1.,
    }];
    // At 10 fps the projected horizontal speed is below one cell per tick.
    let mut last: Option<f64> = None;
    let mut crossed = false;
    for frame in 0..1200 {
        place(&layout, &mut nodes, 1, f64::from(frame) / 10., 0);
        let (x, y) = nodes[0].pos;
        if (y - title).abs() < 10. && (x - 65.).abs() < 12. {
            crossed = true;
            if let Some(prev) = last {
                assert!((x - prev).abs() <= 1.);
            }
        }
        last = Some(x);
    }
    assert!(crossed);
}

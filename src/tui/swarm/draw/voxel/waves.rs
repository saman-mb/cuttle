//! Thin continuous strokes in terminal cells. Scene coordinates use two units per row.
use super::*;

pub(super) fn stroke(points: impl Iterator<Item = Point>, mut paint: impl FnMut(Point, char)) {
    let mut previous = None;
    let mut cell = (0, 0);
    let mut mask = 0u32;
    let mut flush = |(x, y): (i32, i32), bits: u32| {
        if let Some(ch) = char::from_u32(0x2800 + bits) {
            paint((f64::from(x), f64::from(y * 2)), ch);
        }
    };
    for point in points {
        let Some((x, y)) = previous.replace(point) else {
            continue;
        };
        let (dx, dy) = (point.0 - x, point.1 - y);
        let steps = (dx.abs().max(dy.abs()) * 2.).ceil() as i32;
        for i in 0..steps {
            let u = f64::from(i) / f64::from(steps);
            let col = ((x + dx * u) * 2.).floor() as i32;
            let row = ((y + dy * u) * 2.).floor() as i32;
            let next = (col.div_euclid(2), row.div_euclid(4));
            if next != cell {
                if mask != 0 {
                    flush(cell, mask);
                }
                mask = 0;
                cell = next;
            }
            mask |= [[1, 2, 4, 64], [8, 16, 32, 128]][(col & 1) as usize][(row & 3) as usize];
        }
    }
    if mask != 0 {
        flush(cell, mask);
    }
}

// Each trace moves at a steady speed so changes in load affect its height
// without jumping to a different phase. Zero activity gives a flat line.
pub(in super::super) fn divider(
    f: &mut Frame,
    a: Rect,
    d: ColorDepth,
    t: f64,
    tps: f64,
    streams: usize,
) {
    neural::erase(f, a, d);
    let mut cells = vec![[0_u32; 2]; a.area() as usize];
    let rates = [tps.abs().ln_1p() / 7., (streams as f64).ln_1p() / 4.];
    for (lane, rate) in rates.into_iter().enumerate() {
        let amplitude = rate.clamp(0., 1.) * (f64::from(a.height) - 0.4);
        let path = (0..=a.width).map(|x| {
            let x = f64::from(x);
            let phase = if lane == 0 {
                x * 0.15 - t * 2.1
            } else {
                x * 0.21 + t * 1.6
            };
            let wave = phase.sin() * 0.78 + (phase * 1.7).sin() * 0.22;
            (x, f64::from(a.height) + amplitude * wave)
        });
        stroke(path, |(x, y), glyph| {
            let idx = (y as usize / 2) * a.width as usize + x as usize;
            cells[idx][lane] |= glyph as u32 - 0x2800;
        });
    }
    for (i, [speed, active]) in cells.into_iter().enumerate() {
        let rgb = match (speed, active) {
            (0, 0) => continue,
            (0, _) => PURPLE,
            (_, 0) => CYAN,
            _ if tps == 0. && streams == 0 => 0x263e58,
            _ => 0x9abff8,
        };
        let x = (i % a.width as usize) as u16;
        let y = (i / a.width as usize) as u16;
        f.buffer_mut()[(a.x + x, a.y + y)]
            .set_char(char::from_u32(0x2800 + (speed | active)).unwrap())
            .set_fg(color(rgb, d));
    }
}

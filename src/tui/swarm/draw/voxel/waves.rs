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

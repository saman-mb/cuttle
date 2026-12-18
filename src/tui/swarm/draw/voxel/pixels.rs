//! Orthographic boxes on a grid of two square pixels per terminal cell.
use super::*;
use ratatui::style::Color;

pub(super) type Point = (f64, f64);
pub(super) type Rgb = u32;
pub(super) const BG: Rgb = 0x0b1020;
pub(super) const WHITE: Rgb = 0xe1edf9;

pub(super) fn mix(a: Rgb, b: Rgb, f: f64) -> Rgb {
    let t = (f.clamp(0., 1.) * 256.) as u32;
    let channel = |s: u32| ((((a >> s) & 255) * (256 - t) + ((b >> s) & 255) * t) >> 8) << s;
    channel(16) | channel(8) | channel(0)
}

pub(super) fn color(rgb: Rgb, d: ColorDepth) -> Color {
    let [_, r, g, b] = rgb.to_be_bytes();
    match d {
        ColorDepth::TrueColor => Color::Rgb(r, g, b),
        ColorDepth::Ansi256 if rgb == BG => color_or_reset(Ink, d),
        ColorDepth::Ansi256 => {
            let level = |c: u8| {
                if c < 48 {
                    0
                } else {
                    1 + c.saturating_sub(75) / 40
                }
            };
            Color::Indexed(16 + 36 * level(r) + 6 * level(g) + level(b))
        }
        ColorDepth::Mono => Color::Reset,
    }
}

pub(super) struct Canvas {
    width: usize,
    pixels: Vec<Rgb>,
}

impl Canvas {
    pub(super) fn new(area: Rect) -> Self {
        let width = area.width as usize;
        Self {
            width,
            pixels: vec![BG; width * area.height as usize * 2],
        }
    }

    pub(super) fn paint(&self, f: &mut Frame, area: Rect, d: ColorDepth) {
        let buf = f.buffer_mut();
        for (row, pair) in self.pixels.chunks_exact(2 * self.width).enumerate() {
            let (above, below) = pair.split_at(self.width);
            for (x, (&a, &b)) in above.iter().zip(below).enumerate() {
                let cell = &mut buf[(area.x + x as u16, area.y + row as u16)];
                cell.set_bg(color(b, d));
                if a == b {
                    cell.set_char(' ');
                } else {
                    cell.set_char('▀').set_fg(color(a, d));
                }
            }
        }
    }

    pub(super) fn dot(&mut self, x: i32, y: i32, c: Rgb) {
        if x >= 0 && x < self.width as i32 && y >= 0 {
            if let Some(p) = self.pixels.get_mut(y as usize * self.width + x as usize) {
                *p = c;
            }
        }
    }

    // Intersect the four edges with the centre of each scan line.
    fn face(&mut self, points: [Point; 4], c: Rgb) {
        let first = points
            .iter()
            .map(|p| p.1.floor() as i32)
            .min()
            .unwrap()
            .max(0);
        let end = points
            .iter()
            .map(|p| p.1.ceil() as usize)
            .max()
            .unwrap()
            .min(self.pixels.len() / self.width);
        for row in first as usize..end {
            let y = row as f64 + 0.5;
            let (mut left, mut right) = (self.width, 0);
            let mut a = points[3];
            for b in points {
                if (a.1 > y) != (b.1 > y) {
                    let x = a.0 + (b.0 - a.0) * (y - a.1) / (b.1 - a.1);
                    let x = ((x - 0.5).ceil() as usize).min(self.width);
                    left = left.min(x);
                    right = right.max(x);
                }
                a = b;
            }
            if left < right {
                let start = row * self.width;
                self.pixels[start + left..start + right].fill(c);
            }
        }
    }
}

pub(super) struct Camera {
    origin: Point,
    sin: f64,
    cos: f64,
    tilt: f64,
    up: f64,
}

impl Camera {
    pub(super) fn new(origin: Point, angle: f64, tilt: f64) -> Self {
        let (sin, cos) = angle.sin_cos();
        Self {
            origin,
            sin,
            cos,
            tilt,
            up: (1. - tilt * tilt).sqrt(),
        }
    }

    pub(super) fn depth(&self, [x, y, z]: [f64; 3]) -> f64 {
        (x * self.sin + y * self.cos) * self.up + z * self.tilt
    }

    pub(super) fn project(&self, x: f64, y: f64, z: f64) -> Point {
        (
            self.origin.0 + x * self.cos - y * self.sin,
            self.origin.1 + self.tilt * (x * self.sin + y * self.cos) - z * self.up,
        )
    }

    pub(super) fn cuboid(
        &self,
        canvas: &mut Canvas,
        [x, y, z]: [f64; 3],
        [w, d, h]: [f64; 3],
        [top, left, right]: [Rgb; 3],
    ) {
        let corner = |u: f64, v: f64| self.project(x + u * w / 2., y + v * d / 2., z + h);
        let [a, b, c, d] = [
            corner(-1., -1.),
            corner(1., -1.),
            corner(1., 1.),
            corner(-1., 1.),
        ];
        let lower = |(x, y): Point| (x, y + h * self.up);
        canvas.face([c, d, lower(d), lower(c)], left);
        canvas.face([b, c, lower(c), lower(b)], right);
        canvas.face([a, b, c, d], top);
    }
}

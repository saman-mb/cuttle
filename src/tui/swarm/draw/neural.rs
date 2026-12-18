//! Braille geometry. Each cell contains two horizontal and four vertical dots.
use super::*;
use ratatui::widgets::canvas::Context;
use std::f64::consts::{PI, TAU};

type Point = (f64, f64);

pub(super) fn job(task: &Task) -> String {
    let label = task.label();
    let short = label
        .split_whitespace()
        .map(|w| w.trim_matches([':', ',', '.', '(', ')', '[', ']', '`']))
        .filter(|w| {
            !w.is_empty()
                && !w
                    .strip_prefix('#')
                    .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        })
        .filter(|w| {
            !matches!(
                w.to_ascii_lowercase().as_str(),
                "the"
                    | "a"
                    | "an"
                    | "please"
                    | "for"
                    | "to"
                    | "of"
                    | "and"
                    | "in"
                    | "-"
                    | "—"
                    | "&"
            )
        })
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    if short.is_empty() {
        label
    } else {
        short
    }
}

pub(super) fn erase(f: &mut Frame, rect: Rect, d: ColorDepth) {
    f.render_widget(Clear, rect);
    f.render_widget(
        Block::default().style(Style::default().bg(color_or_reset(Ink, d))),
        rect,
    );
}

fn dots(ctx: &mut Context, d: ColorDepth, tint: Token, coords: &[Point]) {
    ctx.draw(&Points {
        coords,
        color: color_or_reset(tint, d),
    });
}

pub(super) struct Flow {
    pub phase: f64,
    pub seed: usize,
    pub live: bool,
    pub selected: bool,
}

// Draw the strands in brightness order. Braille shares one foreground colour
// across all eight dots, so the central wave lights up the surrounding strands.
pub(super) fn stream(ctx: &mut Context, d: ColorDepth, from: Point, to: Point, flow: Flow) {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let len = dx.hypot(dy).max(1.);
    let n = (len * 1.4).ceil() as usize;
    let seed = flow.seed as f64 * 2.4;
    let reach = len.min(110.);
    let mut bands: [Vec<Point>; 3] = Default::default();
    for k in 0..=n {
        if !flow.live && k % 6 > 1 {
            continue;
        }
        let u = k as f64 / n as f64;
        let envelope = (PI * u).sin();
        let bend = envelope * reach * 0.065 * (dy.atan2(dx) * 2. + 3. * u).sin();
        let point = |offset: f64| {
            (
                from.0 + dx * u - dy * (bend + offset) / len,
                from.1 + dy * u + dx * (bend + offset) / len,
            )
        };
        if !flow.live {
            bands[0].push(point(0.));
            continue;
        }
        let wave = 8. * u - flow.phase * 2.8 + seed;
        let width = envelope * reach * if flow.selected { 0.067 } else { 0.047 };
        for strand in [-1., 1.] {
            bands[0].push(point(strand * width * wave.sin()));
        }
        bands[1].push(point(width * 0.48 * (wave + 1.8).sin()));
        let intensity = (wave * 0.8).cos();
        let ridge = width * 0.20 * wave.sin();
        bands[if intensity > 0.25 || flow.selected {
            2
        } else {
            1
        }]
        .push(point(ridge));
        if intensity > 0.6 && flow.selected {
            bands[2].push(point(ridge + envelope));
        }
    }
    let base = if flow.live || flow.selected {
        Sear
    } else {
        BorderDim
    };
    for (band, tint) in bands.iter().zip([base, Chroma, Irid]) {
        dots(ctx, d, tint, band);
    }
}

pub(super) fn return_wave(
    ctx: &mut Context,
    d: ColorDepth,
    a: Rect,
    core: Point,
    flashes: &[(f64, f64, f64)],
    phase: f64,
    complete: bool,
) {
    for &(x, y, start) in flashes {
        let age = phase - start;
        if age >= 0.7 {
            continue;
        }
        let scale = 1. - (age / 0.7).powi(2);
        let dx = (x - f64::from(a.x)) * 2. - core.0;
        let dy = core.1 - (y - f64::from(a.y)) * 4.;
        let ring = |t: f64| {
            (
                core.0 + (dx + 10. * t.cos()) * scale,
                core.1 + (dy + 10. * t.sin()) * scale,
            )
        };
        let points: Vec<_> = (0..48).map(|i| ring(TAU * i as f64 / 48.)).collect();
        dots(ctx, d, Chroma, &points);
    }
    if complete {
        if let Some(&(_, _, start)) = flashes.last() {
            let dt = phase - start - 0.55;
            if dt >= 0. {
                let r = dt * core.0.hypot(core.1) * 1.5;
                let points: Vec<_> = (0..360)
                    .map(|i| {
                        let angle = TAU * i as f64 / 360.;
                        (core.0 + r * angle.cos(), core.1 + r * angle.sin())
                    })
                    .collect();
                dots(ctx, d, if dt < 0.25 { Irid } else { Sear }, &points);
            }
        }
    }
}

pub(super) fn summary(q: &Queue) -> String {
    let mut text = format!("{} verified", q.tasks.len());
    let bounds = q
        .tasks
        .iter()
        .try_fold((u64::MAX, 0), |(start, end), task| {
            Some((start.min(task.started_ms?), end.max(task.ended_ms?)))
        });
    if let Some(elapsed) = bounds.and_then(|(start, end)| end.checked_sub(start)) {
        text.push_str(&format!(" · {}", duration(elapsed)));
    }
    text
}

// Fit the animal and caption into the central opening of the worker orbits.
// Keep point coordinates symmetric, including on terminals with an even width.
pub(super) fn brain(
    s: &SwarmState,
    d: ColorDepth,
    f: &mut Frame,
    a: Rect,
    nodes: &[Rect],
    returning: bool,
) -> Rect {
    let (cx, cy) = (a.x + a.width / 2, a.y + a.height / 2);
    let room = |h: u16| {
        let rect = Rect::new(cx - h, cy - h / 2 - 1, h * 2 + 1, h + 2);
        !nodes.iter().any(|n| n.intersects(rect))
    };
    let h = (4..=17.min(a.height - 3).min(a.width / 2 - 1))
        .rev()
        .find(|&h| room(h))
        .unwrap_or(4);
    let body = Rect::new(cx - h, cy - h / 2 - 1, h * 2 + 1, h);
    let caption = Rect::new(cx - 10, body.bottom(), 20, 1);
    // Cut a round opening in the streams, preserving the corners.
    for y in 0..h {
        let v = (2. * f64::from(y) + 1.) / f64::from(h) - 1.;
        let r = (f64::from(h) * (1. - v * v).sqrt()).ceil() as u16;
        erase(f, Rect::new(cx - r, body.y + y, 2 * r + 1, 1), d);
    }
    let active = !s.stale && s.queue.tasks.iter().any(Task::active);
    let phase = s.phase;
    let context = s
        .live
        .context_used
        .zip(s.live.context_limit)
        .filter(|&(_, limit)| limit > 0)
        .map(|(used, limit)| used as f64 / limit as f64);
    let fish = Canvas::default()
        .marker(Marker::Braille)
        .background_color(color_or_reset(Ink, d))
        .x_bounds([-24., 24.])
        .y_bounds([-24., 24.])
        .paint(|ctx| {
            let breath = (phase * if active { 2.4 } else { 1.3 }).sin();
            let fin = phase * if active { 3.6 } else { 1.65 };
            let small = h < 10;
            let shell = if returning { Irid } else { Gold };
            let mut curve = |color, path: &dyn Fn(f64) -> Point| {
                let mut coords = [(0., 0.); 97];
                for (i, p) in coords.iter_mut().enumerate() {
                    let (x, y) = path(i as f64 / 96.);
                    *p = (x, -y);
                }
                dots(ctx, d, color, &coords);
            };
            if let Some(progress) = context.filter(|_| !small) {
                let arc = |u: f64| {
                    let t = PI * (u - 0.5);
                    (22.5 * t.sin(), -22.5 * t.cos())
                };
                curve(Sear, &arc);
                curve(Irid, &|u| arc(u * progress.min(1.)));
            }
            for side in [-1., 1.] {
                // Undulating skirt around a domed, striped mantle.
                let mantle = |u: f64| {
                    let t = u * 1.85;
                    (side * 13. * t.sin(), -1.5 - (16. + breath) * t.cos())
                };
                if !small {
                    for offset in [0.6, 1.] {
                        curve(if offset < 1. { Sear } else { Biolume }, &|u| {
                            let (x, y) = mantle(u);
                            let frill = (PI * u).sin() * (5. + 2. * (16. * u - fin).sin()) * offset;
                            (x + side * frill, y)
                        });
                    }
                    for i in 0..3 {
                        let y = -10. + i as f64 * 4.;
                        curve(if active && i == 1 { Irid } else { Chroma }, &|u| {
                            (side * u * (7. + i as f64), y - 2.5 * u * u + breath * 0.6)
                        });
                    }
                }
                curve(shell, &mantle);
                // Outer arms curl outwards, shorter inner arms trail below the eyes.
                curve(Irid, &|u| {
                    let t = PI * 1.65 * u;
                    (
                        side * (10. + 7. * u - 4. * t.sin() + 1.3 * u * (fin + t).sin()),
                        8. + 6. * t.sin() + 6. * u,
                    )
                });
                for i in 0..if small { 1 } else { 2 } {
                    curve(if i == 0 { shell } else { Biolume }, &|u| {
                        (
                            side * (2.5
                                + i as f64 * 4.3
                                + u * (2.2 * (fin + u * 5. + i as f64).sin() + 2.)),
                            7. + u * (15. - i as f64 * 3. + breath),
                        )
                    });
                }
                curve(shell, &|u| (side * u * 6., 8. + (u * PI).sin()));
                // Slit pupils stay dark, even with a monochrome palette.
                let blink = if !s.reduced && phase % 6.8 > 6.55 {
                    0.14
                } else {
                    1.
                };
                let eye = |u: f64| {
                    (
                        side * (9. + 5. * (u * TAU).cos()),
                        4. + blink * 4.6 * (u * TAU).sin(),
                    )
                };
                curve(Text, &eye);
                if !small && blink > 0.5 {
                    curve(Irid, &|u| {
                        (
                            side * (9. + 3.9 * (u * TAU).cos()),
                            4. + 3.6 * (u * TAU).sin(),
                        )
                    });
                    curve(shell, &|u| {
                        (side * (6. + 6. * u), 3. + 2. * (u * PI * 2.).sin().abs())
                    });
                }
            }
        });
    f.render_widget(fish, body);
    erase(f, caption, d);
    caption
}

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
    pub live: bool,
    pub selected: bool,
    pub signal: Option<(Signal, f64)>,
}

pub(super) fn stream(ctx: &mut Context, d: ColorDepth, core: Point, to: Point, flow: Flow) {
    let (dx, dy) = (to.0 - core.0, to.1 - core.1);
    let side = dx.signum();
    // Spread the upper links over the dome and the lower ones over
    // the shoulders, keeping them clear of the eyes and arms.
    let angle = ((dy.atan2(dx.abs()) + 0.36) / (PI / 2. + 0.36)).max(0.);
    let from = mantle(core, side, 1. - angle, flow.phase);
    let (x, y) = (to.0 - from.0, to.1 - from.1);
    // Ease the line into the worker. Route steep downward links around the
    // coordinator caption, which occupies the middle twenty cells.
    // At the top of the caption the line is nine dots below the
    // lower shoulder. Only add the clearance that its slope lacks.
    let bend = if y < -16. {
        (16. - side * x * 9. / -y).max(0.)
    } else {
        0.
    };
    let n = (x.hypot(y) * 1.2 + bend * 2.).ceil().max(1.) as usize;
    for i in 0..=n {
        let u = i as f64 / n as f64;
        let smooth = u * (0.4 + 0.6 * u * (3. - 2. * u));
        let (px, py) = if bend > 0. {
            let depth = -y * u;
            let out = (depth / 10.).min(1.);
            let back = ((depth - 15.) / (-y - 15.)).clamp(0., 1.);
            (
                x * u + side * bend * out * (2. - out) * (1. - back * back * (3. - 2. * back)),
                y * u,
            )
        } else if x.abs() > y.abs() {
            (x * u, y * smooth)
        } else {
            (x * smooth, y * u)
        };
        let highlight = flow.signal.and_then(|(signal, progress)| {
            let position = if signal.incoming() { 1. - u } else { u };
            let distance = (position - progress).abs();
            (distance < 0.24).then_some(if distance < 0.07 { Text } else { signal.tint() })
        });
        if !flow.live && highlight.is_none() && i % 5 > 1 && i != n {
            continue;
        }
        let base = match (flow.live, flow.selected) {
            (true, true) => Irid,
            (true, false) => Chroma,
            (false, true) => Sear,
            (false, false) => BorderDim,
        };
        dots(
            ctx,
            d,
            highlight.unwrap_or(base),
            &[(from.0 + px, from.1 + py)],
        );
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
    let mut text = ["verified", "failed", "blocked"]
        .into_iter()
        .filter_map(|state| {
            let count = q.tasks.iter().filter(|t| t.state == state).count();
            (count > 0).then(|| format!("{count} {state}"))
        })
        .collect::<Vec<_>>()
        .join(" · ");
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

// One 9×5 character mascot. Use the same dot coordinates for the silhouette
// and link origins so that neither compositing nor breathing opens a gap.
pub(super) fn core(a: Rect) -> Point {
    (
        f64::from(a.width / 2) * 2. + 0.5,
        f64::from(a.height - a.height / 2) * 4. + 2.,
    )
}

pub(super) fn caption(a: Rect) -> Rect {
    Rect::new(a.x + a.width / 2 - 10, a.y + a.height / 2 + 2, 20, 1)
}

fn mantle((cx, cy): Point, side: f64, u: f64, phase: f64) -> Point {
    let (sn, cs) = (u * PI / 2.).sin_cos();
    let breath = (phase * PI / 2.).sin();
    (cx + side * 8.3 * sn, cy - 1.5 + (8. + 0.65 * breath) * cs)
}

pub(super) fn brain(ctx: &mut Context, d: ColorDepth, core: Point, phase: f64, returning: bool) {
    let (cx, cy) = core;
    let outline = if returning { Chroma } else { Irid };
    let mut body = Vec::with_capacity(170);
    let mut eyes = Vec::new();
    for side in [-1., 1.] {
        for k in 0..=32 {
            let u = k as f64 / 32.;
            body.push(mantle(core, side, u, phase));
            let (sn, cs) = (u * PI / 2.).sin_cos();
            body.push((cx + side * 8.3 * cs, cy - 1.5 - 2.4 * sn));
            let sway = (u * TAU + (phase * PI / 2.).sin()).sin();
            body.push((
                cx + side * (3. + u * (3. + sway)),
                cy - 3.6 - 3.7 * u - 1.5 * (PI * u).sin(),
            ));
            if side > 0. {
                body.push((
                    cx + 1.3 * u * (phase * PI / 2. + u * PI).sin(),
                    cy - 3.9 - 5.4 * u,
                ));
            }
        }
        let eyes_open = phase % 7. < 6.8;
        for dx in [3.5, 4.5] {
            for dy in -1..=1 {
                if eyes_open || dy == 0 {
                    eyes.push((cx + side * dx, cy + f64::from(dy)));
                }
            }
        }
    }
    dots(ctx, d, outline, &body);
    dots(ctx, d, Gold, &eyes);
}

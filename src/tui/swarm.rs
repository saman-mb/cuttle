//! Colony — the radial swarm view (`s` in `cuttle top`, or `cuttle top --swarm`).

//!
//! Agents radiate from a central planner crown on a braille canvas, the same
//! renderer family as the `m` cockpit tachometer. Active agents are spokes whose
//! length grows with tokens and whose tip pulses with tok/s. An agent that goes
//! quiet inks out (a Magma ring blooms outward) and desaturates toward the
//! annulus; the annulus keeps one arc per finished agent, thick by tokens, so
//! the session's history accretes as tree rings at the rim. A rotating Irid fin
//! at the outer edge speeds with aggregate throughput.

use std::f32::consts::TAU;
use std::time::Duration;

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CLine, Points};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::tui::app::CuttleApp;
use crate::tui::state::RecentRequestRow;
use crate::tui::theme::{color_or_reset, rgb, ColorDepth, Token};

/// An agent whose lane has been quiet this long has finished and inks out.
pub const IDLE_DEATH_MS: u64 = 60_000;
/// How long the Magma bloom ring travels outward before the ghost settles.
pub const BLOOM_MS: u64 = 2_000;
/// Spoke slots around the crown.
const SLOTS: usize = 16;
/// Finished agents kept in the annulus ring.
const SEDIMENT_CAP: usize = 64;
/// Ghost fade floor; workhorses (many tokens) fade slower, capped at 3 min.
const FADE_MIN_MS: u64 = 45_000;
const FADE_MAX_MS: u64 = 180_000;

// World geometry (braille dots are 2x4, so x span is scaled to keep them square).
const R_CROWN: f64 = 10.0;
const R_SPOKE_INNER: f64 = 16.0;
const R_RIM: f64 = 92.0;
const DEG_PER_SLOT: f64 = 360.0 / SLOTS as f64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Active,
    Bloom,
    Ghost,
    Sediment,
}

#[derive(Debug, Clone)]
pub struct Agent {
    pub id: u64,
    pub slot: usize,
    /// `model@node` lane this agent runs on.
    pub lane: String,
    pub family: Token,
    pub framework: bool,
    pub first_ms: u64,
    pub last_ms: u64,
    pub tokens: u64,
    pub requests: u64,
    /// EMA of tok/s from recent completions.
    pub live_tps: f64,
    pub phase: Phase,
    pub phase_since_ms: u64,
    /// Ghost fade budget, earned by tokens.
    pub fade_ms: u64,
}

impl Agent {
    fn lane_of(row: &RecentRequestRow) -> String {
        format!("{}@{}", row.model, row.node)
    }

    fn fade_budget(tokens: u64) -> u64 {
        let weight = ((tokens.max(2) as f64).log2() / 4.0).clamp(0.0, 3.0);
        (FADE_MIN_MS as f64 * (1.0 + weight)).min(FADE_MAX_MS as f64) as u64
    }
}

#[derive(Debug, Default)]
pub struct SwarmState {
    pub agents: Vec<Agent>,
    pub next_id: u64,
    /// Highest recent-request id already ingested (ids reset with the stack).
    watermark: u64,
    pub now_ms: u64,
    pub fin_phase: f32,
    pub crown_pulse: f32,
    /// Smoothed inter-frame milliseconds; the colony shows it as fps.
    pub frame_ms_ema: f64,
    pub planner_label: String,
    pub reduced_motion: bool,
    pub total_tokens: u64,
}

impl SwarmState {
    pub fn new(reduced_motion: bool) -> Self {
        Self {
            reduced_motion,
            ..Self::default()
        }
    }

    pub fn tick(&mut self, dt: Duration) {
        let ms = dt.as_millis().min(60_000) as u64;
        self.now_ms += ms;
        if !self.reduced_motion {
            let agg = self
                .agents
                .iter()
                .filter(|a| a.phase == Phase::Active)
                .map(|a| a.live_tps)
                .sum::<f64>();
            self.fin_phase = (self.fin_phase + ms as f32 * (0.05 + agg as f32 / 4000.0)) % 360.0;
            self.crown_pulse = (self.crown_pulse + ms as f32 * 0.004) % TAU;
        }
    }

    /// Feed the latest recent-request window. New rows extend the matching
    /// lane's agent, or spawn one when the lane was quiet past the death line.
    pub fn ingest(&mut self, rows: &[RecentRequestRow]) {
        let now = self.now_ms;
        for row in rows.iter().filter(|r| r.status < 400) {
            if row.id <= self.watermark && self.watermark > 0 {
                continue;
            }
            self.watermark = self.watermark.max(row.id);
            self.total_tokens = self.total_tokens.saturating_add(row.completion_tokens);
            let lane = Agent::lane_of(row);
            let tps = row.tps.unwrap_or(0.0);
            if let Some(a) = self
                .agents
                .iter_mut()
                .find(|a| a.lane == lane && matches!(a.phase, Phase::Active | Phase::Bloom))
            {
                a.tokens = a.tokens.saturating_add(row.completion_tokens);
                a.requests += 1;
                a.last_ms = now;
                a.live_tps = if a.live_tps <= 0.0 {
                    tps
                } else {
                    a.live_tps * 0.6 + tps * 0.4
                };
                // A late completion revives a bloom mid-funeral.
                if a.phase == Phase::Bloom {
                    a.phase = Phase::Active;
                    a.phase_since_ms = now;
                }
            } else {
                let slot = (0..SLOTS)
                    .find(|s| {
                        !self
                            .agents
                            .iter()
                            .any(|a| matches!(a.phase, Phase::Active | Phase::Bloom) && a.slot == *s)
                    })
                    .unwrap_or(0);
                self.agents.push(Agent {
                    id: self.next_id,
                    slot,
                    lane: lane.clone(),
                    family: family_token(&row.model),
                    framework: row.node.contains("framework"),
                    first_ms: now,
                    last_ms: now,
                    tokens: row.completion_tokens,
                    requests: 1,
                    live_tps: tps,
                    phase: Phase::Active,
                    phase_since_ms: now,
                    fade_ms: Agent::fade_budget(row.completion_tokens),
                });
                self.next_id += 1;
            }
        }
        self.age_lifecycle(now);
    }

    fn age_lifecycle(&mut self, now: u64) {

        for a in self.agents.iter_mut() {
            match a.phase {
                Phase::Active => {
                    if now.saturating_sub(a.last_ms) > IDLE_DEATH_MS {
                        a.phase = Phase::Bloom;
                        a.phase_since_ms = now;
                    }
                }
                Phase::Bloom => {
                    if now.saturating_sub(a.phase_since_ms) > BLOOM_MS {
                        a.fade_ms = Agent::fade_budget(a.tokens);
                        a.phase = Phase::Ghost;
                        a.phase_since_ms = now;
                    }
                }
                Phase::Ghost => {
                    if now.saturating_sub(a.phase_since_ms) > a.fade_ms {
                        a.phase = Phase::Sediment;
                        a.phase_since_ms = now;
                    }
                }
                Phase::Sediment => {}
            }
        }
        // Keep the ring a ring: drop the oldest sediment arcs past the cap.
        let sediment = self
            .agents
            .iter()
            .filter(|a| a.phase == Phase::Sediment)
            .count();
        if sediment > SEDIMENT_CAP {
            let drop = sediment - SEDIMENT_CAP;
            let mut dropped = 0;
            self.agents.retain(|a| {
                if a.phase == Phase::Sediment && dropped < drop {
                    dropped += 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut active = 0;
        let mut fading = 0;
        let mut ring = 0;
        for a in &self.agents {
            match a.phase {
                Phase::Active | Phase::Bloom => active += 1,
                Phase::Ghost => fading += 1,
                Phase::Sediment => ring += 1,
            }
        }
        (active, fading, ring)
    }

    pub fn aggregate_tps(&self) -> f64 {
        self.agents
            .iter()
            .filter(|a| a.phase == Phase::Active)
            .map(|a| a.live_tps)
            .sum()
    }
}

/// Model family → spoke hue. Distinct families get distinct chromatophores.
fn family_token(model: &str) -> Token {
    let m = model.to_ascii_lowercase();
    if m.starts_with("glm") {
        Token::Violet
    } else if m.starts_with("muse") {
        Token::Gold
    } else if m.starts_with("inkling") || m.starts_with("nemotron") {
        Token::Biolume
    } else if m.starts_with("bonsai") {
        Token::Leuco
    } else {
        Token::Chroma
    }
}

/// Blend two theme tokens (TrueColor only; other depths snap to `t1`).
fn blend(a: Token, b: Token, f: f64, depth: ColorDepth) -> Color {
    let f = f.clamp(0.0, 1.0);
    match depth {
        ColorDepth::TrueColor => {
            let (r1, g1, b1) = rgb(a);
            let (r2, g2, b2) = rgb(b);
            Color::Rgb(
                (r1 as f64 + (r2 as f64 - r1 as f64) * f).round() as u8,
                (g1 as f64 + (g2 as f64 - g1 as f64) * f).round() as u8,
                (b1 as f64 + (b2 as f64 - b1 as f64) * f).round() as u8,
            )
        }
        ColorDepth::Ansi256 => color_or_reset(if f < 0.5 { a } else { b }, depth),
        ColorDepth::Mono => Color::Reset,
    }
}

/// Polar point: `deg` 0 is up, growing clockwise.
fn pol(deg: f64, r: f64) -> (f64, f64) {
    let rad = deg.to_radians();
    (r * rad.sin(), r * rad.cos())
}

fn seg(ctx: &mut ratatui::widgets::canvas::Context, deg0: f64, deg1: f64, r: f64, color: Color) {
    let (x1, y1) = pol(deg0, r);
    let (x2, y2) = pol(deg1, r);
    ctx.draw(&CLine { x1, y1, x2, y2, color });
}

/// The chromatophore wave: colours a real cuttlefish cycles through in a
/// passing-wave display. Bands travel head-to-tail; speed follows tok/s.
const SKIN_WAVE: [Token; 5] = [
    Token::Chroma,
    Token::Irid,
    Token::Biolume,
    Token::Gold,
    Token::Violet,
];

/// One cuttlefish, drawn top-down on the braille canvas: elongated mantle,
/// undulating fin skirt down both sides, a fan of arms at the head, and
/// travelling chromatophore bands across the body.
#[allow(clippy::too_many_arguments)]
fn draw_cuttle(
    ctx: &mut ratatui::widgets::canvas::Context,
    x: f64,
    y: f64,
    ang_deg: f64,
    len: f64,
    fin_phase: f64,
    band_cols: &[Color],
    outline: Color,
    hunting: bool,
    reduced: bool,
) {
    let rad = ang_deg.to_radians();
    let (ux, uy) = (rad.sin(), rad.cos()); // forward
    let (px, py) = (rad.cos(), -rad.sin()); // perpendicular
    let girth = len * 0.16;
    let head = len * 0.55;
    let tail = -len * 0.55;
    let width = |s: f64| {
        let t = (s - tail) / (head - tail);
        girth * (0.35 + 0.75 * (t * std::f64::consts::PI).sin()) * if t < 0.55 { 1.0 } else { 0.7 }
    };

    // Mantle outline: snout, right flank, tail, left flank.
    let n = 7;
    let mut pts: Vec<(f64, f64)> = vec![(x + ux * head * 1.15, y + uy * head * 1.15)];
    for i in 0..=n {
        let s = head - (head - tail) * i as f64 / n as f64;
        let w = width(s);
        pts.push((x + ux * s + px * w, y + uy * s + py * w));
    }
    pts.push((x + ux * tail, y + uy * tail));
    for i in 0..=n {
        let s = tail + (head - tail) * i as f64 / n as f64;
        let w = width(s);
        pts.push((x + ux * s - px * w, y + uy * s - py * w));
    }
    for w in pts.windows(2) {
        ctx.draw(&CLine {
            x1: w[0].0,
            y1: w[0].1,
            x2: w[1].0,
            y2: w[1].1,
            color: outline,
        });
    }

    // Fin skirt: wavy lines flanking the mantle — the fin that never stops.
    let fin_n = 8;
    for side in [1.0, -1.0] {
        let mut prev: Option<(f64, f64)> = None;
        for i in 0..=fin_n {
            let s = tail + len * 0.7 * i as f64 / fin_n as f64;
            let amp = if reduced {
                0.0
            } else {
                (fin_phase + i as f64 * 1.2).sin() * 0.9
            };
            let off = width(s) + 0.9 + amp;
            let p = (x + ux * s + px * off * side, y + uy * s + py * off * side);
            if let Some(q) = prev {
                ctx.draw(&CLine {
                    x1: q.0,
                    y1: q.1,
                    x2: p.0,
                    y2: p.1,
                    color: outline,
                });
            }
            prev = Some(p);
        }
    }

    // Arms: a short fan at the head; tentacles shoot forward when hunting.
    for k in [-3, -2, -1, 1, 2, 3] {
        let spread = k as f64 * 0.18;
        ctx.draw(&CLine {
            x1: x + ux * head,
            y1: y + uy * head,
            x2: x + ux * head * 1.15 + px * spread * len + ux * len * 0.16,
            y2: y + uy * head * 1.15 + py * spread * len + uy * len * 0.16,
            color: outline,
        });
    }
    if hunting {
        for side in [0.3, -0.3] {
            ctx.draw(&CLine {
                x1: x + ux * head * 1.1,
                y1: y + uy * head * 1.1,
                x2: x + ux * head * 1.1 + px * side * len * 2.2 + ux * len * 0.9,
                y2: y + uy * head * 1.1 + py * side * len * 2.2 + uy * len * 0.9,
                color: outline,
            });
        }
    }

    // Chromatophore bands travelling down the body.
    for (i, col) in band_cols.iter().enumerate() {
        let s = tail + len * 0.95 * (i as f64 + 0.5) / band_cols.len().max(1) as f64;
        let w = width(s) * 0.85;
        ctx.draw(&CLine {
            x1: x + ux * s - px * w,
            y1: y + uy * s - py * w,
            x2: x + ux * s + px * w,
            y2: y + uy * s + py * w,
            color: *col,
        });
    }

    // Eyes.
    let eyes = [
        (x + ux * head * 0.6 + px * girth * 0.9, y + uy * head * 0.6 + py * girth * 0.9),
        (x + ux * head * 0.6 - px * girth * 0.9, y + uy * head * 0.6 - py * girth * 0.9),
    ];
    ctx.draw(&Points {
        coords: &eyes,
        color: outline,
    });
}

/// Blend a live Color toward a target rgb (TrueColor only; other depths keep
/// the token-snapped colour).
fn blend_rgb(a: Color, target: (u8, u8, u8), f: f64) -> Color {
    let f = f.clamp(0.0, 1.0);
    match a {
        Color::Rgb(r, g, b) => Color::Rgb(
            (r as f64 + (target.0 as f64 - r as f64) * f).round() as u8,
            (g as f64 + (target.1 as f64 - g as f64) * f).round() as u8,
            (b as f64 + (target.2 as f64 - b as f64) * f).round() as u8,
        ),
        other => other,
    }
}

/// Bands for one agent this frame: the skin wave, offset per agent, tinted
/// toward the family hue so each species stays recognisable.
fn skin_bands(a: &Agent, now_ms: u64, depth: ColorDepth, reduced: bool) -> Vec<Color> {
    let wave = if reduced {
        a.id as f64
    } else {
        now_ms as f64 * 0.001 * (0.6 + a.live_tps / 120.0) + a.id as f64 * 2.0
    };
    (0..4)
        .map(|i| {
            let idx = ((wave + i as f64).rem_euclid(SKIN_WAVE.len() as f64)) as usize;
            blend(SKIN_WAVE[idx], a.family, 0.45, depth)
        })
        .collect()
}

fn fish_len(tokens: u64) -> f64 {
    8.0 + ((tokens.max(2) as f64).log2() * 1.4).min(12.0)
}

fn arc_span(tokens: u64) -> f64 {
    (3.0 + (tokens.max(2) as f64).log2() * 1.1).min(28.0)
}

#[cfg(test)]
pub(crate) fn draw_test_frame(
    frame: &mut Frame,
    area: Rect,
    state: &SwarmState,
    depth: ColorDepth,
) {
    draw_colony(frame, area, state, depth, &[]);
}

fn draw_colony(
    frame: &mut Frame,
    area: Rect,
    state: &SwarmState,
    depth: ColorDepth,
    hosts: &[(String, Option<f64>, Option<f64>)],
) {
    let d = depth;
    let (active, fading, ring) = state.counts();
    let agg = state.aggregate_tps();

    // Status line.
    let status = Line::from(vec![
        Span::styled(" COLONY ", Style::default().fg(color_or_reset(Token::Gold, d)).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!(
                "· {} · planner {} · {} tok/s · {} tok · {:.0} fps",
                if active == 0 && fading == 0 {
                    "idle".to_string()
                } else {
                    format!("{active} active · {fading} fading · {ring} in the ring")
                },
                state.planner_label,
                fmt_num(agg),
                fmt_num(state.total_tokens as f64),
                1000.0 / state.frame_ms_ema.max(1.0)
            ),
            Style::default().fg(color_or_reset(Token::Muted, d)),
        ),
    ]);
    let head = Rect { height: 1, ..area };
    frame.render_widget(Paragraph::new(status), head);

    // Host footer: memory per node, from live vitals.
    let foot_rows = 2.min(area.height.saturating_sub(3));
    let footer = Rect {
        y: area.y + area.height.saturating_sub(foot_rows),
        height: foot_rows,
        ..area
    };
    let mut spans: Vec<Span> = Vec::new();
    for (name, used, total) in hosts {
        spans.push(Span::styled(
            format!(" {name} "),
            Style::default().fg(color_or_reset(Token::Text, d)).add_modifier(Modifier::BOLD),
        ));
        if let (Some(u), Some(t)) = (used, total) {
            let filled = ((u / t.max(1.0)) * 10.0).round().clamp(0.0, 10.0) as usize;
            spans.push(Span::styled(
                format!("{}/{} GB ", u, t),
                Style::default().fg(color_or_reset(Token::Muted, d)),
            ));
            spans.push(Span::styled(
                "▓".repeat(filled),
                Style::default().fg(color_or_reset(Token::Sear, d)),
            ));
            spans.push(Span::styled(
                "░".repeat(10 - filled),
                Style::default().fg(color_or_reset(Token::BorderDim, d)),
            ));
        }
    }
    if !spans.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(spans)).alignment(Alignment::Center),
            footer,
    );
    }

    let canvas_area = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1 + foot_rows),
        ..area
    };
    if canvas_area.width < 10 || canvas_area.height < 6 {
        return;
    }

    // World coords scaled so a braille dot is square (2 dots wide, 4 tall).
    let y_span = 2.0 * R_RIM + 10.0;
    let x_span = y_span * (canvas_area.width as f64 * 2.0) / (canvas_area.height as f64 * 4.0);
    let half_x = x_span / 2.0;
    let r_rim = R_RIM.min(half_x - 4.0);
    let planner = state.planner_label.clone();
    let fin_deg = state.fin_phase as f64;
    let pulse = state.crown_pulse as f64;
    let now = state.now_ms;
    let reduced = state.reduced_motion;
    let show_labels = canvas_area.width >= 96 && canvas_area.height >= 24;

    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([-half_x, half_x])
        .y_bounds([-y_span / 2.0, y_span / 2.0])
        .background_color(color_or_reset(Token::Ink, d))
        .paint(move |ctx| {
            // Sediment ring: one arc per finished agent, thick by tokens.
            for a in state.agents.iter().filter(|a| a.phase == Phase::Sediment) {
                let deg = a.slot as f64 * DEG_PER_SLOT;
                let half = arc_span(a.tokens) / 2.0;
                let col = color_or_reset(Token::Leuco, d);
                seg(ctx, deg - half, deg + half, r_rim - 10.0, col);
                seg(ctx, deg - half, deg + half, r_rim - 11.0, col);
            }

            // Ghosts: desaturating toward Leuco as their budget runs out.
            for a in state.agents.iter().filter(|a| a.phase == Phase::Ghost) {
                let deg = a.slot as f64 * DEG_PER_SLOT;
                let half = arc_span(a.tokens) / 2.0;
                let f = (now.saturating_sub(a.phase_since_ms) as f64 / a.fade_ms as f64).clamp(0.0, 1.0);
                let col = blend(a.family, Token::Leuco, f, d);
                seg(ctx, deg - half, deg + half, r_rim - 4.0, col);
            }

            for a in state.agents.iter() {
                let deg = a.slot as f64 * DEG_PER_SLOT
                    + if reduced {
                        0.0
                    } else {
                        (now as f64 * 0.00008 + a.id as f64 * 1.7).sin() * 4.0
                    };
                let outline = if a.framework {
                    blend(a.family, Token::Irid, 0.35, d)
                } else {
                    color_or_reset(a.family, d)
                };
                let bands = skin_bands(a, now, d, reduced);
                let len = fish_len(a.tokens);
                let fin_phase = pulse * 2.0 + a.id as f64 * 1.3;
                match a.phase {
                    Phase::Active => {
                        // Bigger fish swim further out; all face their work.
                        let r = R_SPOKE_INNER + 8.0 + (len - 8.0) * 1.8;
                        let (x, y) = pol(deg, r);
                        draw_cuttle(
                            ctx, x, y, deg, len, fin_phase, &bands, outline,
                            a.live_tps > 40.0, reduced,
                        );
                        if show_labels {
                            let (lx, ly) = pol(deg, r + len * 0.9 + 4.0);
                            let txt = format!("W{} {} {:.0}t/s", a.id + 1, a.lane, a.live_tps);
                            let off = txt.chars().count() as f64 * x_span / (canvas_area.width as f64) / 2.0;
                            ctx.print(
                                lx - off,
                                ly,
                                Span::styled(txt, Style::default().fg(color_or_reset(Token::Muted, d))),
                            );
                        }
                    }
                    Phase::Bloom => {
                        // Ink bloom: a Magma cloud swallowing the fish.
                        let t = (now.saturating_sub(a.phase_since_ms) as f64 / BLOOM_MS as f64).clamp(0.0, 1.0);
                        let r = R_SPOKE_INNER + 8.0 + (len - 8.0) * 1.8;
                        let (x, y) = pol(deg, r);
                        let cloud: Vec<(f64, f64)> = {
                            let mut pts = Vec::new();
                            let steps = 24;
                            for i in 0..steps {
                                let ang = i as f64 * 360.0 / steps as f64;
                                for rr in [1.0 + t * 9.0, (1.0 + t * 9.0) * 0.6] {
                                    let (dx, dy) = pol(ang, rr);
                                    pts.push((x + dx, y + dy));
                                }
                            }
                            pts
                        };
                        ctx.draw(&Points {
                            coords: &cloud,
                            color: blend(Token::Magma, Token::Ink, t, d),
                        });
                        draw_cuttle(
                            ctx, x, y, deg, len, fin_phase, &bands,
                            blend(a.family, Token::Magma, t, d), false, true,
                        );
                    }
                    Phase::Ghost => {
                        // The fish drifts out and desaturates toward bone.
                        let f = (now.saturating_sub(a.phase_since_ms) as f64 / a.fade_ms as f64).clamp(0.0, 1.0);
                        let r = R_SPOKE_INNER + 8.0 + f * (r_rim - R_SPOKE_INNER - 16.0);
                        let (x, y) = pol(deg, r);
                        let ghost_outline = blend(a.family, Token::Leuco, f, d);
                        let ghost_bands: Vec<Color> = bands
                            .iter()
                            .map(|c| blend_rgb(*c, rgb(Token::Leuco), f))
                            .collect();
                        draw_cuttle(
                            ctx, x, y, deg, len * (1.0 - 0.4 * f), fin_phase,
                            &ghost_bands, ghost_outline, false, true,
                        );
                    }
                    Phase::Sediment => {}
                }
            }

            // Crown: the planner is the largest fish, holding the centre.
            let crown_dir = if reduced { 0.0 } else { (pulse * 0.5).sin() * 20.0 };
            let crown_bands: Vec<Color> = (0..4)
                .map(|i| blend(SKIN_WAVE[(i + 3) % SKIN_WAVE.len()], Token::Gold, 0.6, d))
                .collect();
            draw_cuttle(
                ctx,
                0.0,
                0.0,
                crown_dir,
                R_CROWN + 6.0,
                pulse * 1.2,
                &crown_bands,
                color_or_reset(Token::Gold, d),
                false,
                reduced,
            );
            if show_labels {
                let label = format!("◉ {planner}");
                let off = label.chars().count() as f64 * x_span / (canvas_area.width as f64) / 2.0;
                ctx.print(
                    -off,
                    -(R_CROWN + 12.0),
                    Span::styled(label, Style::default().fg(color_or_reset(Token::Gold, d))),
                );
            }

            // Fin: the rotating Irid shimmer at the rim, speed set by tick.
            if active > 0 || fading > 0 {
                seg(ctx, fin_deg, fin_deg + 18.0, r_rim, color_or_reset(Token::Irid, d));
                seg(ctx, fin_deg + 2.0, fin_deg + 16.0, r_rim - 1.0, color_or_reset(Token::Irid, d));
            }
        });
    frame.render_widget(canvas, canvas_area);
}

/// Full-screen entry used by the app.
pub fn render_colony(app: &CuttleApp, frame: &mut Frame, area: Rect) {
    let bg = color_or_reset(Token::Ink, app.depth);
    frame.render_widget(
        Paragraph::new("").style(Style::default().bg(bg)),
        area,
    );
    let hosts: Vec<(String, Option<f64>, Option<f64>)> = app
        .view
        .nodes
        .iter()
        .map(|n| (n.host.clone(), n.mem_used_gb, n.mem_total_gb))
        .collect();
    draw_colony(frame, area, &app.swarm, app.depth, &hosts);
}

fn fmt_num(v: f64) -> String {
    if v >= 1_000_000.0 {
        format!("{:.1}M", v / 1_000_000.0)
    } else if v >= 1_000.0 {
        format!("{:.1}k", v / 1_000.0)
    } else {
        format!("{v:.0}")
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u64, model: &str, node: &str, tokens: u64, tps: f64) -> RecentRequestRow {
        RecentRequestRow {
            id,
            time_str: String::new(),
            model: model.to_string(),
            node: node.to_string(),
            tier: None,
            ttft_ms: None,
            duration_ms: 1.0,
            tps: Some(tps),
            completion_tokens: tokens,
            cache_hit_pct: None,
            status: 200,
        }
    }

    fn state() -> SwarmState {
        SwarmState::new(false)
    }

    #[test]
    fn spawns_accumulates_and_earns_fade() {
        let mut s = state();
        s.ingest(&[row(1, "qwen4-35b", "studio", 100, 70.0)]);
        assert_eq!(s.agents.len(), 1);
        s.ingest(&[row(2, "qwen4-35b", "studio", 900, 65.0)]);
        let a = &s.agents[0];
        assert_eq!(a.tokens, 1000);
        assert_eq!(a.requests, 2);
        // EMA moves toward the newer tps but stays between.
        assert!(a.live_tps > 60.0 && a.live_tps < 70.0);
        assert!(a.fade_ms > FADE_MIN_MS);
    }

    #[test]
    fn watermark_skips_replayed_rows() {
        let mut s = state();
        s.ingest(&[row(7, "qwen4-35b", "studio", 10, 1.0)]);
        s.ingest(&[row(7, "qwen4-35b", "studio", 10, 1.0)]);
        assert_eq!(s.agents[0].tokens, 10);
    }

    #[test]
    fn quiet_lane_dies_blooms_fades_settles() {
        let mut s = state();
        s.ingest(&[row(1, "qwen4-35b", "studio", 1000, 70.0)]);
        // Quiet past the death line → bloom.
        s.now_ms += IDLE_DEATH_MS + 1;
        s.ingest(&[]);
        assert_eq!(s.agents[0].phase, Phase::Bloom);
        // A late completion revives it.
        s.ingest(&[row(2, "qwen4-35b", "studio", 50, 70.0)]);
        assert_eq!(s.agents[0].phase, Phase::Active);
        // Let it die again and walk through the funeral.
        s.now_ms += IDLE_DEATH_MS + 1;
        s.ingest(&[]);
        s.now_ms += BLOOM_MS + 1;
        s.ingest(&[]);
        assert_eq!(s.agents[0].phase, Phase::Ghost);
        s.now_ms += s.agents[0].fade_ms + 1;
        s.ingest(&[]);
        assert_eq!(s.agents[0].phase, Phase::Sediment);
        let (active, fading, ring) = s.counts();
        assert_eq!((active, fading, ring), (0, 0, 1));
    }

    #[test]
    fn lanes_are_separate_agents_and_slots_are_reused() {
        let mut s = state();
        s.ingest(&[row(1, "qwen4-35b", "studio", 10, 1.0), row(2, "qwen4-35b", "framework", 10, 1.0)]);
        assert_eq!(s.agents.len(), 2);
        assert_ne!(s.agents[0].slot, s.agents[1].slot);
        assert!(s.agents.iter().any(|a| a.framework));
        // First agent settles; its slot frees for a new lane burst.
        s.now_ms += IDLE_DEATH_MS + BLOOM_MS + FADE_MAX_MS + 10;
        s.ingest(&[]);
        s.ingest(&[row(3, "glm-4.7-flash", "studio", 10, 1.0)]);
        assert!(s
            .agents
            .iter()
            .any(|a| a.phase == Phase::Active && a.family == Token::Violet));
    }

    #[test]
    fn sediment_ring_is_capped() {
        let mut s = state();
        for i in 0..(SEDIMENT_CAP as u64 + 10) {
            s.ingest(&[row(i + 1, "qwen4-35b", "studio", 10, 1.0)]);
            s.now_ms += IDLE_DEATH_MS + BLOOM_MS + FADE_MAX_MS + 10;
            s.ingest(&[]);
        }
        let sediment = s.agents.iter().filter(|a| a.phase == Phase::Sediment).count();
        assert!(sediment <= SEDIMENT_CAP);
    }

    #[test]
    fn frame_renders_without_panicking() {
        use ratatui::backend::TestBackend;
        let mut s = state();
        s.planner_label = "grok-4.7".into();
        for (i, lane) in ["qwen4-35b", "glm-4.7-flash", "inkling-2-mini"].iter().enumerate() {
            s.ingest(&[row(i as u64 + 1, lane, "studio", 500 * (i + 1) as u64, 60.0 - 10.0 * i as f64)]);
        }
        s.now_ms += IDLE_DEATH_MS + 1;
        s.ingest(&[]);
        s.now_ms += BLOOM_MS + 1;
        s.ingest(&[]);
        let backend = TestBackend::new(120, 40);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| {
            let area = f.area();
            draw_test_frame(f, area, &s, ColorDepth::TrueColor);
        })
        .unwrap();
        let buffer = term.backend().buffer().clone();
        let drawn = buffer
            .content()
            .iter()
            .filter(|c| c.symbol() != " ")
            .count();
        assert!(drawn > 200, "colony should paint a real frame, drew {drawn} cells");
    }
}

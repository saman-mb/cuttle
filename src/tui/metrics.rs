//! Fullscreen live-performance cockpit (`m` in `cuttle top`, or `cuttle top --metrics`).
//!
//! A 250° Braille tachometer with big block digits, bento KPI cards, a 5-minute
//! throughput waveform and per-node vitals. Adapts from a full-screen terminal
//! down to a narrow split pane next to a coding agent.

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CLine, Points};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

use crate::tui::app::CuttleApp;
use crate::tui::state::ModelRow;
use crate::tui::theme::{color_or_reset, ColorDepth, Token};
use crate::tui::vitals::MissTracker;
use crate::vitals::{ClusterVitals, NodeVitals};

/// Below this width the cockpit stacks vertically (split-pane mode).
pub const WIDE_MIN_WIDTH: u16 = 108;

const ARC_START_DEG: f64 = 215.0;
const ARC_SWEEP_DEG: f64 = 250.0;

/// Everything the cockpit shows for the current spotlight (cluster or one model).
#[derive(Debug, Clone, Default)]
pub struct Spotlight {
    pub title: String,
    pub subtitle: String,
    pub live_tps: f64,
    pub phase: Option<String>,
    pub active_streams: u64,
    pub avg_tps: Option<f64>,
    pub peak_tps: Option<f64>,
    pub peak_node: Option<String>,
    pub ttft_ms: Option<f64>,
    pub kv_pct: Option<f64>,
    pub prefill_tps: Option<f64>,
    pub mem_used_gb: Option<f64>,
    pub mem_total_gb: Option<f64>,
    pub gpu_pct: Option<f64>,
    pub history: Vec<u64>,
    pub history_title: String,
    pub range_min: Option<f64>,
    pub range_max: Option<f64>,
    pub tokens: u64,
    pub requests: u64,
    pub model_name: Option<String>,
}

/// Local models that can be spotlighted, in table order.
pub fn spotlight_models(app: &CuttleApp) -> Vec<&ModelRow> {
    app.view
        .models
        .iter()
        .collect()
}

/// Number of spotlight targets: cluster + each local model.
pub fn target_count(app: &CuttleApp) -> usize {
    1 + spotlight_models(app).len()
}

pub fn spotlight(app: &CuttleApp) -> Spotlight {
    let models = spotlight_models(app);
    let idx = app.metrics_target_idx;
    if idx == 0 || idx > models.len() {
        cluster_spotlight(app)
    } else {
        model_spotlight(app, models[idx - 1])
    }
}

/// Machines `(online, total)` for the metrics-screen counts, with the same
/// hysteresis semantics as the vitals pane header (#97/#102, see
/// `render_cluster_vitals_pane`): once any node rows have been observed the
/// count comes from `MissTracker::machines_count` — a host is offline only
/// after `CUTTLE_VITALS_OFFLINE_AFTER` consecutive misses, so degraded hosts
/// (1..threshold-1 misses) still count as online. Before the first node
/// snapshot there is nothing to track, so fall back to the raw vitals counts.
fn cockpit_machines_count(
    misses: &MissTracker,
    nodes_len: usize,
    cv: &ClusterVitals,
) -> (u32, u32) {
    if nodes_len == 0 {
        (cv.nodes_online as u32, cv.nodes_total as u32)
    } else {
        misses.machines_count(cv.nodes_total as u32)
    }
}

fn cluster_spotlight(app: &CuttleApp) -> Spotlight {
    let v = &app.view;
    let t = &v.telemetry;
    let mut weighted_ttft = 0.0;
    let mut weighted_kv = 0.0;
    let mut ttft_w = 0u64;
    let mut kv_w = 0u64;
    let mut requests = 0;
    for m in &v.models {
        let mt = &m.telemetry;
        let w = mt.requests.max(1);
        requests += mt.requests;
        if let Some(tt) = mt.ttft_p50_ms {
            weighted_ttft += tt * w as f64;
            ttft_w += w;
        }
        if let Some(k) = mt.cache_hit_pct {
            weighted_kv += k * w as f64;
            kv_w += w;
        }
    }

    let streaming = t.active_streams.iter().any(|s| s.phase == "streaming");
    let phase = if t.active_count == 0 {
        None
    } else if streaming {
        Some("streaming".to_string())
    } else {
        Some("prefill".to_string())
    };
    let live_ttft = t.active_streams.iter().filter_map(|s| s.ttft_ms).reduce(f64::min);
    let live_kv = t
        .active_streams
        .iter()
        .filter_map(|s| match (s.prompt_tokens, s.cached_tokens) {
            (Some(p), Some(c)) if p > 0 => Some(c as f64 / p as f64 * 100.0),
            _ => None,
        })
        .reduce(f64::max);

    let single = if t.active_streams.len() == 1 {
        let s = &t.active_streams[0];
        Some(format!("{} @ {}", s.model, s.node))
    } else {
        None
    };
    let cv = &v.cluster_vitals;
    let subtitle = match single {
        Some(s) => s,
        None => {
            let (online, total) = cockpit_machines_count(&app.vitals_misses, v.nodes.len(), cv);
            format!("{online}/{total} nodes online")
        }
    };

    let history = if t.cluster_tps_history_5m.is_empty() {
        t.cluster_tps_history.clone()
    } else {
        t.cluster_tps_history_5m.clone()
    };

    Spotlight {
        title: "CLUSTER".to_string(),
        subtitle,
        live_tps: t.cluster_live_tps,
        phase,
        active_streams: t.active_count as u64,
        avg_tps: app.cluster_rates.average(),
        peak_tps: app.cluster_rates.peak,
        peak_node: None,
        ttft_ms: live_ttft.or((ttft_w > 0).then(|| weighted_ttft / ttft_w as f64)),
        kv_pct: live_kv.or((kv_w > 0).then(|| weighted_kv / kv_w as f64)),
        prefill_tps: t.cluster_avg_prefill_tps,
        mem_used_gb: (cv.mem_total_gb > 0.0).then_some(cv.mem_used_gb),
        mem_total_gb: (cv.mem_total_gb > 0.0).then_some(cv.mem_total_gb),
        gpu_pct: cv.avg_gpu_pct,
        history,
        history_title: "DECODE TOK/S · LAST 5 MIN".to_string(),
        range_min: t.cluster_5m_min_tps,
        range_max: t.cluster_5m_max_tps,
        tokens: t.total_tokens_served,
        requests,
        model_name: None,
    }
}

fn model_spotlight(app: &CuttleApp, m: &ModelRow) -> Spotlight {
    let mt = &m.telemetry;
    let node = app.view.nodes.iter().find(|n| n.host == m.host);
    let streams: Vec<_> = app
        .view
        .telemetry
        .active_streams
        .iter()
        .filter(|s| s.model == m.name)
        .collect();
    let live_ttft = streams.iter().filter_map(|s| s.ttft_ms).reduce(f64::min);
    let hist_min = mt.tps_history.iter().copied().filter(|v| *v > 0).min();
    let hist_max = mt.tps_history.iter().copied().max().filter(|v| *v > 0);
    let state = if m.is_loaded { "loaded" } else { m.backend_state.as_str() };
    Spotlight {
        title: m.name.to_uppercase(),
        subtitle: format!("{}/{} · {state}", m.host, m.backend),
        live_tps: mt.live_tps.unwrap_or(0.0),
        phase: mt.phase.clone(),
        active_streams: mt.active_streams,
        avg_tps: mt.avg_tps,
        peak_tps: mt.max_tps,
        peak_node: mt.max_tps_node.clone(),
        ttft_ms: live_ttft.or(mt.ttft_p50_ms),
        kv_pct: mt.cache_hit_pct,
        prefill_tps: None,
        mem_used_gb: node
            .and_then(|n| n.gpu_mem_used_gb.or(n.mem_used_gb))
            .or(m.memory_gb),
        mem_total_gb: node.and_then(|n| n.gpu_mem_total_gb.or(n.mem_total_gb)),
        gpu_pct: node.and_then(|n| n.gpu_util_pct),
        history: mt.tps_history.clone(),
        history_title: history_title(mt.tps_history.len()),
        range_min: hist_min.map(|v| v as f64),
        range_max: hist_max.map(|v| v as f64),
        tokens: mt.completion_tokens,
        requests: mt.requests,
        model_name: Some(m.name.clone()),
    }
}

/// Model to bench when `b` is pressed in the cockpit.
pub fn bench_target(app: &CuttleApp) -> Option<String> {
    if let Some(name) = spotlight(app).model_name {
        return Some(name);
    }
    let models = spotlight_models(app);
    models
        .iter()
        .find(|m| m.is_loaded)
        .or_else(|| models.first())
        .map(|m| m.name.clone())
}

pub fn history_title(runs: usize) -> String {
    match runs {
        0 => "TOK/S · NO RUNS YET".to_string(),
        1 => "TOK/S · LAST RUN".to_string(),
        n => format!("TOK/S · LAST {n} RUNS"),
    }
}

/// Smallest "nice" dial ceiling that leaves ~15% headroom.
pub fn dial_ceiling(live: f64, peak: f64) -> f64 {
    let need = live.max(peak) * 1.15;
    for c in [100.0, 150.0, 200.0, 300.0, 500.0, 750.0, 1000.0, 2000.0] {
        if c >= need {
            return c;
        }
    }
    (need / 1000.0).ceil() * 1000.0
}

fn c(tok: Token, d: ColorDepth) -> Color {
    color_or_reset(tok, d)
}

fn fmt_num(v: f64) -> String {
    if v >= 10_000.0 {
        format!("{:.1}K", v / 1000.0)
    } else if v >= 1000.0 {
        format!("{:.2}K", v / 1000.0)
    } else if v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

fn fmt_tokens(v: u64) -> String {
    match v {
        0..=999 => v.to_string(),
        1_000..=999_999 => format!("{:.1}K", v as f64 / 1e3),
        _ => format!("{:.2}M", v as f64 / 1e6),
    }
}

fn bar(ratio: f64, width: usize) -> String {
    let r = ratio.clamp(0.0, 1.0);
    let filled = (r * width as f64).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(width.saturating_sub(filled)))
}

// ---------------------------------------------------------------------------
// Top-level layout
// ---------------------------------------------------------------------------

pub fn render_cockpit(app: &CuttleApp, frame: &mut Frame, area: Rect) {
    let sp = spotlight(app);
    if area.width >= WIDE_MIN_WIDTH && area.height >= 24 {
        render_wide(app, &sp, frame, area);
    } else {
        render_narrow(app, &sp, frame, area);
    }
}

fn render_wide(app: &CuttleApp, sp: &Spotlight, frame: &mut Frame, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(10), Constraint::Length(1)])
        .split(area);
    render_header(app, sp, frame, rows[0]);
    render_footer(app, frame, rows[2], true);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(rows[1]);

    let left = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(62), Constraint::Min(6)])
        .split(cols[0]);
    render_speedometer(app, sp, frame, left[0]);
    render_waveform(app, sp, frame, left[1]);

    // Three cards across only when the right column is wide enough for the
    // peak copy; otherwise 2x3 cards get the breathing room 120-col terminals lack.
    let per_row = if cols[1].width >= 78 { 3 } else { 2 };
    let kpi_h = if per_row == 3 { 8 } else { 12 };
    let node_h = (app.view.nodes.len().max(1) as u16 * 4 + 2).min(cols[1].height / 2);
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(kpi_h),
            Constraint::Length(node_h),
            Constraint::Min(3),
        ])
        .split(cols[1]);
    render_kpis(app, sp, frame, right[0], per_row, true);
    render_nodes_full(app, frame, right[1]);
    render_feed(app, sp, frame, right[2]);
}

fn render_narrow(app: &CuttleApp, sp: &Spotlight, frame: &mut Frame, area: Rect) {
    let h = area.height;
    let gauge_h = if h >= 34 {
        14
    } else if h >= 26 {
        11
    } else {
        8
    };
    let kpi_h = if h >= 20 { 8 } else { 0 };
    let wave_h = if h >= 33 {
        7
    } else if h >= 28 {
        5
    } else {
        0
    };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(gauge_h),
            Constraint::Length(kpi_h),
            Constraint::Length(wave_h),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);
    render_header(app, sp, frame, rows[0]);
    render_speedometer(app, sp, frame, rows[1]);
    if kpi_h > 0 {
        render_kpis(app, sp, frame, rows[2], 2, false);
    }
    if wave_h > 0 {
        render_waveform(app, sp, frame, rows[3]);
    }
    // Fill leftover split-pane rows: node vitals stay on top, recent completions
    // use the space a taller shell pane leaves below them.
    let node_lines = app.view.nodes.len().max(1) as u16
        + app.view.telemetry.active_streams.len() as u16
        + u16::from(bench_line(app, sp).is_some());
    if rows[4].height >= node_lines + 4 {
        let tail = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(node_lines), Constraint::Min(4)])
            .split(rows[4]);
        render_nodes_compact(app, sp, frame, tail[0]);
        render_recent_compact(app, frame, tail[1]);
    } else {
        render_nodes_compact(app, sp, frame, rows[4]);
    }
    render_footer(app, frame, rows[5], false);
}

// ---------------------------------------------------------------------------
// Header / footer
// ---------------------------------------------------------------------------

fn render_header(app: &CuttleApp, sp: &Spotlight, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let pulse_on = app.reduced_motion || app.pulse_phase.sin() > -0.3;
    let (pill, tok) = match sp.phase.as_deref() {
        Some("streaming") => (" ● STREAMING ", Token::Chroma),
        Some("prefill") => (" ◐ PREFILL ", Token::Gold),
        _ if app.view.summary.down > 0 => (" ● DEGRADED · cuttle doctor ", Token::Gold),
        _ => (" ● READY ", Token::Biolume),
    };
    let pill_style = if sp.phase.is_some() && pulse_on {
        Style::default().fg(c(Token::Ink, d)).bg(c(tok, d)).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(c(tok, d)).add_modifier(Modifier::BOLD)
    };
    let mut left = vec![
        Span::styled(
            " cuttle",
            Style::default().fg(c(Token::Biolume, d)).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" metrics ", Style::default().fg(c(Token::Muted, d))),
        Span::styled(pill, pill_style),
        Span::raw(" "),
        Span::styled(
            sp.title.clone(),
            Style::default().fg(c(Token::Text, d)).add_modifier(Modifier::BOLD),
        ),
    ];
    if area.width >= 70 {
        left.push(Span::styled(
            format!(" · {}", sp.subtitle),
            Style::default().fg(c(Token::Muted, d)),
        ));
    }
    let total = target_count(app);
    let right = format!(
        "target {}/{} · decisioning {} ",
        app.metrics_target_idx.min(total - 1) + 1,
        total,
        app.view.summary.decisioning.split(' ').next().unwrap_or("-")
    );
    let left_w: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(left_w + right.chars().count());
    if area.width >= 90 && pad > 0 {
        left.push(Span::raw(" ".repeat(pad)));
        left.push(Span::styled(right, Style::default().fg(c(Token::Muted, d))));
    }
    frame.render_widget(
        Paragraph::new(Line::from(left)).style(Style::default().bg(c(Token::Abyss, d))),
        area,
    );
}

fn render_footer(app: &CuttleApp, frame: &mut Frame, area: Rect, wide: bool) {
    let d = app.depth;
    let text = if wide {
        " m/Esc dashboard · ↑↓ or [ ] spotlight · b bench · t route · p probe · s sweep · : palette · ? help · q quit"
    } else if area.width < 56 {
        " m/Esc back · b bench · q quit"
    } else {
        " m/Esc back · ↑↓ spotlight · b bench · q quit"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text,
            Style::default().fg(c(Token::Muted, d)),
        )))
        .style(Style::default().bg(c(Token::Abyss, d))),
        area,
    );
}

fn panel(app: &CuttleApp, title: &str) -> Block<'static> {
    let d = app.depth;
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(c(Token::BorderDim, d)))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(c(Token::Muted, d)).add_modifier(Modifier::BOLD),
        ))
}

// ---------------------------------------------------------------------------
// Speedometer
// ---------------------------------------------------------------------------

fn arc_point(frac: f64, r: f64) -> (f64, f64) {
    let deg = ARC_START_DEG - ARC_SWEEP_DEG * frac.clamp(0.0, 1.0);
    let rad = deg.to_radians();
    (r * rad.cos(), r * rad.sin())
}

#[derive(Default)]
pub(crate) struct GaugeMotion {
    previous: Option<(usize, f64)>,
    phase: f64,
    flash: f64,
}

impl GaugeMotion {
    pub(crate) fn advance(&mut self, target: usize, peak: Option<f64>, dt: f64) {
        let peak = peak.unwrap_or_default();
        self.phase = (self.phase + dt * 1.15) % std::f64::consts::TAU;
        self.flash = match self.previous {
            Some((idx, old)) if idx == target && peak > old => 1.0,
            Some((idx, old)) if idx == target && peak == old => (self.flash - dt * 1.8).max(0.0),
            _ => 0.0,
        };
        self.previous = Some((target, peak));
    }

    fn sweep(&self, fraction: f64, depth: ColorDepth, motion: bool) -> Color {
        // The scale leaves headroom above the peak. Reach red before that margin.
        if depth != ColorDepth::TrueColor {
            return match depth {
                ColorDepth::Mono => Color::Reset,
                _ => Color::Indexed(match fraction {
                    x if x < 0.14 => 36,
                    x if x < 0.31 => 44,
                    x if x < 0.46 => 220,
                    x if x < 0.58 => 208,
                    x if x < 0.70 => 202,
                    _ => 196,
                }),
            };
        }
        let stops = [
            (0.00, [9., 135., 128.]),
            (0.22, [30., 204., 220.]),
            (0.40, [255., 207., 53.]),
            (0.54, [255., 123., 25.]),
            (0.68, [247., 54., 17.]),
            (0.82, [255., 12., 25.]),
            (1.00, [255., 12., 25.]),
        ];
        let i = stops.partition_point(|(at, _)| *at < fraction).clamp(1, stops.len() - 1);
        let (low, start) = stops[i - 1];
        let (high, end) = stops[i];
        let t = (fraction - low) / (high - low);
        let glow = if motion {
            let crest = (self.phase - fraction * 5.).cos().max(0.);
            (0.18 * crest.powi(14) + 0.26 * self.flash.powi(2)) * (1. - 0.72 * fraction)
        } else {
            0.
        };
        let channel = |i: usize| {
            let base = start[i] + (end[i] - start[i]) * t;
            (base + (255. - base) * glow).round() as u8
        };
        Color::Rgb(channel(0), channel(1), channel(2))
    }
}

fn render_speedometer(app: &CuttleApp, sp: &Spotlight, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let block = panel(app, "THROUGHPUT");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 8 || inner.height < 3 {
        return;
    }

    let shown = app.metrics_display_tps.max(0.0);
    let peak = sp.peak_tps.unwrap_or(0.0);
    let ceiling = dial_ceiling(sp.live_tps.max(shown), peak);
    let ratio = (shown / ceiling).clamp(0.0, 1.0);

    // World coords: y spans [-Y_LO, Y_HI]; x span chosen so a Braille dot is square.
    const Y_LO: f64 = 62.0;
    const Y_HI: f64 = 100.0;
    let y_span = Y_LO + Y_HI;
    let x_span = y_span * (inner.width as f64 * 2.0) / (inner.height as f64 * 4.0);
    let half_x = x_span / 2.0;
    let r = (half_x - 6.0).clamp(10.0, 90.0);
    let label_space = inner.height >= 10 && inner.width >= 30;

    // Size strokes in terminal dots so they stay fine on tall consoles.
    let dot = (y_span / (4. * f64::from(inner.height) - 1.)).min(r * 0.1);
    let motion = !app.reduced_motion;
    let track = if motion && ratio == 0. && d == ColorDepth::TrueColor {
        let breath = (6. * app.gauge.phase.sin()) as i8;
        Color::Rgb((51 + breath) as u8, (65 + breath) as u8, (85 + breath) as u8)
    } else {
        c(Token::BorderDim, d)
    };
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([-half_x, half_x])
        .y_bounds([-Y_LO, Y_HI])
        .background_color(c(Token::Ink, d))
        .paint(move |ctx| {
            const STEPS: usize = 160;
            let seg = |f0: f64, f1: f64, rr: f64, color: Color| {
                let (x1, y1) = arc_point(f0, rr);
                let (x2, y2) = arc_point(f1, rr);
                CLine { x1, y1, x2, y2, color }
            };
            for i in 0..STEPS {
                let f0 = i as f64 / STEPS as f64;
                let f1 = (i + 1) as f64 / STEPS as f64;
                if f1 > ratio {
                    for offset in [0., 0.85] {
                        ctx.draw(&seg(f0.max(ratio), f1, r - offset * dot, track));
                    }
                }
                if f0 < ratio {
                    let color = app.gauge.sweep(f0, d, motion);
                    for offset in [0., 0.8, 1.6, 2.4] {
                        ctx.draw(&seg(f0, f1.min(ratio), r - offset * dot, color));
                    }
                }
            }
            // Major ticks just inside the track.
            for i in 0..=4 {
                let f = i as f64 / 4.0;
                let (x1, y1) = arc_point(f, r - 5.0);
                let (x2, y2) = arc_point(f, r - 8.0);
                ctx.draw(&CLine { x1, y1, x2, y2, color: c(Token::Muted, d) });
            }
            // Peak-hold marker
            if peak > 0.0 {
                let pf = (peak / ceiling).clamp(0.0, 1.0);
                let (x1, y1) = arc_point(pf, r + 4.0);
                let (x2, y2) = arc_point(pf, r - 6.0);
                ctx.draw(&CLine { x1, y1, x2, y2, color: c(Token::Gold, d) });
            }
            // Leave a clear hub for the digits and keep the needle behind the scale.
            if ratio > 0.0 {
                if label_space {
                    let (x1, y1) = arc_point(ratio, r * 0.46);
                    let (x2, y2) = arc_point(ratio, r - 3. * dot);
                    ctx.draw(&CLine { x1, y1, x2, y2, color: app.gauge.sweep(ratio, d, false) });
                }
                let (x1, y1) = arc_point(ratio, r + dot);
                let (x2, y2) = arc_point(ratio, r - 3. * dot);
                ctx.draw(&CLine { x1, y1, x2, y2, color: c(Token::Text, d) });
            }
            if label_space {
                for i in 0..=4 {
                    let f = i as f64 / 4.0;
                    let (x, y) = arc_point(f, r - 16.0);
                    let txt = format!("{:.0}", ceiling * f);
                    let off = txt.chars().count() as f64 * x_span / (inner.width as f64) / 2.0;
                    ctx.print(
                        x - off,
                        y,
                        Span::styled(txt, Style::default().fg(c(Token::Muted, d))),
                    );
                }
            }
        });
    frame.render_widget(canvas, inner);

    // Overlay the readout centered on the dial hub.
    let hub_row = inner.y + ((Y_HI / y_span) * inner.height as f64).round() as u16;
    let big_ok = inner.height >= 12 && inner.width >= 34;
    let value_txt = if shown < 0.05 && sp.avg_tps.is_none() {
        "-".to_string()
    } else {
        format!("{shown:.1}")
    };

    let mut lines: Vec<Line> = Vec::new();
    let val_style = Style::default()
        .fg(c(if sp.phase.is_some() { Token::Text } else { Token::Muted }, d))
        .add_modifier(Modifier::BOLD);
    if big_ok {
        for row in big_digits(&value_txt) {
            lines.push(Line::from(Span::styled(row, val_style)));
        }
    } else {
        lines.push(Line::from(Span::styled(value_txt.clone(), val_style)));
    }
    let (phase_txt, phase_tok) = match sp.phase.as_deref() {
        Some("streaming") => ("decode", Token::Chroma),
        Some("prefill") => ("prefill", Token::Gold),
        _ => ("idle", Token::Muted),
    };
    lines.push(Line::from(vec![
        Span::styled("tok/s · ", Style::default().fg(c(Token::Muted, d))),
        Span::styled(phase_txt, Style::default().fg(c(phase_tok, d))),
    ]));
    if inner.height >= 9 {
        let stat = match (sp.avg_tps, sp.peak_tps) {
            (Some(a), Some(p)) => format!("avg {} · peak {}", fmt_num(a), fmt_num(p)),
            (Some(a), None) => format!("avg {}", fmt_num(a)),
            (None, Some(p)) => format!("peak {}", fmt_num(p)),
            _ => "press b to bench".to_string(),
        };
        lines.push(Line::from(Span::styled(stat, Style::default().fg(c(Token::Muted, d)))));
    }

    let n = lines.len() as u16;
    let digits_h: u16 = if big_ok { 3 } else { 1 };
    let top = hub_row
        .saturating_sub(digits_h.div_ceil(2) + 1)
        .max(inner.y)
        .min((inner.y + inner.height).saturating_sub(n));
    let h = n.min(inner.y + inner.height - top);
    let w = inner.width.saturating_sub(2).min(40);
    let overlay = Rect::new(inner.x + (inner.width - w) / 2, top, w, h);
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), overlay);
}

/// 3x5 pixel font rendered with half blocks into 3 text rows.
fn glyph(ch: char) -> [&'static str; 5] {
    match ch {
        '0' => ["###", "#.#", "#.#", "#.#", "###"],
        '1' => [".#.", "##.", ".#.", ".#.", "###"],
        '2' => ["###", "..#", "###", "#..", "###"],
        '3' => ["###", "..#", ".##", "..#", "###"],
        '4' => ["#.#", "#.#", "###", "..#", "..#"],
        '5' => ["###", "#..", "###", "..#", "###"],
        '6' => ["###", "#..", "###", "#.#", "###"],
        '7' => ["###", "..#", ".#.", ".#.", ".#."],
        '8' => ["###", "#.#", "###", "#.#", "###"],
        '9' => ["###", "#.#", "###", "..#", "###"],
        '.' => [".", ".", ".", ".", "#"],
        '-' => ["...", "...", "###", "...", "..."],
        _ => ["...", "...", "...", "...", "..."],
    }
}

pub fn big_digits(text: &str) -> [String; 3] {
    let mut out = [String::new(), String::new(), String::new()];
    for (gi, ch) in text.chars().enumerate() {
        let g = glyph(ch);
        if gi > 0 {
            for row in out.iter_mut() {
                row.push(' ');
            }
        }
        let w = g[0].len();
        for (ri, row) in out.iter_mut().enumerate() {
            let top = ri * 2;
            for x in 0..w {
                let a = g[top].as_bytes()[x] == b'#';
                let b = top + 1 < 5 && g[top + 1].as_bytes()[x] == b'#';
                row.push(match (a, b) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// KPI cards
// ---------------------------------------------------------------------------

struct Kpi {
    label: &'static str,
    value: String,
    detail: String,
    tok: Token,
}

fn kpis(app: &CuttleApp, sp: &Spotlight) -> Vec<Kpi> {
    let cv = &app.view.cluster_vitals;
    let mem = match (sp.mem_used_gb, sp.mem_total_gb) {
        (Some(u), Some(t)) if t > 0.0 => (
            format!("{u:.1}/{t:.0}G"),
            format!("{} {:.0}%", bar(u / t, 6), u / t * 100.0),
        ),
        (Some(u), _) => (format!("{u:.1} GB"), "-".to_string()),
        _ => ("-".to_string(), "-".to_string()),
    };
    let power = cv
        .total_gpu_power_w
        .map(|w| format!("{w:.0} W"))
        .unwrap_or_else(|| "-".to_string());
    vec![
        Kpi {
            label: "STREAMS · KV",
            value: format!("{} live", sp.active_streams),
            detail: sp
                .kv_pct
                .map(|k| format!("KV hit {k:.0}%"))
                .unwrap_or_else(|| "KV hit -".to_string()),
            tok: if sp.active_streams > 0 { Token::Chroma } else { Token::Text },
        },
        Kpi {
            label: "TTFT · PREFILL",
            value: sp
                .ttft_ms
                .map(|t| format!("{t:.0} ms"))
                .unwrap_or_else(|| "-".to_string()),
            detail: sp
                .prefill_tps
                .map(|p| format!("prefill {} t/s", fmt_num(p)))
                .unwrap_or_else(|| "prefill -".to_string()),
            tok: Token::Gold,
        },
        Kpi {
            label: "MEMORY",
            value: mem.0,
            detail: match sp.gpu_pct {
                Some(g) => format!("{} · GPU {g:.0}%", mem.1),
                None => mem.1,
            },
            tok: Token::Biolume,
        },
        Kpi {
            label: "AVG · PEAK",
            value: match (sp.avg_tps, sp.peak_tps) {
                (Some(a), Some(p)) => format!("{} / {}", fmt_num(a), fmt_num(p)),
                (Some(a), None) => fmt_num(a),
                (None, Some(p)) => format!("- / {}", fmt_num(p)),
                _ => "-".to_string(),
            },
            detail: if sp.model_name.is_none() {
                "5m active / session".to_string()
            } else {
                sp.peak_node.clone().map(|n| format!("peak {n}")).unwrap_or_else(|| "tok/s".to_string())
            },
            tok: Token::Violet,
        },
        Kpi {
            label: "RANGE",
            value: match (sp.range_min, sp.range_max) {
                (Some(lo), Some(hi)) => format!("{}–{}", fmt_num(lo), fmt_num(hi)),
                _ => "-".to_string(),
            },
            detail: format!("{} tok served", fmt_tokens(sp.tokens)),
            tok: Token::Text,
        },
        Kpi {
            label: "NODES · POWER",
            value: {
                let (online, total) =
                    cockpit_machines_count(&app.vitals_misses, app.view.nodes.len(), cv);
                format!("{online}/{total} up")
            },
            detail: format!("GPU {power} · {} req", sp.requests),
            tok: Token::Chroma,
        },
    ]
}

fn render_kpis(
    app: &CuttleApp,
    sp: &Spotlight,
    frame: &mut Frame,
    area: Rect,
    per_row: usize,
    all: bool,
) {
    let d = app.depth;
    let all_kpis = kpis(app, sp);
    let cards: Vec<&Kpi> = if all {
        all_kpis.iter().collect()
    } else {
        // Split-pane: the four that matter most.
        vec![&all_kpis[0], &all_kpis[1], &all_kpis[2], &all_kpis[3]]
    };
    let rows_n = cards.len().div_ceil(per_row);
    let row_rects = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Ratio(1, rows_n as u32); rows_n])
        .split(area);
    for (ri, row_rect) in row_rects.iter().enumerate() {
        let col_rects = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(vec![Constraint::Ratio(1, per_row as u32); per_row])
            .split(*row_rect);
        for ci in 0..per_row {
            let Some(k) = cards.get(ri * per_row + ci) else { continue };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(c(Token::BorderDim, d)))
                .style(Style::default().bg(c(Token::Abyss, d)))
                .title(Span::styled(
                    format!(" {} ", k.label),
                    Style::default().fg(c(Token::Muted, d)),
                ));
            let text = vec![
                Line::from(Span::styled(
                    format!(" {}", k.value),
                    Style::default().fg(c(k.tok, d)).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!(" {}", k.detail),
                    Style::default().fg(c(Token::Muted, d)),
                )),
            ];
            frame.render_widget(Paragraph::new(text).block(block), col_rects[ci]);
        }
    }
}

// ---------------------------------------------------------------------------
// Waveform
// ---------------------------------------------------------------------------

fn render_waveform(app: &CuttleApp, sp: &Spotlight, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let data: Vec<f64> = sp.history.iter().map(|v| *v as f64).collect();
    let max_v = data.iter().copied().fold(0.0_f64, f64::max);
    let y_max = (max_v * 1.15).max(10.0);
    let title = if max_v > 0.0 {
        format!("{} · max {}", sp.history_title, fmt_num(max_v))
    } else {
        sp.history_title.clone()
    };
    let block = panel(app, &title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height < 2 || inner.width < 8 {
        return;
    }
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    if data.iter().all(|v| *v <= 0.0) {
        let msg = Paragraph::new(Line::from(Span::styled(
            "no traffic yet · press b to bench the spotlight",
            Style::default().fg(c(Token::Muted, d)),
        )))
        .alignment(Alignment::Center);
        let mid = Rect::new(parts[0].x, parts[0].y + parts[0].height / 2, parts[0].width, 1);
        frame.render_widget(msg, mid);
    } else {
        let single = data.len() == 1;
        let n = if single {
            1.0
        } else {
            (data.len() - 1).max(1) as f64
        };
        let bounds = if single {
            [0.0, 1.0]
        } else {
            [-0.5, n + 0.5]
        };
        let x_of = |i: usize| if single { 0.5 } else { i as f64 };
        let nonzero: Vec<f64> = data.iter().copied().filter(|v| *v > 0.0).collect();
        let avg = if nonzero.is_empty() {
            0.0
        } else {
            nonzero.iter().sum::<f64>() / nonzero.len() as f64
        };
        let dots: Vec<(f64, f64)> = data
            .iter()
            .enumerate()
            .filter(|(_, v)| **v > 0.0)
            .map(|(i, v)| (x_of(i), *v))
            .collect();
        let avg_pts: Vec<(f64, f64)> = (0..=20)
            .map(|i| {
                let x = bounds[0] + (bounds[1] - bounds[0]) * i as f64 / 20.0;
                (x, avg)
            })
            .collect();
        let canvas = Canvas::default()
            .marker(Marker::Braille)
            .x_bounds(bounds)
            .y_bounds([0.0, y_max])
            .background_color(c(Token::Ink, d))
            .paint(move |ctx| {
                for (i, v) in data.iter().enumerate() {
                    if *v > 0.0 {
                        let x = x_of(i);
                        ctx.draw(&CLine {
                            x1: x,
                            y1: 0.0,
                            x2: x,
                            y2: *v,
                            color: c(Token::BorderFocus, d),
                        });
                    }
                }
                for (i, pair) in data.windows(2).enumerate() {
                    ctx.draw(&CLine {
                        x1: x_of(i),
                        y1: pair[0],
                        x2: x_of(i + 1),
                        y2: pair[1],
                        color: c(Token::Chroma, d),
                    });
                }
                if !dots.is_empty() {
                    ctx.draw(&Points {
                        coords: &dots,
                        color: c(Token::Text, d),
                    });
                }
                if avg > 0.0 {
                    ctx.draw(&Points {
                        coords: &avg_pts,
                        color: c(Token::Gold, d),
                    });
                }
            });
        frame.render_widget(canvas, parts[0]);
    }

    let axis = if sp.model_name.is_some() {
        ("oldest", "", "latest")
    } else {
        ("-5m", "-2.5m", "now")
    };
    let w = parts[1].width as usize;
    let mid_pad = (w / 2).saturating_sub(axis.0.len() + axis.1.len() / 2);
    let right_pad = w.saturating_sub(axis.0.len() + mid_pad + axis.1.len() + axis.2.len());
    let axis_line = format!(
        "{}{}{}{}{}",
        axis.0,
        " ".repeat(mid_pad),
        axis.1,
        " ".repeat(right_pad),
        axis.2
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            axis_line,
            Style::default().fg(c(Token::Muted, d)),
        ))),
        parts[1],
    );
}

// ---------------------------------------------------------------------------
// Node vitals + live feed
// ---------------------------------------------------------------------------

fn node_dot(n: &NodeVitals) -> (&'static str, Token) {
    if n.online {
        ("●", Token::Chroma)
    } else {
        ("✕", Token::Magma)
    }
}

fn pct_tok(p: f64) -> Token {
    if p >= 85.0 {
        Token::Magma
    } else if p >= 60.0 {
        Token::Gold
    } else {
        Token::Chroma
    }
}

fn render_nodes_full(app: &CuttleApp, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let block = panel(app, "NODES");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let bar_w = (inner.width as usize).saturating_sub(34).clamp(6, 24);
    let mut lines: Vec<Line> = Vec::new();
    if app.view.nodes.is_empty() {
        lines.push(Line::from(Span::styled(
            " waiting for node vitals…",
            Style::default().fg(c(Token::Muted, d)),
        )));
    }
    for n in &app.view.nodes {
        let (dot, tok) = node_dot(n);
        let loaded: Vec<String> = app
            .view
            .backends
            .iter()
            .filter(|b| b.host == n.host)
            .flat_map(|b| b.loaded_models.clone())
            .collect();
        lines.push(Line::from(vec![
            Span::styled(format!(" {dot} "), Style::default().fg(c(tok, d))),
            Span::styled(
                format!("{:<10}", n.host),
                Style::default().fg(c(Token::Text, d)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    " {} · {}",
                    n.chip.clone().or_else(|| n.gpu_name.clone()).unwrap_or_default(),
                    if loaded.is_empty() { "no models loaded".to_string() } else { loaded.join(", ") }
                ),
                Style::default().fg(c(Token::Muted, d)),
            ),
        ]));
        let gpu = n.gpu_util_pct.unwrap_or(0.0);
        let vram = match (n.gpu_mem_used_gb, n.gpu_mem_total_gb) {
            (Some(u), Some(t)) if t > 0.0 => format!(" {u:.1}/{t:.0}G"),
            _ => String::new(),
        };
        let extras = [
            n.gpu_temp_c.map(|t| format!("{t:.0}°C")),
            n.gpu_power_w.map(|w| format!("{w:.0}W")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        lines.push(Line::from(vec![
            Span::styled("   GPU ", Style::default().fg(c(Token::Muted, d))),
            Span::styled(bar(gpu / 100.0, bar_w), Style::default().fg(c(pct_tok(gpu), d))),
            Span::styled(
                format!(" {gpu:>3.0}%{vram}  {extras}"),
                Style::default().fg(c(Token::Text, d)),
            ),
        ]));
        let (ram_ratio, ram_txt) = match (n.mem_used_gb, n.mem_total_gb) {
            (Some(u), Some(t)) if t > 0.0 => (u / t, format!(" {u:.1}/{t:.0}G")),
            _ => (0.0, " -".to_string()),
        };
        let cpu = n
            .cpu_pct
            .map(|c| format!("  CPU {c:.0}%"))
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled("   RAM ", Style::default().fg(c(Token::Muted, d))),
            Span::styled(
                bar(ram_ratio, bar_w),
                Style::default().fg(c(pct_tok(ram_ratio * 100.0), d)),
            ),
            Span::styled(format!("{ram_txt}{cpu}"), Style::default().fg(c(Token::Text, d))),
        ]));
        lines.push(Line::from(""));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_nodes_compact(app: &CuttleApp, sp: &Spotlight, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let mut lines: Vec<Line> = Vec::new();
    for n in &app.view.nodes {
        let (dot, tok) = node_dot(n);
        let gpu = n.gpu_util_pct.map(|g| format!("GPU {g:.0}%")).unwrap_or_default();
        let mem = match (n.gpu_mem_used_gb.or(n.mem_used_gb), n.gpu_mem_total_gb.or(n.mem_total_gb)) {
            (Some(u), Some(t)) => format!(" {u:.0}/{t:.0}G"),
            _ => String::new(),
        };
        let extra = [
            n.gpu_temp_c.map(|t| format!("{t:.0}°C")),
            n.gpu_power_w.map(|w| format!("{w:.0}W")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        lines.push(Line::from(vec![
            Span::styled(format!(" {dot} "), Style::default().fg(c(tok, d))),
            Span::styled(
                format!("{:<9}", n.host),
                Style::default().fg(c(Token::Text, d)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {gpu}{mem} {extra}"),
                Style::default().fg(c(Token::Muted, d)),
            ),
        ]));
    }
    for s in &app.view.telemetry.active_streams {
        lines.push(Line::from(Span::styled(
            format!(
                " ▶ {} @ {} · {} · {} tok",
                s.model,
                s.node,
                s.live_tps.map(|t| format!("{t:.0} t/s")).unwrap_or_else(|| s.phase.clone()),
                s.completion_tokens
            ),
            Style::default().fg(c(Token::Chroma, d)),
        )));
    }
    if let Some(line) = bench_line(app, sp) {
        lines.push(line);
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn bench_line(app: &CuttleApp, sp: &Spotlight) -> Option<Line<'static>> {
    let d = app.depth;
    let name = sp.model_name.clone().or_else(|| bench_target(app))?;
    let b = app.last_bench.get(&name)?;
    let txt = if b.ok {
        format!(
            " ⚑ bench {name}: {} t/s · TTFT {} · {}",
            b.tps.map(fmt_num).unwrap_or_else(|| "-".into()),
            b.ttft_ms.map(|t| format!("{t:.0}ms")).unwrap_or_else(|| "-".into()),
            b.time_str
        )
    } else {
        format!(" ⚑ bench {name} failed: {}", b.error.clone().unwrap_or_default())
    };
    Some(Line::from(Span::styled(
        txt,
        Style::default().fg(c(if b.ok { Token::Violet } else { Token::Magma }, d)),
    )))
}

fn render_recent_compact(app: &CuttleApp, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let block = panel(app, "RECENT");
    if area.height < 3 || area.width < 12 {
        return;
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines: Vec<Line> = Vec::new();
    for r in app.view.telemetry.recent_requests.iter().take(inner.height as usize) {
        let ok = r.status < 400;
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", r.time_str),
                Style::default().fg(c(Token::Muted, d)),
            ),
            Span::styled(
                format!("{:<16}", r.model),
                Style::default().fg(c(Token::Text, d)),
            ),
            Span::styled(
                format!(
                    " {:>9} {:>5} tok{}",
                    r.tps.map(|v| format!("{v:.1} t/s")).unwrap_or_else(|| "-".into()),
                    r.completion_tokens,
                    if ok { String::new() } else { format!(" · HTTP {}", r.status) }
                ),
                Style::default().fg(c(if ok { Token::Muted } else { Token::Magma }, d)),
            ),
        ]));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            " idle · no requests yet",
            Style::default().fg(c(Token::Muted, d)),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_feed(app: &CuttleApp, sp: &Spotlight, frame: &mut Frame, area: Rect) {
    let d = app.depth;
    let block = panel(app, "LIVE STREAMS · RECENT");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines: Vec<Line> = Vec::new();
    let t = &app.view.telemetry;
    for s in &t.active_streams {
        lines.push(Line::from(vec![
            Span::styled(" ▶ ", Style::default().fg(c(Token::Chroma, d))),
            Span::styled(
                format!("{:<16}", s.model),
                Style::default().fg(c(Token::Text, d)).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    " {:<9} {:<9} {:>8} {:>6} tok",
                    s.node,
                    s.phase,
                    s.live_tps.map(|v| format!("{v:.1} t/s")).unwrap_or_else(|| "-".into()),
                    s.completion_tokens
                ),
                Style::default().fg(c(Token::Chroma, d)),
            ),
        ]));
    }
    if let Some(line) = bench_line(app, sp) {
        lines.push(line);
    }
    for r in t.recent_requests.iter().take(inner.height as usize) {
        let ok = r.status < 400;
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", r.time_str),
                Style::default().fg(c(Token::Muted, d)),
            ),
            Span::styled(
                format!("{:<16}", r.model),
                Style::default().fg(c(Token::Text, d)),
            ),
            Span::styled(
                format!(
                    " {:>9} · TTFT {:>6} · {:>5} tok{}",
                    r.tps.map(|v| format!("{v:.1} t/s")).unwrap_or_else(|| "-".into()),
                    r.ttft_ms.map(|v| format!("{v:.0}ms")).unwrap_or_else(|| "-".into()),
                    r.completion_tokens,
                    if ok { String::new() } else { format!(" · HTTP {}", r.status) }
                ),
                Style::default().fg(c(if ok { Token::Muted } else { Token::Magma }, d)),
            ),
        ]));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            " idle · no requests yet",
            Style::default().fg(c(Token::Muted, d)),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::cockpit_machines_count;
    use crate::tui::vitals::MissTracker;
    use crate::vitals::ClusterVitals;

    fn cv(nodes_total: usize, nodes_online: usize) -> ClusterVitals {
        ClusterVitals {
            nodes_total,
            nodes_online,
            mem_used_gb: 0.0,
            mem_total_gb: 0.0,
            gpu_mem_used_gb: 0.0,
            gpu_mem_total_gb: 0.0,
            ..Default::default()
        }
    }

    #[test]
    fn no_nodes_observed_falls_back_to_raw_vitals_counts() {
        // nodes_len == 0: nothing has been tracked yet, so the raw vitals
        // counts must be shown unchanged.
        let misses = MissTracker::with_threshold(3);
        let vitals = cv(4, 3);
        assert_eq!(cockpit_machines_count(&misses, 0, &vitals), (3, 4));
    }

    #[test]
    fn degraded_host_still_counts_online_until_threshold() {
        // Miss-threshold semantics (cf. vitals.rs machines_count tests):
        // 1-2 consecutive misses => Degraded => still online; the Nth miss
        // => Offline => excluded from the online count.
        let mut misses = MissTracker::with_threshold(3);
        let vitals = cv(3, 3);
        misses.record("a", false);
        assert_eq!(cockpit_machines_count(&misses, 3, &vitals), (3, 3));
        misses.record("a", false);
        assert_eq!(cockpit_machines_count(&misses, 3, &vitals), (3, 3));
        misses.record("a", false);
        assert_eq!(cockpit_machines_count(&misses, 3, &vitals), (2, 3));
    }

    #[test]
    fn healthy_host_resets_miss_count() {
        let mut misses = MissTracker::with_threshold(3);
        let vitals = cv(2, 2);
        misses.record("a", false);
        misses.record("a", false);
        misses.record("a", true);
        assert_eq!(cockpit_machines_count(&misses, 2, &vitals), (2, 2));
    }
}

#[cfg(test)]
mod cluster_rate_tests {
    use super::*;

    #[test]
    fn gauge_uses_active_cluster_samples_and_session_peak() {
        let mut app = CuttleApp::new("test", false);
        for rate in [530.0, 0.0, 240.0] {
            app.apply_telemetry_json(serde_json::json!({"cluster_live_tps":rate}));
        }
        let sp = cluster_spotlight(&app);
        assert_eq!(sp.avg_tps, Some(385.0));
        assert_eq!(sp.peak_tps, Some(530.0));
        assert_eq!(sp.peak_node, None);
        assert_eq!(cluster_spotlight(&CuttleApp::new("test", false)).peak_tps, None);
    }

    #[test]
    fn speedometer_reaches_hot_red_before_the_auto_scale_headroom() {
        let gauge = GaugeMotion::default();
        let color = |rate| gauge.sweep(rate / dial_ceiling(422., 422.), ColorDepth::TrueColor, false);
        assert!(matches!(color(110.), Color::Rgb(_, g, b) if g > 150 && b > 150));
        assert!(matches!(color(250.), Color::Rgb(255, 120..=190, 0..=60)));
        assert!(matches!(color(422.), Color::Rgb(255, 0..=30, 0..=40)));
        assert_eq!(gauge.sweep(0.84, ColorDepth::Ansi256, false), Color::Indexed(196));
    }

    #[test]
    fn speedometer_peak_glow_fades_and_does_not_follow_target_changes() {
        let mut gauge = GaugeMotion::default();
        gauge.advance(0, Some(120.), 0.1);
        assert_eq!(gauge.flash, 0.);
        gauge.advance(0, Some(130.), 0.1);
        assert_eq!(gauge.flash, 1.);
        gauge.advance(0, Some(130.), 0.6);
        assert_eq!(gauge.flash, 0.);
        gauge.advance(1, Some(280.), 0.1);
        assert_eq!(gauge.flash, 0.);
    }

    #[test]
    fn speedometer_breathes_only_with_motion_and_keeps_the_scale_fixed() {
        let mut app = CuttleApp::new("test", false);
        app.depth = ColorDepth::TrueColor;
        app.metrics_mode = true;
        let draw = |app: &CuttleApp| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 23)).unwrap();
            term.draw(|f| render_speedometer(app, &cluster_spotlight(app), f, f.area())).unwrap();
            term.backend().buffer().clone()
        };
        let first = draw(&app);
        app.tick(std::time::Duration::from_millis(900));
        let next = draw(&app);
        assert!(first != next);
        assert!(first.content().iter().zip(next.content()).all(|(a, b)| a.symbol() == b.symbol()));
        app.reduced_motion = true;
        let still = draw(&app);
        app.tick(std::time::Duration::from_secs(1));
        assert!(still == draw(&app));
    }
}

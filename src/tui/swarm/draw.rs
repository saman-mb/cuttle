mod neural;
mod voxel;
use super::*;
use crate::tui::app::sparkline_str;
use ratatui::{
    symbols::Marker,
    widgets::canvas::{Canvas, Points},
};
use Token::*;

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.into();
    }
    s.chars().take(n.saturating_sub(1)).chain(['…']).collect()
}
fn bar(val: u64, max: u64, n: usize) -> String {
    if max == 0 {
        return "—".into();
    }
    let k = (val.min(max) as f64 / max as f64 * n as f64).round() as usize;
    format!("{}{}", "━".repeat(k), "┄".repeat(n - k))
}
fn context(used: Option<u64>, limit: Option<u64>) -> String {
    match (used, limit) {
        (Some(u), Some(l)) if l > 0 => format!(
            "{} {:.0}%  {u} / {l}",
            bar(u, l, 10),
            u as f64 / l as f64 * 100.0
        ),
        _ => "—".into(),
    }
}
fn duration(ms: u64) -> String {
    format!("{:02}:{:02}", ms / 60000, ms / 1000 % 60)
}
fn runtime(s: &SwarmState, t: &Task) -> String {
    let start = t.started_ms.or_else(|| s.report(t)?.started_ms);
    start
        .map(|x| duration(t.ended_ms.unwrap_or(s.now).saturating_sub(x)))
        .unwrap_or("—".into())
}
fn row(a: Rect, y: u16) -> Rect {
    Rect::new(a.x, a.y + y, a.width, 1)
}
fn style(t: Token, d: ColorDepth) -> Style {
    Style::default().fg(color_or_reset(t, d))
}
fn text(t: Token, d: ColorDepth, s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), style(t, d))
}
fn strong(t: Token, d: ColorDepth, s: impl Into<String>) -> Span<'static> {
    text(t, d, s).patch_style(Style::default().add_modifier(Modifier::BOLD))
}
fn panel(f: &mut Frame, a: Rect, d: ColorDepth, line: Vec<Span<'static>>) {
    f.render_widget(
        Paragraph::new(Line::from(line)).style(style(Text, d).bg(color_or_reset(Abyss, d))),
        a,
    );
}
fn center(f: &mut Frame, a: Rect, line: Vec<Span<'static>>) {
    f.render_widget(
        Paragraph::new(Line::from(line)).alignment(Alignment::Center),
        a,
    );
}
#[derive(Clone, Copy)]
enum Signal {
    Dispatch,
    SteerRequested,
    SteerDelivered,
    Result,
    Failed,
}

impl Signal {
    fn incoming(self) -> bool {
        matches!(self, Self::Result | Self::Failed)
    }
    fn tint(self) -> Token {
        match self {
            Self::Dispatch => Gold,
            Self::SteerRequested | Self::SteerDelivered => Violet,
            Self::Result => Irid,
            Self::Failed => Magma,
        }
    }
    fn map_tint(self, map: Map) -> Token {
        match (map, self) {
            (Map::Bioluminescence, Self::Dispatch) => Biolume,
            (Map::Bioluminescence, Self::SteerRequested | Self::SteerDelivered) => Gold,
            _ => self.tint(),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Dispatch => "Task sent",
            Self::SteerRequested => "Steer requested",
            Self::SteerDelivered => "Steer delivered",
            Self::Result => "Result received",
            Self::Failed => "Worker failed",
        }
    }
    fn badge(self, dx: f64, dy: f64) -> String {
        let action = match self {
            Self::Dispatch => "sent",
            Self::SteerRequested => "request",
            Self::SteerDelivered => "steered",
            Self::Result => "result",
            Self::Failed => "failed",
        };
        let dir = if self.incoming() { -1. } else { 1. };
        let arrow = if dx.abs() >= dy.abs() {
            if dx * dir >= 0. {
                "→"
            } else {
                "←"
            }
        } else if dy * dir >= 0. {
            "↑"
        } else {
            "↓"
        };
        format!("{arrow} {action}")
    }
}

fn last_signal(s: &SwarmState, t: &Task) -> Option<(Signal, u64)> {
    match t.state.as_str() {
        "review" | "verified" => Some((Signal::Result, t.ended_ms?)),
        "failed" => Some((Signal::Failed, t.ended_ms?)),
        "running" => {
            let report = s.report(t);
            [
                (Signal::Dispatch, t.started_ms),
                (
                    Signal::SteerRequested,
                    report.and_then(|w| w.steer_requested_ms),
                ),
                (
                    Signal::SteerDelivered,
                    report.and_then(|w| w.steer_delivered_ms),
                ),
            ]
            .into_iter()
            .filter_map(|(event, at)| Some((event, at?)))
            .max_by_key(|&(_, at)| at)
        }
        _ => None,
    }
}

// One sweep per real event. Neither activity polls nor token streams are
// evidence of messages between a worker and the coordinator.
fn recent(s: &SwarmState, t: &Task) -> Option<(Signal, f64)> {
    if s.stale {
        return None;
    }
    let (signal, at) = last_signal(s, t)?;
    let age = s.now.checked_sub(at)? as f64 / 1000. + (s.phase - s.refresh_phase);
    (age < 5.).then_some((signal, age))
}

fn status(s: &SwarmState, t: &Task) -> String {
    if t.active() && s.stale {
        return "last seen".into();
    }
    if t.state == "queued"
        && !t.after.is_empty()
        && t.after.iter().any(|id| {
            !s.queue
                .tasks
                .iter()
                .any(|a| a.id == *id && a.state == "verified")
        })
    {
        return "waiting".into();
    }
    t.state.clone()
}
fn tint(s: &SwarmState, t: &Task) -> Token {
    if s.stale && t.active() {
        Gold
    } else {
        t.tint()
    }
}
fn activity(s: &SwarmState, t: &Task) -> String {
    if t.active() {
        if let Some(note) = s.report(t).and_then(|w| w.activity.as_deref()) {
            return clean(note);
        }
    }
    if matches!(t.state.as_str(), "blocked" | "failed" | "verified") {
        if let Some(e) = &t.evidence {
            return clean(e);
        }
    }
    if t.state == "queued" && !t.after.is_empty() {
        return format!("After {}", t.after.join(", "));
    }
    t.objective.as_deref().map(clean).unwrap_or_default()
}
pub(super) fn render(s: &SwarmState, v: &ViewState, d: ColorDepth, f: &mut Frame, a: Rect) {
    if a.width < 16 || a.height < 6 {
        return;
    }
    let q = &s.queue;
    let tel = &v.telemetry;
    let w = a.width as usize;
    let idle = q.tasks.is_empty();
    s.compact.set(a.width < 72 || a.height < 18 || (s.map != Map::Neural && !s.control && a.height < 26));
    let control = s.control || s.compact.get();
    let projected = s.map != Map::Neural && !control && d != ColorDepth::Mono;
    let running = q.tasks.iter().filter(|t| t.active()).count();
    let done = q.tasks.iter().filter(|t| t.state == "verified").count();
    let queued = q.tasks.iter().filter(|t| t.state == "queued").count();
    let (flag, col) = if s.frozen.is_some() {
        ("FROZEN", Gold)
    } else if idle {
        if tel.active_streams.is_empty() {
            ("STANDBY", Muted)
        } else {
            ("UNTRACKED", Gold)
        }
    } else if done == q.tasks.len() {
        ("COMPLETE", Chroma)
    } else if q.finished() {
        ("ENDED", Magma)
    } else if s.stale {
        ("LAST KNOWN", Gold)
    } else if q.paused {
        ("PAUSED", Gold)
    } else if q
        .tasks
        .iter()
        .any(|t| matches!(t.state.as_str(), "failed" | "blocked"))
    {
        ("ATTENTION", Magma)
    } else {
        ("LIVE", Irid)
    };
    let mut head = vec![
        strong(Gold, d, "  COLONY   "),
        strong(Text, d, if control {
            "CONTROL"
        } else if projected {
            match s.map {
                Map::Halftone => "HALFTONE",
                Map::Ascii => "ASCII",
                Map::Bioluminescence => "BIOLUMINESCENCE",
                _ => "VOXEL",
            }
        } else {
            "NEURAL"
        }),
        strong(col, d, format!("   ● {flag}   ")),
    ];
    if !idle {
        head.push(text(
            Text,
            d,
            format!(
                "{running}/{} slots   {queued} queued   {done}/{} verified  ",
                q.slots,
                q.tasks.len()
            ),
        ));
        head.push(text(Chroma, d, bar(done as u64, q.tasks.len() as u64, 12)));
        head.push(text(
            Muted,
            d,
            format!(
                "   {} {}",
                if s.pinned.is_some() { "pinned" } else { "run" },
                clip(&s.run, 12)
            ),
        ));
    } else {
        head.push(text(
            Text,
            d,
            format!(
                "{}/{} nodes online    {} loaded models",
                v.nodes.iter().filter(|n| n.online).count(),
                v.nodes.len(),
                v.models.iter().filter(|m| m.is_loaded).count()
            ),
        ));
    }
    panel(f, row(a, 0), d, head);
    let mut sub = vec![text(Muted, d, "  Brain  "), strong(Gold, d, s.brain())];
    if s.live.context_limit.is_some() {
        sub.push(text(
            Irid,
            d,
            format!(
                "    Context  {}",
                context(s.live.context_used, s.live.context_limit)
            ),
        ))
    }
    if !idle {
        sub.push(text(Muted, d, format!("    {}", q.pool)))
    }
    if idle && !tel.active_streams.is_empty() {
        sub.push(text(Gold, d, "    Cluster traffic has no linked swarm"));
    } else if idle {
        sub.push(text(Muted, d, "    Start a swarm to follow its workers"))
    }
    f.render_widget(Paragraph::new(Line::from(sub)), row(a, 1));
    let lanes = if a.height >= 24 && !projected {
        (tel.active_streams.len() as u16).min(a.height / 5)
    } else {
        0
    };
    let footer = if a.height >= 16 && (!s.focus || control) {
        5 + lanes
    } else {
        2
    };
    let mut body = Rect::new(a.x, a.y + 2, a.width, a.height - 2 - footer);
    let waves = projected && s.map == Map::Bioluminescence && footer >= 5 && a.height >= 32;
    if waves {
        body.height -= 3;
        voxel::waves::divider(
            f, Rect::new(body.x, body.bottom(), a.width, 3), d, s.phase,
            tel.cluster_live_tps, tel.active_streams.len(),
        );
    }
    if control {
        table(s, v, d, f, body)
    } else if projected {
        voxel::render(s, d, f, body)
    } else if idle {
        network(s, v, d, f, body)
    } else {
        workers(s, d, f, body)
    }
    let base = a.height - footer;
    if let Some((id, event, _)) = q
        .tasks
        .iter()
        .enumerate()
        .filter_map(|(id, t)| {
            let (event, age) = recent(s, t)?;
            Some((id, event, age))
        })
        .min_by(|a, b| a.2.total_cmp(&b.2))
    {
        let route = if event.incoming() {
            format!("W{:02} → Brain", id + 1)
        } else {
            format!("Brain → W{:02}", id + 1)
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                strong(event.map_tint(s.map), d, format!("  {route}   {}", event.label())),
                text(Muted, d, format!("   {}", q.tasks[id].label())),
            ])),
            row(a, a.height - 2),
        );
    }
    if footer >= 5 {
        let mut hosts = vec![text(Muted, d, "  NODES    ")];
        for n in &v.nodes {
            let pct = n
                .mem_used_gb
                .zip(n.mem_total_gb)
                .filter(|(_, m)| *m > 0.)
                .map(|(u, m)| 100. * u / m);
            let c = if !n.online {
                Magma
            } else if pct.is_some_and(|p| p > 85.) {
                Gold
            } else {
                Irid
            };
            hosts.push(strong(
                c,
                d,
                format!("{} {}  ", if n.online { "●" } else { "×" }, n.host),
            ));
            if n.online {
                if let Some(p) = pct {
                    hosts.push(text(
                        c,
                        d,
                        format!("{} {p:.0}% RAM   ", bar(p as u64, 100, 9)),
                    ));
                }
            } else {
                hosts.push(text(Magma, d, "offline   "));
            }
        }
        f.render_widget(Paragraph::new(Line::from(hosts)), row(a, base));
        let mut traffic = vec![
            text(Muted, d, "  CLUSTER  "),
            strong(
                if waves { Violet } else { Biolume },
                d,
                format!("{} stream{}   ", tel.active_streams.len(),
                    if tel.active_streams.len() == 1 { "" } else { "s" }),
            ),
            strong(Biolume, d, format!("{:.1} tok/s   ", tel.cluster_live_tps.abs())),
        ];
        if !waves {
            traffic.push(text(Irid, d, sparkline_str(&tel.cluster_tps_history, w / 4)));
        }
        for st in tel.active_streams.iter().filter(|_| lanes == 0) {
            traffic.push(text(
                if st.phase == "prefill" {
                    Violet
                } else {
                    Biolume
                },
                d,
                format!("   {} · {} · {}", st.node, st.model, st.phase),
            ));
        }
        f.render_widget(Paragraph::new(Line::from(traffic)), row(a, base + 1));
        for (idx, st) in tel.active_streams.iter().take(lanes as usize).enumerate() {
            let color = if st.phase == "prefill" { Violet } else { Irid };
            let rate = st
                .live_tps
                .map_or_else(|| "—".into(), |n| format!("{n:.1} tok/s"));
            let prompt = st
                .prompt_tokens
                .map_or_else(String::new, |n| format!("   {n} in"));
            let line = Line::from(vec![
                text(Muted, d, format!("  ↳  {:5} ", st.id)),
                strong(color, d, format!("{:11}", st.phase)),
                text(
                    Text,
                    d,
                    format!("{:16} {:26}  ", clip(&st.node, 16), clip(&st.model, 26)),
                ),
                text(color, d, format!("{rate:13}")),
                text(
                    Muted,
                    d,
                    format!(
                        "{}   {prompt}   {} out",
                        duration(st.elapsed_ms as u64),
                        st.completion_tokens
                    ),
                ),
            ]);
            f.render_widget(Paragraph::new(line), row(a, base + 2 + idx as u16));
        }
        let mut focus = vec![];
        if let Some(t) = q
            .tasks
            .get(s.selected)
            .filter(|t| control || (!q.finished() && t.state != "verified"))
        {
            focus.push(strong(
                tint(s, t),
                d,
                format!("  W{:02}      {}   ", s.selected + 1, t.label()),
            ));
            focus.push(text(tint(s, t), d, format!("{}  ", status(s, t))));
            focus.push(text(Text, d, activity(s, t)));
        } else if let Some(r) = tel.recent_requests.first() {
            focus.push(text(
                Muted,
                d,
                format!(
                    "  RECENT   {}   {} · {}   {} tokens   HTTP {}",
                    r.time_str, r.model, r.node, r.completion_tokens, r.status
                ),
            ));
        }
        f.render_widget(Paragraph::new(Line::from(focus)), row(a, base + 2 + lanes));
    }
    let mut keys = vec![];
    let mut add = |k: &str, name: &str| {
        keys.push(strong(Irid, d, format!("  {k} ")));
        keys.push(text(Text, d, name));
    };
    if w >= 72 && a.height >= 18 {
        let can_project = a.height >= 26 && d != ColorDepth::Mono;
        let next = if s.control && can_project {
            "Voxel"
        } else if s.map == Map::Voxel && !s.control {
            "Halftone"
        } else if control || projected {
            "Neural"
        } else {
            "Control"
        };
        add("Tab", next);
        if !control && can_project {
            add("D", match s.map {
                Map::Halftone => "ASCII",
                Map::Ascii => "Bioluminescence",
                _ => "Halftone",
            });
            if s.map == Map::Neural {
                add("V", "Voxel");
            }
        }
    }
    if !control {
        add("F", if s.focus { "Restore" } else { "Focus" });
    }
    if (!idle || !s.runs.is_empty()) && !control {
        add("H", "History");
    }
    if !s.visible().is_empty() {
        add("↑↓", "Select");
        add("Enter", "Inspect");
    }
    add(
        "Space",
        if s.frozen.is_some() {
            "Resume"
        } else {
            "Freeze"
        },
    );
    if !s.runs.is_empty() && (w >= 90 || s.pinned.is_some()) {
        add("[ ]", "Runs");
        if s.pinned.is_some() {
            add("A", "Auto")
        }
    }
    add("Esc", "Back");
    panel(f, row(a, a.height - 1), d, keys);
    if s.inspect && a.width >= 22 && a.height >= 8 {
        if let Some(t) = q.tasks.get(s.selected) {
            inspector(s, t, d, f, a);
        }
    }
}

fn window(s: &SwarmState, cap: usize) -> (Vec<usize>, usize, usize) {
    let mut indices = s.visible();
    let n = indices.len();
    let start = indices.iter().position(|&i| i == s.selected).unwrap_or(0) / cap * cap;
    indices = indices.into_iter().skip(start).take(cap).collect();
    (indices, start, n)
}
fn table(s: &SwarmState, v: &ViewState, d: ColorDepth, f: &mut Frame, a: Rect) {
    let cap = a.height.saturating_sub(1).max(1) as usize;
    let width = a.width as usize;
    if s.queue.tasks.is_empty() {
        panel(
            f,
            row(a, 0),
            d,
            vec![text(
                Muted,
                d,
                "  NODE                  STATE         MEMORY         GPU        MODELS",
            )],
        );
        for (i, n) in v.nodes.iter().take(cap).enumerate() {
            let models = v
                .backends
                .iter()
                .filter(|b| b.host == n.host)
                .flat_map(|b| b.loaded_models.clone())
                .collect::<Vec<_>>()
                .join(", ");
            let mem = n
                .mem_used_gb
                .zip(n.mem_total_gb)
                .map(|(u, t)| format!("{u:.1}/{t:.0} GB"))
                .unwrap_or("—".into());
            let gpu = n
                .gpu_util_pct
                .map(|p| format!("{p:.0}%"))
                .unwrap_or("—".into());
            f.render_widget(
                Paragraph::new(format!(
                    "  {:20}  {:12}  {mem:13}  {gpu:9}  {models}",
                    clip(&n.host, 20),
                    if n.online { "online" } else { "offline" }
                ))
                .style(style(if n.online { Irid } else { Magma }, d)),
                row(a, i as u16 + 1),
            );
        }
        return;
    }
    let col = (width / 3).clamp(6, 38);
    let (indices, start, n) = window(s, cap);
    let summary = if n > cap {
        format!("  {}–{}/{n}", start + 1, start + indices.len())
    } else {
        String::new()
    };
    panel(f,row(a,0),d,vec![text(Muted,d,format!("  JOB    {:col$}  STATE       TIME    ATTEMPT   MODEL / POOL           ACTIVITY{summary}","ASSIGNMENT"))]);
    for (i, id) in indices.iter().copied().enumerate() {
        let t = &s.queue.tasks[id];
        let sel = id == s.selected;
        let model = s
            .report(t)
            .and_then(|r| r.model.as_deref())
            .map(|m| m.strip_prefix("gateway/pool/").unwrap_or(m))
            .unwrap_or("—");
        let line = Line::from(vec![
            strong(
                if sel { Gold } else { Muted },
                d,
                format!("{} W{:02}   ", if sel { "▸" } else { " " }, id + 1),
            ),
            strong(Text, d, format!("{:col$}  ", clip(&t.label(), col))),
            text(tint(s, t), d, format!("{:10}  ", status(s, t))),
            text(
                Muted,
                d,
                format!(
                    "{:6}  {:7}   {:21}  ",
                    runtime(s, t),
                    t.attempts,
                    clip(model, 21)
                ),
            ),
            text(Irid, d, activity(s, t)),
        ]);
        let mut p = Paragraph::new(line);
        if sel {
            p = p.style(Style::default().bg(color_or_reset(RowHighlightBg, d)))
        }
        f.render_widget(p, row(a, i as u16 + 1));
    }
    // Keep history separate from assignments. Multiple tasks can share an engine.
    let y = indices.len() as u16 + 2;
    if a.height > y + 2 && !v.telemetry.recent_requests.is_empty() {
        panel(f,row(a,y),d,vec![text(Muted,d,"  RECENT CLUSTER REQUESTS           NODE                MODEL                       TOKENS    SPEED      HTTP")]);
        for (i, r) in v
            .telemetry
            .recent_requests
            .iter()
            .take((a.height - y - 1).min(6) as usize)
            .enumerate()
        {
            let speed = r.tps.map_or_else(|| "—".into(), |n| format!("{n:.1} t/s"));
            let line = Line::from(vec![
                text(Muted, d, format!("  {:32}  ", clip(&r.time_str, 32))),
                text(
                    Text,
                    d,
                    format!(
                        "{:18}  {:26}  {:6}    {speed:9}  ",
                        clip(&r.node, 18),
                        clip(&r.model, 26),
                        r.completion_tokens
                    ),
                ),
                text(
                    if r.status >= 400 { Magma } else { Irid },
                    d,
                    r.status.to_string(),
                ),
            ]);
            f.render_widget(Paragraph::new(line), row(a, y + 1 + i as u16));
        }
    }
}

// Work in terminal cells, reserving each node's entire label and outline.
// A radial separation of 1.5 boxes keeps diagonal neighbours disjoint too.
fn orbits(a: Rect, count: usize, digits: u16) -> (Vec<Rect>, usize) {
    use std::f64::consts::TAU;
    if count == 0 {
        return (vec![], 1);
    }
    // Prefer full labels on a single ellipse. Test the actual footprints:
    // short, wide terminals have much more horizontal room than vertical.
    if count <= 10 {
        for (width, height) in [(25u16, 8u16), (19, 7), (15, 6)] {
            if height > a.height {
                continue;
            }
            let center = Rect::new(a.x + a.width / 2 - 10, a.y + a.height / 2 - 2, 20, 5);
            for offset in [0.5, 0.0] {
                let mut nodes = vec![];
                for i in 0..count {
                    let angle = if count < 3 {
                        TAU * i as f64 / count as f64
                    } else {
                        TAU * (i as f64 + offset) / count as f64
                    };
                    let (sin, cos) = angle.sin_cos();
                    let rx = f64::from(a.width - width) * if count < 3 { 0.41 } else { 0.49 };
                    let x = (f64::from(a.width - width) / 2. + rx * cos).round() as u16;
                    let y = (f64::from(a.height - height) * (1. + sin) / 2.).round() as u16;
                    let rect = Rect::new(a.x + x, a.y + y, width, height);
                    if rect.intersects(center) || nodes.iter().any(|old| rect.intersects(*old)) {
                        break;
                    }
                    nodes.push(rect);
                }
                if nodes.len() == count {
                    return (nodes, count);
                }
            }
        }
    }
    for (width, height) in [(21, 7), (17, 5), (15, 4)] {
        let width = width.max(digits + 3);
        let rx = (a.width - width) as f64 / 2.;
        let ry = (a.height - height) as f64 / 2.;
        let outer = (rx / f64::from(width)).min(ry / f64::from(height));
        let mut rings = Vec::new();
        let mut capacity = 0;
        let mut r = outer;
        while r >= 1.5 && capacity < count {
            let n = (TAU * r / 1.55).floor() as usize;
            rings.push(n);
            capacity += n;
            r -= 1.5;
        }
        if capacity < count && height > 4 {
            continue;
        }
        // A short terminal still has horizontal room on either side of the hub.
        if rings.is_empty() {
            return (
                vec![
                    Rect::new(a.x, a.y + a.height / 2 - 2, width, 4),
                    Rect::new(a.right() - width, a.y + a.height / 2 - 2, width, 4),
                ],
                2,
            );
        }
        let cap = capacity;
        let mut remaining = count.min(cap);
        let mut nodes = Vec::with_capacity(remaining);
        for (i, slots) in rings.into_iter().enumerate() {
            let n = (remaining * slots).div_ceil(capacity);
            let scale = 1. - i as f64 * 1.5 / outer;
            let offset = if i % 2 == 0 { 0. } else { 0.5 };
            for j in 0..n {
                let angle = TAU * (j as f64 + offset) / n as f64;
                let (sin, cos) = angle.sin_cos();
                let x = (rx * (1. + cos * scale)).round() as u16;
                let y = (ry * (1. + sin * scale)).round() as u16;
                nodes.push(Rect::new(a.x + x, a.y + y, width, height));
            }
            remaining -= n;
            capacity -= slots;
        }
        return (nodes, cap.max(1));
    }
    unreachable!()
}

#[derive(Default)]
pub(super) struct Motion {
    area: Rect,
    last: f64,
    current: HashMap<usize, (f64, f64)>,
    flashes: Vec<(f64, f64, f64)>,
}
impl Motion {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
    fn place(&mut self, s: &SwarmState, a: Rect, ids: &[usize], nodes: &mut [Rect]) {
        let snap = s.reduced || self.area != a;
        let dt = (s.phase - self.last).max(0.);
        self.last = s.phase;
        self.area = a;
        if snap {
            self.reset();
            self.area = a;
            self.last = s.phase;
        }
        let mut old = std::mem::take(&mut self.current);
        for (&id, node) in ids.iter().zip(nodes) {
            let target = (
                f64::from(node.x) + f64::from(node.width) / 2.,
                f64::from(node.y) + f64::from(node.height) / 2.,
            );
            let prev = old.remove(&id).unwrap_or_else(|| {
                if snap {
                    target
                } else {
                    (f64::from(a.x + a.width / 2), f64::from(a.y + a.height / 2))
                }
            });
            let follow = 1. - (-dt * 10.).exp();
            let pos = (
                prev.0 + (target.0 - prev.0) * follow,
                prev.1 + (target.1 - prev.1) * follow,
            );
            self.current.insert(id, pos);
            node.x = ((pos.0 - f64::from(node.width) / 2.).round() as u16)
                .clamp(a.x, a.right() - node.width);
            node.y = ((pos.1 - f64::from(node.height) / 2.).round() as u16)
                .clamp(a.y, a.bottom() - node.height);
        }
        for (id, (x, y)) in old {
            if !snap && s.queue.tasks.get(id).is_some_and(|t| t.state == "verified") {
                self.flashes.push((x, y, s.phase));
            }
        }
        self.flashes.retain(|(_, _, start)| s.phase - start < 1.25);
    }
}

fn workers(s: &SwarmState, d: ColorDepth, f: &mut Frame, a: Rect) {
    use std::f64::consts::TAU;
    let count = s
        .queue
        .tasks
        .iter()
        .filter(|t| t.state != "verified")
        .count();
    let digits = s.queue.tasks.len().to_string().len().max(2) as u16;
    let (mut nodes, cap) = orbits(a, count, digits);
    let (ids, start, total) = window(s, cap);
    nodes.truncate(ids.len());
    let mut motion = s.positions.borrow_mut();
    motion.place(s, a, &ids, &mut nodes);
    let w = f64::from(a.width) * 2. - 1.;
    let h = f64::from(a.height) * 4. - 1.;
    let core = neural::core(a);
    let radius = |node: Rect| match node.height {
        8 => 3,
        6 | 7 => 2,
        _ => 1,
    };
    let location = |node: Rect| {
        (
            f64::from(node.x - a.x + node.width / 2) * 2. + 0.5,
            h - f64::from(node.y - a.y + radius(node)) * 4. - 1.5,
        )
    };
    let returning = motion
        .flashes
        .iter()
        .any(|&(_, _, at)| (0.5..1.).contains(&(s.phase - at)));
    let map = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([0., w])
        .y_bounds([0., h])
        .background_color(color_or_reset(Ink, d))
        .paint(|ctx| {
            for (&id, &node) in ids.iter().zip(&nodes) {
                let t = &s.queue.tasks[id];
                let (x, y) = location(node);
                let live = t.active() && !s.stale;
                neural::stream(
                    ctx,
                    d,
                    core,
                    (x, y),
                    neural::Flow {
                        phase: s.phase,
                        signal: recent(s, t)
                            .filter(|_| !s.reduced)
                            .map(|(event, age)| (event, age / 3.5)),
                        selected: id == s.selected,
                        live,
                    },
                );
            }
            neural::return_wave(ctx, d, a, core, &motion.flashes, s.phase, total == 0);
            neural::brain(ctx, d, core, s.phase, returning);
        });
    f.render_widget(map, a);
    let hub = neural::caption(a);
    neural::erase(f, hub, d);
    let label = if total == 0 {
        if s.queue.tasks.iter().all(|t| t.state == "verified") {
            "Run complete".into()
        } else {
            "Run ended".into()
        }
    } else {
        let brain = s.brain();
        clip(brain.rsplit('/').next().unwrap_or(&brain), 20)
    };
    if total > cap {
        let page = Rect::new(hub.x, hub.y + 1, hub.width, 1);
        neural::erase(f, page, d);
        center(f, page, vec![text(Muted, d, format!("{}–{} of {total}", start + 1, start + ids.len()))]);
    }
    if total == 0 {
        let summary = Rect::new(hub.x - 20, hub.y + 1, 60, 1);
        neural::erase(f, summary, d);
        center(f, summary, vec![text(Irid, d, neural::summary(&s.queue))]);
    }
    center(f, hub, vec![strong(Gold, d, label)]);
    for (&id, &node) in ids.iter().zip(&nodes) {
        let t = &s.queue.tasks[id];
        let sel = id == s.selected;
        let badge = recent(s, t)
            .map(|(event, _)| {
                let (x, y) = location(node);
                (event.tint(), event.badge(x - core.0, y - core.1))
            })
            .unwrap_or_else(|| (tint(s, t), status(s, t)));
        let color = tint(s, t);
        let rad = if matches!(t.state.as_str(), "queued" | "review") {
            1
        } else {
            radius(node)
        };
        let diameter = rad * 2 + 1;
        let mid = node.x + node.width / 2;
        let top = node.y + radius(node) - rad;
        let circle = Rect::new(mid - 2 * rad - 1, top, rad * 4 + 3, diameter);
        let r = f64::from(rad) * 4. + 1.;
        let usage = s
            .report(t)
            .and_then(|w| w.context_used.zip(w.context_limit))
            .filter(|(_, l)| *l > 0);
        let ring = Canvas::default()
            .marker(Marker::Braille)
            .background_color(color_or_reset(Ink, d))
            .x_bounds([-r - 1., r + 1.])
            .y_bounds([-r, r])
            .paint(|ctx| {
                for k in 0..128 {
                    if (t.state == "queued" && k % 8 >= 4) || (t.state == "failed" && k % 32 < 6) {
                        continue;
                    }
                    let theta = TAU * k as f64 / 128.;
                    let (sn, cs) = theta.sin_cos();
                    let pulse = if t.active() && !s.stale {
                        (3. * theta - s.phase * 3. + id as f64).sin()
                    } else {
                        0.
                    };
                    let r = r - 0.45 * (pulse + 1.);
                    let filled = usage.is_some_and(|(u, l)| k as f64 / 128. < u as f64 / l as f64);
                    let tint = if filled || pulse > 0.72 {
                        Irid
                    } else if sel || t.state == "review" {
                        Gold
                    } else {
                        color
                    };
                    let dots = [(sn * r, cs * r), (sn * (r - 1.5), cs * (r - 1.5))];
                    ctx.draw(&Points {
                        coords: &dots[..if sel { 2 } else { 1 }],
                        color: color_or_reset(tint, d),
                    });
                }
            });
        neural::erase(f, circle, d);
        f.render_widget(ring, circle);
        center(
            f,
            row(node, radius(node)),
            vec![strong(
                if sel { Gold } else { Text },
                d,
                format!("W{:02}", id + 1),
            )],
        );
        if node.height >= 4 {
            let line = radius(node) + rad + 1;
            neural::erase(f, row(node, line), d);
            center(
                f,
                row(node, line),
                vec![strong(
                    if sel { Gold } else { Text },
                    d,
                    clip(&neural::job(t), node.width as usize),
                )],
            );
            if node.height > line + 1 {
                neural::erase(f, row(node, line + 1), d);
                center(
                    f,
                    row(node, line + 1),
                    vec![text(badge.0, d, badge.1.clone())],
                );
            }
        }
        if rad >= 3 {
            center(
                f,
                row(node, radius(node) - 1),
                vec![text(badge.0, d, clip(&badge.1, 9))],
            );
            center(
                f,
                row(node, radius(node) + 1),
                vec![text(color, d, clip(&runtime(s, t), 6))],
            );
        }
    }
}

fn network(s: &SwarmState, v: &ViewState, d: ColorDepth, f: &mut Frame, a: Rect) {
    let cap = (a.height as usize / 6).max(1) * 2;
    let total = v.nodes.len();
    let ids = 0..total.min(cap);
    let side = (a.width / 4).clamp(17, 42);
    let mut links = vec![];
    for (i, id) in ids.clone().enumerate() {
        let left = i % 2 == 0;
        let rows = (ids.len() + usize::from(left)) / 2;
        let y = ((2 * (i / 2) + 1) * a.height as usize / (2 * rows)) as u16;
        let x = if left { 0 } else { a.width - side };
        let rect = Rect::new(a.x + x + 1, a.y + y - 1, side - 2, 3);

        let (title, job, detail, c, moving) = {
            let n = &v.nodes[id];
            let streams: Vec<_> = v
                .telemetry
                .active_streams
                .iter()
                .filter(|st| st.node == n.host)
                .collect();
            let label = streams
                .first()
                .map(|st| st.model.clone())
                .or_else(|| {
                    v.backends
                        .iter()
                        .filter(|b| b.host == n.host)
                        .find_map(|b| b.loaded_models.first().cloned())
                })
                .unwrap_or_else(|| {
                    if n.online {
                        "Ready".into()
                    } else {
                        "Offline".into()
                    }
                });
            let detail = if streams.is_empty() {
                n.mem_total_gb
                    .map(|gb| format!("{gb:.0} GB RAM"))
                    .unwrap_or_default()
            } else {
                format!(
                    "{} streams · {:.1} tok/s",
                    streams.len(),
                    streams.iter().filter_map(|st| st.live_tps).sum::<f64>()
                )
            };
            (
                format!("{} {}", if n.online { "●" } else { "×" }, n.host),
                label,
                detail,
                if !n.online {
                    Magma
                } else if streams.is_empty() {
                    Irid
                } else {
                    Biolume
                },
                !streams.is_empty(),
            )
        };
        let card = Rect::new(rect.x - 1, rect.y - 1, side, 5);

        f.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .border_type(ratatui::widgets::BorderType::Rounded)
                .border_style(style(BorderDim, d))
                .style(Style::default().bg(color_or_reset(Abyss, d))),
            card,
        );
        let len = rect.width as usize - 2;
        for (j, (msg, color)) in [(title, c), (job, Text), (detail, Muted)]
            .into_iter()
            .enumerate()
        {
            center(
                f,
                row(rect, j as u16),
                vec![if j == 0 {
                    strong(color, d, clip(&msg, len))
                } else {
                    text(color, d, clip(&msg, len))
                }],
            );
        }
        links.push((left, y, moving));
    }
    let field = Rect::new(a.x + side + 1, a.y, a.width - 2 * side - 2, a.height);
    let w = field.width as f64 * 2. - 1.;
    let h = a.height as f64 * 4. - 1.;
    let core = neural::core(field);
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([0., w])
        .y_bounds([0., h])
        .background_color(color_or_reset(Ink, d))
        .paint(|ctx| {
            for &(left, y, moving) in &links {
                let end = (if left { 0. } else { w }, h - (y as f64 * 4. + 1.));
                neural::stream(
                    ctx,
                    d,
                    core,
                    end,
                    neural::Flow {
                        phase: s.phase,
                        signal: None,
                        selected: false,
                        live: moving,
                    },
                );
            }
            neural::brain(ctx, d, core, s.phase, false);
        });
    f.render_widget(canvas, field);
    let label_rect = neural::caption(field);
    neural::erase(f, label_rect, d);
    let label = s.brain();

    center(
        f,
        label_rect,
        vec![strong(Gold, d, clip(&label, label_rect.width as usize))],
    );
    let sub = if total > cap {
        format!("1–{} of {total}", ids.len())
    } else {
        format!("{} online", v.nodes.iter().filter(|n| n.online).count())
    };
    center(f, row(label_rect, 1), vec![text(Muted, d, sub)]);
}
fn inspector(s: &SwarmState, t: &Task, d: ColorDepth, f: &mut Frame, a: Rect) {
    let w = a.width.saturating_sub(4).min(90);
    let h = a.height.saturating_sub(2).min(26);
    let rect = Rect::new(a.x + (a.width - w) / 2, a.y + (a.height - h) / 2, w, h);
    let col = tint(s, t);
    let border = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(style(col, d))
        .style(style(Text, d).bg(color_or_reset(Abyss, d)))
        .title(strong(
            Text,
            d,
            format!(
                "  W{:02}  {}  ",
                s.selected + 1,
                clip(&t.label(), w.saturating_sub(12) as usize)
            ),
        ));
    f.render_widget(Clear, rect);
    f.render_widget(border, rect);
    let inner = Rect::new(rect.x + 2, rect.y + 1, w - 4, h - 3);
    let report = s.report(t);
    let mut lines = vec![Line::from(vec![
        strong(col, d, format!("● {}    ", status(s, t))),
        text(
            Muted,
            d,
            format!("Attempt {}    {}    {}", t.attempts, runtime(s, t), t.id),
        ),
    ])];
    let mut section = |name: &str, val: String| {
        if !val.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::from(strong(Irid, d, name)));
            lines.push(Line::from(text(Text, d, clean(&val))));
        }
    };
    section(
        "ASSIGNMENT",
        t.objective.clone().unwrap_or_else(|| t.task.clone()),
    );
    if let Some((event, at)) = last_signal(s, t) {
        section(
            "LAST MESSAGE",
            format!(
                "{} · {} ago",
                event.label(),
                duration(s.now.saturating_sub(at))
            ),
        );
    }
    if let Some(e) = &t.evidence {
        section("EVIDENCE", e.clone());
    }
    if let Some(r) = report {
        let age = r
            .updated_ms
            .map(|ms| format!("  ·  {}s ago", s.now.saturating_sub(ms) / 1000))
            .unwrap_or_default();
        if let Some(note) = &r.activity {
            section("LAST ACTIVITY", format!("{note}{age}"))
        }
    }
    let mut execution = format!(
        "Pool  {}",
        s.queue.pool.strip_prefix("pool/").unwrap_or(&s.queue.pool)
    );
    if let Some(model) = report
        .and_then(|r| r.model.as_deref())
        .filter(|m| !m.ends_with(&s.queue.pool))
    {
        execution.push_str(&format!("   ·   Model  {model}"));
    }
    if let Some(host) = report.and_then(|r| r.node.as_deref()) {
        execution.push_str(&format!("   ·   Host  {host}"));
    }
    section("EXECUTION", execution);
    if let Some(r) = report {
        if r.context_limit.is_some() {
            section("CONTEXT", context(r.context_used, r.context_limit))
        }
        if r.history.len() > 1 {
            section("ACTIVITY HISTORY", r.history.join("   →   "));
        }
    }
    if !t.after.is_empty() {
        section("DEPENDS ON", t.after.join(", "));
    }
    let next = s
        .queue
        .tasks
        .iter()
        .filter(|other| other.after.contains(&t.id))
        .map(Task::label)
        .collect::<Vec<_>>();
    if !next.is_empty() {
        section("DOWNSTREAM", next.join(", "));
    }
    if t.objective
        .as_ref()
        .is_some_and(|o| o.trim() != t.task.trim())
    {
        section("FULL BRIEF", t.task.clone());
    }
    if let Some(id) = &t.worker {
        section("WORKER ID", id.clone());
    }
    let body = Paragraph::new(lines).wrap(Wrap { trim: true });
    let max = body
        .line_count(inner.width)
        .saturating_sub(inner.height as usize) as u16;
    s.scroll_limit.set(max);
    f.render_widget(body.scroll((s.scroll.min(max), 0)), inner);
    let hint = if max > 0 {
        "← → Worker   ↑ ↓ Scroll   Esc Close"
    } else {
        "← → Worker   Esc Close"
    };
    center(f, row(rect, h - 2), vec![text(Muted, d, hint)]);
}

#[cfg(test)]
#[test]
fn orbit_footprints_fit_the_viewport_without_overlap() {
    for width in [72, 79, 92, 120, 160, 188, 200, 220] {
        for height in [11, 15, 21, 29, 37, 48, 60, 65] {
            let area = Rect::new(4, 7, width, height);
            for jobs in [1, 2, 3, 8, 14, 24, 32, 50, 100] {
                let (nodes, cap) = orbits(area, jobs, 3);
                assert!(cap > 0 && nodes.len() >= cap.min(jobs));
                for (i, node) in nodes.iter().enumerate() {
                    assert_eq!(node.intersection(area), *node);
                    assert!(
                        nodes[..i].iter().all(|other| !node.intersects(*other)),
                        "{area:?} {jobs} {node:?}"
                    );
                }
            }
        }
    }
}

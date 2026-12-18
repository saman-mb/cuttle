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
    s.compact.set(a.width < 72 || a.height < 18);
    let control = s.control || s.compact.get();
    let running = q.tasks.iter().filter(|t| t.active()).count();
    let done = q.tasks.iter().filter(|t| t.state == "verified").count();
    let queued = q.tasks.iter().filter(|t| t.state == "queued").count();
    let (flag, col) = if s.frozen.is_some() {
        ("FROZEN", Gold)
    } else if idle {
        ("STANDBY", Muted)
    } else if done == q.tasks.len() {
        ("COMPLETE", Chroma)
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
        strong(Text, d, if control { "CONTROL" } else { "NEURAL" }),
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
    if idle {
        sub.push(text(Muted, d, "    Start a swarm to follow its workers"))
    }
    f.render_widget(Paragraph::new(Line::from(sub)), row(a, 1));
    let lanes = if a.height >= 24 {
        (tel.active_streams.len() as u16).min(a.height / 5)
    } else {
        0
    };
    let footer = if a.height >= 16 { 5 + lanes } else { 2 };
    let body = Rect::new(a.x, a.y + 2, a.width, a.height - 2 - footer);
    if control {
        table(s, v, d, f, body)
    } else if idle {
        network(s, v, d, f, body)
    } else {
        workers(s, d, f, body)
    }
    let base = a.height - footer;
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
                Biolume,
                d,
                format!(
                    "{} stream{}   {:.1} tok/s   ",
                    tel.active_streams.len(),
                    if tel.active_streams.len() == 1 {
                        ""
                    } else {
                        "s"
                    },
                    tel.cluster_live_tps.abs()
                ),
            ),
            text(Irid, d, sparkline_str(&tel.cluster_tps_history, w / 4)),
        ];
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
            .filter(|t| control || t.state != "verified")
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
        add("Tab", if control { "Neural" } else { "Control" });
    }
    if !idle {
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
    if !s.runs.is_empty() {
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
    for (width, height) in [(21, 7), (11, 5), (7, 3)] {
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
        if capacity < count && height > 3 {
            continue;
        }
        // A short terminal still has horizontal room on either side of the hub.
        if rings.is_empty() {
            return (
                vec![
                    Rect::new(a.x, a.y + a.height / 2 - 1, width, 3),
                    Rect::new(a.right() - width, a.y + a.height / 2 - 1, width, 3),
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
        self.flashes.retain(|(_, _, start)| s.phase - start < 0.48);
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
    let cx = a.x + a.width / 2;
    let cy = a.y + a.height / 2;
    let w = f64::from(a.width) * 2. - 1.;
    let h = f64::from(a.height) * 4. - 1.;
    let core = (w / 2., h / 2.);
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
    let map = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([0., w])
        .y_bounds([0., h])
        .background_color(color_or_reset(Ink, d))
        .paint(|ctx| {
            for (&id, &node) in ids.iter().zip(&nodes) {
                let t = &s.queue.tasks[id];
                let (x, y) = location(node);
                let dx = x - core.0;
                let dy = y - core.1;
                let len = dx.hypot(dy).max(1.);
                let path = |u: f64| {
                    let bend = (u * std::f64::consts::PI).sin() * len.min(90.) * 0.10;
                    (
                        core.0 + dx * u - bend * dy / len,
                        core.1 + dy * u + bend * dx / len,
                    )
                };
                let chosen = s.selected == id;
                let step = if chosen {
                    1
                } else if t.active() {
                    2
                } else {
                    4
                };
                let pts: Vec<_> = (6..len as usize)
                    .step_by(step)
                    .map(|j| path(j as f64 / len))
                    .collect();
                ctx.draw(&Points {
                    coords: &pts,
                    color: color_or_reset(
                        if chosen {
                            tint(s, t)
                        } else if t.active() {
                            Sear
                        } else {
                            BorderDim
                        },
                        d,
                    ),
                });
                if t.active() && !s.stale && !s.reduced {
                    for j in 0..2 {
                        let p = (s.phase * 0.48 + id as f64 * 0.19 + 0.5 * j as f64).fract();
                        let (x, y) = path(p);
                        ctx.draw(&Points {
                            coords: &[(x, y), (x + 1., y), (x, y + 1.)],
                            color: color_or_reset(if chosen { Text } else { Irid }, d),
                        });
                    }
                }
            }
            ctx.layer();
            for &(x, y, at) in &motion.flashes {
                let r = 9. * (1. - (s.phase - at) / 0.48);
                let dots: Vec<_> = (0..50)
                    .map(|k| {
                        let theta = TAU * k as f64 / 50.;
                        (
                            (x - f64::from(a.x)) * 2. + r * theta.cos(),
                            h - (y - f64::from(a.y)) * 4. + r * theta.sin(),
                        )
                    })
                    .collect();
                ctx.draw(&Points {
                    coords: &dots,
                    color: color_or_reset(Chroma, d),
                });
            }
            for (i, c) in [Gold, Gold, Irid, Biolume].into_iter().enumerate() {
                let r = 1.5 + i as f64 * 1.6;
                let dots: Vec<_> = (0..64)
                    .map(|k| {
                        let b = TAU * k as f64 / 64.;
                        (core.0 + r * b.cos(), core.1 + r * b.sin())
                    })
                    .collect();
                ctx.draw(&Points {
                    coords: &dots,
                    color: color_or_reset(c, d),
                });
            }
        });
    f.render_widget(map, a);
    let hub = Rect::new(cx - 10, cy + 2, 20, 1);
    let label = if total == 0 {
        "Run complete".into()
    } else if total > cap {
        format!("{}–{} of {total}", start + 1, start + ids.len())
    } else if s.live.brain.is_empty() {
        "Coordinator".into()
    } else {
        clip(s.live.brain.rsplit('/').next().unwrap_or_default(), 20)
    };
    f.render_widget(Clear, hub);
    center(f, hub, vec![strong(Gold, d, label)]);
    for (&id, &node) in ids.iter().zip(&nodes) {
        let t = &s.queue.tasks[id];
        let sel = id == s.selected;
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
                    if t.state == "queued" && k % 8 >= 4 {
                        continue;
                    }
                    let theta = TAU * k as f64 / 128.;
                    let (sn, cs) = theta.sin_cos();
                    let filled = usage.is_some_and(|(u, l)| k as f64 / 128. < u as f64 / l as f64);
                    let tint = if filled {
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
        f.render_widget(Clear, circle);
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
        if node.height >= 5 {
            let line = radius(node) + rad + 1;
            f.render_widget(Clear, row(node, line));
            center(
                f,
                row(node, line),
                vec![strong(
                    if sel { Gold } else { Text },
                    d,
                    clip(&t.label(), node.width as usize - 1),
                )],
            );
            if node.height > line + 1 {
                f.render_widget(Clear, row(node, line + 1));
                center(f, row(node, line + 1), vec![text(color, d, status(s, t))]);
            }
        }
        if rad >= 3 {
            center(
                f,
                row(node, radius(node) - 1),
                vec![text(color, d, clip(&status(s, t), 9))],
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
    let cx = a.width / 2;
    let cy = a.height / 2;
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
        links.push((left, y, c, moving));
    }
    let field = Rect::new(a.x + side + 1, a.y, a.width - 2 * side - 2, a.height);
    let w = field.width as f64 * 2. - 1.;
    let h = a.height as f64 * 4. - 1.;
    let mid = h - (cy as f64 * 4. + 1.);
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([0., w])
        .y_bounds([0., h])
        .background_color(color_or_reset(Ink, d))
        .paint(|ctx| {
            for (i, &(left, y, c, moving)) in links.iter().enumerate() {
                let end = h - (y as f64 * 4. + 1.);
                let dir = if left { -1. } else { 1. };
                // Spread sparse connections into a bundle. Keep each strand
                // anchored at both ends so a changing layout stays readable.
                let sparse = links.len() <= 2;
                let path = |t: f64, strand: f64| {
                    let bend = (std::f64::consts::PI * t).sin().powi(2);
                    let amp = if sparse { h * 0.30 } else { 5.0 };
                    let wave = if moving && !s.reduced {
                        0.14 * (t * 6.0 - s.phase * 1.8).sin()
                    } else {
                        0.0
                    };
                    (
                        w / 2. + dir * (7. + (w / 2. - 8.) * t),
                        mid + (end - mid) * t * t * (3. - 2. * t) + amp * bend * (strand + wave),
                    )
                };
                if sparse || moving {
                    for strand in [-1.0, -0.55, 0.55, 1.0] {
                        let points: Vec<_> = (0..w as usize)
                            .map(|k| path(k as f64 / w, strand))
                            .collect();
                        ctx.draw(&Points {
                            coords: &points,
                            color: color_or_reset(
                                if moving && strand > 0.0 {
                                    Sear
                                } else {
                                    BorderDim
                                },
                                d,
                            ),
                        });
                    }
                    ctx.layer();
                }
                let points: Vec<_> = (0..w as usize)
                    .filter(|k| moving || k % 7 < 3)
                    .map(|k| path(k as f64 / w, 0.))
                    .collect();
                ctx.draw(&Points {
                    coords: &points,
                    color: color_or_reset(if moving { Sear } else { BorderDim }, d),
                });
                if moving && !s.reduced {
                    ctx.layer();
                    for j in 0..3 {
                        let t = (s.phase * 0.34 + i as f64 * 0.23 + j as f64 / 3.).fract();
                        let strand = (j as f64 - 1.) * 0.55;
                        let p = path(t, strand);
                        ctx.draw(&Points {
                            coords: &[p, path((t + 0.015).min(1.), strand), (p.0, p.1 + 1.)],
                            color: color_or_reset(c, d),
                        });
                    }
                }
            }
            ctx.layer();
            for ring in 0..3 {
                let r = 3. + ring as f64 * 2.;
                let dots: Vec<_> = (0..64)
                    .map(|j| {
                        let b = (j as f64) * std::f64::consts::TAU / 64.;
                        (w / 2. + r * b.cos(), mid + r * b.sin())
                    })
                    .collect();
                ctx.draw(&Points {
                    coords: &dots,
                    color: color_or_reset([Gold, Irid, Biolume][ring], d),
                });
            }
        });
    f.render_widget(canvas, field);
    let label = "CLUSTER";
    let label_rect = Rect::new(a.x + side + 2, a.y + cy + 2, a.width - 2 * side - 4, 1);
    center(
        f,
        label_rect,
        vec![strong(Gold, d, clip(label, label_rect.width as usize))],
    );
    let sub = if total > cap {
        format!("1–{} of {total}", ids.len())
    } else {
        format!("{} online", v.nodes.iter().filter(|n| n.online).count())
    };
    center(
        f,
        Rect::new(a.x + cx - 8, a.y + cy + 3, 16, 1),
        vec![text(Muted, d, sub)],
    );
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

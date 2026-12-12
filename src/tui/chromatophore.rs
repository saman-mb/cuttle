use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::f32::consts::TAU;

use crate::tui::theme::{color_or_reset, rgb, ColorDepth, Token};

const WAVE_CHARS: &[char] = &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const SPECTRUM: &[Token] = &[
    Token::Biolume,
    Token::Chroma,
    Token::Gold,
    Token::Violet,
    Token::Magma,
];

#[derive(Debug, Clone)]
pub struct WorkItem {
    pub id: u64,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct ChromatophoreRibbon {
    active: Vec<WorkItem>,
    next_id: u64,
    phase: f32,
    pub reduced_motion: bool,
}

impl Default for ChromatophoreRibbon {
    fn default() -> Self {
        Self::new(
            std::env::var("CUTTLE_NO_MOTION")
                .map(|v| !v.is_empty())
                .unwrap_or(false),
        )
    }
}

impl ChromatophoreRibbon {
    pub fn new(reduced_motion: bool) -> Self {
        Self {
            active: Vec::new(),
            next_id: 1,
            phase: 0.0,
            reduced_motion,
        }
    }

    pub fn push(&mut self, label: impl Into<String>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.active.push(WorkItem {
            id,
            label: label.into(),
        });
        id
    }

    pub fn remove(&mut self, id: u64) {
        self.active.retain(|w| w.id != id);
    }

    pub fn update_label(&mut self, id: u64, label: impl Into<String>) {
        if let Some(item) = self.active.iter_mut().find(|w| w.id == id) {
            item.label = label.into();
        }
    }

    pub fn is_working(&self) -> bool {
        !self.active.is_empty()
    }

    pub fn active_label(&self) -> Option<&str> {
        self.active.last().map(|w| w.label.as_str())
    }

    pub fn phase(&self) -> f32 {
        self.phase
    }

    pub fn tick(&mut self, dt_secs: f32) {
        if self.reduced_motion || self.active.is_empty() {
            return;
        }
        self.phase = (self.phase + dt_secs * 1.35).rem_euclid(1.0);
    }

    pub fn sample_rgb(t: f32) -> (u8, u8, u8) {
        let wrapped = t.rem_euclid(1.0);
        let scaled = wrapped * SPECTRUM.len() as f32;
        let idx = (scaled.floor() as usize) % SPECTRUM.len();
        let next = (idx + 1) % SPECTRUM.len();
        let frac = scaled - scaled.floor();
        let (r0, g0, b0) = rgb(SPECTRUM[idx]);
        let (r1, g1, b1) = rgb(SPECTRUM[next]);
        let lerp = |a: u8, b: u8| -> u8 {
            ((a as f32) + ((b as f32) - (a as f32)) * frac)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        (lerp(r0, r1), lerp(g0, g1), lerp(b0, b1))
    }

    pub fn render_spans(&self, depth: ColorDepth) -> Vec<Span<'static>> {
        let Some(label) = self.active_label() else {
            return vec![Span::styled(
                "● ready",
                Style::default()
                    .fg(color_or_reset(Token::Chroma, depth))
                    .add_modifier(Modifier::BOLD),
            )];
        };

        if depth == ColorDepth::Mono {
            return vec![Span::raw(format!("[~] {label}…"))];
        }

        if self.reduced_motion {
            return vec![
                Span::styled(
                    "◈ ",
                    Style::default()
                        .fg(color_or_reset(Token::Gold, depth))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{label}…"),
                    Style::default()
                        .fg(color_or_reset(Token::Text, depth))
                        .add_modifier(Modifier::BOLD),
                ),
            ];
        }

        let cells = 8;
        let mut spans = Vec::with_capacity(cells + 2);
        for i in 0..cells {
            let pos = i as f32 / cells as f32;
            let wave = (((self.phase + pos) * TAU).sin() + 1.0) * 0.5;
            let char_idx = ((wave * (WAVE_CHARS.len() - 1) as f32).round() as usize)
                .min(WAVE_CHARS.len() - 1);
            let ch = WAVE_CHARS[char_idx];
            let color = match depth {
                ColorDepth::TrueColor => {
                    let (r, g, b) = Self::sample_rgb(self.phase + pos * 0.85);
                    Color::Rgb(r, g, b)
                }
                ColorDepth::Ansi256 => {
                    let stop = (((self.phase + pos * 0.85).rem_euclid(1.0) * SPECTRUM.len() as f32)
                        as usize)
                        % SPECTRUM.len();
                    color_or_reset(SPECTRUM[stop], depth)
                }
                ColorDepth::Mono => Color::Reset,
            };
            spans.push(Span::styled(
                ch.to_string(),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("{label}…"),
            Style::default()
                .fg(color_or_reset(Token::Text, depth))
                .add_modifier(Modifier::BOLD),
        ));
        spans
    }
}

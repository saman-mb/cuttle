use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use std::time::Duration;
use tachyonfx::{fx, Duration as FxDuration, EffectManager, Interpolation};

pub struct EffectsEngine {
    manager: EffectManager<()>,
    pub reduced_motion: bool,
}

impl EffectsEngine {
    pub fn new(reduced_motion: bool) -> Self {
        Self {
            manager: EffectManager::default(),
            reduced_motion,
        }
    }

    pub fn fire_row_flash(&mut self, rect: Rect, color: Color) {
        if self.reduced_motion || rect.width == 0 || rect.height == 0 {
            return;
        }
        let effect = fx::fade_from_fg(color, (600, Interpolation::QuadOut)).with_area(rect);
        self.manager.add_effect(effect);
    }

    pub fn fire_boot_fade(&mut self, rect: Rect, bg: Color) {
        if self.reduced_motion || rect.width == 0 || rect.height == 0 {
            return;
        }
        let effect = fx::fade_from_fg(bg, (350, Interpolation::CubicOut)).with_area(rect);
        self.manager.add_effect(effect);
    }

    pub fn process(&mut self, elapsed: Duration, buf: &mut Buffer, area: Rect) {
        if self.reduced_motion || area.width == 0 || area.height == 0 {
            return;
        }
        let ms = elapsed.as_millis().min(u32::MAX as u128) as u32;
        self.manager
            .process_effects(FxDuration::from_millis(ms), buf, area);
    }
}

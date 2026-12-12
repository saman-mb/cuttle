use ratatui::style::Color;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    TrueColor,
    Ansi256,
    Mono,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    Ink,
    Abyss,
    BorderDim,
    BorderFocus,
    Text,
    Muted,
    RowHighlightBg,
    Biolume,
    Chroma,
    Gold,
    Violet,
    Magma,
    Irid,
    Leuco,
    Sear,
}

pub fn rgb(token: Token) -> (u8, u8, u8) {
    match token {
        Token::Ink => (0x0B, 0x10, 0x20),
        Token::Abyss => (0x13, 0x1A, 0x2E),
        Token::BorderDim => (0x33, 0x41, 0x55),
        Token::BorderFocus => (0x17, 0x9E, 0xD1),
        Token::Text => (0xE8, 0xEE, 0xF6),
        Token::Muted => (0x8B, 0x9B, 0xB4),
        Token::RowHighlightBg => (0x1B, 0x2A, 0x4A),
        Token::Biolume => (0x17, 0x9E, 0xD1),
        Token::Chroma => (0x10, 0xA2, 0x6C),
        Token::Gold => (0xD9, 0xA4, 0x41),
        Token::Violet => (0xA8, 0x55, 0xF7),
        Token::Magma => (0xE5, 0x48, 0x4D),
        Token::Irid => (0x7F, 0xD9, 0xC7),
        Token::Leuco => (0xD8, 0xCB, 0xA8),
        Token::Sear => (0x0E, 0x4F, 0x52),
    }
}

pub fn ansi_256(token: Token) -> u8 {
    match token {
        Token::Ink => 17,
        Token::Abyss => 236,
        Token::BorderDim => 240,
        Token::BorderFocus => 38,
        Token::Text => 255,
        Token::Muted => 245,
        Token::RowHighlightBg => 24,
        Token::Biolume => 38,
        Token::Chroma => 35,
        Token::Gold => 172,
        Token::Violet => 135,
        Token::Magma => 196,
        Token::Irid => 80,
        Token::Leuco => 222,
        Token::Sear => 23,
    }
}

pub fn resolve_color(token: Token, depth: ColorDepth) -> Option<Color> {
    match depth {
        ColorDepth::Mono => None,
        ColorDepth::Ansi256 => Some(Color::Indexed(ansi_256(token))),
        ColorDepth::TrueColor => {
            let (r, g, b) = rgb(token);
            Some(Color::Rgb(r, g, b))
        }
    }
}

pub fn color_or_reset(token: Token, depth: ColorDepth) -> Color {
    resolve_color(token, depth).unwrap_or(Color::Reset)
}

pub fn detect_depth() -> ColorDepth {
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return ColorDepth::Mono;
    }
    let colorterm = std::env::var("COLORTERM")
        .unwrap_or_default()
        .to_lowercase();
    if colorterm.contains("truecolor") || colorterm.contains("24bit") {
        return ColorDepth::TrueColor;
    }
    let term = std::env::var("TERM").unwrap_or_default();
    if term.contains("256color") {
        if term.contains("kitty") || term.contains("ghostty") {
            return ColorDepth::TrueColor;
        }
        return ColorDepth::Ansi256;
    }
    if !term.is_empty() {
        return ColorDepth::Ansi256;
    }
    ColorDepth::Mono
}

pub fn state_glyph(state_word: &str) -> &'static str {
    match state_word {
        "serving" | "loaded" | "healthy" => "●",
        "on demand" | "supervised" | "loading" => "◐",
        "idle" | "available" | "cloud" | "sleeping" => "○",
        "disabled" => "⊘",
        "down" | "error" => "✕",
        _ => "·",
    }
}

pub fn state_token(state_word: &str) -> Token {
    match state_word {
        "serving" | "loaded" | "healthy" | "up" => Token::Chroma,
        "on demand" | "supervised" | "available" | "requests" => Token::Biolume,
        "loading" | "heuristic" | "down (heuristic fallback)" => Token::Gold,
        "down" | "error" => Token::Magma,
        _ => Token::Muted,
    }
}

"""Chromatophore theme: tokens, degradation, state words.

State colors are fixed across themes — depth varies, meaning never does.
Every state also carries a word: no color-only information, ever.
"""
from __future__ import annotations

TOKENS: dict[str, str] = {
    "ink": "#0B1020",
    "abyss": "#131A2E",
    "biolume": "#179ED1",
    "gold": "#D9A441",
    "chroma": "#10A26C",
    "magma": "#E5484D",
}

_STATE_WORDS = {
    "healthy": "healthy",
    "busy": "busy",
    "error": "error",
    "loading": "loading",
    "down": "down",
    "requests": "serving",
    "sleeping": "sleeping",
    "supervised": "on demand",
}

# 256-color approximations per token.
_ANSI_256 = {
    "ink": 17,
    "abyss": 236,
    "biolume": 38,
    "gold": 172,
    "chroma": 35,
    "magma": 196,
}


def resolve_color(token: str, depth: str = "truecolor") -> str | int | None:
    """A token's color for the terminal's depth. None = no color (mono)."""
    if depth == "mono":
        return None
    if depth == "256":
        return _ANSI_256.get(token, 250)
    return TOKENS[token]


def state_word(state: str) -> str:
    return _STATE_WORDS.get(state, state)


def detect_depth() -> str:
    """Best-effort terminal color depth: truecolor → 256 → mono."""
    import os
    import sys

    if os.environ.get("NO_COLOR"):
        return "mono"
    term = os.environ.get("TERM", "")
    colorterm = os.environ.get("COLORTERM", "").lower()
    if "truecolor" in colorterm or "24bit" in colorterm:
        return "truecolor"
    if "256color" in term:
        return "truecolor" if sys.stdout.isatty() and "kitty" in term else "256"
    if term:
        return "256"
    return "mono"

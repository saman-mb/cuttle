"""Mascot: the cuttlefish as a status widget.

The glyph map is generated from docs/assets/logo.png by
tools/gen_mascot_map.py (48x24 pixels → 24x12 half-block cells).
Animations are palette remaps over that grid — never redraws — and all
motion honors reduced motion: tints become static, waves freeze.
"""
from __future__ import annotations

import json
import os
import time
from dataclasses import dataclass, field
from pathlib import Path

from . import theme

MAP_PATH = Path(__file__).parent / "mascot_map.json"
MAX_CONCURRENT = 3
WAVE_DECAY_PER_TICK = 0.08
WAVE_LIFETIME_S = 0.8

_DATA: dict | None = None


def _map() -> dict:
    global _DATA
    if _DATA is None:
        _DATA = json.loads(MAP_PATH.read_text())
    return _DATA


def reduced_motion() -> bool:
    return bool(os.environ.get("CUTTLE_NO_MOTION"))


# ── rendering ──────────────────────────────────────────────────────────


@dataclass
class Row:
    text: str
    fg: list[str | int | None] = field(default_factory=list)
    bg: list[str | int | None] = field(default_factory=list)


def _cells() -> list[list[int]]:
    return _map()["cells"]


def render(depth: str = "truecolor", tint: str | None = None) -> list[Row]:
    """Render the mascot as 12 rows of 24 quarter-block cells.

    Each cell packs 4 pixels (48x24 → 24x12); fg carries the first-set
    quadrant's color, bg the second. tint overrides all opaque pixels
    (state signal); mono collapses to '#'/space — never tofu.
    """
    cells = _cells()
    h = len(cells)
    w = len(cells[0])

    def px(x: int, y: int) -> int:
        return cells[y][x] if 0 <= y < h and 0 <= x < w else -1

    rows: list[Row] = []
    for cy in range(0, h, 2):
        text = ""
        fg: list[str | int | None] = []
        bg: list[str | int | None] = []
        for cx in range(0, w, 2):
            tl, tr = px(cx, cy), px(cx + 1, cy)
            bl, br = px(cx, cy + 1), px(cx + 1, cy + 1)
            quad = (tl >= 0, tr >= 0, bl >= 0, br >= 0)
            if depth == "mono":
                glyph = "#" if any(quad) else " "
                text += glyph
                fg.append(None)
                bg.append(None)
                continue
            if not any(quad):
                text += " "
                fg.append(None)
                bg.append(None)
                continue
            glyph = _QUADRANT_GLYPHS[quad]
            first = next(v for v, on in zip((tl, tr, bl, br), quad) if on)
            second_set = [v for v, on in zip((tl, tr, bl, br), quad) if on][1:]
            second = second_set[0] if second_set else -1
            fg.append(theme.resolve_color(_tinted(first, tint), depth))
            bg.append(
                theme.resolve_color(_tinted(second, tint) if second >= 0 else "ink", depth)
            )
            text += glyph
        rows.append(Row(text=text, fg=fg, bg=bg))
    return rows


# quadrant masks: (TL, TR, BL, BR) → glyph
_QUADRANT_GLYPHS: dict[tuple[bool, bool, bool, bool], str] = {
    (True, False, False, False): "▘",
    (False, True, False, False): "▝",
    (False, False, True, False): "▖",
    (False, False, False, True): "▗",
    (True, True, False, False): "▀",
    (False, False, True, True): "▄",
    (True, False, True, False): "▌",
    (False, True, False, True): "▐",
    (True, False, False, True): "▚",
    (False, True, True, False): "▞",
    (True, True, True, False): "▛",
    (True, True, False, True): "▜",
    (True, False, True, True): "▙",
    (False, True, True, True): "▟",
    (True, True, True, True): "█",
}


def _token_name(index: int) -> str:
    names = ["ink", "abyss", "biolume", "gold", "chroma", "magma"]
    return names[index] if 0 <= index < len(names) else "abyss"


def _tinted(index: int, tint: str | None) -> str:
    if tint:
        return tint
    name = _token_name(index)
    return "abyss" if name == "ink" else name


# ── chromatophore waves ───────────────────────────────────────────────


@dataclass
class Wave:
    token: str
    fired_at: float
    intensity: float = 1.0


_waves: list[Wave] = []


def reset_waves() -> None:
    _waves.clear()


def fire_wave(token: str) -> None:
    if reduced_motion():
        return
    if len(_waves) >= MAX_CONCURRENT:
        _waves.pop(0)
    _waves.append(Wave(token=token, fired_at=time.time()))


def tick_waves(now: float | None = None) -> None:
    t = time.time() if now is None else now
    for w in _waves[:]:
        age = t - w.fired_at
        w.intensity = max(0.0, 1.0 - age / WAVE_LIFETIME_S)
        if w.intensity <= 0:
            _waves.remove(w)


def active_waves() -> int:
    return len(_waves)


def wave_intensity() -> float:
    return max((w.intensity for w in _waves), default=0.0)


def wave_tint() -> str | None:
    """Dominant wave token for the current frame, or None."""
    if reduced_motion() or not _waves:
        return None
    return max(_waves, key=lambda w: w.intensity).token


# ── fleet state → skin ────────────────────────────────────────────────


def tint_for_state(state: str) -> str:
    return {
        "healthy": "chroma",
        "requests": "biolume",
        "loading": "gold",
        "error": "magma",
        "down": "magma",
        "sleeping": "abyss",
        "supervised": "abyss",
    }.get(state, "chroma")


def splash_lines() -> list[str]:
    """ASCII ink splash: skippable, never shown in --plain mode."""
    art = [
        r"      .---.  ",
        r"    .'     '.  cuttle",
        r"   /  (^ ^)  \\  local llm cluster",
        r"   |\\  ~  _/  /",
        r"    '.,---.'",
    ]
    return art

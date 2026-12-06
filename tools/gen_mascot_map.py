#!/usr/bin/env python3
"""Build-time: convert docs/assets/logo.png into a compact TUI glyph map.

Output: cuttle/tui/mascot_map.json — 48x24 palette indices (or -1 for
transparent), quantized to the chromatophore token set. The TUI renders
this as 24x12 cells of half-block glyphs with palette remaps for waves.
"""
from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SRC = ROOT / "docs" / "assets" / "logo.png"
OUT = ROOT / "cuttle" / "tui" / "mascot_map.json"

TOKENS = [
    (0x0B, 0x10, 0x20),  # ink (near-transparent role: background)
    (0x13, 0x1A, 0x2E),  # abyss
    (0x17, 0x9E, 0xD1),  # biolume
    (0xD9, 0xA4, 0x41),  # gold
    (0x10, 0xA2, 0x6C),  # chroma
    (0xE5, 0x48, 0x4D),  # magma
]
W, H = 48, 24


def nearest(r: int, g: int, b: int) -> int:
    best, best_d = 0, 1 << 30
    for i, (tr, tg, tb) in enumerate(TOKENS):
        d = (r - tr) ** 2 + (g - tg) ** 2 + (b - tb) ** 2
        if d < best_d:
            best, best_d = i, d
    return best


def main() -> int:
    txt = subprocess.run(
        ["magick", str(SRC), "-resize", f"{W}x{H}!", "txt:-"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    pixels: dict[tuple[int, int], tuple[int, int, int, int]] = {}
    import re

    pat = re.compile(r"^(\d+),(\d+):\s*\((\d+),(\d+),(\d+),(\d+)\)")
    for line in txt.splitlines():
        m = pat.match(line.strip())
        if not m:
            continue
        x_s, y_s, r, g, b, a = (int(v) for v in m.groups())
        pixels[(x_s, y_s)] = (r, g, b, a)

    cells: list[list[int]] = []
    for y in range(H):
        row: list[int] = []
        for x in range(W):
            r, g, b, a = pixels.get((x, y), (0, 0, 0, 0))
            row.append(-1 if a < 40 else nearest(r, g, b))
        cells.append(row)

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(
        json.dumps(
            {
                "w": W,
                "h": H,
                "palette": ["#0B1020", "#131A2E", "#179ED1", "#D9A441", "#10A26C", "#E5484D"],
                "cells": cells,
            }
        )
    )
    opaque = sum(1 for row in cells for v in row if v >= 0)
    print(f"wrote {OUT} ({opaque}/{W * H} opaque pixels)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

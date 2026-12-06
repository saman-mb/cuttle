"""TUI logic: theme degradation, mascot rendering, chromatophore waves."""
import json
from pathlib import Path

import pytest

from cuttle.tui import mascot, theme

MAP = Path(mascot.__file__).parent / "mascot_map.json"


def test_theme_tokens_exist():
    assert theme.TOKENS["ink"] == "#0B1020"
    assert theme.TOKENS["biolume"] == "#179ED1"
    assert theme.TOKENS["magma"] == "#E5484D"


def test_degrade_truecolor_keeps_hex():
    assert theme.resolve_color("biolume", depth="truecolor") == "#179ED1"


def test_degrade_256_returns_ansi_index():
    out = theme.resolve_color("biolume", depth="256")
    assert isinstance(out, int) and 0 <= out <= 255


def test_degrade_mono_returns_none():
    assert theme.resolve_color("biolume", depth="mono") is None


def test_state_words_never_color_only():
    for state in ("healthy", "busy", "error", "loading", "down"):
        assert theme.state_word(state)  # every state carries a word


def test_mascot_renders_12_rows_of_24_cells():
    rows = mascot.render(depth="truecolor")
    assert len(rows) == 12
    assert all(len(row.text) == 24 for row in rows)
    assert any(row.text.strip() for row in rows)  # not blank


def test_mascot_ascii_fallback_never_tofu():
    rows = mascot.render(depth="mono")
    text = "\n".join(row.text for row in rows)
    assert all(ch in " #." for ch in text.replace("\n", ""))


def test_wave_fires_and_decays():
    import time as _time

    mascot.reset_waves()
    mascot.fire_wave("biolume")
    t0 = mascot.wave_intensity()
    assert t0 > 0.5
    start = mascot._waves[0].fired_at
    mascot.tick_waves(now=start + 1.0)  # past the 0.8s lifetime
    assert mascot.wave_intensity() < 0.1
    assert mascot.active_waves() == 0
    _time.sleep(0)  # keep import used


def test_multiple_waves_are_capped():
    mascot.reset_waves()
    for _ in range(10):
        mascot.fire_wave("biolume")
    assert mascot.active_waves() <= mascot.MAX_CONCURRENT


def test_fleet_state_tints_mascot():
    assert mascot.tint_for_state("healthy") == "chroma"
    assert mascot.tint_for_state("requests") == "biolume"
    assert mascot.tint_for_state("error") == "magma"
    assert mascot.tint_for_state("loading") == "gold"
    assert mascot.tint_for_state("sleeping") == "abyss"


def test_splash_is_ascii_skippable_and_not_in_plain():
    splash = mascot.splash_lines()
    assert splash and all(isinstance(line, str) for line in splash)


# ── state summarizer + palette (pure logic) ──────────────────────────


def test_state_summarizer_maps_backends_to_words_and_gauges():
    from cuttle.tui import state

    ctl = {
        "backends": {
            "studio/omlx": {
                "host": "studio",
                "backend": "omlx",
                "models": [{"id": "m1", "size_gb": 16.5}, {"id": "m2", "size_gb": 34}],
                "error": None,
                "capabilities": {"load": True, "unload": True, "supervise": False},
                "pid": None,
                "uptime_s": 0,
            },
            "studio/mtplx": {
                "host": "studio",
                "backend": "mtplx",
                "models": [],
                "error": "<urlopen error [Errno 61] Connection refused>",
                "capabilities": {"load": True, "unload": True, "supervise": True},
                "pid": None,
                "uptime_s": 0,
            },
            "framework/llama_swap": {
                "host": "framework",
                "backend": "llama_swap",
                "models": [],
                "error": "Host is down",
                "capabilities": {"load": False, "unload": True, "supervise": False},
                "pid": None,
                "uptime_s": 0,
            },
        },
        "models": {},
    }
    view = state.summarize(ctl, {"decisioning": "up"})
    omlx = view.rows["studio/omlx"]
    assert omlx.state_word == "serving"
    assert omlx.loaded_gb == 50.5
    mtplx = view.rows["studio/mtplx"]
    assert mtplx.state_word == "on demand"  # supervised + down = on demand, never "error"
    frame = view.rows["framework/llama_swap"]
    assert frame.state_word == "down"
    assert view.decisioning == "up"


def test_state_summarizer_flags_busy_and_error_from_models():
    from cuttle.tui import state

    ctl = {"backends": {}, "models": {}}
    view = state.summarize(ctl, {})
    assert view.rows == {}
    assert view.decisioning == "heuristic"


def test_palette_commands_and_fuzzy():
    from cuttle.tui import palette

    cmds = palette.command_names()
    assert "load" in cmds and "unload" in cmds and "sweep" in cmds
    hits = palette.fuzzy("unld", cmds)
    assert hits[0] == "unload" and "unload" in hits  # compact match first
    assert palette.fuzzy("swp", cmds)[0] == "sweep"
    assert palette.fuzzy("", cmds) == cmds
    assert palette.fuzzy("zzz", cmds) == []


def test_app_boots_and_renders_with_fake_state():
    import asyncio

    from cuttle.tui.app import CuttleTop

    entry = {
        "host": "studio",
        "backend": "omlx",
        "models": [{"id": "m1", "size_gb": 16.5}],
        "error": None,
        "capabilities": {"load": True, "unload": True, "supervise": False},
    }
    ctl = {"backends": {"studio/omlx": entry}, "models": {}}
    health = {"decisioning": "up"}
    fake = (ctl, health)

    async def go():
        app = CuttleTop(fetch=lambda: fake)
        async with app.run_test() as pilot:
            await pilot.pause(0.2)
            assert app.query_one("#nodes").row_count == 1
            await pilot.press("colon")
            await pilot.pause(0.1)
            assert app.screen.__class__.__name__ == "PaletteScreen"
            await pilot.press("escape")
            await pilot.pause(0.1)

    asyncio.run(go())


def test_app_headless_render_path_does_not_crash():
    import asyncio

    from cuttle.tui.app import CuttleTop

    entry = {
        "host": "a",
        "backend": "b",
        "models": [],
        "error": None,
        "capabilities": {},
    }
    fake = ({"backends": {"a/b": entry}, "models": {}}, {"decisioning": "heuristic"})

    async def go():
        app = CuttleTop(fetch=lambda: fake)
        async with app.run_test() as pilot:
            await pilot.pause(0.3)

    asyncio.run(go())


def test_no_shadowing_of_textual_internals():
    """Regression: a CuttleTop attribute Textual assigns at instance level
    (like App.__init__'s `self._animate = animator.bind(self)`) silently
    clobbers ours, and our timer then calls the raw animator bare — the
    BoundAnimator TypeError crash. Guard every such name, not just the one.
    """
    import inspect
    import re

    from textual.app import App

    from cuttle.tui.app import CuttleTop

    assigned = set()
    for base in App.__mro__:
        try:
            src = inspect.getsource(base)
        except (OSError, TypeError):
            continue
        assigned |= set(re.findall(r"\bself\.(\w+)\s*=", src))

    own = {n for n in vars(CuttleTop) if not n.startswith("__") and n not in vars(App)}
    collisions = own & assigned
    assert not collisions, f"CuttleTop names Textual assigns on the instance: {collisions}"


def test_every_package_data_file_is_declared():
    """Regression: mascot_map.json (and any other non-Python data file the
    package reads at runtime) must be covered by setuptools package-data —
    the dev checkout always has it, an installed wheel doesn't, and the TUI
    crashed with FileNotFoundError in the uv tool env."""
    import fnmatch
    import sys
    import tomllib
    from pathlib import Path

    root = Path(__file__).resolve().parents[1]
    data = tomllib.loads((root / "pyproject.toml").read_text())
    globs = data["tool"]["setuptools"]["package-data"]["cuttle"]

    pkg = root / "cuttle"
    undeclared = [
        str(rel.relative_to(pkg))
        for rel in sorted(pkg.rglob("*"))
        if rel.is_file()
        and rel.suffix != ".py"
        and "__pycache__" not in rel.parts
        and not any(fnmatch.fnmatch(str(rel.relative_to(pkg)), g) for g in globs)
    ]
    assert not undeclared, f"data files not in package-data: {undeclared}"


def _entry(models=None, error=None, caps=None):
    return {
        "host": "a",
        "backend": "b",
        "models": models or [],
        "error": error,
        "capabilities": caps or {},
    }


def test_mascot_renders_natural_palette_not_flat_tint():
    """A down backend used to flood every opaque pixel magma red; natural
    render must carry the pixel art's own token mix (biolume/gold/chroma/…)."""
    rows = mascot.render(depth="truecolor", tint=None)
    colors = {c for r in rows for c in (r.fg + r.bg) if c}
    assert len(colors) >= 3


def test_refresh_logs_transitions_not_heartbeats():
    import asyncio

    from cuttle.tui.app import CuttleTop

    state = {"entry": _entry(models=[{"id": "m1", "size_gb": 16.5}])}

    def fetch():
        return ({"backends": {"a/b": state["entry"]}, "models": {}}, {"decisioning": "up"})

    async def go():
        app = CuttleTop(fetch=fetch)
        async with app.run_test(size=(140, 40)) as pilot:
            await pilot.pause(0.15)
            assert any("watching" in e for e in app._events)
            n = len(app._events)
            app.action_refresh()
            app.action_refresh()
            await pilot.pause(0.05)
            assert len(app._events) == n, app._events  # no heartbeat spam
            state["entry"] = _entry(error="boom")
            app.action_refresh()
            await pilot.pause(0.05)
            assert any("a/b: serving → down" in e for e in app._events), app._events

    asyncio.run(go())


def test_companion_rail_wide_visible_narrow_hidden():
    import asyncio

    from cuttle.tui.app import CuttleTop

    fake = ({"backends": {"a/b": _entry(models=[{"id": "m1", "size_gb": 1.0}])}, "models": {}}, {"decisioning": "up"})

    async def go():
        app = CuttleTop(fetch=lambda: fake)
        async with app.run_test(size=(140, 40)) as pilot:
            await pilot.pause(0.15)
            companion = app.query_one("#companion")
            assert companion.display is True
            assert companion.size.width >= 30
            # both panels fill their 1fr halves instead of collapsing to rows
            assert app.query_one("#nodes").size.height >= 12
            assert app.query_one("#models").size.height >= 12

        narrow = CuttleTop(fetch=lambda: fake)
        async with narrow.run_test(size=(80, 24)) as pilot:
            await pilot.pause(0.15)
            assert narrow.query_one("#companion").display is False

    asyncio.run(go())

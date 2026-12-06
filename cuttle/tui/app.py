"""cuttle top — the deep-sea ops console.

Textual app: fleet table, models table, mascot companion (state → skin),
command palette, undo ticker. Polls the controller/router; every action has
a single key, a mouse path, and a CLI equivalent. Reduced motion freezes
waves into static tints; --plain prints one text snapshot and exits.
"""
from __future__ import annotations

import json
import time
import urllib.request
from typing import Any, Callable
from urllib.request import ProxyHandler, build_opener

from textual.app import App, ComposeResult
from textual.binding import Binding
from textual.containers import Horizontal, Vertical
from textual.screen import ModalScreen
from textual.widgets import DataTable, Footer, Header, Input, OptionList, RichLog, Static

from . import mascot, palette, state as state_mod
from ..daemon import cluster_ports, resolve_cluster_path

_OPENER = build_opener(ProxyHandler({}))

POLL_SECONDS = 2.0


def _get(url: str, timeout: float = 8.0) -> dict[str, Any]:
    with _OPENER.open(url, timeout=timeout) as resp:
        return json.load(resp)


def default_fetch(cluster: str) -> Callable[[], tuple[dict, dict]]:
    _router, controller_port, _litellm = cluster_ports(cluster)

    def fetch() -> tuple[dict, dict]:
        try:
            ctl = _get(f"http://127.0.0.1:{controller_port}/state")
        except Exception as exc:  # noqa: BLE001
            ctl = {"backends": {}, "models": {}, "error": str(exc)}
        try:
            health = _get(f"http://127.0.0.1:{_router}/healthz", timeout=4)
        except Exception:  # noqa: BLE001
            health = {}
        return ctl, health

    return fetch


# ── command palette ───────────────────────────────────────────────────


class PaletteScreen(ModalScreen[str]):
    BINDINGS = [("escape", "cancel", "cancel")]

    def __init__(self, commands: list[str]) -> None:
        super().__init__()
        self._commands = commands

    def compose(self) -> ComposeResult:
        yield Input(placeholder="command…", id="palette-input")
        yield OptionList(*self._commands, id="palette-list")

    def on_mount(self) -> None:
        self.query_one("#palette-input", Input).focus()

    def on_input_changed(self, event: Input.Changed) -> None:
        hits = palette.fuzzy(event.value)
        listing = self.query_one("#palette-list", OptionList)
        listing.clear_options()
        for cmd in hits:
            listing.add_option(cmd)

    def on_option_list_option_selected(self, event: OptionList.OptionSelected) -> None:
        self.dismiss(str(event.option.prompt))

    def action_cancel(self) -> None:
        self.dismiss("")


# ── the app ───────────────────────────────────────────────────────────


class CuttleTop(App):
    TITLE = "cuttle"
    SUB_TITLE = "fleet"

    CSS = """
    Screen { background: #0B1020; }
    #fleet { height: 1fr; }
    #nodes { width: 42%; }
    #right { width: 1fr; }
    #mascot { height: 13; content-align: center middle; text-align: center; }
    DataTable { background: #131A2E; }
    RichLog { height: 6; background: #0B1020; }
    """

    BINDINGS = [
        Binding("q", "quit", "quit"),
        Binding("l", "load_selected", "load"),
        Binding("u", "unload_selected", "unload"),
        Binding("z", "undo", "undo"),
        Binding("s", "sweep", "sweep"),
        Binding("r", "reload_config", "reload"),
        Binding("colon", "palette", "commands"),
        Binding("question_mark", "help", "help"),
    ]

    def __init__(self, fetch: Callable[[], tuple[dict, dict]] | None = None) -> None:
        super().__init__()
        self._fetch = fetch
        self._view: state_mod.ViewState | None = None
        self._selected_model: str | None = None
        self._last_unloaded: tuple[str, float] | None = None
        self._last_models_count: dict[str, int] = {}

    def compose(self) -> ComposeResult:
        yield Header()
        with Horizontal(id="fleet"):
            yield DataTable(id="nodes")
            with Vertical(id="right"):
                yield Static("", id="mascot")
                yield DataTable(id="models")
        yield RichLog(id="ticker", highlight=False, markup=False)
        yield Footer()

    def on_mount(self) -> None:
        nodes = self.query_one("#nodes", DataTable)
        nodes.add_columns("host/backend", "state", "loaded", "pid")
        models = self.query_one("#models", DataTable)
        models.add_columns("model", "memory", "backend", "state")
        self.set_interval(POLL_SECONDS, self.action_refresh)
        self.set_interval(1.0, self._mascot_tick)
        self.action_refresh()

    # ── data ──────────────────────────────────────────────────────────
    def _ensure_fetch(self) -> Callable[[], tuple[dict, dict]]:
        if self._fetch is None:
            cluster = resolve_cluster_path() or "cluster.yaml"
            self._fetch = default_fetch(cluster)
        return self._fetch

    def action_refresh(self) -> None:
        ctl, health = self._ensure_fetch()()
        view = state_mod.summarize(ctl, health)
        self._view = view

        # chromatophore: transitions fire waves
        for key, row in view.rows.items():
            now_loaded = len(row.models)
            before = self._last_models_count.get(key, 0)
            if now_loaded > before:
                mascot.fire_wave("biolume")
            if row.state_word == "down" and before:
                mascot.fire_wave("magma")
            self._last_models_count[key] = now_loaded

        nodes = self.query_one("#nodes", DataTable)
        nodes.clear()
        for key, row in view.rows.items():
            nodes.add_row(
                f"{row.host}/{row.backend}", row.state_word, f"{row.loaded_gb:g} GB",
                str(row.pid or "-"),
            )

        models = self.query_one("#models", DataTable)
        models.clear()
        for name, info in (ctl.get("models") or {}).items():
            for p in info.get("placements", []):
                word = "on demand" if (p.get("kind") == "supervised") else "routed"
                models.add_row(name, f"{info.get('memory_gb') or '-'} GB", p.get("backend", "-"), word)
        ticker = self.query_one("#ticker", RichLog)
        dec = view.decisioning
        self.sub_title = f"fleet · decisioning {dec}"
        if view.rows:
            ticker.write(f"[{time.strftime('%H:%M:%S')}] {len(view.rows)} backends · decisioning {dec}")

    def _mascot_tick(self) -> None:
        mascot.tick_waves()
        widget = self.query_one("#mascot", Static)
        tint = mascot.wave_tint()
        rows = mascot.render(depth="truecolor", tint=tint or (self._fleet_tint()))
        lines: list[str] = []
        for row in rows:
            # Rich markup per cell would be heavy; render with ANSI escapes
            line = ""
            for ch, fg, bg in zip(row.text, row.fg, row.bg):
                if fg is None:
                    line += ch
                else:
                    line += f"[{fg}]{ch}[/]"
            lines.append(line)
        widget.update("\n".join(lines))

    def _fleet_tint(self) -> str:
        if self._view is None:
            return "abyss"
        words = [r.state_word for r in self._view.rows.values()]
        if any(w == "down" for w in words):
            return "magma"
        if any(w == "serving" for w in words):
            return "chroma"
        return "abyss"

    # ── selection helpers ─────────────────────────────────────────────
    def _selected(self) -> str | None:
        models = self.query_one("#models", DataTable)
        try:
            row = models.get_row_at(models.cursor_row)
        except Exception:  # noqa: BLE001
            return None
        return str(row[0]) if row else None

    def _log(self, msg: str) -> None:
        self.query_one("#ticker", RichLog).write(
            f"[{time.strftime('%H:%M:%S')}] {msg}"
        )

    def _post(self, path: str) -> dict[str, Any]:
        _router, controller_port, _litellm = cluster_ports(
            resolve_cluster_path() or "cluster.yaml"
        )
        return _get(f"http://127.0.0.1:{controller_port}{path}", timeout=60)

    # ── actions ───────────────────────────────────────────────────────
    def action_load_selected(self) -> None:
        model = self._selected()
        if not model:
            self._log("no model selected")
            return
        from urllib.parse import quote

        result = self._post(f"/ensure?model={quote(model)}&wait_ms=6000")
        mascot.fire_wave("gold")
        self._log(f"ensure {model}: {result.get('status', result)}")

    def action_unload_selected(self) -> None:
        model = self._selected()
        if not model:
            self._log("no model selected")
            return
        from urllib.parse import quote

        result = self._post(f"/unload?model={quote(model)}")
        status = result.get("status", "?")
        self._log(f"unload {model}: {status}")
        if status == "unloaded":
            self._last_unloaded = (model, time.time())
            mascot.fire_wave("magma")
            self._log("z undoes this for 5s")

    def action_undo(self) -> None:
        if not self._last_unloaded:
            self._log("nothing to undo")
            return
        model, ts = self._last_unloaded
        if time.time() - ts > 5:
            self._log("undo window expired")
            return
        from urllib.parse import quote

        result = self._post(f"/ensure?model={quote(model)}&wait_ms=60000")
        self._log(f"undo: ensure {model}: {result.get('status', result)}")
        self._last_unloaded = None

    def action_sweep(self) -> None:
        result = self._post("/sweep")
        n = len(result.get("unloaded", []))
        self._log(f"sweep: {n} evicted")

    def action_reload_config(self) -> None:
        result = self._post("/reload")
        self._log(f"reload: {'ok' if result.get('ok') else result}")
        self.action_refresh()

    def action_palette(self) -> None:
        def chosen(command: str | None) -> None:
            if not command:
                return
            actions = {
                "load": self.action_load_selected,
                "unload": self.action_unload_selected,
                "sweep": self.action_sweep,
                "unload-all": lambda: self._log("unload-all: use the CLI (`curl -X POST :8099/unload-all`)"),
                "reload": self.action_reload_config,
                "top": lambda: None,
                "models": lambda: self.query_one("#models", DataTable).focus(),
                "help": self.action_help,
                "quit": self.exit,
            }
            fn = actions.get(command)
            if fn:
                fn()

        self.push_screen(PaletteScreen(palette.command_names()), chosen)

    def action_help(self) -> None:
        self._log("keys: l load · u unload · z undo · s sweep · r reload · : palette · q quit")


# ─- plain mode (headless parity) ───────────────────────────────────────


def print_plain() -> int:
    cluster = resolve_cluster_path()
    if not cluster:
        print("error: no cluster.yaml here and none recorded", flush=True)
        return 1
    fetch = default_fetch(cluster)
    ctl, health = fetch()
    view = state_mod.summarize(ctl, health)
    print(f"cuttle · cluster {cluster}")
    print(f"decisioning: {view.decisioning}")
    for key, row in view.rows.items():
        print(
            f"  {key:<28} {row.state_word:<10} {row.loaded_gb:>7g} GB  "
            f"pid {row.pid or '-'}"
        )
    return 0

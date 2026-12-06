"""cuttle top — the deep-sea ops console.

Textual app: a fleet panel and a models panel on the left, a companion rail
on the right (the mascot renders *natural* colors — tints are event flashes,
never ambient), and an event log at the bottom that only speaks when
something changes. Every action has a single key, a mouse path, and a CLI
equivalent. Reduced motion freezes waves; --plain prints one snapshot.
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

from . import mascot, palette, state as state_mod, theme
from ..daemon import cluster_ports, resolve_cluster_path

_OPENER = build_opener(ProxyHandler({}))

POLL_SECONDS = 2.0
RAIL_MIN_WIDTH = 92  # below this the companion rail hides; tables take the room
RAIL_WIDTH = 38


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


def _hex(token: str) -> str:
    return theme.TOKENS[token]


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

    CSS = f"""
    Screen {{ background: {_hex("ink")}; }}
    Header {{ background: {_hex("ink")}; }}
    #main {{ height: 1fr; }}
    #left {{ width: 1fr; }}
    #companion {{
        width: {RAIL_WIDTH};
        padding: 0 1;
        border: round #1F2A44;
    }}
    #mascot {{ height: 13; content-align: center middle; }}
    #stats {{ height: 1fr; padding: 1 0 0 0; }}
    #nodes, #models {{ height: 1fr; border: round #1F2A44; }}
    DataTable {{ background: {_hex("ink")}; }}
    DataTable > .datatable--header {{ background: {_hex("abyss")}; }}
    #ticker {{
        height: 4;
        padding: 0 1;
        border-top: solid #1F2A44;
        background: {_hex("ink")};
    }}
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
        self._prev_states: dict[str, str] = {}
        self._events: list[str] = []
        self._stats_text = ""
        self._booted = False

    def compose(self) -> ComposeResult:
        yield Header()
        with Horizontal(id="main"):
            with Vertical(id="left"):
                yield DataTable(id="nodes")
                yield DataTable(id="models")
            with Vertical(id="companion"):
                yield Static("", id="mascot")
                yield Static("", id="stats")
        yield RichLog(id="ticker", highlight=False, markup=False)
        yield Footer()

    def on_mount(self) -> None:
        nodes = self.query_one("#nodes", DataTable)
        nodes.add_columns("host/backend", "state", "loaded", "pid")
        nodes.border_title = "fleet"
        models = self.query_one("#models", DataTable)
        models.add_columns("model", "memory", "backend", "placement")
        models.border_title = "models"
        self.query_one("#companion").border_title = "companion"
        self.set_interval(POLL_SECONDS, self.action_refresh)
        self.set_interval(1.0, self._mascot_tick)
        self.action_refresh()

    def on_resize(self, event: Any) -> None:
        try:
            self.query_one("#companion").display = event.size.width >= RAIL_MIN_WIDTH
        except Exception:  # noqa: BLE001 — resize can land before compose finishes
            pass

    # ── data ──────────────────────────────────────────────────────────
    def _ensure_fetch(self) -> Callable[[], tuple[dict, dict]]:
        if self._fetch is None:
            cluster = resolve_cluster_path() or "cluster.yaml"
            self._fetch = default_fetch(cluster)
        return self._fetch

    def _event(self, msg: str) -> None:
        line = f"{time.strftime('%H:%M:%S')}  {msg}"
        self._events.append(line)
        self.query_one("#ticker", RichLog).write(line)

    def action_refresh(self) -> None:
        ctl, health = self._ensure_fetch()()
        view = state_mod.summarize(ctl, health)
        self._view = view

        # the log carries transitions, not heartbeats
        for key, row in view.rows.items():
            before = self._prev_states.get(key)
            if before is not None and before != row.state_word:
                self._event(f"{key}: {before} → {row.state_word}")
                if row.state_word == "serving":
                    mascot.fire_wave("chroma")
                elif row.state_word in ("down", "error"):
                    mascot.fire_wave("magma")
            self._prev_states[key] = row.state_word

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

        self._render_stats(view)
        if not self._booted:
            self._booted = True
            self._event(f"watching {len(view.rows)} backends · decisioning {view.decisioning}")

    def _render_stats(self, view: state_mod.ViewState) -> None:
        words = [r.state_word for r in view.rows.values()]
        down = sum(1 for w in words if w in ("down", "error"))
        dec = view.decisioning
        if dec == "up":
            dec_color = _hex("chroma")
        elif "heuristic" in dec:
            dec_color = _hex("gold")
        else:
            dec_color = _hex("magma")
        rows = [
            ("fleet", f"{len(words)} backends", "#E8EEF6"),
            ("serving", str(words.count("serving")), _hex("chroma")),
            ("on demand", str(words.count("on demand")), _hex("biolume")),
            ("down", str(down), _hex("magma") if down else "#7A8699"),
            ("decisioning", dec, dec_color),
        ]
        self._stats_text = "\n".join(
            f"[#7A8699]{label:<11}[/] [{color}]{value}[/]" for label, value, color in rows
        )
        self.query_one("#stats", Static).update(self._stats_text)

    def _mascot_tick(self) -> None:
        mascot.tick_waves()
        widget = self.query_one("#mascot", Static)
        # natural palette by default — a wave is a brief chromatophore flash,
        # not an ambient repaint. (A down remote used to flood the whole body
        # magma red; the companion stats carry per-state semantics instead.)
        rows = mascot.render(depth="truecolor", tint=mascot.wave_tint())
        lines: list[str] = []
        for row in rows:
            line = ""
            for ch, fg, bg in zip(row.text, row.fg, row.bg):
                if fg is None:
                    line += ch
                elif bg is None:
                    line += f"[{fg}]{ch}[/]"
                else:
                    line += f"[{fg} on {bg}]{ch}[/]"
            lines.append(line)
        widget.update("\n".join(lines))

    # ── selection helpers ─────────────────────────────────────────────
    def _selected(self) -> str | None:
        models = self.query_one("#models", DataTable)
        try:
            row = models.get_row_at(models.cursor_row)
        except Exception:  # noqa: BLE001
            return None
        return str(row[0]) if row else None

    def _post(self, path: str) -> dict[str, Any]:
        _router, controller_port, _litellm = cluster_ports(
            resolve_cluster_path() or "cluster.yaml"
        )
        return _get(f"http://127.0.0.1:{controller_port}{path}", timeout=60)

    # ── actions ───────────────────────────────────────────────────────
    def action_load_selected(self) -> None:
        model = self._selected()
        if not model:
            self._event("no model selected")
            return
        from urllib.parse import quote

        result = self._post(f"/ensure?model={quote(model)}&wait_ms=6000")
        mascot.fire_wave("gold")
        self._event(f"ensure {model}: {result.get('status', result)}")

    def action_unload_selected(self) -> None:
        model = self._selected()
        if not model:
            self._event("no model selected")
            return
        from urllib.parse import quote

        result = self._post(f"/unload?model={quote(model)}")
        status = result.get("status", "?")
        self._event(f"unload {model}: {status}")
        if status == "unloaded":
            self._last_unloaded = (model, time.time())
            mascot.fire_wave("magma")
            self._event("z undoes this for 5s")

    def action_undo(self) -> None:
        if not self._last_unloaded:
            self._event("nothing to undo")
            return
        model, ts = self._last_unloaded
        if time.time() - ts > 5:
            self._event("undo window expired")
            return
        from urllib.parse import quote

        result = self._post(f"/ensure?model={quote(model)}&wait_ms=60000")
        self._event(f"undo: ensure {model}: {result.get('status', result)}")
        self._last_unloaded = None

    def action_sweep(self) -> None:
        result = self._post("/sweep")
        n = len(result.get("unloaded", []))
        self._event(f"sweep: {n} evicted")

    def action_reload_config(self) -> None:
        result = self._post("/reload")
        self._event(f"reload: {'ok' if result.get('ok') else result}")
        self.action_refresh()

    def action_palette(self) -> None:
        def chosen(command: str | None) -> None:
            if not command:
                return
            actions = {
                "load": self.action_load_selected,
                "unload": self.action_unload_selected,
                "sweep": self.action_sweep,
                "unload-all": lambda: self._event("unload-all: use the CLI (`curl -X POST :8099/unload-all`)"),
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
        self._event("keys: l load · u unload · z undo · s sweep · r reload · : palette · q quit")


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

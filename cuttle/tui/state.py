"""Controller state → TUI view model.

Pure mapping: every state carries a word (never color-only), supervised
backends read as "on demand" rather than "down", and busy/error are
honest. The app polls; this module decides what the user sees.
"""
from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class BackendRow:
    key: str
    host: str
    backend: str
    state_word: str
    loaded_gb: float
    models: list[str]
    pid: int | None = None
    tint: str = "chroma"


@dataclass
class ViewState:
    rows: dict[str, BackendRow] = field(default_factory=dict)
    decisioning: str = "heuristic"
    error: str | None = None


def _state_word(entry: dict) -> str:
    caps = entry.get("capabilities") or {}
    err = entry.get("error")
    models = entry.get("models") or []
    if err and caps.get("supervise"):
        return "on demand"
    if err:
        return "down"
    if models:
        return "serving"
    if caps.get("supervise"):
        return "on demand"
    return "idle"


def _tint(word: str) -> str:
    return {
        "serving": "chroma",
        "on demand": "abyss",
        "down": "magma",
        "idle": "abyss",
    }.get(word, "chroma")


def summarize(controller_state: dict, router_health: dict) -> ViewState:
    rows: dict[str, BackendRow] = {}
    for key, entry in (controller_state.get("backends") or {}).items():
        word = _state_word(entry)
        models = [m.get("id", "") for m in (entry.get("models") or [])]
        loaded = round(
            sum(float(m.get("size_gb") or 0) for m in (entry.get("models") or [])), 1
        )
        rows[key] = BackendRow(
            key=key,
            host=entry.get("host", key.split("/")[0]),
            backend=entry.get("backend", key.split("/")[-1]),
            state_word=word,
            loaded_gb=loaded,
            models=models,
            pid=entry.get("pid"),
            tint=_tint(word),
        )
    return ViewState(
        rows=rows,
        decisioning=(router_health or {}).get("decisioning", "heuristic"),
        error=None,
    )

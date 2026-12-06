"""Command palette: every action, fuzzy-filterable (k9s muscle memory)."""
from __future__ import annotations

COMMANDS: list[tuple[str, str]] = [
    ("load", "ensure the selected model is loaded (preflight)"),
    ("unload", "unload the selected model (busy-guarded)"),
    ("sweep", "run the idle sweep now"),
    ("unload-all", "unload every evictable model"),
    ("reload", "reload cluster.yaml into the controller"),
    ("top", "jump to the fleet view"),
    ("models", "jump to the models view"),
    ("help", "show keys and commands"),
    ("quit", "leave the TUI"),
]


def command_names() -> list[str]:
    return [name for name, _ in COMMANDS]


def describe(name: str) -> str:
    for cmd, desc in COMMANDS:
        if cmd == name:
            return desc
    return ""


def fuzzy(query: str, commands: list[str] | None = None) -> list[str]:
    """Subsequence match, ranked by compactness; empty query = all."""
    cmds = commands if commands is not None else command_names()
    q = query.strip().lower()
    if not q:
        return cmds
    out: list[str] = []
    for cmd in cmds:
        pos, hits = 0, 0
        for ch in q:
            found = cmd.find(ch, pos)
            if found < 0:
                hits = -1
                break
            hits += found - pos
            pos = found + 1
        if hits >= 0:
            out.append(cmd)
    return sorted(out, key=lambda c: abs(len(c) - len(q)))

"""Node abstraction: label-based placement and join tokens.

Placements may target a named host (`host:`) or a capability selector
(`select:`) that matches host labels — clusters survive renames and move
between machines. Join tokens are single-use and expire; enrollment only
counts after the coordinator can dial back.
"""
from __future__ import annotations

import json
import secrets
import time
from pathlib import Path
from typing import Any

from .schema import Site


def match_hosts(site: Site, select: dict[str, Any]) -> list[str]:
    """Hosts whose labels satisfy every selector entry.

    Exact string match, or a comparison string for numeric host fields
    (memory_gb, ceiling_gb): ">=96", "<64", "==128".
    """
    out: list[str] = []
    for name, host in site.hosts.items():
        labels = {**(host.get("labels") or {}), "memory_gb": host.get("memory_gb"), "os": host.get("os")}
        if all(_matches(labels.get(key), value) for key, value in select.items()):
            out.append(name)
    return out


def _matches(actual: Any, expected: Any) -> bool:
    if actual is None:
        return False
    if isinstance(expected, str):
        import re

        m = re.match(r"^(>=|<=|==|!=|>|<)\s*(-?\d+(?:\.\d+)?)$", expected.strip())
        if m:
            op, rhs = m.group(1), float(m.group(2))
            try:
                a = float(actual)
            except (TypeError, ValueError):
                return False
            return {
                ">=": a >= rhs,
                "<=": a <= rhs,
                "==": a == rhs,
                "!=": a != rhs,
                ">": a > rhs,
                "<": a < rhs,
            }[op]
    return str(actual) == str(expected)


# ── join tokens ────────────────────────────────────────────────────────


def _tokens_path() -> Path:
    return Path.home() / ".cuttle" / "join-tokens.json"


def issue_join_token(ttl_seconds: int = 600) -> str:
    token = f"cuttle-join-{secrets.token_urlsafe(24)}"
    path = _tokens_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError):
        data = {}
    now = time.time()
    for t, meta in list(data.items()):  # prune expired
        if meta.get("expires", 0) < now:
            del data[t]
    data[token] = {"expires": now + ttl_seconds}
    path.write_text(json.dumps(data))
    return token


def verify_join_token(token: str) -> bool:
    """Single-use: valid + unexpired → consumed and True; anything else False."""
    path = _tokens_path()
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError):
        return False
    meta = data.get(token)
    if not meta or meta.get("expires", 0) < time.time():
        data.pop(token, None)
        try:
            path.write_text(json.dumps(data))
        except OSError:
            pass
        return False
    del data[token]
    try:
        path.write_text(json.dumps(data))
    except OSError:
        pass
    return True

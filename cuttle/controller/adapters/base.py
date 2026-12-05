"""Adapter contract for lifecycle-aware backends."""
from __future__ import annotations

import json
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from typing import Any
from urllib.request import ProxyHandler, build_opener

_OPENER = build_opener(ProxyHandler({}))


@dataclass
class BackendModel:
    id: str
    loaded: bool = False
    loading: bool = False
    size_bytes: int = 0
    last_access: float | None = None
    pinned: bool = False
    is_default: bool = False
    raw: dict[str, Any] = field(default_factory=dict)


@dataclass
class BackendActivity:
    used_bytes: int = 0
    max_bytes: int = 0
    active_requests: int = 0
    pressure: str = "ok"
    raw: dict[str, Any] = field(default_factory=dict)


def get_json(url: str, timeout: float = 3.0) -> Any:
    with _OPENER.open(url, timeout=timeout) as resp:
        return json.load(resp)


def post_json(url: str, timeout: float = 180.0) -> Any:
    req = urllib.request.Request(url, method="POST")
    with _OPENER.open(req, timeout=timeout) as resp:
        raw = resp.read()
        return json.loads(raw) if raw else {}


def post_text(url: str, timeout: float = 180.0) -> str:
    """POST an admin endpoint that replies with plain text."""
    req = urllib.request.Request(url, method="POST")
    with _OPENER.open(req, timeout=timeout) as resp:
        return resp.read().decode(errors="replace")


def quote(model_id: str) -> str:
    return urllib.parse.quote(model_id, safe="")

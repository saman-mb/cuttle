"""Ollama adapter — self-managed engine with real load telemetry.

Ollama auto-loads models on request and unloads them on its own idle TTL;
cuttle reads /api/ps for what's resident, /api/tags for what's available,
and can explicitly unload via keep_alive=0.
"""
from __future__ import annotations

import json
import urllib.request
from urllib.request import ProxyHandler, build_opener

from .base import BackendActivity, BackendModel, get_json

BACKEND = "ollama"
SUPPORTS_ENSURE = False
SUPPORTS_UNLOAD = True

_OPENER = build_opener(ProxyHandler({}))


def _api(base: str) -> str:
    """Ollama's API lives at the root; strip a /v1 the config carried."""
    base = base.rstrip("/")
    return base[: -len("/v1")] if base.endswith("/v1") else base


def models(base: str) -> list[BackendModel]:
    root = _api(base)
    tags = get_json(root + "/api/tags", timeout=3)
    try:
        ps = get_json(root + "/api/ps", timeout=3)
    except Exception:  # noqa: BLE001 — ps is optional on older builds
        ps = {}
    loaded = {m.get("model", "") for m in ps.get("models", [])}
    out: list[BackendModel] = []
    for m in tags.get("models", []):
        out.append(
            BackendModel(
                id=m.get("name", ""),
                loaded=m.get("name", "") in loaded,
                size_bytes=int(m.get("size") or 0),
                raw=m,
            )
        )
    return [m for m in out if m.id]


def available(base: str) -> list[str]:
    return [m.id for m in models(base)]


def activity(base: str) -> BackendActivity:
    return BackendActivity()


def unload(base: str, model_id: str) -> None:
    """Explicit unload: keep_alive=0 ends the model's residency now."""
    req = urllib.request.Request(
        f"{_api(base)}/api/generate",
        data=json.dumps({"model": model_id, "keep_alive": 0}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with _OPENER.open(req, timeout=180) as resp:
        resp.read()

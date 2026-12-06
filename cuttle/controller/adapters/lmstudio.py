"""LM Studio adapter — JIT loading with TTL; explicit unload via REST.

Models load on first request (JIT) and stay resident until the idle TTL
expires; cuttle reads /api/v0/models state and can unload explicitly.
"""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json, post_json, quote

BACKEND = "lmstudio"
SUPPORTS_ENSURE = False
SUPPORTS_UNLOAD = True


def _api(base: str) -> str:
    base = base.rstrip("/")
    return base[: -len("/v1")] if base.endswith("/v1") else base


def _is_loaded(entry: dict) -> bool:
    state = entry.get("state") or {}
    if state.get("loaded"):
        return True
    legacy = entry.get("loaded_instances")
    return bool(legacy)


def models(base: str) -> list[BackendModel]:
    data = get_json(_api(base) + "/api/v0/models", timeout=3)
    out: list[BackendModel] = []
    for m in data.get("data", []):
        out.append(BackendModel(id=m.get("id", ""), loaded=_is_loaded(m), raw=m))
    return [m for m in out if m.id]


def available(base: str) -> list[str]:
    return [m.id for m in models(base)]


def activity(base: str) -> BackendActivity:
    return BackendActivity()


def unload(base: str, model_id: str) -> None:
    post_json(f"{_api(base)}/api/v0/models/{quote(model_id)}/unload", timeout=60)

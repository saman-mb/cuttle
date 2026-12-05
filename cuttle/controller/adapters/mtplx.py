"""MTPLX adapter — availability check only (no admin API)."""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json

BACKEND = "mtplx"
SUPPORTS_ENSURE = False
SUPPORTS_UNLOAD = False


def models(base: str) -> list[BackendModel]:
    data = get_json(base.rstrip("/") + "/v1/models", timeout=2)
    return [BackendModel(id=m.get("id", ""), loaded=True, raw=m) for m in data.get("data", [])]


def activity(base: str) -> BackendActivity:
    return BackendActivity()


def available(base: str) -> list[str]:
    return [m.id for m in models(base)]

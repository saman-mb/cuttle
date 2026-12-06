"""vLLM adapter — self-managed single-model-per-process server.

vLLM serves whatever it was launched with; there is no admin load/unload
API. Routing + health only, honest capabilities.
"""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json

BACKEND = "vllm"
SUPPORTS_ENSURE = False
SUPPORTS_UNLOAD = False


def _v1(base: str) -> str:
    base = base.rstrip("/")
    return base if base.endswith("/v1") else base + "/v1"


def models(base: str) -> list[BackendModel]:
    data = get_json(_v1(base) + "/models", timeout=3)
    return [BackendModel(id=m.get("id", ""), loaded=True, raw=m) for m in data.get("data", [])]


def available(base: str) -> list[str]:
    return [m.id for m in models(base)]


def activity(base: str) -> BackendActivity:
    return BackendActivity()

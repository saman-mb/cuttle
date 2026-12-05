"""Generic adapter — any OpenAI-compatible backend with no lifecycle API.

Used for Ollama, vLLM, LM Studio, plain llama.cpp, and unknown backend names.
Models are assumed to auto-load on request, so availability is read from
`/v1/models` and no load/unload is attempted.
"""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json

BACKEND = "generic"
SUPPORTS_ENSURE = False
SUPPORTS_UNLOAD = False


def _v1(base: str) -> str:
    base = base.rstrip("/")
    return base if base.endswith("/v1") else base + "/v1"


def models(base: str) -> list[BackendModel]:
    data = get_json(_v1(base) + "/models", timeout=2)
    return [BackendModel(id=m.get("id", ""), loaded=False, raw=m) for m in data.get("data", [])]


def available(base: str) -> list[str]:
    return [m.id for m in models(base)]


def activity(base: str) -> BackendActivity:
    return BackendActivity()
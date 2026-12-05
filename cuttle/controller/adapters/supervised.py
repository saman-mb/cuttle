"""Supervised adapter — engines cuttle runs as processes (no admin API).

Works for MTPLX, plain `llama-server`, single-model vLLM, headless LM Studio:
anything that is just a process serving an OpenAI-compatible port. Load and
unload are process lifecycle: spawn the rendered command, wait for readiness,
SIGTERM the process group on unload — never while the port has live
connections.
"""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json

BACKEND = "supervised"
SUPPORTS_ENSURE = True
SUPPORTS_UNLOAD = True


def _v1(base: str) -> str:
    base = base.rstrip("/")
    return base if base.endswith("/v1") else base + "/v1"


def models(base: str) -> list[BackendModel]:
    """Whatever the engine currently serves counts as loaded."""
    data = get_json(_v1(base) + "/models", timeout=2)
    return [BackendModel(id=m.get("id", ""), loaded=True, raw=m) for m in data.get("data", [])]


def available(base: str) -> list[str]:
    return [m.id for m in models(base)]


def activity(base: str) -> BackendActivity:
    return BackendActivity()

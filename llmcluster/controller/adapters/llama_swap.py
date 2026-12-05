"""llama-swap adapter — state only; llama-swap swaps models itself."""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json

BACKEND = "llama_swap"
SUPPORTS_ENSURE = False


def models(base: str) -> list[BackendModel]:
    data = get_json(base.rstrip("/") + "/running", timeout=2)
    out = []
    for m in data.get("running", []):
        out.append(
            BackendModel(
                id=m.get("model", ""),
                loaded=m.get("state") == "ready",
                raw=m,
            )
        )
    return out


def activity(base: str) -> BackendActivity:
    return BackendActivity()

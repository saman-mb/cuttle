"""llama-swap adapter — state plus per-model unload via its admin API."""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json, post_text, quote

BACKEND = "llama_swap"
SUPPORTS_ENSURE = False
SUPPORTS_UNLOAD = True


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


def available(base: str) -> list[str]:
    data = get_json(base.rstrip("/") + "/v1/models", timeout=2)
    return [m.get("id", "") for m in data.get("data", [])]


def unload(base: str, model_id: str) -> None:
    post_text(base.rstrip("/") + f"/api/models/unload/{quote(model_id)}", timeout=30)
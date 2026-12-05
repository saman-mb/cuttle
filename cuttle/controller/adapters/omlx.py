"""oMLX adapter — full lifecycle via the admin API."""
from __future__ import annotations

from .base import BackendActivity, BackendModel, get_json, post_json, quote

BACKEND = "omlx"
SUPPORTS_ENSURE = True
SUPPORTS_UNLOAD = True


def models(base: str) -> list[BackendModel]:
    data = get_json(base.rstrip("/") + "/admin/api/models")
    out = []
    for m in data.get("models", []):
        out.append(
            BackendModel(
                id=m.get("id", ""),
                loaded=bool(m.get("loaded")),
                loading=bool(m.get("is_loading")),
                size_bytes=int(m.get("actual_size") or 0)
                or int(m.get("estimated_size") or 0),
                last_access=m.get("last_access"),
                pinned=bool(m.get("pinned")),
                is_default=bool(m.get("is_default")),
                raw=m,
            )
        )
    return out


def activity(base: str) -> BackendActivity:
    data = get_json(base.rstrip("/") + "/admin/api/activity")
    active = data.get("active_models", {})
    return BackendActivity(
        used_bytes=int(active.get("model_memory_used") or 0),
        max_bytes=int(active.get("model_memory_max") or 0),
        active_requests=int(active.get("total_active_requests") or 0),
        pressure=(active.get("memory_pressure") or {}).get("pressure_level", "ok"),
        raw=active,
    )


def available(base: str) -> list[str]:
    return [m.id for m in models(base)]


def load(base: str, model_id: str) -> None:
    post_json(base.rstrip("/") + f"/admin/api/models/{quote(model_id)}/load")


def unload(base: str, model_id: str) -> None:
    post_json(base.rstrip("/") + f"/admin/api/models/{quote(model_id)}/unload")

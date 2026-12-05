"""Lifecycle controller: preflight (ensure/check), idle sweep, state."""
from __future__ import annotations

import time
from datetime import datetime
from typing import Any

from .adapters import ADAPTERS


def _parse_ts(value: Any) -> float | None:
    if value is None:
        return None
    if isinstance(value, (int, float)):
        return float(value)
    s = str(value).strip()
    try:
        return float(s)
    except ValueError:
        pass
    try:
        return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()
    except ValueError:
        return None


class Controller:
    def __init__(self, config: dict[str, Any]):
        self.config = config
        self.models = config.get("models", {})
        self.idle_minutes = float(config.get("idle_minutes", 15))
        self.headroom_gb = float(config.get("headroom_gb", 8))
        self.wait_ms_default = int(config.get("wait_ms", {}).get("normal", 6000))

    # ---- adapters -----------------------------------------------------
    def _adapter(self, backend: str):
        return ADAPTERS.get(backend)

    def _placement_models(self, placement: dict) -> list:
        adapter = self._adapter(placement["backend"])
        if not adapter:
            return []
        return adapter.models(placement["control_url"])

    # ---- state --------------------------------------------------------
    def state(self) -> dict[str, Any]:
        hosts: dict[str, Any] = {}
        for name, model in self.models.items():
            for placement in model.get("placements", []):
                key = f"{placement['host']}/{placement['backend']}"
                entry = hosts.setdefault(
                    key,
                    {
                        "host": placement["host"],
                        "backend": placement["backend"],
                        "control_url": placement["control_url"],
                        "models": [],
                        "error": None,
                    },
                )
                try:
                    loaded = {
                        m.id: m for m in self._placement_models(placement) if m.loaded
                    }
                    entry["models"] = [
                        {"id": mid, "size_gb": round(m.size_bytes / 1024**3, 1)}
                        for mid, m in loaded.items()
                    ]
                except Exception as exc:  # noqa: BLE001
                    entry["error"] = str(exc)
        return {
            "ts": time.time(),
            "idle_minutes": self.idle_minutes,
            "headroom_gb": self.headroom_gb,
            "backends": hosts,
            "models": {
                name: {
                    "memory_gb": m.get("memory_gb"),
                    "placements": [
                        {
                            "host": p["host"],
                            "backend": p["backend"],
                            "model_id": p["model_id"],
                            "manual": p.get("manual", False),
                        }
                        for p in m.get("placements", [])
                    ],
                }
                for name, m in self.models.items()
            },
        }

    # ---- ensure -------------------------------------------------------
    def _ensure_omlx(self, placement: dict, model_id: str, wait_ms: int) -> tuple[int, dict]:
        base = placement["control_url"]
        omlx = self._adapter("omlx")
        models = omlx.models(base)
        target = next((m for m in models if m.id == model_id), None)
        if not target:
            return 404, {"model": model_id, "backend": "omlx", "error": "unknown model"}
        if target.loaded:
            return 200, {"model": model_id, "backend": "omlx", "status": "loaded"}
        if target.loading:
            return 202, {"model": model_id, "backend": "omlx", "status": "loading"}

        act = omlx.activity(base)
        ceiling = act.max_bytes
        need = act.used_bytes + target.size_bytes + int(self.headroom_gb * 1024**3) - ceiling
        evicted: list[str] = []
        if need > 0 and ceiling:
            if act.active_requests > 0:
                return 409, {
                    "model": model_id,
                    "backend": "omlx",
                    "error": "busy: active requests; cannot evict",
                }
            candidates = [
                m for m in models
                if m.loaded and m.id != model_id and not m.pinned and not m.is_default
            ]
            candidates.sort(key=lambda m: _parse_ts(m.last_access) or 0)
            used = act.used_bytes
            for m in candidates:
                if used + target.size_bytes + int(self.headroom_gb * 1024**3) <= ceiling:
                    break
                omlx.unload(base, m.id)
                used -= m.size_bytes
                evicted.append(m.id)

        omlx.load(base, model_id)
        end = time.time() + max(wait_ms, 0) / 1000.0
        while time.time() < end:
            current = next((m for m in omlx.models(base) if m.id == model_id), None)
            if current and current.loaded:
                return 200, {
                    "model": model_id,
                    "backend": "omlx",
                    "status": "loaded",
                    "evicted": evicted,
                }
            if current and not current.loading:
                return 500, {
                    "model": model_id,
                    "backend": "omlx",
                    "status": "failed",
                    "evicted": evicted,
                }
            time.sleep(1)
        return 202, {
            "model": model_id,
            "backend": "omlx",
            "status": "loading",
            "evicted": evicted,
        }

    def ensure(self, model: str, wait_ms: int | None = None, check_only: bool = False) -> tuple[int, dict]:
        if model not in self.models:
            return 404, {"error": f"unknown model {model}"}
        wait = self.wait_ms_default if wait_ms is None else wait_ms
        placements = self.models[model].get("placements", [])
        if not placements:
            return 200, {"model": model, "status": "cloud_or_unmanaged"}

        if check_only:
            errors: list[str] = []
            for placement in placements:
                adapter = self._adapter(placement["backend"])
                if not adapter:
                    continue
                try:
                    loaded = [m.id for m in adapter.models(placement["control_url"]) if m.loaded]
                except Exception as exc:  # noqa: BLE001
                    errors.append(str(exc))
                    continue
                if placement["model_id"] in loaded:
                    return 200, {
                        "model": model,
                        "backend": placement["backend"],
                        "status": "loaded",
                    }
            detail = {"model": model, "status": "unavailable"}
            if errors:
                detail["errors"] = errors
            return 409, detail

        for placement in placements:
            if placement.get("manual"):
                continue
            adapter = self._adapter(placement["backend"])
            if not adapter:
                continue
            if placement["backend"] == "omlx":
                return self._ensure_omlx(placement, placement["model_id"], wait)
            try:
                loaded = [m.id for m in adapter.models(placement["control_url"]) if m.loaded]
            except Exception as exc:  # noqa: BLE001
                return 503, {"model": model, "backend": placement["backend"], "error": str(exc)}
            if placement["model_id"] in loaded:
                return 200, {
                    "model": model,
                    "backend": placement["backend"],
                    "status": "loaded",
                }
            return 409, {
                "model": model,
                "backend": placement["backend"],
                "status": "unavailable",
            }
        return 409, {"model": model, "status": "no_controllable_placement"}

    # ---- sweep --------------------------------------------------------
    def sweep(self, idle_minutes: float | None = None) -> dict[str, Any]:
        idle = self.idle_minutes if idle_minutes is None else idle_minutes
        seen: set[str] = set()
        unloaded: list[dict] = []
        now = time.time()
        for model in self.models.values():
            for placement in model.get("placements", []):
                if placement["backend"] != "omlx":
                    continue
                base = placement["control_url"]
                if base in seen:
                    continue
                seen.add(base)
                omlx = self._adapter("omlx")
                try:
                    act = omlx.activity(base)
                    if act.active_requests > 0:
                        continue
                    for m in omlx.models(base):
                        if not m.loaded or m.pinned or m.is_default:
                            continue
                        ts = _parse_ts(m.last_access)
                        if ts is not None and now - ts > idle * 60:
                            omlx.unload(base, m.id)
                            unloaded.append({"id": m.id, "idle_s": int(now - ts)})
                except Exception as exc:  # noqa: BLE001
                    unloaded.append({"backend": base, "error": str(exc)})
        return {"unloaded": unloaded, "idle_minutes": idle}

    # ---- unload -------------------------------------------------------
    def unload(self, model: str) -> tuple[int, dict]:
        if model not in self.models:
            return 404, {"error": f"unknown model {model}"}
        for placement in self.models[model].get("placements", []):
            if placement["backend"] != "omlx":
                continue
            try:
                self._adapter("omlx").unload(placement["control_url"], placement["model_id"])
                return 200, {"model": model, "status": "unloaded"}
            except Exception as exc:  # noqa: BLE001
                return 500, {"model": model, "error": str(exc)}
        return 409, {"model": model, "error": "no controllable placement"}

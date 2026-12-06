"""Lifecycle controller: preflight (ensure/check), idle sweep, state."""
from __future__ import annotations

import time
from datetime import datetime
from typing import Any

from .adapters import ADAPTERS
from .. import proc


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

    def reload(self, config: dict[str, Any]) -> None:
        """Apply edited site config without restarting the controller."""
        self.config = config
        self.models = config.get("models", {})
        self.idle_minutes = float(config.get("idle_minutes", 15))
        self.headroom_gb = float(config.get("headroom_gb", 8))
        self.wait_ms_default = int(config.get("wait_ms", {}).get("normal", 6000))

    # ---- adapters -----------------------------------------------------
    def _adapter(self, backend: str):
        # Unknown/self-managed backends fall back to the generic adapter:
        # availability is checked, but nothing is loaded or unloaded.
        return ADAPTERS.get(backend) or ADAPTERS["generic"]

    def _adapter_for(self, placement: dict):
        """Kind-aware: supervised placements use the supervised adapter."""
        if self._is_supervised(placement):
            return ADAPTERS["supervised"]
        return self._adapter(placement["backend"])

    def _is_supervised(self, placement: dict) -> bool:
        return placement.get("kind") == "supervised"

    @staticmethod
    def _supervised_name(placement: dict) -> str:
        return f"{placement['host']}-{placement['backend']}"

    @staticmethod
    def _port_busy(port: int) -> bool:
        """True while any TCP connection on the engine port is ESTABLISHED."""
        try:
            import psutil

            try:
                conns = psutil.net_connections(kind="inet")
            except (psutil.AccessDenied, PermissionError):
                conns = None
            if conns is not None:
                for c in conns:
                    if c.status != psutil.CONN_ESTABLISHED:
                        continue
                    if (c.laddr and c.laddr.port == port) or (c.raddr and c.raddr.port == port):
                        return True
                return False
        except ImportError:
            pass
        import subprocess

        out = subprocess.run(
            ["lsof", "-nP", f"-iTCP:{port}", "-sTCP:ESTABLISHED"],
            capture_output=True,
            text=True,
            timeout=5,
        )
        return bool(out.stdout.strip())

    def _placement_models(self, placement: dict) -> list:
        adapter = self._adapter_for(placement)
        return adapter.models(placement["control_url"])

    def _available(self, placement: dict) -> list[str]:
        adapter = self._adapter_for(placement)
        fn = getattr(adapter, "available", None)
        if fn:
            return fn(placement["control_url"])
        return [m.id for m in adapter.models(placement["control_url"]) if m.loaded]

    # ---- state --------------------------------------------------------
    def state(self) -> dict[str, Any]:
        hosts: dict[str, Any] = {}
        for name, model in self.models.items():
            for placement in model.get("placements", []):
                key = f"{placement['host']}/{placement['backend']}"
                adapter = self._adapter_for(placement)
                entry = hosts.setdefault(
                    key,
                    {
                        "host": placement["host"],
                        "backend": placement["backend"],
                        "control_url": placement["control_url"],
                        "models": [],
                        "error": None,
                        "capabilities": (
                            {"load": True, "unload": True, "supervise": True}
                            if self._is_supervised(placement)
                            else {
                                "load": bool(getattr(adapter, "SUPPORTS_ENSURE", False)),
                                "unload": bool(getattr(adapter, "SUPPORTS_UNLOAD", False)),
                                "supervise": False,
                            }
                        ),
                    },
                )
                if self._is_supervised(placement):
                    info = proc.adopt(self._supervised_name(placement))
                    entry["pid"] = info.pid if info else None
                    entry["uptime_s"] = int(time.time() - info.started_ts) if info else 0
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
    def _ensure_supervised(self, placement: dict, wait_ms: int) -> tuple[int, dict]:
        """Spawn/verify a supervised engine process serving this model.

        One process per backend definition: if it is already serving the
        target, done; if it is serving something else, stop it (guarded by
        the live-connection check) and start the target; if it is down, start
        it. Adopt-on-restart means a daemon crash never reloads weights.
        """
        import shlex

        base = placement["control_url"]
        port = int(placement["port"])
        model_id = placement["model_id"]
        name = self._supervised_name(placement)

        # A failed probe is NOT evidence the engine is down or wrong: a
        # healthy idle engine whose /v1/models call flaked must never be
        # stopped and reloaded. Only a SUCCESSFUL probe that lists other
        # models justifies a guarded swap.
        probe_ok = True
        try:
            avail = self._adapter("supervised").available(base)
        except Exception:  # noqa: BLE001
            avail, probe_ok = [], False

        if probe_ok and model_id in avail:
            info = proc.adopt(name)
            return 200, {
                "model": model_id,
                "backend": placement["backend"],
                "status": "loaded",
                "pid": info.pid if info else None,
            }

        # Process up but (verified) serving another model → guarded swap.
        # A process that is up with a failed probe falls through to the
        # readiness poll without touching it.
        if proc.running(name) and probe_ok and avail:
            if self._port_busy(port):
                return 409, {
                    "model": model_id,
                    "backend": placement["backend"],
                    "error": "busy: live connections on the engine port; refusing to swap",
                }
            proc.stop(name)
            time.sleep(1)

        if not proc.running(name):
            command = placement["command"].format(model_id=model_id, port=port)
            argv = shlex.split(command)
            proc.spawn(name, argv)

        deadline = time.time() + max(wait_ms, 3000) / 1000.0
        while time.time() < deadline:
            try:
                if model_id in self._adapter("supervised").available(base):
                    proc.refresh_meta(name)  # exec-wrappers rewrite cmdline
                    info = proc.adopt(name)
                    return 200, {
                        "model": model_id,
                        "backend": placement["backend"],
                        "status": "loaded",
                        "pid": info.pid if info else None,
                    }
            except Exception:  # noqa: BLE001
                pass
            if not proc.running(name):
                log_tail = ""
                try:
                    log_path = proc.run_dir() / f"{name}.log"
                    log_tail = log_path.read_text(errors="replace")[-400:]
                except OSError:
                    pass
                return 500, {
                    "model": model_id,
                    "backend": placement["backend"],
                    "status": "failed",
                    "error": f"engine process exited during startup: {log_tail}",
                }
            time.sleep(0.5)
        return 202, {"model": model_id, "backend": placement["backend"], "status": "loading"}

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
        evicted: list[str] = []

        # Per-model active request check: find which models are busy.
        busy_models: list[str] = []
        for am in act.raw.get("models", []):
            if int(am.get("active_requests", 0)) > 0:
                busy_models.append(am.get("id", ""))

        # Solo-model detection: target needs >60% of the ceiling.
        # Generic: works for any model on any host, not just GLM-5.3 on a Studio.
        solo = target.size_bytes > ceiling * 0.6 if ceiling else False

        if solo:
            # Solo models require ALL memory. Refuse if anything is active.
            if busy_models:
                return 409, {
                    "model": model_id,
                    "backend": "omlx",
                    "error": "busy: solo model requires all memory; other models have active requests",
                    "busy_models": busy_models,
                }
            # Unload ALL other non-pinned, non-default models.
            for m in models:
                if m.loaded and m.id != model_id and not m.pinned and not m.is_default:
                    try:
                        omlx.unload(base, m.id)
                        evicted.append(m.id)
                    except Exception:
                        pass
            # Give the OS a moment to actually free the memory.
            time.sleep(2)
        else:
            # Non-solo: evict only what's needed to fit, oldest first.
            need = act.used_bytes + target.size_bytes + int(self.headroom_gb * 1024**3) - ceiling
            if need > 0 and ceiling:
                if busy_models:
                    return 409, {
                        "model": model_id,
                        "backend": "omlx",
                        "error": "busy: active requests on other models; cannot evict",
                        "busy_models": busy_models,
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
                    try:
                        omlx.unload(base, m.id)
                        used -= m.size_bytes
                        evicted.append(m.id)
                    except Exception:
                        pass

        try:
            omlx.load(base, model_id)
        except Exception as exc:
            return 500, {"model": model_id, "backend": "omlx", "status": "failed", "evicted": evicted, "error": str(exc)}
        end = time.time() + max(wait_ms, 0) / 1000.0
        while time.time() < end:
            current = next((m for m in omlx.models(base) if m.id == model_id), None)
            if current and current.loaded:
                return 200, {
                    "model": model_id,
                    "backend": "omlx",
                    "status": "loaded",
                    "evicted": evicted,
                    "solo": solo,
                }
            if current and not current.loading:
                return 500, {
                    "model": model_id,
                    "backend": "omlx",
                    "status": "failed",
                    "evicted": evicted,
                    "solo": solo,
                }
            time.sleep(1)
        return 202, {
            "model": model_id,
            "backend": "omlx",
            "status": "loading",
            "evicted": evicted,
            "solo": solo,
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
                adapter = self._adapter_for(placement)
                try:
                    avail = self._available(placement)
                except Exception as exc:  # noqa: BLE001
                    errors.append(str(exc))
                    continue
                if placement["model_id"] in avail:
                    status = "loaded" if any(
                        m.id == placement["model_id"] and m.loaded
                        for m in adapter.models(placement["control_url"])
                    ) else "available"
                    return 200, {
                        "model": model,
                        "backend": placement["backend"],
                        "status": status,
                    }
            detail = {"model": model, "status": "unavailable"}
            if errors:
                detail["errors"] = errors
            return 409, detail

        for placement in placements:
            if placement.get("manual"):
                continue
            if self._is_supervised(placement):
                return self._ensure_supervised(placement, wait)
            adapter = self._adapter_for(placement)
            if placement["backend"] == "omlx":
                return self._ensure_omlx(placement, placement["model_id"], wait)
            try:
                avail = self._available(placement)
            except Exception as exc:  # noqa: BLE001
                return 503, {"model": model, "backend": placement["backend"], "error": str(exc)}
            if placement["model_id"] in avail:
                try:
                    loaded = any(
                        m.id == placement["model_id"] and m.loaded
                        for m in adapter.models(placement["control_url"])
                    )
                except Exception:  # noqa: BLE001
                    loaded = False
                return 200, {
                    "model": model,
                    "backend": placement["backend"],
                    "status": "loaded" if loaded else "available",
                }
            return 409, {
                "model": model,
                "backend": placement["backend"],
                "status": "unavailable",
                "error": f"{placement['backend']} does not list model {placement['model_id']}",
            }
        return 409, {"model": model, "status": "no_controllable_placement", "error": "no backend can load this model"}

    # ---- sweep --------------------------------------------------------
    def sweep(self, idle_minutes: float | None = None) -> dict[str, Any]:
        idle = self.idle_minutes if idle_minutes is None else idle_minutes
        seen: set[tuple[str, str]] = set()
        unloaded: list[dict] = []
        now = time.time()

        id_map: dict[tuple[str, str], tuple[str, Any]] = {}
        for name, model in self.models.items():
            for p in model.get("placements", []):
                id_map[(p["backend"], p["model_id"])] = (name, model.get("memory_gb"))

        for model in self.models.values():
            for placement in model.get("placements", []):
                backend = placement["backend"]
                base = placement["control_url"]
                if (backend, base) in seen:
                    continue
                seen.add((backend, base))

                # Supervised engines have no idle telemetry: they are never
                # idle-swept (kept loaded by design; unload via API).
                if self._is_supervised(placement):
                    continue

                adapter = self._adapter(backend)
                if not adapter or not getattr(adapter, "SUPPORTS_UNLOAD", False):
                    continue

                if backend == "llama_swap":
                    # Swappable backend: no idle telemetry, but models reload on
                    # demand, so an explicit sweep may evict what is loaded.
                    try:
                        for m in adapter.models(base):
                            if not m.loaded:
                                continue
                            adapter.unload(base, m.id)
                            name, mem = id_map.get((backend, m.id), (m.id, None))
                            unloaded.append({"id": m.id, "model": name, "memory_gb": mem, "reason": "swappable"})
                    except Exception as exc:  # noqa: BLE001
                        unloaded.append({"backend": base, "error": str(exc)})
                    continue

                if backend != "omlx":
                    continue
                omlx = adapter
                try:
                    act = omlx.activity(base)
                    # Per-model busy check: never sweep a model with active requests.
                    busy_ids: set[str] = {
                        am.get("id", "")
                        for am in act.raw.get("models", [])
                        if int(am.get("active_requests", 0)) > 0
                    }
                    if busy_ids:
                        continue
                    for m in omlx.models(base):
                        if not m.loaded or m.pinned or m.is_default:
                            continue
                        if m.id in busy_ids:
                            continue
                        ts = _parse_ts(m.last_access)
                        if ts is not None and now - ts > idle * 60:
                            try:
                                omlx.unload(base, m.id)
                                name, mem = id_map.get((backend, m.id), (m.id, None))
                                unloaded.append({"id": m.id, "model": name, "memory_gb": mem, "idle_s": int(now - ts)})
                            except Exception as exc:  # noqa: BLE001
                                unloaded.append({"id": m.id, "error": str(exc)})
                except Exception as exc:  # noqa: BLE001
                    unloaded.append({"backend": base, "error": str(exc)})
        return {"unloaded": unloaded, "idle_minutes": idle}

    # ---- unload all ---------------------------------------------------
    def unload_all(self) -> dict[str, Any]:
        """Evict every evictable model. Busy oMLX models and pinned models are kept."""
        seen: set[tuple[str, str]] = set()
        unloaded: list[dict] = []
        busy: list[dict] = []
        skipped: list[dict] = []
        errors: list[dict] = []

        id_map: dict[tuple[str, str], tuple[str, Any]] = {}
        for name, model in self.models.items():
            for p in model.get("placements", []):
                id_map[(p["backend"], p["model_id"])] = (name, model.get("memory_gb"))

        for model in self.models.values():
            for placement in model.get("placements", []):
                backend = placement["backend"]
                base = placement["control_url"]
                if (backend, base) in seen:
                    continue
                seen.add((backend, base))

                if self._is_supervised(placement):
                    # Supervised engines: process stop, busy-guarded. They
                    # are excluded from idle sweeps (no idle telemetry) but
                    # unload_all must free them.
                    proc_name = self._supervised_name(placement)
                    if not proc.running(proc_name):
                        continue
                    site_name, site_mem = id_map.get(
                        (backend, placement["model_id"]), (placement["model_id"], None)
                    )
                    if self._port_busy(int(placement["port"])):
                        busy.append(
                            {
                                "id": placement["model_id"],
                                "model": site_name,
                                "reason": "live connections on the engine port",
                            }
                        )
                        continue
                    proc.stop(proc_name)
                    unloaded.append(
                        {
                            "id": placement["model_id"],
                            "model": site_name,
                            "memory_gb": site_mem,
                            "backend": backend,
                        }
                    )
                    continue

                adapter = self._adapter(backend)
                if not getattr(adapter, "SUPPORTS_UNLOAD", False):
                    continue

                try:
                    loaded = [m for m in adapter.models(base) if m.loaded]
                except Exception as exc:  # noqa: BLE001
                    errors.append({"backend": base, "error": str(exc)})
                    continue

                active: dict[str, int] = {}
                if backend == "omlx":
                    try:
                        act = adapter.activity(base)
                        active = {
                            am.get("id", ""): int(am.get("active_requests", 0))
                            for am in act.raw.get("models", [])
                        }
                    except Exception as exc:  # noqa: BLE001
                        errors.append({"backend": base, "error": str(exc)})
                        continue

                for m in loaded:
                    name, site_mem = id_map.get((backend, m.id), (m.id, None))
                    mem = round(m.size_bytes / 1024**3, 2) if m.size_bytes else site_mem
                    if backend == "omlx" and (m.pinned or m.is_default):
                        skipped.append({"id": m.id, "model": name, "reason": "pinned" if m.pinned else "default"})
                        continue
                    if active.get(m.id, 0) > 0:
                        busy.append({"id": m.id, "model": name, "active_requests": active[m.id]})
                        continue
                    try:
                        adapter.unload(base, m.id)
                        unloaded.append({"id": m.id, "model": name, "memory_gb": mem, "backend": backend})
                    except Exception as exc:  # noqa: BLE001
                        errors.append({"id": m.id, "model": name, "error": str(exc)})

        freed = sum(u.get("memory_gb") or 0 for u in unloaded)
        return {
            "unloaded": unloaded,
            "busy": busy,
            "skipped": skipped,
            "errors": errors,
            "freed_gb": round(freed, 2),
        }

    # ---- unload -------------------------------------------------------
    def unload(self, model: str) -> tuple[int, dict]:
        if model not in self.models:
            return 404, {"error": f"unknown model {model}"}
        for placement in self.models[model].get("placements", []):
            if self._is_supervised(placement):
                name = self._supervised_name(placement)
                if not proc.running(name):
                    return 200, {"model": model, "status": "not_loaded"}
                if self._port_busy(int(placement["port"])):
                    return 409, {
                        "model": model,
                        "error": "busy: live connections on the engine port; refusing to unload",
                    }
                proc.stop(name)
                return 200, {"model": model, "status": "unloaded", "backend": placement["backend"]}
            adapter = self._adapter(placement["backend"])
            if not adapter or not getattr(adapter, "SUPPORTS_UNLOAD", False):
                continue
            base = placement["control_url"]

            if placement["backend"] != "omlx":
                # Backends without an activity API (llama-swap): unload only
                # if the model is actually running; the backend stops it.
                try:
                    loaded = [m.id for m in adapter.models(base) if m.loaded]
                except Exception as exc:  # noqa: BLE001
                    return 503, {
                        "model": model,
                        "error": f"cannot verify model state; refusing to unload ({exc})",
                    }
                if placement["model_id"] not in loaded:
                    return 200, {"model": model, "status": "not_loaded"}
                try:
                    adapter.unload(base, placement["model_id"])
                    return 200, {"model": model, "status": "unloaded", "backend": placement["backend"]}
                except Exception as exc:  # noqa: BLE001
                    return 500, {"model": model, "error": str(exc)}
            omlx = adapter

            # Guard: never unload a model with active requests.
            # FAIL CLOSED: if we can't check activity, refuse to unload.
            try:
                m = next(
                    (m for m in omlx.models(base) if m.id == placement["model_id"] and m.loaded),
                    None,
                )
                if not m:
                    return 200, {"model": model, "status": "not_loaded", "backend": "omlx"}
                if m:
                    act = omlx.activity(base)
                    for am in act.raw.get("models", []):
                        if am.get("id") == placement["model_id"]:
                            if int(am.get("active_requests", 0)) > 0:
                                return 409, {
                                    "model": model,
                                    "error": "busy: model has active requests; refusing to unload",
                                    "active_requests": am.get("active_requests"),
                                }
                            break
                    else:
                        # Model not found in activity data — it might have
                        # just started. Check global count as fallback.
                        if act.active_requests > 0:
                            return 409, {
                                "model": model,
                                "error": "busy: global active requests present; refusing to unload",
                                "active_requests": act.active_requests,
                            }
            except Exception as exc:
                return 503, {
                    "model": model,
                    "error": f"cannot verify model is idle; refusing to unload ({exc})",
                }

            try:
                omlx.unload(base, placement["model_id"])
                return 200, {"model": model, "status": "unloaded"}
            except Exception as exc:  # noqa: BLE001
                return 500, {"model": model, "error": str(exc)}
        return 409, {"model": model, "error": "no controllable placement: backend cannot unload models"}

"""The node agent: fingerprint, slice store, token-gated endpoints.

Runs on every enrolled machine. The coordinator dials it with the
join-issued token; the agent never exposes anything without it. The
request data plane (engine proxying) rides these same authenticated
endpoints.
"""
from __future__ import annotations

import json
from pathlib import Path
from typing import Any, Callable

from aiohttp import web

from .probe import detect_backends, detect_chip, detect_memory_gb

AGENT_PORT = 8100


def slice_path() -> Path:
    return Path.home() / ".cuttle" / "agent" / "slice.json"


def load_slice() -> dict[str, Any]:
    try:
        return json.loads(slice_path().read_text())
    except (OSError, ValueError):
        return {}


def save_slice(slice_: dict[str, Any]) -> None:
    slice_path().parent.mkdir(parents=True, exist_ok=True)
    slice_path().write_text(json.dumps(slice_, indent=2))


def default_fingerprint() -> dict[str, Any]:
    return {
        "os": detect_chip() and __import__("platform").system().lower(),
        "chip": detect_chip(),
        "memory_gb": detect_memory_gb(),
        "backends": detect_backends(),
    }


@web.middleware
async def _token_gate(request: web.Request, handler):
    if request.path == "/healthz":
        return await handler(request)
    token = request.headers.get("X-Cuttle-Token", "")
    if token != request.app["token"]:
        return web.json_response({"error": "unauthorized"}, status=401)
    return await handler(request)


def make_agent_app(
    token: str,
    fingerprint: Callable[[], dict[str, Any]] | None = None,
) -> web.Application:
    app = web.Application(middlewares=[_token_gate])
    app["token"] = token
    fp = fingerprint or default_fingerprint

    async def healthz(request: web.Request) -> web.Response:
        return web.json_response({"status": "ok", "role": "agent"})

    async def get_fingerprint(request: web.Request) -> web.Response:
        return web.json_response(fp())

    async def get_slice(request: web.Request) -> web.Response:
        data = load_slice()
        if not data:
            return web.json_response({"error": "no slice — join first"}, status=404)
        return web.json_response(data)

    async def put_slice(request: web.Request) -> web.Response:
        save_slice(await request.json())
        return web.json_response({"ok": True})

    app.router.add_get("/healthz", healthz)
    app.router.add_get("/fingerprint", get_fingerprint)
    app.router.add_get("/slice", get_slice)
    app.router.add_post("/slice", put_slice)
    return app


def run_agent(token: str, host: str = "0.0.0.0", port: int = AGENT_PORT) -> None:
    """Foreground agent service (`cuttle agent run`)."""
    app = make_agent_app(token=token)
    print(f"cuttle agent on {host}:{port} — token-gated, slice from ~/.cuttle/agent/slice.json")
    web.run_app(app, host=host, port=port, print=None)


async def join(
    coordinator_url: str,
    token: str,
    name: str,
    host: str = "0.0.0.0",
    port: int = AGENT_PORT,
) -> tuple[int, dict[str, Any]]:
    """Register with the coordinator. The coordinator verifies the token,
    dials this machine back, and returns our config slice."""
    import platform

    import aiohttp

    advertise = f"http://127.0.0.1:{port}"  # coordinator rewrites to our source IP
    body = {
        "token": token,
        "name": name,
        "advertise_url": advertise,
        "entry": {
            "os": platform.system().lower(),
            "memory_gb": detect_memory_gb(),
            "labels": {},
            "backend": {},  # the coordinator fills backends from fingerprint
        },
        "fingerprint": default_fingerprint(),
    }
    async with aiohttp.ClientSession() as session:
        async with session.post(
            f"{coordinator_url.rstrip('/')}/node/join", json=body, timeout=aiohttp.ClientTimeout(total=20)
        ) as resp:
            payload = await resp.json()
            return resp.status, payload

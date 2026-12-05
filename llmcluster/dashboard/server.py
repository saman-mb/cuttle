"""Dashboard — cluster status, memory map, actions, route test."""
from __future__ import annotations

import asyncio
import json
import os
import subprocess
import time
from pathlib import Path
from typing import Any

import aiohttp
from aiohttp import web
import jinja2

from .config import (
    ConfigError,
    dump_config,
    parse_and_validate,
    read_config,
    structure_changed,
    write_config,
)

TEMPLATES_DIR = Path(__file__).parent / "templates"
STATIC_DIR = Path(__file__).parent / "static"


class Dashboard:
    def __init__(
        self,
        controller_url: str,
        litellm_url: str,
        router_url: str,
        site_path: str | None = None,
    ):
        self.controller_url = controller_url.rstrip("/")
        self.litellm_url = litellm_url.rstrip("/")
        self.router_url = router_url.rstrip("/")
        self.site_path = site_path
        self._session: aiohttp.ClientSession | None = None
        self._site_models: dict[str, Any] = {}
        self._site_routing: dict[str, Any] = {}
        self._site_hosts: dict[str, Any] = {}
        self._gateway_key: str = "sk-local-gateway"
        self.jinja = jinja2.Environment(
            loader=jinja2.FileSystemLoader(str(TEMPLATES_DIR)),
            autoescape=True,
        )

    async def _get_session(self) -> aiohttp.ClientSession:
        if self._session is None or self._session.closed:
            self._session = aiohttp.ClientSession()
        return self._session

    def load_site_models(self) -> None:
        if not self.site_path or not os.path.exists(self.site_path):
            return
        import yaml
        with open(self.site_path) as fh:
            data = yaml.safe_load(fh) or {}
        self._site_models = data.get("models", {})
        self._site_routing = data.get("routing", {})
        self._site_hosts = data.get("hosts", {})
        self._gateway_key = (data.get("gateway") or {}).get("master_key", "sk-local-gateway")

    # ── data gathering ────────────────────────────────────────────
    async def get_state(self) -> dict[str, Any]:
        session = await self._get_session()
        state: dict[str, Any] = {"ts": time.time(), "hosts": {}, "router": None, "models": []}

        try:
            async with session.get(f"{self.controller_url}/state", timeout=aiohttp.ClientTimeout(total=3)) as resp:
                if resp.status == 200:
                    ctrl = await resp.json()
                    state["hosts"] = ctrl.get("backends", {})
                    state["idle_minutes"] = ctrl.get("idle_minutes", 15)
        except Exception:
            state["controller"] = "unreachable"

        try:
            async with session.get(f"{self.router_url}/healthz", timeout=aiohttp.ClientTimeout(total=3)) as resp:
                if resp.status == 200:
                    state["router"] = await resp.json()
        except Exception:
            state["router"] = None

        try:
            auth_headers = {"Authorization": f"Bearer {self._gateway_key}"}
            async with session.get(
                f"{self.litellm_url}/v1/models",
                headers=auth_headers,
                timeout=aiohttp.ClientTimeout(total=3),
            ) as resp:
                if resp.status == 200:
                    data = await resp.json()
                    state["models"] = [m.get("id", "") for m in data.get("data", [])]
        except Exception:
            state["models"] = []

        return state

    # ── actions ───────────────────────────────────────────────────
    async def action(self, name: str, payload: dict[str, Any]) -> dict[str, Any]:
        session = await self._get_session()
        if name == "unload":
            model = payload.get("model", "")
            async with session.post(
                f"{self.controller_url}/unload",
                params={"model": model},
                timeout=aiohttp.ClientTimeout(total=10),
            ) as resp:
                return {"status": resp.status, "body": await resp.json()}
        elif name == "ensure":
            model = payload.get("model", "")
            wait = payload.get("wait_ms", 6000)
            async with session.post(
                f"{self.controller_url}/ensure",
                params={"model": model, "wait_ms": str(wait)},
                timeout=aiohttp.ClientTimeout(total=max(wait / 1000, 10) + 5),
            ) as resp:
                return {"status": resp.status, "body": await resp.json()}
        elif name == "sweep":
            idle = payload.get("idle_minutes", 0)
            async with session.post(
                f"{self.controller_url}/sweep",
                params={"idle_minutes": str(idle)},
                timeout=aiohttp.ClientTimeout(total=30),
            ) as resp:
                return {"status": resp.status, "body": await resp.json()}
        elif name == "route-test":
            prompt = payload.get("prompt", "")
            async with session.post(
                f"{self.router_url}/route",
                json={"prompt": prompt},
                timeout=aiohttp.ClientTimeout(total=15),
            ) as resp:
                return {"status": resp.status, "body": await resp.json()}
        elif name == "mtplx-start":
            try:
                proc = subprocess.Popen(
                    [
                        os.path.expanduser("~/.mtplx/bin/mtplx"), "serve",
                        "--model", payload.get("model", ""),
                        "--host", "127.0.0.1", "--port", "8004",
                        "--no-auth", "--yes",
                    ],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                return {"status": 202, "body": {"pid": proc.pid, "message": "starting"}}
            except Exception as exc:
                return {"status": 500, "body": {"error": str(exc)}}
        return {"status": 400, "body": {"error": f"unknown action {name}"}}

    # ── config ───────────────────────────────────────────────────
    async def reload_services(self) -> dict[str, Any]:
        session = await self._get_session()
        out: dict[str, Any] = {}
        for name, url in (("router", self.router_url), ("controller", self.controller_url)):
            try:
                async with session.post(f"{url}/reload", timeout=aiohttp.ClientTimeout(total=10)) as resp:
                    out[name] = {"status": resp.status, "body": await resp.json()}
            except Exception as exc:  # noqa: BLE001
                out[name] = {"status": 0, "error": str(exc)}
        return out

    async def save_config(self, text: str) -> dict[str, Any]:
        if not self.site_path:
            raise ConfigError(["dashboard started without --site; editing is unavailable"])
        old = read_config(self.site_path)
        data = parse_and_validate(self.site_path, text)
        backup = write_config(self.site_path, text)
        self.load_site_models()
        return {
            "ok": True,
            "backup": backup,
            "restart_required": structure_changed(old["data"], data),
            "reloads": await self.reload_services(),
        }

    async def save_tiers(self, tiers: dict[str, list[str]]) -> dict[str, Any]:
        cfg = read_config(self.site_path)
        data = cfg["data"]
        data.setdefault("routing", {})["tiers"] = tiers
        return await self.save_config(dump_config(data))

    async def save_policy(self, policy: dict[str, Any]) -> dict[str, Any]:
        allowed = {
            "idle_minutes", "headroom_gb", "default_tier", "overflow",
            "hysteresis_confidence", "fail_open",
        }
        cfg = read_config(self.site_path)
        data = cfg["data"]
        current = data.setdefault("routing", {}).setdefault("policy", {})
        for key, value in policy.items():
            if key in allowed:
                current[key] = value
        return await self.save_config(dump_config(data))


# ── handlers ──────────────────────────────────────────────────────

async def handle_index(request: web.Request) -> web.Response:
    dash: Dashboard = request.app["dashboard"]
    state = await dash.get_state()
    models_meta = dash._site_models
    template = dash.jinja.get_template("index.html")
    html = template.render(state=state, models_meta=models_meta)
    return web.Response(text=html, content_type="text/html")


async def handle_api_state(request: web.Request) -> web.Response:
    dash: Dashboard = request.app["dashboard"]
    dash.load_site_models()
    state = await dash.get_state()
    state["models_meta"] = dash._site_models
    state["routing"] = dash._site_routing
    state["site_hosts"] = dash._site_hosts
    return web.json_response(state)


async def handle_api_action(request: web.Request) -> web.Response:
    dash: Dashboard = request.app["dashboard"]
    body = await request.json()
    name = request.match_info["name"]
    try:
        result = await dash.action(name, body)
    except Exception as exc:  # noqa: BLE001
        result = {"status": 502, "body": {"error": f"{type(exc).__name__}: {exc}"}}
    return web.json_response(result, status=result.get("status", 200))


async def handle_api_config(request: web.Request) -> web.Response:
    dash: Dashboard = request.app["dashboard"]
    if not dash.site_path:
        return web.json_response({"errors": ["dashboard started without --site"]}, status=400)
    try:
        cfg = read_config(dash.site_path)
    except ConfigError as exc:
        return web.json_response({"errors": exc.errors}, status=400)
    return web.json_response(cfg)


async def _save(request: web.Request, operation) -> web.Response:
    dash: Dashboard = request.app["dashboard"]
    if not dash.site_path:
        return web.json_response({"errors": ["dashboard started without --site"]}, status=400)
    body = await request.json()
    try:
        result = await operation(dash, body)
    except ConfigError as exc:
        return web.json_response({"errors": exc.errors}, status=400)
    except OSError as exc:
        return web.json_response({"errors": [f"cannot write site.yaml: {exc}"]}, status=500)
    return web.json_response(result)


async def handle_api_config_save(request: web.Request) -> web.Response:
    return await _save(request, lambda dash, body: dash.save_config(body.get("yaml", "")))


async def handle_api_tiers(request: web.Request) -> web.Response:
    return await _save(request, lambda dash, body: dash.save_tiers(body.get("tiers", {})))


async def handle_api_policy(request: web.Request) -> web.Response:
    return await _save(request, lambda dash, body: dash.save_policy(body.get("policy", {})))


async def handle_api_config_validate(request: web.Request) -> web.Response:
    dash: Dashboard = request.app["dashboard"]
    if not dash.site_path:
        return web.json_response({"errors": ["dashboard started without --site"]}, status=400)
    body = await request.json()
    try:
        parse_and_validate(dash.site_path, body.get("yaml", ""))
    except ConfigError as exc:
        return web.json_response({"errors": exc.errors}, status=400)
    return web.json_response({"ok": True})


def create_app(
    controller_url: str,
    litellm_url: str,
    router_url: str,
    site_path: str | None = None,
) -> web.Application:
    dash = Dashboard(controller_url, litellm_url, router_url, site_path)
    dash.load_site_models()
    app = web.Application()
    app["dashboard"] = dash

    app.router.add_get("/", handle_index)
    app.router.add_get("/api/state", handle_api_state)
    app.router.add_get("/api/config", handle_api_config)
    app.router.add_post("/api/config", handle_api_config_save)
    app.router.add_post("/api/config/validate", handle_api_config_validate)
    app.router.add_post("/api/config/tiers", handle_api_tiers)
    app.router.add_post("/api/config/policy", handle_api_policy)
    app.router.add_post("/api/action/{name}", handle_api_action)
    app.router.add_static("/static/", STATIC_DIR)

    return app


def run_dashboard(
    controller_url: str = "http://127.0.0.1:8099",
    litellm_url: str = "http://127.0.0.1:4000",
    router_url: str = "http://127.0.0.1:4000",
    site_path: str | None = None,
    host: str = "127.0.0.1",
    port: int = 8080,
):
    app = create_app(controller_url, litellm_url, router_url, site_path)
    print(f"llmcluster dashboard on {host}:{port}", flush=True)
    web.run_app(app, host=host, port=port, print=None)

"""Router service — transparent proxy at :4000 with auto-routing.

- POST /v1/chat/completions with model:"auto" → classify → preflight →
  rewrite → forward to LiteLLM (transparent streaming, x-served-model header)
- POST /route → decision only (no completion forwarded)
- Everything else → pass through to LiteLLM untouched
- GET /healthz → status + counters
- Decision log → JSONL file
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import os
import time
from pathlib import Path
from typing import Any

import aiohttp
from aiohttp import web

from .config import routing_config
from ..schema import SiteError, load_and_validate


class Router:
    def __init__(self, config: dict[str, Any], litellm_url: str, port: int = 4000):
        self.config = config
        self.litellm_url = litellm_url.rstrip("/")
        self.port = port
        self.controller_url = os.environ.get(
            "CONTROLLER_URL", config["controller_url"]
        ).rstrip("/")
        self.decisioning_url = (
            os.environ.get("DECISIONING_URL")
            or config.get("decisioning_url")
            or config.get("classifier_url")
            or ""
        ).rstrip("/")
        self.decisioning_model = (
            config.get("decisioning_model") or config.get("classifier_model") or ""
        )
        self.decisioning_api_key = config.get("decisioning_api_key", "")
        self.decisioning_api_key_env = config.get("decisioning_api_key_env", "")
        self._decisioning_state: str | None = None
        self.tier_order = config["tier_order"]
        self.tiers = config["tiers"]
        self.criteria = config["criteria"]
        self.default_tier = config["default_tier"]
        self.wait_ms = config["wait_ms"]
        self.fail_open = config["fail_open"]

        self.counters: dict[str, int] = {
            "requests_total": 0,
            "auto_routed": 0,
            "passthrough": 0,
            "preflight_ensure": 0,
            "preflight_skip": 0,
            "fallbacks_used": 0,
        }
        self.preflight_latencies: list[float] = []
        self._session: aiohttp.ClientSession | None = None
        self.decision_log_path = Path(
            os.environ.get("CUTTLE_DECISION_LOG", "/tmp/cuttle-decisions.jsonl")
        )

    def apply_config(self, config: dict[str, Any]) -> None:
        """Swap routing rules in place so edits apply without a restart."""
        self.config = config
        self.tier_order = config["tier_order"]
        self.tiers = config["tiers"]
        self.criteria = config["criteria"]
        self.default_tier = config["default_tier"]
        self.wait_ms = config["wait_ms"]
        self.fail_open = config["fail_open"]
        self.decisioning_url = (
            os.environ.get("DECISIONING_URL")
            or config.get("decisioning_url")
            or config.get("classifier_url")
            or ""
        ).rstrip("/")
        self.decisioning_model = (
            config.get("decisioning_model") or config.get("classifier_model") or ""
        )
        self.decisioning_api_key = config.get("decisioning_api_key", "")
        self.decisioning_api_key_env = config.get("decisioning_api_key_env", "")

    async def _get_session(self) -> aiohttp.ClientSession:
        if self._session is None or self._session.closed:
            self._session = aiohttp.ClientSession()
        return self._session

    # ── classification ────────────────────────────────────────────
    HEAVY_KEYWORDS = (
        "architect",
        "design",
        "strateg",
        "research",
        "refactor",
        "migrat",
        "synthesi",
        "trade-off",
        "cross-repo",
        "novel",
    )

    def _heuristic(self, prompt: str) -> str:
        """Length + keyword fallback when no decisioning model answers."""
        text = prompt.lower()
        words = len(text.split())
        live = [t for t in self.tier_order if self.tiers.get(t)]
        if any(k in text for k in self.HEAVY_KEYWORDS) or words > 120:
            for name in ("extreme", "heavy"):
                if name in live:
                    return name
            return live[-1] if live else self.default_tier
        if words <= 5:
            return live[0] if live else self.default_tier
        return self.default_tier

    def _decisioning_key(self) -> str:
        """Direct key, or resolved from the named env var."""
        if self.decisioning_api_key:
            return self.decisioning_api_key
        if self.decisioning_api_key_env:
            return os.environ.get(self.decisioning_api_key_env, "")
        return ""

    async def _classify_structured(self, prompt: str) -> tuple[str, float] | None:
        """Standard OpenAI chat completions with JSON output.

        Works against any OpenAI-compatible decisioning model — a small
        local GGUF or a cheap cloud model. Returns None on any failure so
        the caller falls back to the heuristic.
        """
        criteria_text = "\n".join(
            f"- {tier}: {desc}" for tier, desc in self.criteria.items()
        )
        instruction = (
            "Classify the user request into exactly one tier. Pick the "
            f"smallest tier that can handle it fully.\nCriteria:\n{criteria_text}\n"
            'Respond with JSON only: {"tier": "<tier name>", "confidence": <number 0..1>}'
        )
        try:
            session = await self._get_session()
            headers: dict[str, str] = {}
            key = self._decisioning_key()
            if key:
                headers["Authorization"] = f"Bearer {key}"
            async with session.post(
                f"{self.decisioning_url.rstrip('/')}/chat/completions",
                headers=headers,
                json={
                    "model": self.decisioning_model,
                    "messages": [
                        {
                            "role": "user",
                            "content": f"{instruction}\n\nUser request: {prompt[:1600]}",
                        }
                    ],
                    "response_format": {"type": "json_object"},
                    "max_tokens": 60,
                    "temperature": 0,
                },
                timeout=aiohttp.ClientTimeout(total=8),
            ) as resp:
                if resp.status != 200:
                    return None
                data = await resp.json()
                content = data["choices"][0]["message"].get("content", "")
                parsed = json.loads(content)
                tier = str(parsed.get("tier", "")).strip().lower()
                confidence = float(parsed.get("confidence", 0.7))
                if tier in self.criteria:
                    self._decisioning_state = "up"
                    return tier, confidence
                for name in self.criteria:
                    if name in tier:
                        self._decisioning_state = "up"
                        return name, confidence
        except Exception:
            self._decisioning_state = "down"
            return None
        self._decisioning_state = "down"
        return None

    async def classify(self, prompt: str) -> tuple[str | None, float]:
        """Call the decision model, return (tier_name, confidence).

        Falls back to the length/keyword heuristic when no decisioning model
        is configured or the call fails — `auto` never silently dies.
        """
        if self.decisioning_url and self.decisioning_model:
            result = await self._classify_structured(prompt)
            if result is not None:
                return result
        return self._heuristic(prompt), 0.5

    def _decisioning_status(self) -> str:
        """Honest: config says what SHOULD work; the last call says what DOES."""
        if not (self.decisioning_url and self.decisioning_model):
            return "heuristic"
        if self._decisioning_state == "down":
            return "down (heuristic fallback)"
        return "up"

    # ── wait budgets ──────────────────────────────────────────────
    def wait_for(self, model: str) -> int:
        """Model override wins, then the model's tier budget, then default."""
        if model in self.wait_ms:
            return self.wait_ms[model]
        for tier in self.tier_order:
            if model in self.tiers.get(tier, []) and tier in self.wait_ms:
                return self.wait_ms[tier]
        return self.wait_ms.get("default", 5000)

    # ── preflight ─────────────────────────────────────────────────
    async def preflight(self, model: str) -> tuple[bool, str]:
        """Ask the controller if this model is servable right now."""
        if model not in [m for members in self.tiers.values() for m in members]:
            return True, "not_in_tiers"

        wait = self.wait_for(model)
        if wait == 0:
            return True, "skip"

        try:
            session = await self._get_session()
            start = time.monotonic()
            async with session.post(
                f"{self.controller_url}/ensure",
                params={"model": model, "wait_ms": str(wait)},
                timeout=aiohttp.ClientTimeout(total=max(wait / 1000, 2) + 2),
            ) as resp:
                elapsed = (time.monotonic() - start) * 1000
                self.preflight_latencies.append(elapsed)
                if len(self.preflight_latencies) > 100:
                    self.preflight_latencies.pop(0)
                if resp.status == 200:
                    self.counters["preflight_ensure"] += 1
                    return True, "loaded"
                return False, f"status_{resp.status}"
        except Exception:
            if self.fail_open:
                return True, "fail_open"
            return False, "controller_unreachable"

    # ── model selection ──────────────────────────────────────────
    async def pick_model(self, prompt: str, tier: str) -> str | None:
        """Walk the tier's chain, preflight each candidate, return the first that passes."""
        members = self.tiers.get(tier, [])
        for model in members:
            ok, _ = await self.preflight(model)
            if ok:
                return model
        # Step up a tier
        idx = self.tier_order.index(tier) if tier in self.tier_order else 0
        for t in self.tier_order[idx + 1:]:
            for model in self.tiers.get(t, []):
                ok, _ = await self.preflight(model)
                if ok:
                    self.counters["fallbacks_used"] += 1
                    return model
        return None

    # ── decision logging ──────────────────────────────────────────
    def log_decision(self, prompt: str, tier: str, model: str, preflight: str, fallbacks: list[str]):
        entry = {
            "ts": time.time(),
            "prompt_hash": hashlib.sha256(prompt.encode()).hexdigest()[:16],
            "tier": tier,
            "model": model,
            "preflight": preflight,
            "fallbacks": fallbacks,
        }
        try:
            with open(self.decision_log_path, "a") as fh:
                fh.write(json.dumps(entry) + "\n")
        except OSError:
            pass

    # ── route (decision only) ────────────────────────────────────
    async def route(self, prompt: str) -> dict[str, Any]:
        tier, confidence = await self.classify(prompt)
        if tier is None:
            tier = self.default_tier
        model = await self.pick_model(prompt, tier)
        if model is None:
            model = self.tiers.get(self.tier_order[-1], [None])[-1] if self.tier_order else None
        return {
            "tier": tier,
            "confidence": round(confidence, 3),
            "model": model,
            "preflight": "ensure" if model else "unavailable",
            "wait_ms": self.wait_for(model) if model else 0,
            "fallbacks": [m for m in self.tiers.get(tier, []) if m != model],
        }

    # ── health ────────────────────────────────────────────────────
    def health(self) -> dict[str, Any]:
        latencies = sorted(self.preflight_latencies)
        p50 = latencies[len(latencies) // 2] if latencies else 0
        p95 = latencies[int(len(latencies) * 0.95)] if latencies else 0
        return {
            "status": "ok",
            **self.counters,
            "preflight_p50_ms": round(p50, 1),
            "preflight_p95_ms": round(p95, 1),
            "classifier": "up" if (self.decisioning_url and self.decisioning_model) else "heuristic",
            "decisioning": self._decisioning_status(),
            "decisioning_state": self._decisioning_status(),
            "tiers": self.tier_order,
        }


# ── HTTP handlers ─────────────────────────────────────────────────

def extract_last_user(messages: list[dict[str, Any]]) -> str:
    for m in reversed(messages):
        if m.get("role") == "user":
            content = m.get("content", "")
            if isinstance(content, str):
                return content
            if isinstance(content, list):
                return " ".join(
                    b.get("text", "") for b in content if b.get("type") == "text"
                )
    return ""


async def handle_route(request: web.Request) -> web.Response:
    router: Router = request.app["router"]
    body = await request.json()
    prompt = body.get("prompt", "")
    result = await router.route(prompt)
    return web.json_response(result)


async def handle_healthz(request: web.Request) -> web.Response:
    router: Router = request.app["router"]
    return web.json_response(router.health())


async def handle_reload(request: web.Request) -> web.Response:
    router: Router = request.app["router"]
    site_path = request.app.get("site_path")
    if not site_path:
        return web.json_response({"error": "router started without --site"}, status=400)
    try:
        site = load_and_validate(site_path)
    except SiteError as exc:
        return web.json_response({"error": str(exc)}, status=400)
    router.apply_config(routing_config(site))
    return web.json_response({"ok": True, "tiers": router.tier_order})


async def handle_chat_completions(request: web.Request) -> web.StreamResponse:
    router: Router = request.app["router"]
    router.counters["requests_total"] += 1

    body = await request.json()
    model = body.get("model", "")

    if model != "auto":
        router.counters["passthrough"] += 1
        return await forward(request, body, router)

    # Auto-routing
    router.counters["auto_routed"] += 1
    prompt = extract_last_user(body.get("messages", []))

    tier, confidence = await router.classify(prompt)
    if tier is None:
        tier = router.default_tier

    resolved = await router.pick_model(prompt, tier)
    if resolved is None:
        return web.json_response(
            {"error": {"message": "no model available from auto-routing", "type": "routing_error"}},
            status=503,
        )

    body["model"] = resolved
    router.log_decision(prompt, tier, resolved, "ensure", [])

    response = await forward(request, body, router, extra_headers={"x-served-model": resolved})
    return response


async def forward(
    request: web.Request,
    body: dict[str, Any],
    router: Router,
    extra_headers: dict[str, str] | None = None,
) -> web.StreamResponse:
    """Transparent streaming proxy to LiteLLM."""
    session = await router._get_session()

    headers = {
        "Content-Type": "application/json",
        "Authorization": request.headers.get("Authorization", ""),
    }
    if extra_headers:
        headers.update(extra_headers)

    url = f"{router.litellm_url}/v1/chat/completions"
    async with session.post(url, json=body, headers=headers) as upstream:
        proxy_resp = web.StreamResponse(
            status=upstream.status,
            reason=upstream.reason,
        )
        for key, value in upstream.headers.items():
            if key.lower() not in ("transfer-encoding", "content-encoding", "content-length"):
                proxy_resp.headers[key] = value
        if extra_headers:
            for key, value in extra_headers.items():
                proxy_resp.headers[key] = value

        await proxy_resp.prepare(request)
        async for chunk in upstream.content.iter_any():
            await proxy_resp.write(chunk)
        await proxy_resp.write_eof()
        return proxy_resp


async def handle_passthrough(request: web.Request) -> web.StreamResponse:
    """Forward any non-chat request to LiteLLM untouched."""
    router: Router = request.app["router"]
    session = await router._get_session()

    url = f"{router.litellm_url}{request.path_qs}"
    method = request.method
    body = await request.read() if method in ("POST", "PUT", "PATCH") else None

    headers = {}
    for key in ("Authorization", "Content-Type", "Accept"):
        if key in request.headers:
            headers[key] = request.headers[key]

    async with session.request(method, url, data=body, headers=headers) as upstream:
        proxy_resp = web.StreamResponse(status=upstream.status, reason=upstream.reason)
        for key, value in upstream.headers.items():
            if key.lower() not in ("transfer-encoding", "content-encoding", "content-length"):
                proxy_resp.headers[key] = value
        await proxy_resp.prepare(request)
        async for chunk in upstream.content.iter_any():
            await proxy_resp.write(chunk)
        await proxy_resp.write_eof()
        return proxy_resp


def create_app(
    config: dict[str, Any],
    litellm_url: str,
    port: int = 4000,
    site_path: str | None = None,
) -> web.Application:
    router = Router(config, litellm_url, port)
    app = web.Application()
    app["router"] = router
    app["site_path"] = site_path

    app.router.add_post("/route", handle_route)
    app.router.add_get("/healthz", handle_healthz)
    app.router.add_post("/reload", handle_reload)
    app.router.add_post("/v1/chat/completions", handle_chat_completions)
    app.router.add_route("*", "/{tail:.*}", handle_passthrough)

    return app


def run_router(
    config: dict[str, Any],
    litellm_url: str,
    host: str = "0.0.0.0",
    port: int = 4000,
    site_path: str | None = None,
):
    app = create_app(config, litellm_url, port, site_path=site_path)
    print(f"cuttle router on {host}:{port} → {litellm_url}", flush=True)
    web.run_app(app, host=host, port=port, print=None)

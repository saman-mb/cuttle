"""Decisioning: structured-output classify over standard chat completions,
heuristic fallback when no decisioning model is configured or reachable."""
import asyncio
import json

from aiohttp import web

from cuttle.router.server import Router


def make_router(url: str = "", model: str = "") -> Router:
    config = {
        "controller_url": "http://127.0.0.1:8099",
        "decisioning_url": url,
        "decisioning_model": model,
        "tier_order": ["trivial", "normal", "heavy"],
        "tiers": {"trivial": ["small"], "normal": ["mid"], "heavy": ["cloud-x"]},
        "criteria": {
            "trivial": "small fast answers",
            "normal": "routine coding",
            "heavy": "frontier judgment",
        },
        "default_tier": "normal",
        "wait_ms": {"default": 5000},
        "fail_open": True,
    }
    return Router(config, "http://127.0.0.1:4001")


async def _serve(handler):
    app = web.Application()
    app.router.add_post("/v1/chat/completions", handler)
    runner = web.AppRunner(app)
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", 0)
    await site.start()
    port = runner.addresses[0][1]
    return runner, f"http://127.0.0.1:{port}/v1"


def test_structured_decisioning_sends_auth_when_configured():
    async def handler(request):
        assert request.headers.get("Authorization") == "Bearer sk-decider"
        return web.json_response(
            {
                "choices": [
                    {"message": {"content": json.dumps({"tier": "normal", "confidence": 0.8})}}
                ]
            }
        )

    async def run():
        runner, url = await _serve(handler)
        r = None
        try:
            r = make_router(url, "decider")
            r.decisioning_api_key = "sk-decider"
            return await r.classify("write a test")
        finally:
            if r is not None and r._session is not None:
                await r._session.close()
            await runner.cleanup()

    assert asyncio.run(run()) == ("normal", 0.8)


def test_decisioning_api_key_env_is_resolved(monkeypatch):
    r = make_router("http://127.0.0.1:9000/v1", "decider")
    monkeypatch.setenv("DECIDER_KEY", "sk-from-env")
    r.decisioning_api_key_env = "DECIDER_KEY"
    assert r._decisioning_key() == "sk-from-env"


def test_health_reflects_decisioning_degrade_honestly():
    r = make_router("http://127.0.0.1:1/v1", "decider")  # unreachable
    asyncio.run(r.classify("say hi"))
    assert r.health()["decisioning"] == "down (heuristic fallback)"
    r2 = make_router()  # not configured at all
    assert r2.health()["decisioning"] == "heuristic"


def test_structured_decisioning_returns_tier():
    async def handler(request):
        body = await request.json()
        assert body["model"] == "decider"
        assert body["response_format"] == {"type": "json_object"}
        return web.json_response(
            {
                "choices": [
                    {
                        "message": {
                            "content": json.dumps({"tier": "heavy", "confidence": 0.9})
                        }
                    }
                ]
            }
        )

    async def run():
        runner, url = await _serve(handler)
        r = None
        try:
            r = make_router(url, "decider")
            return await r.classify("design a distributed database")
        finally:
            if r is not None and r._session is not None:
                await r._session.close()
            await runner.cleanup()

    assert asyncio.run(run()) == ("heavy", 0.9)


def test_unreachable_decisioning_falls_back_to_heuristic():
    r = make_router("http://127.0.0.1:1/v1", "decider")
    tier, _ = asyncio.run(r.classify("say hi"))
    assert tier == "trivial"


def test_heuristic_short_prompt_is_trivial():
    r = make_router()
    assert asyncio.run(r.classify("say hi"))[0] == "trivial"


def test_heuristic_heavy_keywords_are_heavy():
    r = make_router()
    tier, _ = asyncio.run(
        r.classify("refactor the architecture of the entire system and design a strategy")
    )
    assert tier == "heavy"


def test_heuristic_routine_coding_is_default_tier():
    r = make_router()
    tier, _ = asyncio.run(r.classify("add a login test and run the suite"))
    assert tier == "normal"


def test_health_reports_decisioning_state():
    r = make_router("http://127.0.0.1:9000/v1", "decider")
    assert r.health()["decisioning"] == "up"
    r = make_router()
    assert r.health()["decisioning"] == "heuristic"

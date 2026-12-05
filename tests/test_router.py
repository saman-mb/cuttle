"""Router wait-budget resolution: model override > tier budget > default."""
from llmcluster.router.server import Router

CONFIG = {
    "controller_url": "http://127.0.0.1:8099",
    "classifier_url": "",
    "classifier_model": "",
    "tier_order": ["trivial", "normal", "heavy"],
    "tiers": {
        "trivial": ["small"],
        "normal": ["mid", "big"],
        "heavy": ["cloud-x"],
    },
    "criteria": {},
    "default_tier": "normal",
    "wait_ms": {"default": 5000, "trivial": 2000, "normal": 6000, "big": 60000, "cloud-x": 0},
    "fail_open": True,
}


def make_router() -> Router:
    return Router(CONFIG, "http://127.0.0.1:4001")


def test_tier_budget_applies_to_member_models():
    r = make_router()
    assert r.wait_for("small") == 2000
    assert r.wait_for("mid") == 6000


def test_model_override_beats_tier_budget():
    r = make_router()
    assert r.wait_for("big") == 60000
    assert r.wait_for("cloud-x") == 0


def test_unknown_model_falls_back_to_default():
    r = make_router()
    assert r.wait_for("not-in-any-tier") == 5000
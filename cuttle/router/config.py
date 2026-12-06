"""Criteria autogeneration from site model metadata."""
from __future__ import annotations

from typing import Any

from ..schema import Site

TIER_DESCRIPTIONS: dict[str, str] = {
    "trivial": (
        "A fast local model answers fully: simple factual questions, "
        "status checks, single commands, mechanical follow-ups."
    ),
    "normal": (
        "The default local coding tier handles it: routine code edits, "
        "running apps and tests, installs, configuration, standard "
        "multi-step tasks, ordinary debugging."
    ),
    "heavy": (
        "A frontier model is needed: architecture and design decisions, "
        "strategy, research synthesis, deep cross-file debugging, "
        "high-stakes judgment."
    ),
    "extreme": (
        "Only the hardest problems: novel architecture, ambiguous "
        "high-stakes judgment, very deep cross-repo debugging, long-horizon "
        "planning. Use rarely."
    ),
}


def _model_summary(name: str, model: dict[str, Any]) -> str:
    parts = [name]
    mem = model.get("memory_gb")
    if mem:
        parts.append(f"{mem} GB")
    if model.get("cloud"):
        parts.append("cloud")
    if len(parts) == 1:
        return parts[0]
    return parts[0] + " (" + ", ".join(parts[1:]) + ")"


def autogen_criteria(site: Site) -> dict[str, str]:
    """Generate tier criteria from the user's model fleet."""
    tiers = site.routing.get("tiers") or {}
    criteria: dict[str, str] = {}
    for tier, members in tiers.items():
        if not members:
            continue
        summaries = [_model_summary(m, site.models.get(m, {})) for m in members]
        fleet = " and ".join(summaries) if len(summaries) <= 2 else ", ".join(summaries[:-1]) + f" and {summaries[-1]}"
        desc = TIER_DESCRIPTIONS.get(tier, "Pick the smallest tier that handles this request fully.")
        criteria[tier] = f"Tier '{tier}' contains {fleet}. {desc}"
    return criteria


def routing_config(site: Site) -> dict[str, Any]:
    """Render the router service config from site.yaml."""
    policy = site.routing.get("policy") or {}
    tiers = site.routing.get("tiers") or {}

    user_criteria = site.routing.get("criteria") or {}
    criteria = user_criteria if user_criteria else autogen_criteria(site)

    wait_default = int(policy.get("wait_ms", {}).get("default", 5000))
    wait_overrides = {
        k: int(v) for k, v in policy.get("wait_ms", {}).items() if k != "default"
    }

    tier_order = list(tiers.keys())
    default_tier = policy.get("default_tier", "normal")
    if default_tier not in tier_order and tier_order:
        default_tier = tier_order[min(len(tier_order) // 2, len(tier_order) - 1)]

    decisioning = site.data.get("decisioning") or {}
    legacy_classifier = site.data.get("classifier") or {}

    return {
        "tier_order": tier_order,
        "tiers": {tier: list(members) for tier, members in tiers.items()},
        "criteria": criteria,
        "decisioning": decisioning or legacy_classifier or None,
        "default_tier": default_tier,
        "overflow": policy.get("overflow", "last"),
        "hysteresis_confidence": float(policy.get("hysteresis_confidence", 0.6)),
        "fail_open": bool(policy.get("fail_open", True)),
        "wait_ms": {"default": wait_default, **wait_overrides},
        "controller_url": site.data.get("gateway", {}).get("controller_url", "http://127.0.0.1:8099"),
        "decisioning_url": decisioning.get("base_url") or legacy_classifier.get("base_url", ""),
        "decisioning_model": decisioning.get("model") or legacy_classifier.get("id", ""),
        "decisioning_api_key": decisioning.get("api_key", ""),
        "decisioning_api_key_env": decisioning.get("api_key_env", ""),
    }

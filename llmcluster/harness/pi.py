"""Pi harness integration: thin router client + model registry install."""
from __future__ import annotations

import json
import os
import shutil
import time
from importlib.resources import files
from pathlib import Path
from typing import Any

import yaml

from ..schema import Site


def pi_config(site: Site) -> dict[str, Any]:
    """Thin-client config: just the router URL and fallback."""
    gateway = site.data.get("gateway", {})
    tiers = site.routing.get("tiers") or {}
    policy = site.routing.get("policy") or {}

    # Default model: first member of the default tier, or first non-cloud model.
    default_tier = policy.get("default_tier", "normal")
    members = tiers.get(default_tier, [])
    if not members:
        for tier_members in tiers.values():
            members = tier_members
            if members:
                break
    default_model = members[0] if members else ""

    return {
        "router_url": gateway.get("public_base", f"http://localhost:{gateway.get('port', 4000)}"),
        "default_model": default_model,
        "context_window": int(policy.get("context_window", 262144)),
    }


def _gateway_models(site: Site) -> list[dict[str, Any]]:
    out = []
    for name, model in site.models.items():
        out.append(
            {
                "id": name,
                "name": name,
                "contextWindow": int(model.get("context_window", 1048576)),
                "maxTokens": int(model.get("max_tokens", 32768)),
                "input": ["text", "image"],
                "reasoning": True,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            }
        )
    return out


def _merge_classifier(providers: dict[str, Any], classifier: dict[str, Any]) -> None:
    provider = classifier["provider"]
    entry = providers.setdefault(
        provider,
        {
            "name": f"{provider} (llmcluster)",
            "baseUrl": classifier.get("base_url", "http://localhost:9931/v1"),
            "api": "openai-completions",
            "apiKey": "llama",
            "authHeader": True,
            "models": [],
        },
    )
    entry.setdefault("baseUrl", classifier.get("base_url", "http://localhost:9931/v1"))
    entry.setdefault("api", "openai-completions")
    entry.setdefault("apiKey", "llama")
    entry.setdefault("authHeader", True)
    models = [m for m in entry.get("models", []) if m.get("id") != classifier["id"]]
    models.append(
        {
            "id": classifier["id"],
            "name": f"{classifier['id']} (classifier)",
            "type": "classifier",
            "contextWindow": 32768,
            "maxTokens": 8192,
            "input": ["text"],
            "reasoning": False,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        }
    )
    entry["models"] = models


def _backup(path: Path) -> Path | None:
    if not path.exists():
        return None
    stamp = time.strftime("%Y%m%d-%H%M%S")
    backup = path.with_name(path.name + f".bak-{stamp}")
    shutil.copy2(path, backup)
    return backup


def install_pi(
    site: Site,
    pi_agent_dir: str | Path | None = None,
    set_default: bool = True,
    dry_run: bool = False,
) -> dict[str, Any]:
    agent_dir = Path(pi_agent_dir or os.path.expanduser("~/.pi/agent"))
    actions: list[str] = []
    backups: list[str] = []

    config_path = agent_dir / "llmcluster-router.json"
    extension_path = agent_dir / "extensions" / "llmcluster-router.ts"
    models_path = agent_dir / "models.json"
    settings_path = agent_dir / "settings.json"

    if not dry_run:
        agent_dir.mkdir(parents=True, exist_ok=True)
        (agent_dir / "extensions").mkdir(parents=True, exist_ok=True)

    config = pi_config(site)
    actions.append(f"write {config_path}")
    if not dry_run:
        with open(config_path, "w", encoding="utf-8") as fh:
            json.dump(config, fh, indent=2)
            fh.write("\n")

    template = (files("llmcluster.harness") / "pi_router.ts").read_text(encoding="utf-8")
    actions.append(f"write {extension_path}")
    if not dry_run:
        if extension_path.exists():
            b = _backup(extension_path)
            if b:
                backups.append(str(b))
        with open(extension_path, "w", encoding="utf-8") as fh:
            fh.write(template)

    models: dict[str, Any] = {}
    if models_path.exists():
        try:
            models = json.loads(models_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError:
            models = {}
    providers = models.setdefault("providers", {})
    gateway = providers.setdefault(
        "gateway",
        {
            "name": "Local Gateway (LiteLLM)",
            "baseUrl": f"http://localhost:{site.data.get('gateway', {}).get('port', 4000)}/v1",
            "api": "openai-completions",
            "apiKey": site.data.get("gateway", {}).get("master_key", "sk-local-gateway"),
            "authHeader": True,
            "models": [],
        },
    )
    gateway["baseUrl"] = f"http://localhost:{site.data.get('gateway', {}).get('port', 4000)}/v1"
    gateway["api"] = gateway.get("api", "openai-completions")
    gateway["apiKey"] = site.data.get("gateway", {}).get("master_key", "sk-local-gateway")
    gateway["authHeader"] = gateway.get("authHeader", True)
    gateway["models"] = _gateway_models(site)
    classifier = site.data.get("classifier")
    if classifier:
        _merge_classifier(providers, classifier)

    actions.append(f"write {models_path}")
    if not dry_run:
        if models_path.exists():
            b = _backup(models_path)
            if b:
                backups.append(str(b))
        with open(models_path, "w", encoding="utf-8") as fh:
            json.dump(models, fh, indent=2)
            fh.write("\n")

    if set_default:
        settings: dict[str, Any] = {}
        if settings_path.exists():
            try:
                settings = json.loads(settings_path.read_text(encoding="utf-8"))
            except json.JSONDecodeError:
                settings = {}
        settings["defaultProvider"] = "llmcluster"
        settings["defaultModel"] = "auto"
        actions.append(f"set default model in {settings_path}")
        if not dry_run:
            if settings_path.exists():
                b = _backup(settings_path)
                if b:
                    backups.append(str(b))
            with open(settings_path, "w", encoding="utf-8") as fh:
                json.dump(settings, fh, indent=2)
                fh.write("\n")

    return {
        "dry_run": dry_run,
        "agent_dir": str(agent_dir),
        "actions": actions,
        "backups": backups,
        "virtual_model": "llmcluster/auto",
    }


def uninstall_pi(pi_agent_dir: str | Path | None = None) -> dict[str, Any]:
    """Remove the llmcluster Pi integration, restoring backups if present."""
    agent_dir = Path(pi_agent_dir or os.path.expanduser("~/.pi/agent"))
    actions: list[str] = []

    targets = [
        agent_dir / "llmcluster-router.json",
        agent_dir / "extensions" / "llmcluster-router.ts",
    ]

    for target in targets:
        if not target.exists():
            continue
        # Find the most recent backup
        backups = sorted(target.parent.glob(target.name + ".bak-*"))
        if backups:
            shutil.copy2(backups[-1], target)
            actions.append(f"restored {target} from {backups[-1].name}")
            target.unlink()
        else:
            target.unlink()
            actions.append(f"removed {target}")

    return {"actions": actions, "agent_dir": str(agent_dir)}

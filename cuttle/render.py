"""Render a cluster.yaml into configs for the tools we reuse."""
from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

import yaml

from .schema import Site


def _placement_deployment(site: Site, name: str, model: dict, placement: dict) -> dict:
    host = placement["host"]
    backend_name = placement["backend"]
    backend = site.host_backend(host, backend_name)
    info: dict[str, Any] = {"id": f"{name}-{host}-{backend_name}"}
    if model.get("embedding"):
        info["mode"] = "embedding"
    if model.get("vision"):
        info["supports_vision"] = True
    return {
        "model_name": name,
        "litellm_params": {
            "model": f"openai/{placement.get('model_id', name)}",
            "api_base": backend["gateway_url"],
            "api_key": backend.get("api_key", "local"),
            "max_parallel_requests": int(backend.get("max_parallel", 1)),
        },
        "model_info": info,
    }


def render_litellm(site: Site) -> dict[str, Any]:
    model_list: list[dict] = []
    for name, model in site.models.items():
        if model.get("cloud"):
            cp = model["cloud_params"]
            params = {
                "model": f"openai/{cp['model']}",
                "api_base": cp["api_base"],
                "api_key": f"os.environ/{cp.get('api_key_env', 'API_KEY')}",
            }
            if cp.get("extra_headers"):
                params["extra_headers"] = cp["extra_headers"]
            model_list.append(
                {"model_name": name, "litellm_params": params, "model_info": {"id": f"{name}-cloud"}}
            )
            continue
        for placement in site.placements(name):
            model_list.append(_placement_deployment(site, name, model, placement))

    gateway = site.data.get("gateway", {})
    config: dict[str, Any] = {
        "model_list": model_list,
        "router_settings": gateway.get(
            "router_settings",
            {
                "routing_strategy": "least-busy",
                "num_retries": 2,
                "allowed_fails": 2,
                "cooldown_time": 30,
                "timeout": 600,
            },
        ),
    }
    litellm_settings: dict[str, Any] = dict(gateway.get("litellm_settings") or {})
    litellm_settings.setdefault("drop_params", True)
    fallbacks = site.routing.get("fallbacks") or {}
    if fallbacks:
        litellm_settings["fallbacks"] = [{name: chain} for name, chain in fallbacks.items()]
    context_fallbacks = site.routing.get("context_window_fallbacks") or {}
    if context_fallbacks:
        litellm_settings["context_window_fallbacks"] = [
            {name: chain} for name, chain in context_fallbacks.items()
        ]
    config["litellm_settings"] = litellm_settings
    return config


def _cmd_for_placement(backend: dict, placement: dict) -> str:
    launcher = backend.get("launcher")
    if not launcher:
        raise ValueError(f"backend {backend} needs a launcher to render llama-swap")
    parts = [launcher, "-m", placement["model_file"]]
    if placement.get("context"):
        parts += ["-c", str(placement["context"])]
    flags = placement.get("flags") or {}
    for key, value in flags.items():
        flag = key if key.startswith("-") else f"--{key}"
        if value is True:
            parts.append(flag)
        elif value not in (False, None):
            parts += [flag, str(value)]
    return " ".join(parts)


def render_llama_swap(site: Site, host: str) -> dict[str, Any] | None:
    host_cfg = site.hosts[host]
    if "llama_swap" not in host_cfg["backend"]:
        return None
    backend = host_cfg["backend"]["llama_swap"]
    models: dict[str, Any] = {}
    embeds: list[str] = []
    for name, model in site.models.items():
        if model.get("cloud"):
            continue
        for placement in site.placements(name):
            if placement["host"] != host or placement["backend"] != "llama_swap":
                continue
            key = placement.get("model_id", name)
            cmd = _cmd_for_placement(backend, placement)
            stop = f"pkill -f {json.dumps(placement['model_file'])}"
            models[key] = {"cmd": cmd, "cmdStop": stop}
            if model.get("embedding"):
                embeds.append(key)

    yaml_doc: dict[str, Any] = {
        "healthCheckTimeout": int(backend.get("health_check_timeout", 900)),
        "logLevel": "info",
        "models": models,
    }
    if embeds:
        yaml_doc["groups"] = {
            "chat": {
                "swap": True,
                "exclusive": True,
                "members": [k for k in models if k not in embeds],
            },
            "embeddings": {
                "swap": False,
                "exclusive": False,
                "persistent": True,
                "members": embeds,
            },
        }
    else:
        yaml_doc["groups"] = {
            "chat": {"swap": True, "exclusive": True, "members": list(models)}
        }
    return yaml_doc


def render_controller(site: Site) -> dict[str, Any]:
    policy = site.routing.get("policy") or {}
    models: dict[str, Any] = {}
    for name, model in site.models.items():
        if model.get("cloud"):
            models[name] = {"memory_gb": model.get("memory_gb"), "cloud": True, "placements": []}
            continue
        placements = []
        for placement in site.placements(name):
            backend = site.host_backend(placement["host"], placement["backend"])
            rendered = {
                "host": placement["host"],
                "backend": placement["backend"],
                "model_id": placement.get("model_id", name),
                "control_url": backend.get("control_url", backend["gateway_url"]),
                "gateway_url": backend["gateway_url"],
                "manual": bool(backend.get("manual", False)),
            }
            if backend.get("kind") == "supervised":
                rendered.update(
                    {
                        "kind": "supervised",
                        "command": backend["command"],
                        "port": backend["port"],
                        "readiness_path": backend.get("readiness_path", "/v1/models"),
                    }
                )
            placements.append(rendered)
        models[name] = {
            "memory_gb": model.get("memory_gb"),
            "placements": placements,
        }
    return {
        "idle_minutes": float(policy.get("idle_minutes", 15)),
        "headroom_gb": float(policy.get("headroom_gb", 8)),
        "sweep_seconds": float(policy.get("sweep_seconds", 60)),
        "preflight": policy.get("preflight", {}),
        "wait_ms": policy.get("wait_ms", {}),
        "tiers": site.routing.get("tiers", {}),
        "models": models,
    }


def render_opencode(site: Site) -> dict[str, Any]:
    gateway = site.data.get("gateway", {})
    key = gateway.get("master_key", "sk-local-gateway")
    port = int(gateway.get("port", 4000))
    models: dict[str, Any] = {}
    for name in site.models:
        models[name] = {
            "name": name,
            "reasoning": True,
            "attachment": True,
            "tool_call": True,
            "temperature": True,
            "limit": {"context": 1048576, "output": 32768},
            "cost": {"input": 0, "output": 0},
        }
    return {
        "provider": {
            "litellm": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "LiteLLM Gateway",
                "options": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": key},
                "models": models,
            }
        }
    }


def render_pi(site: Site) -> dict[str, Any]:
    gateway = site.data.get("gateway", {})
    key = gateway.get("master_key", "sk-local-gateway")
    models = [
        {
            "id": name,
            "name": name,
            "contextWindow": 1048576,
            "maxTokens": 32768,
            "input": ["text", "image"],
            "reasoning": True,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        }
        for name in site.models
    ]
    return {
        "providers": {
            "gateway": {
                "name": "Local Gateway (LiteLLM)",
                "baseUrl": "http://localhost:4000/v1",
                "api": "openai-completions",
                "apiKey": key,
                "authHeader": True,
                "models": models,
            }
        }
    }


def render_all(site: Site, outdir: str | Path) -> list[Path]:
    out = Path(outdir)
    out.mkdir(parents=True, exist_ok=True)
    written: list[Path] = []

    def write(name: str, payload: Any, as_json: bool = False) -> None:
        path = out / name
        with open(path, "w", encoding="utf-8") as fh:
            if as_json:
                json.dump(payload, fh, indent=2)
                fh.write("\n")
            else:
                yaml.safe_dump(payload, fh, sort_keys=False)
        written.append(path)

    write("litellm.yaml", render_litellm(site))
    for host in site.hosts:
        doc = render_llama_swap(site, host)
        if doc is not None:
            write(f"llama-swap.{host}.yaml", doc)
    write("controller.json", render_controller(site), as_json=True)
    write("harness-opencode.json", render_opencode(site), as_json=True)
    write("harness-pi.json", render_pi(site), as_json=True)
    return written

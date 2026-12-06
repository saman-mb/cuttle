"""Load and validate a cluster.yaml against schema v1/v2."""
from __future__ import annotations

import os
from dataclasses import dataclass
from typing import Any

import jsonschema
import yaml

SCHEMA: dict[str, Any] = {
    "$schema": "https://json-schema.org/draft/2020-12/schema",
    "type": "object",
    "required": ["version", "hosts", "models", "routing"],
    "properties": {
        "version": {"enum": [1, 2]},
        "name": {"type": "string"},
        "decisioning": {
            "type": "object",
            "required": ["model", "base_url"],
            "properties": {
                "model": {"type": "string", "minLength": 1},
                "base_url": {"type": "string", "minLength": 1},
                "method": {"enum": ["structured", "heuristic"], "default": "structured"},
                "api_key": {"type": "string"},
                "api_key_env": {"type": "string"},
            },
            "additionalProperties": True,
        },
        "gateway": {
            "type": "object",
            "properties": {
                "port": {"type": "integer", "default": 4000},
                "master_key": {"type": "string", "default": "sk-local-gateway"},
                "public_base": {"type": "string"},
                "controller_url": {"type": "string", "default": "http://127.0.0.1:8099"},
                "litellm_settings": {"type": "object"},
                "router_settings": {"type": "object"},
            },
            "additionalProperties": True,
        },
        "classifier": {
            "type": "object",
            "required": ["provider", "id"],
            "properties": {
                "provider": {"type": "string"},
                "id": {"type": "string"},
                "base_url": {"type": "string"},
            },
            "additionalProperties": True,
        },
        "hosts": {
            "type": "object",
            "additionalProperties": {
                "type": "object",
                "required": ["os", "memory_gb", "backend"],
                "properties": {
                    "os": {"type": "string"},
                    "memory_gb": {"type": "number", "exclusiveMinimum": 0},
                    "ceiling_gb": {"type": "number", "exclusiveMinimum": 0},
                    "labels": {
                        "type": "object",
                        "additionalProperties": {"type": "string"},
                    },
                    "backend": {
                        "type": "object",
                        "minProperties": 1,
                        "additionalProperties": {
                            "type": "object",
                            "required": ["gateway_url"],
                            "properties": {
                                "gateway_url": {"type": "string"},
                                "control_url": {"type": "string"},
                                "launcher": {"type": "string"},
                                "manual": {"type": "boolean", "default": False},
                                "max_parallel": {"type": "integer", "default": 1},
                                "api_key": {"type": "string", "default": "local"},
                                "kind": {"type": "string"},
                                "command": {"type": "string"},
                                "port": {"type": "integer"},
                                "readiness_path": {"type": "string"},
                            },
                            "additionalProperties": True,
                        },
                    },
                },
                "additionalProperties": True,
            },
        },
        "models": {
            "type": "object",
            "minProperties": 1,
            "additionalProperties": {
                "type": "object",
                "properties": {
                    "memory_gb": {"type": "number", "exclusiveMinimum": 0},
                    "cloud": {"type": "boolean", "default": False},
                    "cloud_params": {
                        "type": "object",
                        "properties": {
                            "model": {"type": "string"},
                            "api_base": {"type": "string"},
                            "api_key_env": {"type": "string"},
                        },
                        "required": ["model", "api_base"],
                        "additionalProperties": True,
                    },
                    "placements": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["backend"],
                            "properties": {
                                "host": {"type": "string"},
                                "backend": {"type": "string"},
                                "model_id": {"type": "string"},
                                "model_file": {"type": "string"},
                                "context": {"type": "integer"},
                                "flags": {"type": "object"},
                                "select": {
                                    "type": "object",
                                    "additionalProperties": True,
                                },
                            },
                            "allOf": [
                                {
                                    "if": {"not": {"required": ["select"]}},
                                    "then": {"required": ["host", "model_id"]},
                                },
                                {
                                    "if": {"required": ["select"]},
                                    "then": {"required": ["model_id"]},
                                },
                            ],
                            "additionalProperties": True,
                        },
                    },
                },
                "additionalProperties": True,
            },
        },
        "routing": {
            "type": "object",
            "required": ["tiers"],
            "properties": {
                "tiers": {
                    "type": "object",
                    "additionalProperties": {
                        "type": "array",
                        "items": {"type": "string"},
                    },
                },
                "fallbacks": {
                    "type": "object",
                    "additionalProperties": {
                        "type": "array",
                        "items": {"type": "string"},
                    },
                },
                "policy": {"type": "object", "additionalProperties": True},
            },
            "additionalProperties": True,
        },
    },
    "additionalProperties": True,
}


class SiteError(ValueError):
    """Raised when a site file is invalid."""


@dataclass
class Site:
    path: str
    data: dict[str, Any]

    @property
    def hosts(self) -> dict[str, Any]:
        return self.data["hosts"]

    @property
    def models(self) -> dict[str, Any]:
        return self.data["models"]

    @property
    def routing(self) -> dict[str, Any]:
        return self.data["routing"]

    def placements(self, model: str) -> list[dict[str, Any]]:
        return list(self.models[model].get("placements") or [])

    def host_backend(self, host: str, backend: str) -> dict[str, Any]:
        return self.hosts[host]["backend"][backend]


def load_site(path: str) -> Site:
    if not os.path.exists(path):
        raise SiteError(f"site file not found: {path}")
    with open(path, "r", encoding="utf-8") as fh:
        data = yaml.safe_load(fh)
    if not isinstance(data, dict):
        raise SiteError("site file must be a YAML mapping")
    return Site(path=path, data=data)


def validate_site(site: Site) -> list[str]:
    errors: list[str] = []
    validator = jsonschema.Draft202012Validator(SCHEMA)
    for err in sorted(validator.iter_errors(site.data), key=lambda e: list(e.path)):
        where = ".".join(str(p) for p in err.path) or "<root>"
        errors.append(f"{where}: {err.message}")

    if errors:
        return errors

    hosts, models = site.hosts, site.models
    for host_name, host in hosts.items():
        for backend_name, backend in (host.get("backend") or {}).items():
            if backend.get("kind") == "supervised":
                if not backend.get("command"):
                    errors.append(
                        f"hosts.{host_name}.backend.{backend_name}: supervised backend needs command"
                    )
                if not backend.get("port"):
                    errors.append(
                        f"hosts.{host_name}.backend.{backend_name}: supervised backend needs port"
                    )
    for model_name, model in models.items():
        if model.get("cloud"):
            if not model.get("cloud_params"):
                errors.append(f"models.{model_name}: cloud model needs cloud_params")
            continue
        if not model.get("placements"):
            errors.append(f"models.{model_name}: non-cloud model needs placements")
            continue
        for i, placement in enumerate(model["placements"]):
            where = f"models.{model_name}.placements[{i}]"
            backend = placement.get("backend")
            select = placement.get("select")
            host = placement.get("host")
            if select:
                from .nodes import match_hosts

                matched = match_hosts(site, select)
                if not matched:
                    errors.append(f"{where}: no host matches select {select}")
                    continue
                if not any(
                    backend in hosts[h].get("backend", {}) for h in matched
                ):
                    errors.append(
                        f"{where}: no host matching select {select} has backend {backend!r}"
                    )
                continue
            if host not in hosts:
                errors.append(f"{where}: unknown host {host!r}")
                continue
            if backend not in hosts[host]["backend"]:
                errors.append(f"{where}: host {host!r} has no backend {backend!r}")
            mem = model.get("memory_gb")
            ceiling = hosts[host].get("ceiling_gb", hosts[host]["memory_gb"])
            if mem is not None and mem > ceiling:
                errors.append(
                    f"{where}: model memory {mem} GB exceeds host {host!r} ceiling {ceiling} GB"
                )
            if backend == "llama_swap" and not placement.get("model_file"):
                errors.append(f"{where}: llama_swap placement needs model_file")
            mem = model.get("memory_gb")
            ceiling = hosts[host].get("ceiling_gb", hosts[host]["memory_gb"])
            if mem is not None and mem > ceiling:
                errors.append(
                    f"{where}: model memory {mem} GB exceeds host {host!r} ceiling {ceiling} GB"
                )
            if backend == "llama_swap" and not placement.get("model_file"):
                errors.append(f"{where}: llama_swap placement needs model_file")

    tier_names = set(models)
    for tier, chain in (site.routing.get("tiers") or {}).items():
        for name in chain:
            if name not in tier_names:
                errors.append(f"routing.tiers.{tier}: unknown model {name!r}")
    for name, chain in (site.routing.get("fallbacks") or {}).items():
        if name not in tier_names:
            errors.append(f"routing.fallbacks.{name}: unknown model")
        for target in chain:
            if target not in tier_names:
                errors.append(f"routing.fallbacks.{name}: unknown fallback {target!r}")

    return errors


def load_and_validate(path: str) -> Site:
    site = load_site(path)
    errors = validate_site(site)
    if errors:
        raise SiteError("\n".join(errors))
    return site

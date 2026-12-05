"""Dashboard model-add flow writes valid site.yaml."""
import asyncio
import shutil
from pathlib import Path

import pytest

from llmcluster.controller.adapters.base import BackendModel
from llmcluster.dashboard.config import ConfigError, read_config
from llmcluster.dashboard.server import Dashboard

ROOT = Path(__file__).resolve().parents[1]
SITE = ROOT / "examples" / "single-mac" / "site.yaml"

LLAMA_SITE = """\
version: 1
name: fw
hosts:
  fw:
    os: linux
    memory_gb: 32
    backend:
      llama_swap:
        gateway_url: http://host.docker.internal:8080/v1
        control_url: http://host.docker.internal:8080
models:
  old:
    memory_gb: 1
    placements:
      - host: fw
        backend: llama_swap
        model_id: old
        model_file: /models/old.gguf
routing:
  tiers:
    normal: [old]
"""


def _dash(tmp_path, text=None):
    target = tmp_path / "site.yaml"
    if text is None:
        shutil.copyfile(SITE, target)
    else:
        target.write_text(text)
    dash = Dashboard("http://controller", "http://litellm", "http://router", str(target))

    async def fake_reload():
        return {"router": {"status": 200}, "controller": {"status": 200}}

    dash.reload_services = fake_reload
    return dash, target


def test_add_local_model_and_tier(tmp_path):
    dash, target = _dash(tmp_path)
    result = asyncio.run(dash.save_model({
        "name": "new-local",
        "cloud": False,
        "host": "studio",
        "backend": "omlx",
        "model_id": "New-4bit",
        "memory_gb": 12,
        "tiers": ["normal"],
    }))
    assert result["ok"]
    data = read_config(str(target))["data"]
    assert data["models"]["new-local"]["placements"][0]["model_id"] == "New-4bit"
    assert "new-local" in data["routing"]["tiers"]["normal"]


def test_add_cloud_model(tmp_path):
    dash, target = _dash(tmp_path)
    result = asyncio.run(dash.save_model({
        "name": "new-cloud",
        "cloud": True,
        "model": "gpt-x",
        "api_base": "https://example.invalid/v1",
        "api_key_env": "X_KEY",
        "tiers": ["heavy"],
    }))
    assert result["ok"]
    data = read_config(str(target))["data"]
    assert data["models"]["new-cloud"]["cloud"] is True
    assert "new-cloud" in data["routing"]["tiers"]["heavy"]


def test_duplicate_model_is_rejected(tmp_path):
    dash, _ = _dash(tmp_path)
    with pytest.raises(ConfigError):
        asyncio.run(dash.save_model({
            "name": "glm-4.7-flash",
            "cloud": True,
            "model": "x",
            "api_base": "https://x/v1",
        }))


def test_llama_swap_requires_model_file(tmp_path):
    dash, _ = _dash(tmp_path, LLAMA_SITE)
    with pytest.raises(ConfigError) as exc:
        asyncio.run(dash.save_model({
            "name": "muse",
            "cloud": False,
            "host": "fw",
            "backend": "llama_swap",
            "model_id": "muse",
            "memory_gb": 17,
        }))
    assert "model_file" in str(exc.value)

    result = asyncio.run(dash.save_model({
        "name": "muse",
        "cloud": False,
        "host": "fw",
        "backend": "llama_swap",
        "model_id": "muse",
        "model_file": "/models/muse.gguf",
        "memory_gb": 17,
    }))
    assert result["ok"]


def test_available_models_excludes_known_and_reports_sizes(tmp_path, monkeypatch):
    from llmcluster.controller.adapters import omlx

    dash, _ = _dash(tmp_path)
    monkeypatch.setattr(
        omlx, "models",
        lambda base: [
            BackendModel(id="GLM-4.7-Flash-4bit", loaded=True, size_bytes=17 * 1024**3),
            BackendModel(id="brand-new", loaded=False, size_bytes=0),
        ],
    )
    found = dash._available_models_sync()["models"]
    ids = [m["model_id"] for m in found]
    assert "GLM-4.7-Flash-4bit" not in ids  # already in the site
    assert "brand-new" in ids

from pathlib import Path

import pytest

from cuttle.render import (
    render_controller,
    render_llama_swap,
    render_litellm,
    render_pi,
)
from cuttle.schema import SiteError, load_and_validate, load_site, validate_site

ROOT = Path(__file__).resolve().parents[1]
EXAMPLES = ROOT / "examples"


def test_examples_validate():
    for path in EXAMPLES.glob("*/site.yaml"):
        site = load_and_validate(str(path))
        assert site.hosts
        assert site.models


def test_memory_fit_is_rejected():
    site = load_site(str(EXAMPLES / "mac-plus-strix-halo" / "cluster.yaml"))
    site.data["models"]["glm-5.3-flash"]["memory_gb"] = 999
    errors = validate_site(site)
    assert any("exceeds host" in err for err in errors)


def test_render_litellm():
    site = load_and_validate(str(EXAMPLES / "mac-plus-strix-halo" / "cluster.yaml"))
    config = render_litellm(site)
    names = {entry["model_name"] for entry in config["model_list"]}
    assert {"qwen4-35b", "inkling-2-mini", "cloud-qwen4-max"} <= names
    qwen4 = [e for e in config["model_list"] if e["model_name"] == "qwen4-35b"]
    assert len(qwen4) == 2
    fallbacks = config["litellm_settings"]["fallbacks"]
    assert {"qwen4-35b": ["glm-5.3-flash", "cloud-glm-5.3"]} in fallbacks


def test_render_llama_swap():
    site = load_and_validate(str(EXAMPLES / "mac-plus-strix-halo" / "cluster.yaml"))
    doc = render_llama_swap(site, "framework")
    assert doc is not None
    assert {"qwen4-35b", "inkling-2-mini", "muse-glimmer"} <= set(doc["models"])
    assert "--spec-type draft-mtp" in doc["models"]["qwen4-35b"]["cmd"]


def test_render_controller_and_pi():
    site = load_and_validate(str(EXAMPLES / "single-mac" / "cluster.yaml"))
    controller = render_controller(site)
    assert controller["idle_minutes"] == 15
    assert "qwen4-35b" in controller["models"]
    pi = render_pi(site)
    assert "gateway" in pi["providers"]
    assert any(m["id"] == "qwen4-35b" for m in pi["providers"]["gateway"]["models"])

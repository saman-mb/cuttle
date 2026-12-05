from pathlib import Path

from llmcluster.controller.runtime import Controller
from llmcluster.render import render_controller
from llmcluster.schema import load_and_validate

ROOT = Path(__file__).resolve().parents[1]


def _controller():
    site = load_and_validate(str(ROOT / "examples" / "single-mac" / "site.yaml"))
    return Controller(render_controller(site))


def test_unknown_model():
    controller = _controller()
    code, payload = controller.ensure("does-not-exist")
    assert code == 404


def test_state_is_resilient_when_backends_down():
    controller = _controller()
    state = controller.state()
    assert "backends" in state
    # backends are unreachable in CI; state must still return
    assert isinstance(state["backends"], dict)


def test_cloud_model_is_skipped():
    controller = _controller()
    code, payload = controller.ensure("cloud-glm-5.3")
    assert code == 200
    assert payload["status"] == "cloud_or_unmanaged"

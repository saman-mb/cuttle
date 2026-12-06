"""Controller unload paths for lifecycle-aware and manual backends."""
from cuttle.controller.adapters import generic, llama_swap
from cuttle.controller.adapters.base import BackendModel
from cuttle.controller.runtime import Controller


def _controller(backend: str, model_id: str = "m", manual: bool = False) -> Controller:
    return Controller(
        {
            "models": {
                "m": {
                    "memory_gb": 1,
                    "placements": [
                        {
                            "host": "h",
                            "backend": backend,
                            "model_id": model_id,
                            "control_url": "http://backend:1",
                            "manual": manual,
                        }
                    ],
                }
            },
            "idle_minutes": 15,
            "headroom_gb": 8,
            "wait_ms": {"normal": 1000},
        }
    )


def test_llama_swap_unload_calls_admin_api(monkeypatch):
    calls = []
    monkeypatch.setattr(llama_swap, "models", lambda base: [BackendModel(id="m", loaded=True)])
    monkeypatch.setattr(llama_swap, "unload", lambda base, model_id: calls.append(model_id))

    code, payload = _controller("llama_swap").unload("m")
    assert code == 200
    assert payload["status"] == "unloaded"
    assert calls == ["m"]


def test_llama_swap_unload_is_idempotent_when_not_loaded(monkeypatch):
    calls = []
    monkeypatch.setattr(llama_swap, "models", lambda base: [])
    monkeypatch.setattr(llama_swap, "unload", lambda base, model_id: calls.append(model_id))

    code, payload = _controller("llama_swap").unload("m")
    assert code == 200
    assert payload["status"] == "not_loaded"
    assert calls == []


def test_manual_backend_has_no_unload_and_no_false_success():
    code, payload = _controller("mtplx", manual=True).unload("m")
    assert code == 409
    assert "no controllable placement" in payload["error"]


def test_state_exposes_backend_capabilities():
    state = _controller("llama_swap").state()
    caps = state["backends"]["h/llama_swap"]["capabilities"]
    assert caps == {"load": False, "unload": True, "supervise": False}


def test_llama_swap_ensure_accepts_configured_but_unloaded_model(monkeypatch):
    monkeypatch.setattr(llama_swap, "available", lambda base: ["m"])
    monkeypatch.setattr(llama_swap, "models", lambda base: [])

    code, payload = _controller("llama_swap").ensure("m")
    assert code == 200
    assert payload["status"] == "available"


def test_generic_backend_is_routable(monkeypatch):
    monkeypatch.setattr(generic, "available", lambda base: ["m"])
    monkeypatch.setattr(generic, "models", lambda base: [])

    code, payload = _controller("generic").ensure("m")
    assert code == 200
    assert payload["status"] == "available"


def test_unknown_backend_falls_back_to_generic(monkeypatch):
    monkeypatch.setattr(generic, "available", lambda base: ["m"])
    monkeypatch.setattr(generic, "models", lambda base: [])

    code, payload = _controller("some-unknown-engine").ensure("m")
    assert code == 200
    assert payload["status"] == "available"


def test_sweep_evicts_swappable_backend(monkeypatch):
    calls = []
    monkeypatch.setattr(llama_swap, "models", lambda base: [BackendModel(id="m", loaded=True)])
    monkeypatch.setattr(llama_swap, "unload", lambda base, model_id: calls.append(model_id))

    result = _controller("llama_swap").sweep()
    assert calls == ["m"]
    assert result["unloaded"][0]["model"] == "m"
    assert result["unloaded"][0]["memory_gb"] == 1
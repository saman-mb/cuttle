"""Unload-all keeps busy/pinned oMLX models and stops llama-swap models."""
from llmcluster.controller.adapters import llama_swap, omlx
from llmcluster.controller.adapters.base import BackendActivity, BackendModel
from llmcluster.controller.runtime import Controller


def _omlx_controller():
    def model(name, model_id):
        return {"memory_gb": 10, "placements": [{
            "host": "h", "backend": "omlx", "model_id": model_id,
            "control_url": "http://omlx:8000",
        }]}
    return Controller({
        "models": {
            "a": model("a", "A"),
            "b": model("b", "B"),
            "c": model("c", "C"),
            "d": model("d", "D"),
        },
        "idle_minutes": 15, "headroom_gb": 8, "wait_ms": {"normal": 1000},
    })


def test_unload_all_skips_busy_and_pinned(monkeypatch):
    calls = []
    monkeypatch.setattr(omlx, "models", lambda base: [
        BackendModel(id="A", loaded=True, size_bytes=10 * 1024**3),
        BackendModel(id="B", loaded=True, size_bytes=10 * 1024**3),
        BackendModel(id="C", loaded=True, pinned=True),
        BackendModel(id="D", loaded=True, is_default=True),
    ])
    monkeypatch.setattr(
        omlx, "activity",
        lambda base: BackendActivity(raw={"models": [{"id": "A", "active_requests": 2}]}),
    )
    monkeypatch.setattr(omlx, "unload", lambda base, model_id: calls.append(model_id))

    result = _omlx_controller().unload_all()
    assert calls == ["B"]
    assert [m["id"] for m in result["unloaded"]] == ["B"]
    assert [m["id"] for m in result["busy"]] == ["A"]
    assert {m["id"] for m in result["skipped"]} == {"C", "D"}
    assert result["freed_gb"] == 10


def test_unload_all_stops_llama_swap(monkeypatch):
    calls = []
    monkeypatch.setattr(llama_swap, "models", lambda base: [BackendModel(id="muse", loaded=True)])
    monkeypatch.setattr(llama_swap, "unload", lambda base, model_id: calls.append(model_id))
    controller = Controller({
        "models": {"muse": {"memory_gb": 17, "placements": [{
            "host": "fw", "backend": "llama_swap", "model_id": "muse",
            "control_url": "http://fw:8080",
        }]}},
        "idle_minutes": 15, "headroom_gb": 8, "wait_ms": {"normal": 1000},
    })
    result = controller.unload_all()
    assert calls == ["muse"]
    assert result["freed_gb"] == 17

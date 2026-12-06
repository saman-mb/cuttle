"""Supervised backend: spawn/ensure/unload with live-connection guard."""
import json
import socket
import sys
import time
from pathlib import Path

import pytest

from cuttle import proc
from cuttle.controller.runtime import Controller
from cuttle.render import render_controller
from cuttle.schema import load_and_validate

PROC_NAME = "studio-llama_cpp"


@pytest.fixture(autouse=True)
def run_dir(tmp_path, monkeypatch):
    monkeypatch.setenv("CUTTLE_RUN_DIR", str(tmp_path / "run"))
    yield
    proc.stop(PROC_NAME)


@pytest.fixture()
def engine(tmp_path):
    """A real 'engine': http.server serving a static /v1/models."""
    srv = tmp_path / "srv"
    (srv / "v1").mkdir(parents=True)
    (srv / "v1" / "models").write_text(json.dumps({"data": [{"id": "test-model"}]}))
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return {
        "port": port,
        "command": f'"{sys.executable}" -m http.server {{port}} --directory "{srv}"',
    }


def make_controller(engine) -> Controller:
    port = engine["port"]
    placement = {
        "host": "studio",
        "backend": "llama_cpp",
        "kind": "supervised",
        "model_id": "test-model",
        "control_url": f"http://127.0.0.1:{port}/v1",
        "gateway_url": f"http://127.0.0.1:{port}/v1",
        "manual": False,
        "command": engine["command"],
        "port": port,
        "readiness_path": "/v1/models",
    }
    return Controller(
        {
            "models": {"sup-model": {"memory_gb": 1, "placements": [placement]}},
            "idle_minutes": 15,
            "headroom_gb": 8,
            "wait_ms": {"normal": 6000},
        }
    )


def test_ensure_spawns_engine_and_reports_loaded(engine):
    c = make_controller(engine)
    code, body = c.ensure("sup-model", wait_ms=15000)
    assert code == 200, body
    assert body["status"] == "loaded"
    assert body["backend"] == "llama_cpp"
    assert proc.alive(PROC_NAME)


def test_ensure_is_idempotent_when_already_serving(engine):
    c = make_controller(engine)
    _, first = c.ensure("sup-model", wait_ms=15000)
    _, second = c.ensure("sup-model", wait_ms=15000)
    assert second["status"] == "loaded"
    assert first.get("pid") == second.get("pid")


def test_unload_refused_while_connection_live(engine):
    c = make_controller(engine)
    c.ensure("sup-model", wait_ms=15000)
    client = socket.socket()
    client.connect(("127.0.0.1", engine["port"]))
    try:
        code, body = c.unload("sup-model")
        assert code == 409, body
        assert "busy" in str(body).lower()
    finally:
        client.close()
    time.sleep(0.3)
    code, body = c.unload("sup-model")
    assert code == 200, body
    assert body["status"] == "unloaded"
    assert not proc.alive(PROC_NAME)


def test_unload_all_stops_supervised_engines(engine):
    c = make_controller(engine)
    c.ensure("sup-model", wait_ms=15000)
    result = c.unload_all()
    assert any(u.get("model") == "sup-model" for u in result["unloaded"]), result
    assert not proc.alive(PROC_NAME)


def test_unload_all_keeps_busy_supervised_engine(engine):
    c = make_controller(engine)
    c.ensure("sup-model", wait_ms=15000)
    client = socket.socket()
    client.connect(("127.0.0.1", engine["port"]))
    try:
        result = c.unload_all()
        assert any(b.get("model") == "sup-model" for b in result["busy"]), result
        assert proc.alive(PROC_NAME)
    finally:
        client.close()


def test_unload_when_down_reports_not_loaded(engine):
    c = make_controller(engine)
    code, body = c.unload("sup-model")
    assert code == 200, body
    assert body["status"] == "not_loaded"


def test_probe_failure_never_reloads_a_live_engine(engine, monkeypatch):
    """A transient /v1/models failure on a healthy engine must not be read
    as 'serving another model' — that would stop and reload 20+ GB."""
    from cuttle.controller.adapters import supervised as supervised_adapter

    c = make_controller(engine)
    c.ensure("sup-model", wait_ms=15000)
    pid_before = proc.adopt(PROC_NAME).pid

    def boom(base):
        raise RuntimeError("transient probe failure")

    monkeypatch.setattr(supervised_adapter, "available", boom)
    code, body = c.ensure("sup-model", wait_ms=1000)
    assert code == 202, body
    assert body["status"] == "loading"
    assert proc.adopt(PROC_NAME).pid == pid_before  # never stopped


def test_swap_only_when_probe_lists_a_different_model(engine, monkeypatch):
    from cuttle.controller.adapters import supervised as supervised_adapter

    c = make_controller(engine)
    c.ensure("sup-model", wait_ms=15000)
    pid_before = proc.adopt(PROC_NAME).pid

    monkeypatch.setattr(supervised_adapter, "available", lambda base: ["a-different-model"])
    code, body = c.ensure("sup-model", wait_ms=2000)
    assert code in (200, 202), body
    assert proc.adopt(PROC_NAME).pid != pid_before  # swapped


def test_state_reports_supervise_capability_and_pid(engine):
    c = make_controller(engine)
    c.ensure("sup-model", wait_ms=15000)
    entry = c.state()["backends"]["studio/llama_cpp"]
    assert entry["capabilities"] == {"load": True, "unload": True, "supervise": True}
    assert entry.get("pid", 0) > 0


def test_render_controller_injects_supervised_fields(tmp_path):
    body = """
        version: 2
        name: render-test
        hosts:
          studio:
            os: macos
            memory_gb: 256
            backend:
              llama_cpp:
                kind: supervised
                gateway_url: http://127.0.0.1:8010/v1
                command: llama-server --model {model_id} --port {port}
                port: 8010
        models:
          m1:
            memory_gb: 4
            placements:
              - {host: studio, backend: llama_cpp, model_id: m1.gguf}
        routing:
          tiers: {normal: [m1]}
          fallbacks: {}
          policy: {default_tier: normal}
    """
    path = tmp_path / "cluster.yaml"
    path.write_text(__import__("textwrap").dedent(body))
    site = load_and_validate(str(path))
    rendered = render_controller(site)
    p = rendered["models"]["m1"]["placements"][0]
    assert p["kind"] == "supervised"
    assert p["command"] == "llama-server --model {model_id} --port {port}"
    assert p["port"] == 8010

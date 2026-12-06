"""Named backend adapters: ollama (ps/keep_alive), lmstudio (JIT/unload),
vllm (self-managed). Fake engines are stdlib threading servers — the
adapters are synchronous urllib clients, so they must not share an event
loop with the server."""
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from cuttle.controller.adapters import ADAPTERS, lmstudio, ollama, vllm


class FakeEngine:
    """Routes: {(method, path): payload | callable(body) -> (status, payload)}"""

    def __init__(self, routes):
        self.routes = routes
        self.seen: dict = {"bodies": {}, "paths": []}
        engine = self

        class Handler(BaseHTTPRequestHandler):
            def _dispatch(self, method):
                path = self.path.split("?")[0]
                engine.seen["paths"].append((method, path))
                key = (method, path)
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                body = json.loads(raw) if raw else None
                if body is not None:
                    engine.seen["bodies"][path] = body
                if key not in engine.routes:
                    self.send_response(404)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                entry = engine.routes[key]
                if callable(entry):
                    status, payload = entry(body)
                else:
                    status, payload = 200, entry
                data = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):  # noqa: N802
                self._dispatch("GET")

            def do_POST(self):  # noqa: N802
                self._dispatch("POST")

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    @property
    def base(self) -> str:
        return f"http://127.0.0.1:{self.server.server_port}"

    def stop(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


# ── ollama ────────────────────────────────────────────────────────────


OLLAMA_ROUTES = {
    ("GET", "/api/tags"): {
        "models": [{"name": "llama3.2:latest", "size": 2_000_000_000}, {"name": "b:latest", "size": 5}]
    },
    ("GET", "/api/ps"): {"models": [{"model": "llama3.2:latest", "size_vram": 1_500_000_000}]},
    ("POST", "/api/generate"): {"done": True},
}


def test_ollama_registry_and_capabilities():
    assert ADAPTERS["ollama"] is ollama
    assert ollama.SUPPORTS_ENSURE is False  # auto-loads on request
    assert ollama.SUPPORTS_UNLOAD is True


def test_ollama_models_merge_tags_and_ps():
    e = FakeEngine(OLLAMA_ROUTES)
    try:
        models = ollama.models(e.base)
        assert [m.id for m in models] == ["llama3.2:latest", "b:latest"]
        assert models[0].loaded is True
        assert models[0].size_bytes == 2_000_000_000
        assert models[1].loaded is False
        assert ollama.available(e.base) == ["llama3.2:latest", "b:latest"]
    finally:
        e.stop()


def test_ollama_unload_uses_keep_alive_zero():
    e = FakeEngine(OLLAMA_ROUTES)
    try:
        ollama.unload(e.base, "llama3.2:latest")
        assert e.seen["bodies"]["/api/generate"] == {"model": "llama3.2:latest", "keep_alive": 0}
    finally:
        e.stop()


def test_ollama_handles_v1_suffixed_control_url():
    e = FakeEngine(OLLAMA_ROUTES)
    try:
        assert ollama.models(e.base + "/v1") != []  # /v1 stripped internally
    finally:
        e.stop()


# ── lmstudio ──────────────────────────────────────────────────────────


LMSTUDIO_ROUTES = {
    ("GET", "/api/v0/models"): {
        "data": [
            {"id": "qwen4-14b", "state": {"loaded": [{"context_length": 8192}], "not_loaded": []}},
            {"id": "gemma-9b", "state": {"loaded": [], "not_loaded": [{"context_length": 4096}]}},
        ]
    },
    ("POST", "/api/v0/models/qwen4-14b/unload"): {"id": "qwen4-14b", "status": "unloaded"},
}


def test_lmstudio_registry_and_capabilities():
    assert ADAPTERS["lmstudio"] is lmstudio
    assert lmstudio.SUPPORTS_ENSURE is False  # JIT loads on request
    assert lmstudio.SUPPORTS_UNLOAD is True


def test_lmstudio_models_read_state():
    e = FakeEngine(LMSTUDIO_ROUTES)
    try:
        result = {m.id: m.loaded for m in lmstudio.models(e.base)}
        assert result == {"qwen4-14b": True, "gemma-9b": False}
    finally:
        e.stop()


def test_lmstudio_models_read_legacy_loaded_instances():
    routes = {
        ("GET", "/api/v0/models"): {
            "data": [{"id": "m1", "loaded_instances": [{"context_length": 4096}]}]
        }
    }
    e = FakeEngine(routes)
    try:
        assert lmstudio.models(e.base)[0].loaded is True
    finally:
        e.stop()


def test_lmstudio_unload_posts_model_endpoint():
    e = FakeEngine(LMSTUDIO_ROUTES)
    try:
        lmstudio.unload(e.base, "qwen4-14b")
        assert ("POST", "/api/v0/models/qwen4-14b/unload") in e.seen["paths"]
    finally:
        e.stop()


# ── vllm ──────────────────────────────────────────────────────────────


VLLM_ROUTES = {("GET", "/v1/models"): {"data": [{"id": "meta-llama/Llama-3.1-8B"}]}}


def test_vllm_registry_and_capabilities():
    assert ADAPTERS["vllm"] is vllm
    assert vllm.SUPPORTS_ENSURE is False
    assert vllm.SUPPORTS_UNLOAD is False


def test_vllm_lists_served_models_as_loaded():
    e = FakeEngine(VLLM_ROUTES)
    try:
        models = vllm.models(e.base + "/v1")
        assert models[0].id == "meta-llama/Llama-3.1-8B"
        assert models[0].loaded is True
    finally:
        e.stop()

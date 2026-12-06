"""Probe output must always be a valid starter site."""
from cuttle.probe import starter_site
from cuttle.schema import Site, validate_site


def _valid(info):
    site = starter_site(info)
    return site, validate_site(Site(path="site.yaml", data=site))


def test_no_backends_still_validates():
    site, errors = _valid({"os": "linux", "chip": "x", "memory_gb": 32, "backends": {}, "models": {}})
    assert errors == []
    assert "replace-me" in site["models"]


def test_ollama_models_are_included_without_model_file():
    site, errors = _valid({
        "os": "linux", "chip": "x", "memory_gb": 32,
        "backends": {"ollama": "http://localhost:11434"},
        "models": {"ollama": [{"id": "llama3.2:latest", "size_gb": 2.0}]},
    })
    assert errors == []
    assert "llama3.2:latest" in site["models"]
    assert site["models"]["llama3.2:latest"]["placements"][0]["backend"] == "ollama"


def test_llama_swap_starter_gets_model_file_placeholder():
    site, errors = _valid({
        "os": "linux", "chip": "x", "memory_gb": 64,
        "backends": {"llama_swap": "http://localhost:8080"},
        "models": {"llama_swap": [{"id": "muse", "size_gb": 17}]},
    })
    assert errors == []
    placement = site["models"]["muse"]["placements"][0]
    assert placement["model_file"].endswith("muse.gguf")


def test_probe_uses_docker_host_for_containers():
    site = starter_site({
        "os": "darwin", "chip": "m", "memory_gb": 64,
        "backends": {"omlx": "http://127.0.0.1:8000"},
        "models": {"omlx": [{"id": "m", "size_gb": 2}]},
    }, docker=True)
    assert site["hosts"]["primary"]["backend"]["omlx"]["control_url"] == "http://host.docker.internal:8000"


def test_probe_native_uses_loopback():
    site = starter_site({
        "os": "darwin", "chip": "m", "memory_gb": 64,
        "backends": {"omlx": "http://127.0.0.1:8000"},
        "models": {"omlx": [{"id": "m", "size_gb": 2}]},
    }, docker=False)
    assert site["hosts"]["primary"]["backend"]["omlx"]["control_url"] == "http://127.0.0.1:8000"


def test_tiers_are_populated_from_model_sizes():
    site, errors = _valid({
        "os": "linux", "chip": "x", "memory_gb": 64,
        "backends": {"generic": "http://localhost:8000"},
        "models": {"generic": [
            {"id": "small", "size_gb": 2},
            {"id": "mid", "size_gb": 10},
            {"id": "big", "size_gb": 40},
        ]},
    })
    assert errors == []
    assert site["routing"]["tiers"]["trivial"] == ["small"]
    assert site["routing"]["tiers"]["heavy"] == ["big"]

def test_detect_backends_finds_lmstudio_and_vllama():
    """Wide probe: lmstudio on its port, vllm on a custom base, injected map."""
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    def make(routes):
        class H(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                body = routes.get(self.path, b"{}")
                if self.path not in routes:
                    self.send_response(404)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                data = json.dumps(body).encode() if not isinstance(body, bytes) else body
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *a):
                pass

        srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        return srv

    lm = make({"/api/v0/models": {"data": [{"id": "m"}]}})
    vl = make({"/v1/models": {"data": [{"id": "v"}]}})
    try:
        lm_base = f"http://127.0.0.1:{lm.server_port}"
        vl_base = f"http://127.0.0.1:{vl.server_port}"
        from cuttle.probe import BACKENDS, detect_backends

        custom = dict(BACKENDS)
        custom["lmstudio"] = (lm_base, "/api/v0/models")
        custom["vllm"] = (vl_base, "/v1/models")
        found = detect_backends(custom)
        assert found.get("lmstudio") == lm_base
        assert found.get("vllm") == vl_base
    finally:
        lm.shutdown()
        vl.shutdown()


def test_detect_backends_prefers_omlx_over_vllam_on_same_port():
    """Port 8000 is oMLX's home too: omlx claims it, vllm on the same base
    is skipped rather than double-claiming one server."""
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    class H(BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            routes = {"/admin/api/models": b'{"models":[]}', "/v1/models": b'{"data":[]}'}
            if self.path in routes:
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"{}")
            else:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

        def log_message(self, *a):
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        base = f"http://127.0.0.1:{srv.server_port}"
        from cuttle.probe import detect_backends

        custom = {
            "omlx": (base, "/admin/api/models"),
            "vllm": (base, "/v1/models"),
        }
        found = detect_backends(custom)
        assert "omlx" in found
        assert "vllm" not in found
    finally:
        srv.shutdown()

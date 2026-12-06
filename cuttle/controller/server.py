"""HTTP surface for the lifecycle controller."""
from __future__ import annotations

import json
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

from ..render import render_controller
from ..schema import load_and_validate
from .runtime import Controller


def build_config(site_path: str | None = None, config_path: str | None = None) -> dict[str, Any]:
    if config_path:
        with open(config_path, "r", encoding="utf-8") as fh:
            return json.load(fh)
    if not site_path:
        raise ValueError("one of site_path or config_path is required")
    site = load_and_validate(site_path)
    return render_controller(site)


def _dial_back(url: str, timeout: float = 4.0) -> bool:
    """Can the coordinator actually reach the agent? Enrollment only
    counts when this returns True."""
    from urllib.request import ProxyHandler, build_opener

    opener = build_opener(ProxyHandler({}))
    try:
        with opener.open(url, timeout=timeout) as resp:
            return 200 <= resp.status < 300
    except Exception:  # noqa: BLE001
        return False


def make_handler(controller: Controller, site_path: str | None = None):
    class Handler(BaseHTTPRequestHandler):
        def _send(self, code: int, payload: Any) -> None:
            body = json.dumps(payload).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _query(self) -> tuple[str, dict[str, list[str]]]:
            parsed = urllib.parse.urlparse(self.path)
            return parsed.path, urllib.parse.parse_qs(parsed.query)

        def do_GET(self) -> None:  # noqa: N802
            path, query = self._query()
            try:
                if path in ("/healthz", "/"):
                    return self._send(200, {"status": "ok"})
                if path == "/reload":
                    if not site_path:
                        return self._send(400, {"error": "controller started without --site"})
                    controller.reload(build_config(site_path=site_path))
                    return self._send(200, {"ok": True})
                if path == "/state":
                    return self._send(200, controller.state())
                if path == "/ensure":
                    model = (query.get("model") or [None])[0]
                    if not model:
                        return self._send(400, {"error": "model required"})
                    wait_ms = query.get("wait_ms")
                    mode = (query.get("mode") or ["ensure"])[0]
                    code, payload = controller.ensure(
                        model,
                        int(wait_ms[0]) if wait_ms else None,
                        check_only=mode == "check",
                    )
                    return self._send(code, payload)
                if path == "/unload":
                    model = (query.get("model") or [None])[0]
                    if not model:
                        return self._send(400, {"error": "model required"})
                    code, payload = controller.unload(model)
                    return self._send(code, payload)
                if path == "/sweep":
                    idle = query.get("idle_minutes")
                    return self._send(
                        200, controller.sweep(float(idle[0]) if idle else None)
                    )
                if path == "/unload-all":
                    return self._send(200, controller.unload_all())
                if path == "/node/join":
                    if not site_path:
                        return self._send(400, {"error": "controller started without --site"})
                    length = int(self.headers.get("Content-Length") or 0)
                    raw = self.rfile.read(length) if length else b"{}"
                    try:
                        body = json.loads(raw)
                    except ValueError:
                        return self._send(400, {"error": "invalid JSON body"})
                    from ..nodes import handle_join

                    code, payload = handle_join(site_path, body, _dial_back)
                    return self._send(code, payload)
                return self._send(404, {"error": "unknown path"})
            except Exception as exc:  # noqa: BLE001
                return self._send(500, {"error": str(exc)})

        def do_POST(self) -> None:  # noqa: N802
            self.do_GET()

        def log_message(self, fmt: str, *args: Any) -> None:
            print(f"{time.strftime('%H:%M:%S')} {fmt % args}", flush=True)

    return Handler


def _sweeper(controller: Controller, seconds: float) -> None:
    while True:
        time.sleep(seconds)
        try:
            result = controller.sweep()
            if result.get("unloaded"):
                print(f"sweep: {result}", flush=True)
        except Exception as exc:  # noqa: BLE001
            print(f"sweep error: {exc}", flush=True)


def run_server(
    controller: Controller,
    host: str = "127.0.0.1",
    port: int = 8099,
    sweep_seconds: float | None = None,
    site_path: str | None = None,
) -> None:
    seconds = sweep_seconds if sweep_seconds is not None else float(
        controller.config.get("sweep_seconds", 60)
    )
    threading.Thread(target=_sweeper, args=(controller, seconds), daemon=True).start()
    server = ThreadingHTTPServer((host, port), make_handler(controller, site_path=site_path))
    print(f"cuttle controller on {host}:{port} (sweep {seconds}s)", flush=True)
    server.serve_forever()

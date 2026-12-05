"""Health checks for a rendered cluster."""
from __future__ import annotations

import json
import urllib.request
from urllib.request import ProxyHandler, build_opener

from .schema import Site

_OPENER = build_opener(ProxyHandler({}))


def _status(url: str, timeout: float = 2.0) -> tuple[bool, str]:
    try:
        with _OPENER.open(url, timeout=timeout) as resp:
            body = resp.read(2000)
            return True, f"HTTP {resp.status} ({len(body)} bytes)"
    except Exception as exc:  # noqa: BLE001
        return False, str(exc)


def run_doctor(site: Site) -> tuple[list[tuple[str, bool, str]], bool]:
    gateway = site.data.get("gateway", {})
    port = int(gateway.get("port", 4000))
    rows: list[tuple[str, bool, str]] = []
    ok, detail = _status(f"http://127.0.0.1:{port}/v1/models")
    rows.append((f"gateway :{port}", ok, detail))

    for host, cfg in site.hosts.items():
        for backend, params in cfg["backend"].items():
            url = params.get("control_url", params["gateway_url"])
            probe_url = url.rstrip("/") + "/v1/models"
            if backend == "omlx":
                probe_url = url.rstrip("/") + "/admin/api/models"
            if backend == "llama_swap":
                probe_url = url.rstrip("/") + "/running"
            ok, detail = _status(probe_url)
            rows.append((f"{host}/{backend}", ok, detail))

    return rows, all(row[1] for row in rows)


def print_report(rows: list[tuple[str, bool, str]]) -> None:
    width = max(len(name) for name, _, _ in rows) + 2
    for name, ok, detail in rows:
        mark = "OK" if ok else "FAIL"
        print(f"{mark:4} {name:<{width}} {detail}")

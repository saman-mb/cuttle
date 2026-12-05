"""Health checks for a rendered cluster."""
from __future__ import annotations

import urllib.request
from urllib.request import ProxyHandler, build_opener

from .schema import Site

_OPENER = build_opener(ProxyHandler({}))


def _status(url: str, timeout: float = 2.0, headers: dict[str, str] | None = None) -> tuple[bool, str]:
    req = urllib.request.Request(url, headers=headers or {})
    try:
        with _OPENER.open(req, timeout=timeout) as resp:
            body = resp.read(2000)
            return True, f"HTTP {resp.status} ({len(body)} bytes)"
    except Exception as exc:  # noqa: BLE001
        return False, str(exc)


def _candidates(url: str) -> list[str]:
    """host.docker.internal works inside Docker; from the host use loopback."""
    urls = [url]
    replaced = url.replace("host.docker.internal", "127.0.0.1")
    if replaced != url:
        urls.append(replaced)
    return urls


def run_doctor(site: Site) -> tuple[list[tuple[str, bool, str]], bool]:
    gateway = site.data.get("gateway", {})
    port = int(gateway.get("port", 4000))
    key = gateway.get("master_key", "sk-local-gateway")
    rows: list[tuple[str, bool, str]] = []
    ok = False
    detail = ""
    for url in _candidates(f"http://127.0.0.1:{port}/v1/models"):
        ok, detail = _status(url, headers={"Authorization": f"Bearer {key}"})
        if ok:
            break
    rows.append((f"gateway :{port}", ok, detail))

    for host, cfg in site.hosts.items():
        for backend, params in cfg["backend"].items():
            url = params.get("control_url", params["gateway_url"])
            suffix = "/v1/models"
            if backend == "omlx":
                suffix = "/admin/api/models"
            if backend == "llama_swap":
                suffix = "/running"
            ok = False
            detail = ""
            for base in _candidates(url.rstrip("/")):
                ok, detail = _status(base + suffix)
                if ok:
                    break
            if not ok and params.get("kind") == "supervised":
                # Supervised engines start on demand; down-but-configured is
                # a healthy state, not a failure.
                rows.append((f"{host}/{backend}", True, "supervised, starts on demand"))
                continue
            rows.append((f"{host}/{backend}", ok, detail))

    return rows, all(row[1] for row in rows)


def print_report(rows: list[tuple[str, bool, str]]) -> None:
    width = max(len(name) for name, _, _ in rows) + 2
    for name, ok, detail in rows:
        mark = "OK" if ok else "FAIL"
        print(f"{mark:4} {name:<{width}} {detail}")

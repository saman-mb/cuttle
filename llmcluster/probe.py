"""Best-effort hardware/backend probe -> starter site.yaml."""
from __future__ import annotations

import json
import platform
import subprocess
import sys
import urllib.request
from urllib.request import ProxyHandler, build_opener

import yaml

_OPENER = build_opener(ProxyHandler({}))

BACKENDS = {
    "omlx": ("http://127.0.0.1:8000", "/admin/api/models"),
    "mtplx": ("http://127.0.0.1:8004", "/v1/models"),
    "llama_swap": ("http://127.0.0.1:8080", "/running"),
    "ollama": ("http://127.0.0.1:11434", "/api/tags"),
}


def _run(cmd: list[str]) -> str:
    try:
        return subprocess.check_output(cmd, text=True, timeout=5).strip()
    except Exception:
        return ""


def detect_memory_gb() -> float:
    system = platform.system()
    if system == "Darwin":
        raw = _run(["sysctl", "-n", "hw.memsize"])
        if raw.isdigit():
            return round(int(raw) / 1024**3, 1)
    if system == "Linux":
        try:
            with open("/proc/meminfo", "r", encoding="utf-8") as fh:
                for line in fh:
                    if line.startswith("MemTotal:"):
                        return round(int(line.split()[1]) / 1024**2, 1)
        except OSError:
            pass
    return 0.0


def detect_chip() -> str:
    system = platform.system()
    if system == "Darwin":
        return _run(["sysctl", "-n", "machdep.cpu.brand_string"]) or "Apple Silicon"
    if system == "Linux":
        try:
            with open("/proc/cpuinfo", "r", encoding="utf-8") as fh:
                for line in fh:
                    if line.startswith("model name"):
                        return line.split(":", 1)[1].strip()
        except OSError:
            pass
    return platform.processor() or "unknown"


def detect_backends() -> dict[str, str]:
    found: dict[str, str] = {}
    for name, (base, path) in BACKENDS.items():
        try:
            with _OPENER.open(base + path, timeout=1.5) as resp:
                if resp.status < 500:
                    found[name] = base
        except Exception:
            continue
    return found


def probe() -> dict:
    return {
        "os": platform.system().lower(),
        "chip": detect_chip(),
        "memory_gb": detect_memory_gb(),
        "backends": detect_backends(),
    }


def starter_site(info: dict) -> dict:
    backends = info["backends"]
    host_backend: dict[str, dict] = {}
    for name, base in backends.items():
        host_backend[name] = {"gateway_url": base + "/v1", "control_url": base}
    if not host_backend:
        host_backend["llama_swap"] = {
            "gateway_url": "http://127.0.0.1:8080/v1",
            "control_url": "http://127.0.0.1:8080",
            "launcher": "llama-server",
        }
    first = next(iter(host_backend))
    return {
        "version": 1,
        "name": "my-cluster",
        "hosts": {
            "primary": {
                "os": info["os"],
                "chip": info["chip"],
                "memory_gb": info["memory_gb"] or 32,
                "backend": host_backend,
            }
        },
        "models": {
            "replace-me": {
                "memory_gb": 1,
                "placements": [
                    {"host": "primary", "backend": first, "model_id": "replace-me"}
                ],
            }
        },
        "routing": {
            "tiers": {"normal": ["replace-me"]},
            "fallbacks": {},
            "policy": {
                "idle_minutes": 15,
                "headroom_gb": 8,
                "preflight": {"normal": "ensure"},
                "wait_ms": {"normal": 6000},
            },
        },
    }


def main() -> int:
    info = probe()
    print(yaml.safe_dump(starter_site(info), sort_keys=False))
    print(f"# detected: {json.dumps(info)}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

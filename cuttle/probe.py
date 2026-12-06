"""Best-effort hardware/backend probe -> starter cluster.yaml."""
from __future__ import annotations

import json
import platform
import subprocess
import sys
import urllib.request
from urllib.request import ProxyHandler, build_opener

import yaml

_OPENER = build_opener(ProxyHandler({}))

# Ordered: omlx claims :8000 before vllm (same port, different admin API).
BACKENDS = {
    "omlx": ("http://127.0.0.1:8000", "/admin/api/models"),
    "vllm": ("http://127.0.0.1:8000", "/v1/models"),
    "ollama": ("http://127.0.0.1:11434", "/api/tags"),
    "lmstudio": ("http://127.0.0.1:1234", "/api/v0/models"),
    "llama_swap": ("http://127.0.0.1:8080", "/running"),
    "mtplx": ("http://127.0.0.1:8004", "/v1/models"),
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


def detect_backends(backends: dict[str, tuple[str, str]] | None = None) -> dict[str, str]:
    """Probe each known port; a base claimed by one backend is not
    re-probed by another (omlx and vllm both live on :8000)."""
    found: dict[str, str] = {}
    claimed: set[str] = set()
    for name, (base, path) in (backends or BACKENDS).items():
        if base in claimed:
            continue
        try:
            with _OPENER.open(base + path, timeout=1.5) as resp:
                if resp.status < 500:
                    found[name] = base
                    claimed.add(base)
        except Exception:
            continue
    return found


def _get(url: str, timeout: float = 2.0):
    with _OPENER.open(url, timeout=timeout) as resp:
        return json.load(resp)


def detect_models(name: str, base: str) -> list[dict]:
    """Best-effort model inventory for a detected backend."""
    base = base.rstrip("/")
    try:
        if name == "omlx":
            data = _get(base + "/admin/api/models")
            out = []
            for m in data.get("models", []):
                size = int(m.get("actual_size") or m.get("estimated_size") or 0)
                out.append({"id": m.get("id", ""), "size_gb": round(size / 1024**3, 2) if size else None})
            return [m for m in out if m["id"]]
        if name == "ollama":
            data = _get(base + "/api/tags")
            out = []
            for m in data.get("models", []):
                size = int(m.get("size") or 0)
                out.append({"id": m.get("name", ""), "size_gb": round(size / 1024**3, 2) if size else None})
            return [m for m in out if m["id"]]
        if name in ("llama_swap", "mtplx", "vllm", "supervised"):
            data = _get(base + "/v1/models")
            return [{"id": m.get("id", ""), "size_gb": None} for m in data.get("data", []) if m.get("id")]
        if name == "lmstudio":
            base = base.rstrip("/")
            base = base[: -len("/v1")] if base.endswith("/v1") else base
            data = _get(base + "/api/v0/models")
            return [{"id": m.get("id", ""), "size_gb": None} for m in data.get("data", []) if m.get("id")]
    except Exception:
        pass
    return []


def probe() -> dict:
    backends = detect_backends()
    return {
        "os": platform.system().lower(),
        "chip": detect_chip(),
        "memory_gb": detect_memory_gb(),
        "backends": backends,
        "models": {name: detect_models(name, base) for name, base in backends.items()},
    }


def _docker_base(base: str) -> str:
    return base.replace("127.0.0.1", "host.docker.internal").replace("localhost", "host.docker.internal")


def starter_site(info: dict, docker: bool = False) -> dict:
    backends = info["backends"]
    host_backend: dict[str, dict] = {}
    for name, base in backends.items():
        if docker:
            base = _docker_base(base)
        entry = {"gateway_url": base + "/v1", "control_url": base}
        if name == "llama_swap":
            entry["launcher"] = "llama-server"
        if name == "mtplx":
            entry["manual"] = True
        host_backend[name] = entry
    if not host_backend:
        host_backend["llama_swap"] = {
            "gateway_url": "http://127.0.0.1:8080/v1",
            "control_url": "http://127.0.0.1:8080",
            "launcher": "llama-server",
        }

    models: dict[str, dict] = {}
    for backend, items in (info.get("models") or {}).items():
        for item in items:
            model_id = item["id"]
            key = model_id
            if key in models:
                key = f"{model_id}@{backend}"
            placement = {"host": "primary", "backend": backend, "model_id": model_id}
            if backend == "llama_swap":
                placement["model_file"] = f"/path/to/{model_id.split('/')[-1]}.gguf"
            models[key] = {
                "memory_gb": item.get("size_gb") or 1,
                "placements": [placement],
            }

    if not models:
        first = next(iter(host_backend))
        placement = {"host": "primary", "backend": first, "model_id": "replace-me"}
        if first == "llama_swap":
            placement["model_file"] = "/path/to/replace-me.gguf"
        models["replace-me"] = {"memory_gb": 1, "placements": [placement]}

    ordered = sorted(models, key=lambda n: models[n].get("memory_gb") or 0)
    tiers: dict[str, list[str]] = {"trivial": [], "normal": [], "heavy": []}
    if len(ordered) == 1:
        tiers["normal"] = ordered
    elif len(ordered) == 2:
        tiers["trivial"] = ordered[:1]
        tiers["normal"] = ordered[1:]
    else:
        tiers["trivial"] = ordered[:1]
        tiers["normal"] = ordered[1:-1]
        tiers["heavy"] = ordered[-1:]

    fallbacks = {}
    for i, name in enumerate(ordered[:-1]):
        fallbacks[name] = ordered[i + 1:]

    return {
        "version": 2,
        "name": "my-cluster",
        "hosts": {
            "primary": {
                "os": info["os"],
                "chip": info["chip"],
                "memory_gb": info["memory_gb"] or 32,
                "backend": host_backend,
            }
        },
        "models": models,
        "routing": {
            "tiers": tiers,
            "fallbacks": fallbacks,
            "policy": {
                "idle_minutes": 15,
                "headroom_gb": 8,
                "default_tier": "normal",
                "preflight": {"trivial": "ensure", "normal": "ensure", "heavy": "skip"},
                "wait_ms": {"default": 5000, "trivial": 2000, "normal": 6000},
            },
        },
    }


def main(native: bool = False) -> int:
    info = probe()
    print(yaml.safe_dump(starter_site(info, docker=not native), sort_keys=False))
    print(f"# detected: {json.dumps(info)}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

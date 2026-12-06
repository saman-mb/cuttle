"""cuttled — the native control plane daemon.

Supervises the router, controller, and LiteLLM as detached child processes
(via `cuttle.proc`): adopt-on-restart, crash respawns in the monitor loop,
clear port-collision errors, never kills a process it didn't spawn.
"""
from __future__ import annotations

import json
import secrets
import shutil
import socket
import sys
import time
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from urllib.request import ProxyHandler, build_opener

import yaml

from . import proc

_OPENER = build_opener(ProxyHandler({}))


@dataclass
class Child:
    name: str
    argv: list[str]
    port: int
    health_path: str = "/healthz"
    env: dict[str, str] = field(default_factory=dict)


def port_in_use(port: int, host: str = "127.0.0.1") -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex((host, port)) == 0


def _health_ok(port: int, path: str, timeout: float = 2.0) -> bool:
    try:
        url = f"http://127.0.0.1:{port}{path}"
        with _OPENER.open(url, timeout=timeout) as resp:
            return 200 <= resp.status < 300
    except Exception:  # noqa: BLE001
        return False


def load_env_file(path: str | Path) -> dict[str, str]:
    """Minimal KEY=VALUE loader (.env). Comments and blanks skipped."""
    env: dict[str, str] = {}
    p = Path(path)
    if not p.exists():
        return env
    for line in p.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, _, value = line.partition("=")
        env[key.strip()] = value.strip().strip("'\"")
    return env


def default_children(
    cluster_path: str,
    rendered_dir: str,
    *,
    router_port: int = 4000,
    controller_port: int = 8099,
    litellm_port: int = 4001,
) -> list[Child]:
    """The production trio, built from the current interpreter."""
    py = sys.executable
    litellm_bin = shutil.which("litellm") or str(Path(py).parent / "litellm")
    cluster = str(Path(cluster_path).resolve())
    cluster_dir = Path(cluster).parent
    litellm_config = str(Path(rendered_dir).resolve() / "litellm.yaml")

    try:
        cluster_data = yaml.safe_load(Path(cluster).read_text()) or {}
    except (OSError, yaml.YAMLError):
        cluster_data = {}
    master_key = (cluster_data.get("gateway") or {}).get("master_key", "")
    extra_env = load_env_file(cluster_dir / ".env")

    litellm_env: dict[str, str] = dict(extra_env)
    if master_key:
        litellm_env["LITELLM_MASTER_KEY"] = str(master_key)
    router_env: dict[str, str] = {
        "CONTROLLER_URL": f"http://127.0.0.1:{controller_port}",
        **extra_env,
    }
    return [
        Child(
            name="cuttle-controller",
            argv=[
                py, "-m", "cuttle", "controller",
                "--site", cluster,
                "--host", "127.0.0.1",
                "--port", str(controller_port),
            ],
            port=controller_port,
            health_path="/healthz",
        ),
        Child(
            name="cuttle-litellm",
            argv=[
                litellm_bin,
                "--config", litellm_config,
                "--port", str(litellm_port),
                "--num_workers", "1",
            ],
            port=litellm_port,
            health_path="/health/liveliness",
            env=litellm_env,
        ),
        Child(
            name="cuttle-router",
            argv=[
                py, "-m", "cuttle", "router", cluster,
                "--litellm", f"http://127.0.0.1:{litellm_port}",
                "--host", "127.0.0.1",
                "--port", str(router_port),
            ],
            port=router_port,
            health_path="/healthz",
            env=router_env,
        ),
    ]


def cluster_ports(cluster_path: str | None) -> tuple[int, int, int]:
    """(router, controller, litellm) ports from cluster.yaml; defaults."""
    router, controller, litellm = 4000, 8099, 4001
    if cluster_path and Path(cluster_path).exists():
        try:
            data = yaml.safe_load(Path(cluster_path).read_text()) or {}
            gateway = data.get("gateway") or {}
            router = int(gateway.get("port", router))
            controller = int(gateway.get("controller_port", controller))
            litellm = int(gateway.get("litellm_port", litellm))
        except (OSError, yaml.YAMLError, TypeError, ValueError):
            pass
    return router, controller, litellm


class Daemon:
    def __init__(
        self,
        cluster_path: str,
        children: list[Child] | None = None,
        rendered_dir: str = "rendered",
    ):
        self.cluster_path = cluster_path
        if children is not None:
            self.children = children
        else:
            router_port, controller_port, litellm_port = cluster_ports(cluster_path)
            self.children = default_children(
                cluster_path,
                rendered_dir,
                router_port=router_port,
                controller_port=controller_port,
                litellm_port=litellm_port,
            )

    # ---- lifecycle ----------------------------------------------------
    def start_children(self, wait_s: float = 25.0) -> dict:
        # Missing binaries (e.g. litellm without the [native] extra) must be
        # a clear error, never an unhandled Popen traceback.
        for child in self.children:
            binary = child.argv[0]
            if not (Path(binary).exists() or shutil.which(binary)):
                return {
                    "started": [],
                    "adopted": [],
                    "error": (
                        f"{binary} is not installed — {child.name} cannot start. "
                        'Install the native extras: pip install "cuttle[native]"'
                    ),
                }
        started: list[str] = []
        adopted: list[str] = []
        for child in self.children:
            if proc.owned(child.name):
                adopted.append(child.name)
                continue
            if port_in_use(child.port):
                return {
                    "started": started,
                    "adopted": adopted,
                    "error": (
                        f"port {child.port} is already in use by another process "
                        f"and {child.name} is not running under cuttle — "
                        "stop it or change the port"
                    ),
                }
            proc.spawn(child.name, child.argv, env=child.env or None)
            started.append(child.name)

        deadline = time.time() + wait_s
        pending = [c for c in self.children if not _health_ok(c.port, c.health_path)]
        while pending and time.time() < deadline:
            pending = [c for c in pending if not _health_ok(c.port, c.health_path)]
            if pending:
                time.sleep(0.5)
        unhealthy = [c.name for c in pending]
        if not unhealthy:
            # Exec-wrappers rewrite cmdlines (venv shims); re-record so
            # strict adopt() also matches from now on.
            for child in self.children:
                proc.refresh_meta(child.name)
        return {
            "started": started,
            "adopted": adopted,
            "unhealthy": unhealthy,
            "error": f"children did not become healthy: {', '.join(unhealthy)}" if unhealthy else None,
        }

    def stop_children(self) -> dict:
        stopped: list[str] = []
        missing: list[str] = []
        for child in self.children:
            if proc.owned(child.name):
                proc.stop(child.name)
                stopped.append(child.name)
            else:
                missing.append(child.name)
        return {"stopped": stopped, "not_running": missing}

    def status(self) -> dict:
        children: dict[str, dict] = {}
        for child in self.children:
            info = proc.adopt(child.name)
            alive = proc.owned(child.name)
            children[child.name] = {
                "alive": alive,
                "pid": info.pid if (info and alive) else (proc._meta(child.name) or {}).get("pid"),
                "port": child.port,
                "healthy": _health_ok(child.port, child.health_path),
            }
        return {"cluster": self.cluster_path, "children": children}

    def run_forever(self, interval: float = 10.0) -> None:
        """Monitor loop: respawn crashed children, keep engines untouched."""
        backoff: dict[str, float] = {}
        while True:
            for child in self.children:
                if proc.alive(child.name):
                    continue
                now = time.time()
                if now < backoff.get(child.name, 0):
                    continue
                backoff[child.name] = now + 30
                if port_in_use(child.port):
                    continue  # something else owns the port; do not fight it
                proc.spawn(child.name, child.argv, env=child.env or None)
            time.sleep(interval)


def ensure_master_key(cluster_path: str) -> str:
    """Generate a random master key if the config has none. Idempotent.

    Existing keys are kept (harnesses point at them); a backup of the
    previous config is written before any edit.
    """
    path = Path(cluster_path)
    data = yaml.safe_load(path.read_text()) or {}
    gateway = data.setdefault("gateway", {})
    existing = gateway.get("master_key")
    if existing:
        return str(existing)

    key = f"sk-cuttle-{secrets.token_urlsafe(24)}"
    gateway["master_key"] = key
    backup_dir = path.parent / "backups"
    backup_dir.mkdir(exist_ok=True)
    backup = backup_dir / f"{path.stem}.bak-{time.strftime('%Y%m%d-%H%M%S')}.yaml"
    shutil.copyfile(path, backup)
    path.write_text(
        yaml.safe_dump(data, sort_keys=False, allow_unicode=True, default_flow_style=False, width=120)
    )
    return key


# ── cluster path resolution (cwd first, recorded fallback) ────────────
def cluster_path_file() -> Path:
    return Path.home() / ".cuttle" / "cluster-path"


def record_cluster_path(cluster_path: str) -> None:
    p = cluster_path_file()
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(str(Path(cluster_path).resolve()))


def resolve_cluster_path() -> str | None:
    """The cluster config to operate on: ./cluster.yaml wins, then the
    recorded path from the last successful `up`. None means neither."""
    cwd = Path.cwd() / "cluster.yaml"
    if cwd.exists():
        return str(cwd)
    recorded = cluster_path_file()
    if recorded.exists():
        candidate = Path(recorded.read_text().strip())
        if candidate.exists():
            return str(candidate)
    return None


# ── user-service install (macOS launchd / Linux systemd) ─────────────
SERVICE_ID = "com.cuttle.daemon"


def _service_paths() -> tuple[Path, Path]:
    import platform

    home = Path.home()
    if platform.system() == "Darwin":
        return (
            home / "Library" / "LaunchAgents" / f"{SERVICE_ID}.plist",
            home / ".cuttle" / "logs",
        )
    return (
        home / ".config" / "systemd" / "user" / "cuttle.service",
        home / ".cuttle" / "logs",
    )


def _launchd_plist(cluster_dir: str, py: str) -> str:
    logs = (Path.home() / ".cuttle" / "logs").resolve()
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{SERVICE_ID}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{py}</string>
        <string>-m</string>
        <string>cuttle</string>
        <string>daemon</string>
        <string>run</string>
    </array>
    <key>WorkingDirectory</key><string>{cluster_dir}</string>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>StandardOutPath</key><string>{logs}/cuttled.out</string>
    <key>StandardErrorPath</key><string>{logs}/cuttled.err</string>
</dict>
</plist>
"""


def _systemd_unit(cluster_dir: str, py: str) -> str:
    return f"""[Unit]
Description=cuttle daemon (native LLM control plane)
After=network-online.target

[Service]
Type=simple
WorkingDirectory={cluster_dir}
ExecStart={py} -m cuttle daemon run
Restart=always
RestartSec=10

[Install]
WantedBy=default.target
"""


def install_service(cluster_path: str) -> int:
    import os
    import platform
    import subprocess

    path, logs = _service_paths()
    logs.mkdir(parents=True, exist_ok=True)
    cluster_dir = str(Path(cluster_path).resolve().parent)
    py = sys.executable
    content = (
        _launchd_plist(cluster_dir, py)
        if platform.system() == "Darwin"
        else _systemd_unit(cluster_dir, py)
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    existed = path.exists()
    path.write_text(content)

    if platform.system() == "Darwin":
        uid = os.getuid()
        subprocess.run(["launchctl", "bootout", f"gui/{uid}", str(path)], capture_output=True)
        result = subprocess.run(["launchctl", "bootstrap", f"gui/{uid}", str(path)], capture_output=True, text=True)
        if result.returncode != 0:
            print(f"warning: launchctl bootstrap: {result.stderr.strip()}", file=sys.stderr)
        subprocess.run(["launchctl", "kickstart", f"gui/{uid}/{SERVICE_ID}"], capture_output=True)
        print(f"cuttled installed as launchd agent: {path} ({'updated' if existed else 'created'})")
        print("starts at login; logs in ~/.cuttle/logs/")
        return 0

    subprocess.run(["systemctl", "--user", "daemon-reload"], capture_output=True)
    subprocess.run(["systemctl", "--user", "enable", "--now", "cuttle"], capture_output=True)
    print(f"cuttled installed as systemd user unit: {path}")
    linger = subprocess.run(
        ["loginctl", "show-user", "--property=Linger", os.environ.get("USER", "")],
        capture_output=True, text=True,
    ).stdout
    if "Linger=yes" not in linger:
        print("hint: enable lingering so cuttled survives logout:")
        print(f"  sudo loginctl enable-linger {os.environ.get('USER', '')}")
    return 0


def uninstall_service() -> int:
    import os
    import platform
    import subprocess

    path, _logs = _service_paths()
    if not path.exists():
        print("no cuttled service installed")
        return 0
    if platform.system() == "Darwin":
        uid = os.getuid()
        subprocess.run(["launchctl", "bootout", f"gui/{uid}", str(path)], capture_output=True)
    else:
        subprocess.run(["systemctl", "--user", "disable", "--now", "cuttle"], capture_output=True)
    path.unlink()
    print("cuttled service removed (children and engines left as they are)")
    return 0

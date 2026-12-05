"""Process manager for supervised engines and daemon children.

Every managed process is spawned detached (own session), recorded in a
pidfile-style JSON meta file, and re-adopted by pid + cmdline match after a
daemon restart — a crash never orphans or double-spawns an engine, and
cuttle never signals a process whose cmdline doesn't match what it spawned.
"""
from __future__ import annotations

import json
import os
import signal
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import psutil


def run_dir() -> Path:
    return Path(os.environ.get("CUTTLE_RUN_DIR", "~/.cuttle/run")).expanduser()


@dataclass
class ProcInfo:
    pid: int
    argv: list[str]
    started_ts: float


def _meta_path(name: str) -> Path:
    return run_dir() / f"{name}.json"


def _log_path(name: str) -> Path:
    return run_dir() / f"{name}.log"


def _meta(name: str) -> dict[str, Any] | None:
    path = _meta_path(name)
    if not path.exists():
        return None
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return None


def _settle_cmdline(pid: int, argv: list[str], settle_s: float = 2.0) -> list[str]:
    """Wait out exec-wrappers and record the cmdline the process becomes.

    Launchers like `mtplx serve` re-exec into a different command line
    within milliseconds; adoption must match the post-exec args or a healthy
    engine reads as dead. Samples until the cmdline is stable or the window
    closes; falls back to the spawn argv.
    """
    deadline = time.time() + settle_s
    last: list[str] | None = None
    while time.time() < deadline:
        try:
            live = psutil.Process(pid).cmdline()
        except (psutil.NoSuchProcess, psutil.AccessDenied, psutil.ZombieProcess):
            return argv
        if live and live != last:
            last = live
            time.sleep(0.25)
            continue
        if live and live == last:
            return live if len(live) > 1 else argv
        time.sleep(0.25)
    return last or argv


def spawn(name: str, argv: list[str], env: dict[str, str] | None = None) -> ProcInfo:
    """Start a detached process and record its identity."""
    run_dir().mkdir(parents=True, exist_ok=True)
    log = open(_log_path(name), "ab")
    try:
        proc_ = subprocess.Popen(
            argv,
            stdout=log,
            stderr=log,
            stdin=subprocess.DEVNULL,
            start_new_session=True,
            env={**os.environ, **(env or {})},
        )
    finally:
        log.close()
    settled = _settle_cmdline(proc_.pid, list(argv))
    info = ProcInfo(pid=proc_.pid, argv=settled, started_ts=time.time())
    _meta_path(name).write_text(
        json.dumps({"pid": info.pid, "argv": info.argv, "started_ts": info.started_ts})
    )
    return info


def _live_process(meta: dict[str, Any]) -> psutil.Process | None:
    """The pid's live process, only if the cmdline matches the record.

    Compares arguments only (argv[1:]): on macOS psutil reports the resolved
    framework binary in argv[0], so the spawn-time executable path never
    matches. Processes spawned without arguments cannot be safely adopted.
    """
    try:
        p = psutil.Process(int(meta["pid"]))
        if not p.is_running() or p.status() == psutil.STATUS_ZOMBIE:
            return None
        live = " ".join(p.cmdline()[1:])
        recorded = " ".join(meta.get("argv", [])[1:])
        if not recorded or recorded not in live:
            return None
        return p
    except (psutil.NoSuchProcess, psutil.AccessDenied, ValueError, KeyError, IndexError):
        return None


def adopt(name: str) -> ProcInfo | None:
    """Recover a previously spawned process from its meta file."""
    meta = _meta(name)
    if not meta:
        return None
    if _live_process(meta) is None:
        return None
    return ProcInfo(
        pid=int(meta["pid"]), argv=list(meta.get("argv", [])), started_ts=float(meta.get("started_ts", 0.0))
    )


def alive(name: str) -> bool:
    return adopt(name) is not None


def stop(name: str, timeout: float = 10.0) -> bool:
    """Terminate a process group we spawned. True when it is gone.

    Never signals a live process whose cmdline doesn't match the record:
    that process isn't ours.
    """
    meta = _meta(name)
    if meta:
        p = _live_process(meta)
        if p is not None:
            try:
                pgid = os.getpgid(p.pid)
                os.killpg(pgid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError):
                p.terminate()
            try:
                p.wait(timeout=timeout)
            except psutil.TimeoutExpired:
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError, UnboundLocalError):
                    p.kill()
                p.wait(timeout=5)
    if meta:
        try:
            _meta_path(name).unlink(missing_ok=True)
        except OSError:
            pass
    return not alive(name)


def processes() -> dict[str, ProcInfo]:
    """All currently adopted processes."""
    out: dict[str, ProcInfo] = {}
    for path in run_dir().glob("*.json"):
        info = adopt(path.stem)
        if info:
            out[path.stem] = info
    return out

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

_WINDOWS = os.name == "nt"


def _popen_kwargs() -> dict:
    """Detached spawn, per-platform: own session on POSIX, new process group
    on Windows (no sessions there)."""
    if _WINDOWS:
        return {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
    return {"start_new_session": True}


def _group_id(pid: int) -> int | None:
    if _WINDOWS:
        return None
    try:
        return os.getpgid(pid)
    except (ProcessLookupError, PermissionError, OSError):
        return None


def _signal_group(pid: int, sig: int) -> None:
    """Terminate the process (and its group on POSIX; children on Windows)."""
    if _WINDOWS:
        p = psutil.Process(pid)
        for child in p.children(recursive=True):
            try:
                child.terminate()
            except psutil.Error:
                pass
        p.terminate()
        return
    os.killpg(os.getpgid(pid), sig)


def _hard_kill_group(pid: int) -> None:
    if _WINDOWS:
        p = psutil.Process(pid)
        for child in p.children(recursive=True):
            try:
                child.kill()
            except psutil.Error:
                pass
        p.kill()
        return
    os.killpg(os.getpgid(pid), signal.SIGKILL)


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
            env={**os.environ, **(env or {})},
            **_popen_kwargs(),
        )
    finally:
        log.close()
    info = ProcInfo(pid=proc_.pid, argv=list(argv), started_ts=time.time())
    # On POSIX, start_new_session guarantees pgid == pid at spawn; recording
    # it lets stop() verify the group is still OURS even after exec-wrappers
    # rewrite the cmdline, and never signal a recycled pid's group. Windows
    # has no process groups to verify — identity falls back to cmdline match.
    meta: dict[str, Any] = {"pid": info.pid, "argv": info.argv, "started_ts": info.started_ts}
    if not _WINDOWS:
        meta["pgid"] = proc_.pid
    _meta_path(name).write_text(json.dumps(meta))
    return info


def running(name: str) -> bool:
    """Fresh-spawn liveness: the recorded pid is alive, whatever its cmdline.

    Meaningful only for the caller that just spawned the process (identity
    is fresh). Cross-restart checks must use adopt().
    """
    meta = _meta(name)
    if not meta:
        return False
    try:
        p = psutil.Process(int(meta["pid"]))
        return p.is_running() and p.status() != psutil.STATUS_ZOMBIE
    except (psutil.NoSuchProcess, psutil.AccessDenied, ValueError, KeyError):
        return False


def owned(name: str) -> bool:
    """Is this process ours and alive, exec-rewrite-proof?

    Identity = the pgid recorded at spawn (start_new_session makes it ours):
    venv shims and launchers re-exec into different cmdlines, but the process
    group never changes. Legacy meta without a pgid falls back to strict
    cmdline matching.
    """
    meta = _meta(name)
    if not meta:
        return False
    try:
        p = psutil.Process(int(meta["pid"]))
        if not p.is_running() or p.status() == psutil.STATUS_ZOMBIE:
            return False
        if meta.get("pgid"):
            return _group_id(p.pid) == int(meta["pgid"])
        return _live_process(meta) is not None
    except (psutil.NoSuchProcess, psutil.AccessDenied, ValueError, KeyError):
        return False


def running_pid(pid: int) -> bool:
    """Is this raw pid alive? (test/inspection helper)"""
    try:
        p = psutil.Process(pid)
        return p.is_running() and p.status() != psutil.STATUS_ZOMBIE
    except (psutil.NoSuchProcess, psutil.AccessDenied, ValueError):
        return False


def refresh_meta(name: str) -> ProcInfo | None:
    """Re-record the live cmdline (exec-wrappers rewrite it)."""
    meta = _meta(name)
    if not meta:
        return None
    try:
        live = psutil.Process(int(meta["pid"])).cmdline()
    except (psutil.NoSuchProcess, psutil.AccessDenied, ValueError, KeyError):
        return None
    if not live:
        return None
    meta["argv"] = live
    _meta_path(name).write_text(json.dumps(meta))
    return ProcInfo(
        pid=int(meta["pid"]), argv=list(live), started_ts=float(meta.get("started_ts", 0.0))
    )


def _live_process(meta: dict[str, Any]) -> psutil.Process | None:
    """The pid's live process, only if the args match the record exactly.

    Compares arguments only (argv[1:]): on macOS psutil reports the resolved
    framework binary in argv[0], so the spawn-time executable path never
    matches. Exact equality, never substring: "sleep 30" is not "sleep 300".
    Processes spawned without arguments cannot be safely adopted.
    """
    try:
        p = psutil.Process(int(meta["pid"]))
        if not p.is_running() or p.status() == psutil.STATUS_ZOMBIE:
            return None
        live = " ".join(p.cmdline()[1:])
        recorded = " ".join(meta.get("argv", [])[1:])
        if not recorded or recorded != live:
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

    Identity is the recorded pgid (created by our spawn's start_new_session):
    if the pid now leads a different group — stale meta plus pid reuse — the
    process is not ours and is never signaled. Legacy meta without a pgid
    falls back to exact cmdline verification.
    """
    meta = _meta(name)
    if meta:
        ours = False
        try:
            p = psutil.Process(int(meta["pid"]))
            alive = p.is_running() and p.status() != psutil.STATUS_ZOMBIE
        except (psutil.NoSuchProcess, psutil.AccessDenied, ValueError, KeyError):
            alive = False
            p = None
        if alive:
            if meta.get("pgid"):
                try:
                    ours = os.getpgid(p.pid) == int(meta["pgid"])
                except (ProcessLookupError, PermissionError, OSError):
                    ours = False
            else:
                ours = _live_process(meta) is not None
        if ours and p is not None:
            try:
                _signal_group(p.pid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError, psutil.Error):
                p.terminate()
            try:
                p.wait(timeout=timeout)
            except psutil.TimeoutExpired:
                try:
                    _hard_kill_group(p.pid)
                except (psutil.Error, OSError):
                    pass
                p.wait(timeout=5)
        try:
            _meta_path(name).unlink(missing_ok=True)
        except OSError:
            pass
    return not running(name)


def processes() -> dict[str, ProcInfo]:
    """All currently adopted processes."""
    out: dict[str, ProcInfo] = {}
    for path in run_dir().glob("*.json"):
        info = adopt(path.stem)
        if info:
            out[path.stem] = info
    return out

"""Process manager: detached spawn, pidfile adopt, guarded stop."""
import json
import os
import signal
import time

import pytest

from cuttle import proc


@pytest.fixture(autouse=True)
def run_dir(tmp_path, monkeypatch):
    monkeypatch.setenv("CUTTLE_RUN_DIR", str(tmp_path / "run"))
    yield tmp_path / "run"


def test_spawn_is_alive_and_recorded(run_dir):
    info = proc.spawn("t-sleep", ["sleep", "300"])
    assert info.pid > 0
    assert proc.alive("t-sleep")
    meta = run_dir / "t-sleep.json"
    assert meta.exists()


def test_stop_terminates_and_cleans(run_dir):
    proc.spawn("t-sleep", ["sleep", "300"])
    assert proc.stop("t-sleep", timeout=5)
    assert not proc.alive("t-sleep")
    assert not (run_dir / "t-sleep.json").exists()


def test_adopt_recovers_pid_after_memory_loss(run_dir):
    info = proc.spawn("t-sleep", ["sleep", "300"])
    # in-memory state gone (daemon restart) — adopt from pidfile
    again = proc.adopt("t-sleep")
    assert again is not None and again.pid == info.pid


def test_adopt_returns_none_for_dead_process(run_dir):
    info = proc.spawn("t-sleep", ["sleep", "300"])
    os.kill(info.pid, signal.SIGKILL)
    time.sleep(0.2)
    assert proc.adopt("t-sleep") is None


def test_adopt_rejects_cmdline_mismatch(run_dir):
    info = proc.spawn("t-real", ["sleep", "300"])
    meta = run_dir / "t-real.json"
    meta.write_text(meta.read_text().replace('"300"', '"999"'))
    # pid alive but arguments don't match → not ours, never signal it
    assert proc.adopt("t-real") is None
    os.kill(info.pid, signal.SIGTERM)  # cleanup by hand


def test_adopt_requires_exact_args_not_substring(run_dir):
    # "sleep 30" is a substring of "sleep 300": substring identity is not
    # identity. A tampered/stale meta must not adopt a lookalike process.
    info = proc.spawn("t-sub", ["sleep", "300"])
    meta = run_dir / "t-sub.json"
    meta.write_text(meta.read_text().replace('"300"', '"30"'))
    assert proc.adopt("t-sub") is None
    os.kill(info.pid, signal.SIGTERM)


def test_stop_refuses_foreign_pgid(run_dir):
    # Identity is the recorded pgid: a pid whose group doesn't match (stale
    # meta + pid reuse) is not ours — stop must refuse to signal it.
    info = proc.spawn("t-pgid", ["sleep", "300"])
    meta = run_dir / "t-pgid.json"
    data = json.loads(meta.read_text())
    data["pgid"] = data["pid"] + 1000  # wrong group → not ours
    meta.write_text(json.dumps(data))
    proc.stop("t-pgid")  # must refuse, not raise
    time.sleep(0.3)
    # the real process was NOT signaled
    assert proc.running_pid(info.pid)
    os.kill(info.pid, signal.SIGTERM)  # cleanup by hand
    time.sleep(0.3)


def test_stop_without_process_is_a_noop(run_dir):
    assert proc.stop("never-spawned")


def test_spawn_records_post_exec_cmdline(run_dir):
    # bash -c 'exec sleep 300' re-execs into a different cmdline; monitoring
    # a fresh spawn must use running(), and refresh_meta must re-record what
    # the process BECAME so later adoption still matches.
    info = proc.spawn("t-reexec", ["bash", "-c", "exec sleep 300"])
    assert proc.running("t-reexec")  # fresh spawn: pid identity, any cmdline
    time.sleep(0.5)
    proc.refresh_meta("t-reexec")
    assert proc.alive("t-reexec")  # strict match against the post-exec args
    assert proc.stop("t-reexec")
    assert not proc.running("t-reexec")


def test_spawn_appends_to_log(run_dir):
    proc.spawn("t-echo", ["bash", "-c", "echo hello-from-child"])
    time.sleep(0.5)
    log = run_dir / "t-echo.log"
    assert "hello-from-child" in log.read_text()

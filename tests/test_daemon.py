"""cuttled: supervised children (router/controller/litellm), port guards,
master-key generation."""
import socket
import sys
import time
from pathlib import Path

import pytest
import yaml

from cuttle import proc
from cuttle.daemon import Daemon, Child, ensure_master_key, port_in_use


@pytest.fixture(autouse=True)
def run_dir(tmp_path, monkeypatch):
    monkeypatch.setenv("CUTTLE_RUN_DIR", str(tmp_path / "run"))
    yield
    for child in ("stub-a", "stub-b"):
        proc.stop(child)


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def stub_child(name: str) -> Child:
    port = free_port()
    return Child(
        name=name,
        argv=[sys.executable, "-m", "http.server", str(port)],
        port=port,
        health_path="/",
    )


def make_daemon(*children: Child) -> Daemon:
    d = Daemon(cluster_path="/nonexistent", children=list(children))
    return d


def test_start_children_spawns_and_waits_for_health():
    a, b = stub_child("stub-a"), stub_child("stub-b")
    d = make_daemon(a, b)
    result = d.start_children(wait_s=15)
    assert result["started"] == ["stub-a", "stub-b"]
    assert proc.alive("stub-a") and proc.alive("stub-b")


def test_start_is_idempotent_adopts_running_children():
    a = stub_child("stub-a")
    d = make_daemon(a)
    d.start_children(wait_s=15)
    pid_before = proc.adopt("stub-a").pid
    result = d.start_children(wait_s=15)
    assert result["adopted"] == ["stub-a"]
    assert proc.adopt("stub-a").pid == pid_before


def test_stop_children_stops_only_ours():
    a, b = stub_child("stub-a"), stub_child("stub-b")
    d = make_daemon(a, b)
    d.start_children(wait_s=15)
    d.stop_children()
    assert not proc.alive("stub-a") and not proc.alive("stub-b")


def test_status_reports_children():
    a = stub_child("stub-a")
    d = make_daemon(a)
    d.start_children(wait_s=15)
    s = d.status()
    assert s["children"]["stub-a"]["alive"] is True
    assert s["children"]["stub-a"]["healthy"] is True


def test_children_survive_exec_rewrites_in_status_and_stop(tmp_path, monkeypatch):
    """The litellm venv shim re-execs into a different cmdline; status must
    still see the child and stop_children must actually stop it."""
    monkeypatch.setenv("CUTTLE_RUN_DIR", str(tmp_path / "run"))
    port = free_port()
    child = Child(
        name="stub-shim",
        argv=["bash", "-c", f"exec {sys.executable} -m http.server {port}"],
        port=port,
        health_path="/",
    )
    d = make_daemon(child)
    result = d.start_children(wait_s=15)
    assert not result.get("error"), result
    assert d.status()["children"]["stub-shim"]["alive"] is True
    stopped = d.stop_children()
    assert stopped["stopped"] == ["stub-shim"]
    from cuttle import proc

    assert not proc.running("stub-shim")


def test_missing_binary_is_a_clear_error_not_a_traceback(tmp_path):
    from cuttle.daemon import Child

    d = make_daemon(Child(name="stub-missing", argv=["/nonexistent/binary-x"], port=free_port()))
    result = d.start_children(wait_s=2)
    assert result["error"]
    assert "/nonexistent/binary-x" in result["error"]
    assert "native" in result["error"]  # install hint


def test_port_collision_is_a_clear_error_not_a_kill():
    a = stub_child("stub-a")
    d = make_daemon(a)
    squatter = socket.socket()
    squatter.bind(("127.0.0.1", a.port))
    squatter.listen(1)
    try:
        result = d.start_children(wait_s=2)
        assert result["error"]
        assert str(a.port) in result["error"]
        assert not proc.alive("stub-a")
    finally:
        squatter.close()


def test_port_in_use_detects_listener():
    port = free_port()
    assert not port_in_use(port)
    s = socket.socket()
    s.bind(("127.0.0.1", port))
    s.listen(1)
    try:
        assert port_in_use(port)
    finally:
        s.close()


def test_ensure_master_key_generates_when_absent(tmp_path):
    path = tmp_path / "cluster.yaml"
    path.write_text(
        yaml.safe_dump(
            {"version": 2, "gateway": {"port": 4000}, "hosts": {}, "models": {}, "routing": {}}
        )
    )
    key = ensure_master_key(str(path))
    assert key.startswith("sk-cuttle-")
    data = yaml.safe_load(path.read_text())
    assert data["gateway"]["master_key"] == key
    backups = list((tmp_path / "backups").glob("*.yaml")) if (tmp_path / "backups").exists() else []
    assert backups, "a backup of the previous config must exist"


def test_ensure_master_key_keeps_existing(tmp_path):
    path = tmp_path / "cluster.yaml"
    path.write_text(
        yaml.safe_dump(
            {
                "version": 2,
                "gateway": {"port": 4000, "master_key": "sk-my-key"},
                "hosts": {},
                "models": {},
                "routing": {},
            }
        )
    )
    assert ensure_master_key(str(path)) == "sk-my-key"


def test_daemon_reads_ports_from_cluster(tmp_path):
    from cuttle.daemon import Daemon, cluster_ports

    path = tmp_path / "cluster.yaml"
    path.write_text(
        yaml.safe_dump(
            {"version": 2, "gateway": {"port": 4100, "controller_port": 8199, "litellm_port": 4101}}
        )
    )
    assert cluster_ports(str(path)) == (4100, 8199, 4101)
    d = Daemon(str(path))
    by_port = {c.port: c.name for c in d.children}
    assert by_port == {8199: "cuttle-controller", 4101: "cuttle-litellm", 4100: "cuttle-router"}
    assert cluster_ports(str(tmp_path / "missing.yaml")) == (4000, 8099, 4001)


def test_default_children_pass_master_key_to_litellm(tmp_path):
    from cuttle.daemon import default_children

    path = tmp_path / "cluster.yaml"
    path.write_text(
        yaml.safe_dump({"version": 2, "gateway": {"port": 4000, "master_key": "sk-x"}})
    )
    children = default_children(str(path), str(tmp_path))
    litellm = next(c for c in children if c.name == "cuttle-litellm")
    assert litellm.env["LITELLM_MASTER_KEY"] == "sk-x"


def test_env_file_is_loaded_and_merged(tmp_path):
    from cuttle.daemon import load_env_file

    env_file = tmp_path / ".env"
    env_file.write_text("CLOUD_KEY=abc\n# comment\nEMPTY_LINE_OK=yes\n")
    env = load_env_file(env_file)
    assert env == {"CLOUD_KEY": "abc", "EMPTY_LINE_OK": "yes"}


def test_dry_run_has_zero_side_effects(tmp_path, monkeypatch):
    """up --dry-run from a foreign dir must not create files or inject keys."""
    import argparse

    from cuttle.cli import _cmd_up

    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("HOME", str(tmp_path))
    args = argparse.Namespace(dry_run=True, doctor=False)
    code = _cmd_up(args)
    assert code == 1, "foreign dir without --init must refuse"
    assert not (tmp_path / "cluster.yaml").exists()
    assert not (tmp_path / "rendered").exists()
    assert not (tmp_path / "backups").exists()


def test_resolve_cluster_path_prefers_cwd_then_recorded(tmp_path, monkeypatch):
    from cuttle import daemon as daemon_mod

    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    cluster_dir = tmp_path / "cluster"
    cluster_dir.mkdir()
    (cluster_dir / "cluster.yaml").write_text("version: 2\n")

    recorded = home / ".cuttle" / "cluster-path"
    recorded.parent.mkdir(parents=True)
    recorded.write_text(str(cluster_dir / "cluster.yaml"))

    # cwd wins over recorded
    other = tmp_path / "other"
    other.mkdir()
    (other / "cluster.yaml").write_text("version: 2\n")
    monkeypatch.chdir(other)
    assert daemon_mod.resolve_cluster_path() == str(other / "cluster.yaml")

    # recorded used when cwd has none
    empty = tmp_path / "empty"
    empty.mkdir()
    monkeypatch.chdir(empty)
    assert daemon_mod.resolve_cluster_path() == str(cluster_dir / "cluster.yaml")

    # neither → None
    recorded.unlink()
    assert daemon_mod.resolve_cluster_path() is None

"""Service install: launchd plist (macOS) / systemd unit (Linux) generation.

Generation is tested with a fake HOME; the launchctl/systemctl calls are
exercised live in the owner migration, not here.
"""
import platform

import pytest

from cuttle import daemon


@pytest.fixture()
def fake_home(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setattr(daemon.Path, "home", lambda: tmp_path)
    return tmp_path


@pytest.mark.skipif(platform.system() != "Darwin", reason="macOS plist")
def test_install_writes_launchd_plist(fake_home):
    rc = daemon.install_service(str(fake_home / "cluster.yaml"))
    assert rc == 0
    plist = fake_home / "Library" / "LaunchAgents" / "com.cuttle.daemon.plist"
    text = plist.read_text()
    assert "<key>KeepAlive</key><true/>" in text
    assert "<string>daemon</string>" in text
    assert "<string>run</string>" in text
    assert str(fake_home) in text  # WorkingDirectory + log paths absolute
    assert "~/" not in text  # launchd never expands ~


@pytest.mark.skipif(platform.system() != "Darwin", reason="macOS uninstall")
def test_uninstall_removes_plist(fake_home):
    daemon.install_service(str(fake_home / "cluster.yaml"))
    rc = daemon.uninstall_service()
    assert rc == 0
    assert not (fake_home / "Library" / "LaunchAgents" / "com.cuttle.daemon.plist").exists()


@pytest.mark.skipif(platform.system() == "Darwin", reason="Linux unit")
def test_install_writes_systemd_unit(fake_home):
    rc = daemon.install_service(str(fake_home / "cluster.yaml"))
    assert rc == 0
    unit = fake_home / ".config" / "systemd" / "user" / "cuttle.service"
    text = unit.read_text()
    assert "daemon run" in text
    assert "Restart=always" in text

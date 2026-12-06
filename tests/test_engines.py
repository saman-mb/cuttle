"""Engine fetcher: llama.cpp release binaries for supervised backends."""
import io
import platform
import zipfile
from pathlib import Path
from unittest.mock import MagicMock

import pytest

from cuttle import engines


def test_asset_for_platform_macos_arm64():
    assets = [
        {"name": "llama-5.0.0-bin-macos-arm64.zip"},
        {"name": "llama-5.0.0-bin-ubuntu-x64.zip"},
        {"name": "llama-5.0.0-bin-win-x64.zip"},
    ]
    assert engines._pick_asset(assets, "darwin", "arm64") == "llama-5.0.0-bin-macos-arm64.zip"


def test_asset_for_platform_linux_x86_64():
    assets = [
        {"name": "llama-5.0.0-bin-macos-arm64.zip"},
        {"name": "llama-5.0.0-bin-ubuntu-x64.zip"},
    ]
    assert engines._pick_asset(assets, "linux", "x86_64") == "llama-5.0.0-bin-ubuntu-x64.zip"


def test_asset_missing_raises_clear_error():
    with pytest.raises(engines.EngineFetchError) as exc:
        engines._pick_asset([{"name": "llama-5.0.0-bin-win-x64.zip"}], "darwin", "arm64")
    assert "no llama.cpp release binary for darwin/arm64" in str(exc.value)


def _fake_zip() -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("llama-server", "#!/bin/sh\n# fake engine\n")
        z.writestr("README.md", "not an executable")
    return buf.getvalue()


def test_install_extracts_only_the_server_binary(tmp_path, monkeypatch):
    monkeypatch.setattr(platform, "system", lambda: "Darwin")
    captured = {}

    def fake_latest(fetch=None):
        assets = [{"name": "llama-5.0.0-bin-macos-arm64.zip", "browser_download_url": "http://x/z.zip"}]
        return assets[0], fake_latest  # noqa

    def fake_download(url: str) -> bytes:
        return _fake_zip()

    path = engines.install_llama_cpp(
        target_dir=str(tmp_path),
        pick_asset=lambda assets, s, m: "llama-5.0.0-bin-macos-arm64.zip",
        latest_release=lambda: {"assets": [{"name": "llama-5.0.0-bin-macos-arm64.zip", "browser_download_url": "http://x/z.zip"}]},
        download=fake_download,
    )
    server = Path(path)
    assert server.exists()
    assert server.name == "llama-server"
    assert not (server.parent / "README.md").exists()
    assert server.stat().st_mode & 0o111  # executable


def test_install_failure_is_a_clear_error(tmp_path):
    def boom(url: str) -> bytes:
        raise OSError("network down")

    with pytest.raises(engines.EngineFetchError) as exc:
        engines.install_llama_cpp(
            target_dir=str(tmp_path),
            pick_asset=lambda assets, s, m: "llama-5.0.0-bin-macos-arm64.zip",
            latest_release=lambda: {"assets": [{"name": "llama-5.0.0-bin-macos-arm64.zip", "browser_download_url": "http://x/z.zip"}]},
            download=boom,
        )
    assert "network down" in str(exc.value)

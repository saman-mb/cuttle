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
        {"name": "llama-b13024-bin-macos-arm64.tar.gz"},
        {"name": "llama-b13024-bin-macos-x64.tar.gz"},
        {"name": "llama-b13024-bin-ubuntu-x64.tar.gz"},
        {"name": "cudart-llama-b13024-bin-ubuntu-cuda-12.8-x64.tar.gz"},
    ]
    assert engines._pick_asset(assets, "darwin", "arm64") == "llama-b13024-bin-macos-arm64.tar.gz"


def test_asset_prefers_plain_build_over_cuda_variant():
    assets = [
        {"name": "llama-b13024-bin-ubuntu-cuda-12.8-x64.tar.gz"},
        {"name": "llama-b13024-bin-ubuntu-x64.tar.gz"},
        {"name": "cudart-llama-b13024-bin-ubuntu-cuda-12.8-x64.tar.gz"},
        {"name": "llama-b13024-bin-linux-arm64-snapdragon.tar.gz"},
    ]
    assert engines._pick_asset(assets, "linux", "x86_64") == "llama-b13024-bin-ubuntu-x64.tar.gz"


def test_asset_for_platform_linux_x86_64():
    assets = [
        {"name": "llama-b13024-bin-macos-arm64.tar.gz"},
        {"name": "llama-b13024-bin-ubuntu-x64.tar.gz"},
    ]
    assert engines._pick_asset(assets, "linux", "x86_64") == "llama-b13024-bin-ubuntu-x64.tar.gz"


def test_asset_missing_raises_clear_error():
    with pytest.raises(engines.EngineFetchError) as exc:
        engines._pick_asset([{"name": "llama-b13024-bin-win-x64.tar.gz"}], "darwin", "arm64")
    assert "no llama.cpp release binary for darwin/arm64" in str(exc.value)


def _fake_archive() -> bytes:
    import tarfile

    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as t:
        for name, body in (
            ("build/bin/llama-server", b"#!/bin/sh\n# fake engine\n"),
            ("build/bin/README.md", b"not an executable"),
        ):
            info = tarfile.TarInfo(name)
            info.size = len(body)
            t.addfile(info, io.BytesIO(body))
    buf.seek(0)
    return buf.getvalue()


def test_install_extracts_only_the_server_binary(tmp_path, monkeypatch):
    monkeypatch.setattr(platform, "system", lambda: "Darwin")
    captured = {}

    def fake_download(url: str) -> bytes:
        return _fake_archive()

    path = engines.install_llama_cpp(
        target_dir=str(tmp_path),
        pick_asset=lambda assets, s, m: "llama-b13024-bin-macos-arm64.tar.gz",
        latest_release=lambda: {"assets": [{"name": "llama-b13024-bin-macos-arm64.tar.gz", "browser_download_url": "http://x/z.tgz"}]},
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
            pick_asset=lambda assets, s, m: "llama-b13024-bin-macos-arm64.tar.gz",
            latest_release=lambda: {"assets": [{"name": "llama-b13024-bin-macos-arm64.tar.gz", "browser_download_url": "http://x/z.tgz"}]},
            download=boom,
        )
    assert "network down" in str(exc.value)

"""Engine fetcher: official llama.cpp release binaries for supervised backends.

cuttle never bundles engine code; for supervised llama.cpp backends it can
fetch the upstream release binary into ~/.cuttle/engines/ and print the
supervised command line to paste into cluster.yaml.
"""
from __future__ import annotations

import json
import platform
import stat
import urllib.request
import zipfile
from pathlib import Path
from typing import Any, Callable
from urllib.request import ProxyHandler, build_opener

_OPENER = build_opener(ProxyHandler({}))
RELEASES_API = "https://api.github.com/repos/ggml-org/llama.cpp/releases"


class EngineFetchError(Exception):
    pass


def engines_dir() -> Path:
    return Path.home() / ".cuttle" / "engines"


def _pick_asset(assets: list[dict], system: str, machine: str) -> str:
    s = system.lower()
    m = machine.lower()
    if s == "darwin":
        frag = "macos-arm64" if "arm" in m or m == "arm64" else "macos-x64"
    elif s == "linux":
        frag = "ubuntu-x64" if m in ("x86_64", "amd64") else "ubuntu-arm64"
    else:
        raise EngineFetchError(f"no llama.cpp release binary for {system}/{machine}")
    for asset in assets:
        if frag in asset.get("name", ""):
            return asset["name"]
    raise EngineFetchError(f"no llama.cpp release binary for {system}/{machine} in this release")


def _default_latest_release() -> dict[str, Any]:
    """Newest llama.cpp release that actually ships binaries.

    /releases/latest points at a binary-less tag; the daily builds are
    prereleases, so we walk the list and take the first with assets.
    """
    req = urllib.request.Request(RELEASES_API, headers={"Accept": "application/vnd.github+json"})
    with _OPENER.open(req, timeout=20) as resp:
        releases = json.load(resp)
    for release in releases:
        if release.get("assets"):
            return release
    return {}


def _default_download(url: str) -> bytes:
    with _OPENER.open(url, timeout=300) as resp:
        return resp.read()


def install_llama_cpp(
    target_dir: str | None = None,
    pick_asset: Callable[[list[dict], str, str], str] = _pick_asset,
    latest_release: Callable[[], dict[str, Any]] = _default_latest_release,
    download: Callable[[str], bytes] = _default_download,
) -> str:
    """Fetch the latest llama-server release binary. Returns its path.

    Only the llama-server executable is extracted (marked executable);
    everything else in the archive is ignored.
    """
    system = platform.system()
    machine = platform.machine()
    release = latest_release()
    assets = release.get("assets") or []
    name = pick_asset(assets, system, machine)
    url = next(a.get("browser_download_url") for a in assets if a.get("name") == name)
    try:
        blob = download(url)
    except OSError as exc:
        raise EngineFetchError(f"download failed ({exc})") from exc

    out_dir = Path(target_dir) if target_dir else engines_dir() / "llama-cpp"
    out_dir.mkdir(parents=True, exist_ok=True)
    member_path = None
    if name.endswith(".zip"):
        try:
            archive = zipfile.ZipFile(__import__("io").BytesIO(blob))
        except zipfile.BadZipFile as exc:
            raise EngineFetchError("downloaded release is not a valid zip") from exc
        candidates = [n for n in archive.namelist() if n.rstrip("/").endswith("llama-server")]
        if not candidates:
            raise EngineFetchError("no llama-server binary in the release archive")
        member_path = candidates[0]
        blob_member = archive.read(member_path)
    else:
        import tarfile

        try:
            tar = tarfile.open(fileobj=__import__("io").BytesIO(blob), mode="r:*")
        except tarfile.TarError as exc:
            raise EngineFetchError("downloaded release is not a valid archive") from exc
        candidates = [m for m in tar.getmembers() if m.name.rstrip("/").endswith("llama-server") and m.isfile()]
        if not candidates:
            raise EngineFetchError("no llama-server binary in the release archive")
        member = candidates[0]
        blob_member = tar.extractfile(member).read()
    target = out_dir / "llama-server"
    target.write_bytes(blob_member)
    target.chmod(target.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return str(target)


def supervised_command(binary_path: str, port: int = 8010) -> str:
    """The cluster.yaml command template for a supervised llama.cpp backend."""
    return f"{binary_path} --model {{model_id}} --port {{port}}"

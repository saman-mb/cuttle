"""Config editing: read, validate, write site.yaml, reload services."""
from __future__ import annotations

import copy
import os
import shutil
import time
from typing import Any

import yaml

from ..schema import Site, validate_site


class ConfigError(ValueError):
    def __init__(self, errors: list[str]):
        super().__init__("\n".join(errors))
        self.errors = errors


def read_config(path: str) -> dict[str, Any]:
    with open(path, "r", encoding="utf-8") as fh:
        text = fh.read()
    data = yaml.safe_load(text)
    if not isinstance(data, dict):
        raise ConfigError(["site file must be a YAML mapping"])
    return {"path": path, "yaml": text, "data": data}


def parse_and_validate(path: str, text: str) -> dict[str, Any]:
    try:
        data = yaml.safe_load(text)
    except yaml.YAMLError as exc:
        raise ConfigError([f"YAML parse error: {exc}"]) from exc
    if not isinstance(data, dict):
        raise ConfigError(["site file must be a YAML mapping"])
    errors = validate_site(Site(path=path, data=data))
    if errors:
        raise ConfigError(errors)
    return data


def dump_config(data: dict[str, Any]) -> str:
    return yaml.safe_dump(
        data,
        sort_keys=False,
        allow_unicode=True,
        default_flow_style=False,
        width=120,
    )


def backup_config(path: str) -> str | None:
    if not os.path.exists(path):
        return None
    try:
        st = os.stat(path)
        owner = (st.st_uid, st.st_gid)
    except OSError:
        owner = None
    stamp = time.strftime("%Y%m%d-%H%M%S")
    folder = os.environ.get("LLMCLUSTER_BACKUP_DIR") or os.path.dirname(path) or "."
    os.makedirs(folder, exist_ok=True)
    backup = os.path.join(folder, os.path.basename(path) + f".bak.{stamp}")
    shutil.copy2(path, backup)
    if owner and os.geteuid() == 0:
        try:
            os.chown(backup, *owner)
        except OSError:
            pass
    # keep the ten most recent backups
    prefix = os.path.basename(path) + ".bak."
    backups = sorted(
        os.path.join(folder, f) for f in os.listdir(folder) if f.startswith(prefix)
    )
    for old in backups[:-10]:
        try:
            os.remove(old)
        except OSError:
            pass
    return backup


def write_config(path: str, text: str) -> str | None:
    backup = backup_config(path)
    try:
        st = os.stat(path)
        owner = (st.st_uid, st.st_gid)
    except OSError:
        owner = None
    # Write in place: atomic rename over a Docker bind-mounted file fails with EBUSY.
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(text)
    # Keep host ownership when the container runs as root (Linux bind mounts).
    if owner and os.geteuid() == 0:
        try:
            os.chown(path, *owner)
        except OSError:
            pass
    return backup


def structure_changed(old: dict[str, Any], new: dict[str, Any]) -> bool:
    """True when LiteLLM must be re-rendered (models, hosts, or placements changed)."""
    keys = ("models", "hosts", "gateway", "classifier")
    return any(copy.deepcopy(old.get(k)) != copy.deepcopy(new.get(k)) for k in keys)

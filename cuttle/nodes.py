"""Node abstraction: label-based placement and join tokens.

Placements may target a named host (`host:`) or a capability selector
(`select:`) that matches host labels — clusters survive renames and move
between machines. Join tokens are single-use and expire; enrollment only
counts after the coordinator can dial back.
"""
from __future__ import annotations

import json
import secrets
import time
from pathlib import Path
from typing import Any

from .schema import Site


def match_hosts(site: Site, select: dict[str, Any]) -> list[str]:
    """Hosts whose labels satisfy every selector entry.

    Exact string match, or a comparison string for numeric host fields
    (memory_gb, ceiling_gb): ">=96", "<64", "==128".
    """
    out: list[str] = []
    for name, host in site.hosts.items():
        labels = {**(host.get("labels") or {}), "memory_gb": host.get("memory_gb"), "os": host.get("os")}
        if all(_matches(labels.get(key), value) for key, value in select.items()):
            out.append(name)
    return out


def _matches(actual: Any, expected: Any) -> bool:
    if actual is None:
        return False
    if isinstance(expected, str):
        import re

        m = re.match(r"^(>=|<=|==|!=|>|<)\s*(-?\d+(?:\.\d+)?)$", expected.strip())
        if m:
            op, rhs = m.group(1), float(m.group(2))
            try:
                a = float(actual)
            except (TypeError, ValueError):
                return False
            return {
                ">=": a >= rhs,
                "<=": a <= rhs,
                "==": a == rhs,
                "!=": a != rhs,
                ">": a > rhs,
                "<": a < rhs,
            }[op]
    return str(actual) == str(expected)


# ── cluster.yaml mutation for enrollment ───────────────────────────────


def apply_node(cluster_path: str, name: str, entry: dict[str, Any]) -> None:
    """Write an enrolled node into cluster.yaml. Idempotent by name."""
    import shutil as _shutil

    import yaml

    path = Path(cluster_path)
    data = yaml.safe_load(path.read_text()) or {}
    hosts = data.setdefault("hosts", {})
    hosts[name] = entry
    backup_dir = path.parent / "backups"
    backup_dir.mkdir(exist_ok=True)
    _shutil.copyfile(path, backup_dir / f"{path.stem}.node-add-{int(time.time())}.yaml")
    path.write_text(
        yaml.safe_dump(data, sort_keys=False, allow_unicode=True, default_flow_style=False, width=120)
    )


def slice_for_node(site: Site, name: str) -> dict[str, Any] | None:
    """The node's backends slice, handed to the agent at join."""
    host = site.hosts.get(name)
    if not host:
        return None
    return {
        "node": name,
        "os": host.get("os"),
        "memory_gb": host.get("memory_gb"),
        "labels": host.get("labels") or {},
        "backends": host.get("backend") or {},
    }


def remove_node(cluster_path: str, name: str) -> None:
    """Remove a node, refusing if any placement would be stranded."""
    import shutil as _shutil

    import yaml

    from .schema import SiteError, load_and_validate

    path = Path(cluster_path)
    data = yaml.safe_load(path.read_text()) or {}
    hosts = data.get("hosts") or {}
    if name not in hosts:
        return
    referencing = [
        f"{model}.{i}"
        for model, m in (data.get("models") or {}).items()
        for i, p in enumerate(m.get("placements") or [])
        if p.get("host") == name
    ]
    if referencing:
        raise ValueError(
            f"cannot remove node {name!r}: placements reference it ({', '.join(referencing)}); "
            "remove or re-select those placements first"
        )
    # select placements: would removing strand them with zero matching hosts?
    _pre_hosts = dict(hosts)
    del _pre_hosts[name]
    for model, m in (data.get("models") or {}).items():
        for i, p in enumerate(m.get("placements") or []):
            select = p.get("select")
            if not select:
                continue
            survivors = [
                h
                for h, cfg in _pre_hosts.items()
                if all(
                    _matches(
                        {**(cfg.get("labels") or {}), "memory_gb": cfg.get("memory_gb"), "os": cfg.get("os")}.get(k),
                        v,
                    )
                    for k, v in select.items()
                )
            ]
            if not survivors:
                raise ValueError(
                    f"cannot remove node {name!r}: models.{model}.placements[{i}] "
                    f"select {select} would match no remaining host"
                )
    del hosts[name]
    backup_dir = path.parent / "backups"
    backup_dir.mkdir(exist_ok=True)
    _shutil.copyfile(path, backup_dir / f"{path.stem}.node-rm-{int(time.time())}.yaml")
    path.write_text(
        yaml.safe_dump(data, sort_keys=False, allow_unicode=True, default_flow_style=False, width=120)
    )
    load_and_validate(str(path))  # the result must still validate


def _tokens_path() -> Path:
    return Path.home() / ".cuttle" / "join-tokens.json"


def issue_join_token(ttl_seconds: int = 600) -> str:
    token = f"cuttle-join-{secrets.token_urlsafe(24)}"
    path = _tokens_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError):
        data = {}
    now = time.time()
    for t, meta in list(data.items()):  # prune expired
        if meta.get("expires", 0) < now:
            del data[t]
    data[token] = {"expires": now + ttl_seconds}
    path.write_text(json.dumps(data))
    return token


def verify_join_token(token: str) -> bool:
    """Single-use: valid + unexpired → consumed and True; anything else False."""
    path = _tokens_path()
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError):
        return False
    meta = data.get(token)
    if not meta or meta.get("expires", 0) < time.time():
        data.pop(token, None)
        try:
            path.write_text(json.dumps(data))
        except OSError:
            pass
        return False
    del data[token]
    try:
        path.write_text(json.dumps(data))
    except OSError:
        pass
    return True

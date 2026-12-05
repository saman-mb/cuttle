"""cuttle command line."""
from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from pathlib import Path

import yaml

from . import __version__
from .controller import build_config, run_server, Controller
from .daemon import ensure_master_key
from .doctor import print_report, run_doctor
from .harness import install_pi, uninstall_pi, pi_config
from .probe import main as probe_main
from .probe import probe, starter_site
from .render import render_all
from .router.config import routing_config, autogen_criteria
from .schema import SiteError, load_and_validate, validate_site, load_site


def _cmd_validate(args: argparse.Namespace) -> int:
    try:
        site = load_site(args.site)
        errors = validate_site(site)
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    if errors:
        for err in errors:
            print(f"error: {err}", file=sys.stderr)
        return 1
    print(f"OK {args.site} ({len(site.hosts)} hosts, {len(site.models)} models)")
    return 0


def _cmd_render(args: argparse.Namespace) -> int:
    try:
        site = load_and_validate(args.site)
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    written = render_all(site, args.out)
    for path in written:
        print(path)
    return 0


def _cmd_doctor(args: argparse.Namespace) -> int:
    try:
        site = load_and_validate(args.site)
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    rows, ok = run_doctor(site)
    print_report(rows)
    return 0 if ok else 1


def _cmd_controller(args: argparse.Namespace) -> int:
    try:
        config = build_config(site_path=args.site, config_path=args.config)
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    run_server(
        Controller(config),
        host=args.host,
        port=args.port,
        sweep_seconds=args.sweep_seconds,
        site_path=args.site,
    )
    return 0


def _cmd_route(args: argparse.Namespace) -> int:
    import asyncio
    import json as _json
    try:
        site = load_and_validate(args.site)
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    config = routing_config(site)
    for key in ("decisioning_url", "classifier_url", "controller_url"):
        if config.get(key):
            config[key] = config[key].replace("host.docker.internal", "127.0.0.1")

    from .router.server import Router

    async def _route():
        router = Router(config, args.litellm)
        try:
            return await router.route(args.prompt)
        finally:
            if router._session and not router._session.closed:
                await router._session.close()

    result = asyncio.run(_route())

    if args.json:
        print(_json.dumps(result, indent=2))
    else:
        tier_colors = {"trivial": "\033[32m", "normal": "\033[34m", "heavy": "\033[33m", "extreme": "\033[31m"}
        c = tier_colors.get(result["tier"], "")
        reset = "\033[0m"
        print(f"mode:      {c}{result['tier']}{reset}")
        print(f"model:     {result['model']}")
        print(f"preflight: {result['preflight']} · {result['wait_ms']}ms")
        if result.get("fallbacks"):
            print(f"fallbacks: {' → '.join(result['fallbacks'])}")
    return 0


def _cmd_router(args: argparse.Namespace) -> int:
    try:
        site = load_and_validate(args.site)
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    config = routing_config(site)
    from .router.server import run_router
    run_router(config, args.litellm, host=args.host, port=args.port, site_path=args.site)
    return 0


def _cmd_dashboard(args: argparse.Namespace) -> int:
    from .dashboard.server import run_dashboard
    run_dashboard(
        controller_url=args.controller_url,
        litellm_url=args.litellm_url,
        router_url=args.router_url,
        site_path=args.site,
        host=args.host,
        port=args.port,
    )
    return 0


def _compose_path(args: argparse.Namespace) -> Path | None:
    root = Path.cwd()
    path = (root / args.compose).resolve()
    if not path.exists():
        print(f"error: {path} not found — run this from the repo root", file=sys.stderr)
        return None
    return path


def _cmd_up(args: argparse.Namespace) -> int:
    root = Path.cwd()
    cluster_path = root / "cluster.yaml"
    if not cluster_path.exists():
        info = probe()
        cluster_path.write_text(
            yaml.safe_dump(
                starter_site(info),
                sort_keys=False,
                allow_unicode=True,
                default_flow_style=False,
                width=120,
            )
        )
        detected = ", ".join(info["backends"]) or "none"
        print(f"wrote {cluster_path} (detected backends: {detected})")
        if not info["backends"]:
            print("warning: no inference backend detected — edit cluster.yaml or start one, then rerun")

    try:
        site = load_and_validate(str(cluster_path))
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    gateway = site.data.get("gateway", {})
    router_port = int(gateway.get("port", 4000))
    controller_port = int(gateway.get("controller_port", 8099))
    litellm_port = int(gateway.get("litellm_port", 4001))

    out = root / "rendered"
    render_all(site, str(out))
    key = ensure_master_key(str(cluster_path))

    from .daemon import Daemon, default_children

    children = default_children(
        str(cluster_path),
        str(out),
        router_port=router_port,
        controller_port=controller_port,
        litellm_port=litellm_port,
    )
    daemon = Daemon(str(cluster_path), children=children)

    print("+ cuttled native stack:", ", ".join(c.name for c in children), flush=True)
    if args.dry_run:
        return 0

    result = daemon.start_children()
    if result.get("error"):
        print(f"error: {result['error']}", file=sys.stderr)
        return 1
    print(f"  started:  {', '.join(result['started']) or '-'}")
    print(f"  adopted:  {', '.join(result['adopted']) or '-'}")

    print()
    print("stack is up:")
    print(f"  router     http://127.0.0.1:{router_port}   (use model: \"auto\")")
    print(f"  dashboard  cuttle dashboard --site {cluster_path}")
    print(f"  key        {key}")
    print("  stop       cuttle down")
    if args.doctor:
        rows, ok = run_doctor(site)
        print()
        print_report(rows)
        if not ok:
            print("\nwarning: stack is running, but some backends are unreachable; see above")
    return 0


def _cmd_down(args: argparse.Namespace) -> int:
    from .daemon import Daemon

    daemon = Daemon(str(Path.cwd() / "cluster.yaml"))
    result = daemon.stop_children()
    stopped = ", ".join(result["stopped"]) or "-"
    print(f"stopped: {stopped}")
    if result["not_running"]:
        print(f"not running: {', '.join(result['not_running'])}")
    print("engines are left running by design — they serve independently of cuttled")
    return 0


def _cmd_status(args: argparse.Namespace) -> int:
    import json as _json

    import urllib.request

    from .daemon import Daemon

    daemon = Daemon(str(Path.cwd() / "cluster.yaml"))
    state = daemon.status()
    print(f"cluster: {state['cluster']}")
    for name, info in state["children"].items():
        mark = "up" if info["alive"] and info["healthy"] else ("alive" if info["alive"] else "down")
        pid = info["pid"] or "-"
        print(f"  {name:<18} {mark:<6} pid {pid}  port {info['port']}")
    try:
        with urllib.request.urlopen("http://127.0.0.1:8099/state", timeout=3) as resp:
            ctl = _json.load(resp)
        loaded = sum(
            len(b.get("models", [])) for b in ctl.get("backends", {}).values()
        )
        print(f"  backends reporting: {len(ctl.get('backends', {}))}, models loaded: {loaded}")
        for key, b in ctl.get("backends", {}).items():
            err = b.get("error")
            flag = f"  error: {err}" if err else ""
            print(f"    {key}:{flag}")
    except Exception:
        print("  controller state unavailable (is the stack up? run `cuttle up`)")
    return 0


def _cmd_daemon(args: argparse.Namespace) -> int:
    from .daemon import Daemon, install_service, uninstall_service

    cluster = str(Path.cwd() / "cluster.yaml")
    if args.daemon_cmd == "run":
        daemon = Daemon(cluster)
        result = daemon.start_children()
        if result.get("error"):
            print(f"error: {result['error']}", file=sys.stderr)
            return 1
        print("cuttled running — supervising children until stopped", flush=True)
        daemon.run_forever()
        return 0
    if args.daemon_cmd == "stop":
        result = Daemon(cluster).stop_children()
        print("stopped:", ", ".join(result["stopped"]) or "-")
        return 0
    if args.daemon_cmd == "install":
        return install_service(cluster)
    if args.daemon_cmd == "uninstall":
        return uninstall_service()
    return 1


def _cmd_harness_uninstall(args: argparse.Namespace) -> int:
    if args.target != "pi":
        print(f"unsupported harness: {args.target}", file=sys.stderr)
        return 1
    result = uninstall_pi(pi_agent_dir=args.pi_agent_dir)
    for action in result["actions"]:
        print(action)
    if not result["actions"]:
        print("nothing to uninstall")
    return 0


def _cmd_harness_install(args: argparse.Namespace) -> int:
    try:
        site = load_and_validate(args.site)
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    if args.target != "pi":
        print(f"unsupported harness: {args.target}", file=sys.stderr)
        return 1
    result = install_pi(
        site,
        pi_agent_dir=args.pi_agent_dir,
        set_default=not args.no_set_default,
        dry_run=args.dry_run,
    )
    for action in result["actions"]:
        print(action)
    for backup in result["backups"]:
        print(f"backup {backup}")
    print(f"installed virtual model: {result['virtual_model']}")
    if not args.dry_run:
        print("restart Pi (or start a new session) to load the extension")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="cuttle", description=__doc__)
    parser.add_argument("--version", action="version", version=__version__)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("probe", help="detect hardware/backends and print a starter cluster.yaml")
    p.add_argument("--native", action="store_true", help="use localhost instead of host.docker.internal")
    p.set_defaults(func=lambda args: probe_main(native=args.native))

    p = sub.add_parser("up", help="validate, render, and start the native stack")
    p.add_argument("--no-doctor", action="store_false", dest="doctor", default=True)
    p.add_argument("--dry-run", action="store_true")
    p.set_defaults(func=_cmd_up)

    p = sub.add_parser("down", help="stop the native stack (engines keep running)")
    p.set_defaults(func=_cmd_down)

    p = sub.add_parser("status", help="show daemon children and backend health")
    p.set_defaults(func=_cmd_status)

    p = sub.add_parser("daemon", help="manage the cuttled service")
    dsub = p.add_subparsers(dest="daemon_cmd", required=True)
    dsub.add_parser("run", help="supervise children in the foreground")
    dsub.add_parser("stop", help="stop the supervised children")
    dsub.add_parser("install", help="install as a user service (launchd/systemd)")
    dsub.add_parser("uninstall", help="remove the user service")
    p.set_defaults(func=_cmd_daemon)

    p = sub.add_parser("validate", help="validate cluster.yaml")
    p.add_argument("site")
    p.set_defaults(func=_cmd_validate)

    p = sub.add_parser("render", help="render configs from cluster.yaml")
    p.add_argument("site")
    p.add_argument("--out", default="rendered")
    p.set_defaults(func=_cmd_render)

    p = sub.add_parser("doctor", help="check gateway and backend health")
    p.add_argument("site")
    p.set_defaults(func=_cmd_doctor)

    p = sub.add_parser("controller", help="run the lifecycle controller")
    p.add_argument("--site")
    p.add_argument("--config")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=8099)
    p.add_argument("--sweep-seconds", type=float)
    p.set_defaults(func=_cmd_controller)

    p = sub.add_parser("route", help="show where a prompt would be routed")
    p.add_argument("site")
    p.add_argument("--prompt", required=True)
    p.add_argument("--litellm", default="http://127.0.0.1:4000")
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=_cmd_route)

    p = sub.add_parser("router", help="run the auto-routing proxy")
    p.add_argument("site")
    p.add_argument("--litellm", default="http://127.0.0.1:4001")
    p.add_argument("--host", default="0.0.0.0")
    p.add_argument("--port", type=int, default=4000)
    p.set_defaults(func=_cmd_router)

    p = sub.add_parser("dashboard", help="run the cluster dashboard")
    p.add_argument("--site")
    p.add_argument("--controller-url", default="http://127.0.0.1:8099")
    p.add_argument("--litellm-url", default="http://127.0.0.1:4000")
    p.add_argument("--router-url", default="http://127.0.0.1:4000")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=8080)
    p.set_defaults(func=_cmd_dashboard)

    p = sub.add_parser("harness", help="install harness integrations")
    hsub = p.add_subparsers(dest="harness_cmd", required=True)
    install = hsub.add_parser("install", help="install a harness integration")
    install.add_argument("target", choices=["pi"])
    install.add_argument("--site", required=True)
    install.add_argument("--pi-agent-dir")
    install.add_argument("--no-set-default", action="store_true")
    install.add_argument("--dry-run", action="store_true")
    install.set_defaults(func=_cmd_harness_install)

    uninstall = hsub.add_parser("uninstall", help="uninstall a harness integration")
    uninstall.add_argument("target", choices=["pi"])
    uninstall.add_argument("--pi-agent-dir")
    uninstall.set_defaults(func=_cmd_harness_uninstall)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())

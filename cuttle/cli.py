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
    from .daemon import Daemon, default_children, record_cluster_path, resolve_cluster_path

    root = Path.cwd()
    explicit = getattr(args, "cluster", None)
    cluster_path = Path(explicit) if explicit else root / "cluster.yaml"
    bootstrap = getattr(args, "init", False)

    if not cluster_path.exists():
        recorded = resolve_cluster_path()
        if recorded and not bootstrap:
            cluster_path = Path(recorded)
            print(f"no cluster.yaml here — using recorded cluster {cluster_path}")
        elif bootstrap:
            info = probe()
            cluster_path.write_text(
                yaml.safe_dump(
                    starter_site(info, docker=False),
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
        else:
            print(
                f"error: no cluster.yaml in {root} and no recorded cluster.\n"
                "  to set up a fresh cluster here:  cuttle up --init\n"
                "  or run from your cluster directory (one containing cluster.yaml)",
                file=sys.stderr,
            )
            return 1

    try:
        site = load_and_validate(str(cluster_path))
    except SiteError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    gateway = site.data.get("gateway", {})
    router_port = int(gateway.get("port", 4000))
    controller_port = int(gateway.get("controller_port", 8099))
    litellm_port = int(gateway.get("litellm_port", 4001))

    if args.dry_run:
        print(f"cluster:   {cluster_path} ({len(site.hosts)} hosts, {len(site.models)} models)")
        print(f"router:    127.0.0.1:{router_port}   controller: 127.0.0.1:{controller_port}")
        print(f"litellm:   127.0.0.1:{litellm_port}")
        print("children:  cuttle-controller, cuttle-litellm, cuttle-router")
        print("validate + render would run; nothing is written on --dry-run")
        return 0

    out = root / "rendered"
    render_all(site, str(out))
    key = ensure_master_key(str(cluster_path))

    children = default_children(
        str(cluster_path),
        str(out),
        router_port=router_port,
        controller_port=controller_port,
        litellm_port=litellm_port,
    )
    daemon = Daemon(str(cluster_path), children=children)

    print("+ cuttled native stack:", ", ".join(c.name for c in children), flush=True)

    result = daemon.start_children()
    if result.get("error"):
        print(f"error: {result['error']}", file=sys.stderr)
        if result.get("started"):
            print(f"note: partially started: {', '.join(result['started'])} — re-run after fixing", file=sys.stderr)
        return 1
    print(f"  started:  {', '.join(result['started']) or '-'}")
    print(f"  adopted:  {', '.join(result['adopted']) or '-'}")
    record_cluster_path(str(cluster_path))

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
    from .daemon import Daemon, resolve_cluster_path

    cluster = getattr(args, "cluster", None) or resolve_cluster_path()
    if not cluster:
        print(
            "error: no cluster.yaml here and none recorded — nothing to stop.\n"
            "run from your cluster directory, or start one with: cuttle up --init",
            file=sys.stderr,
        )
        return 1
    daemon = Daemon(cluster)
    result = daemon.stop_children()
    stopped = ", ".join(result["stopped"]) or "-"
    print(f"stopped: {stopped}")
    if result["not_running"]:
        print(f"not running: {', '.join(result['not_running'])}")
    print("inference engines (your model servers) are left running by design")


def _cmd_status(args: argparse.Namespace) -> int:
    import json as _json

    import urllib.request

    from .daemon import Daemon, resolve_cluster_path

    cluster = getattr(args, "cluster", None) or resolve_cluster_path()
    if not cluster:
        print(
            "error: no cluster.yaml here and none recorded.\n"
            "run from your cluster directory, or start one with: cuttle up --init",
            file=sys.stderr,
        )
        return 1
    daemon = Daemon(cluster)
    state = daemon.status()
    print(f"cluster: {state['cluster']}")
    for name, info in state["children"].items():
        if info["alive"] and info["healthy"]:
            mark = "up"
        elif info["alive"]:
            mark = "starting"
        else:
            mark = "down"
        pid = info["pid"] or "-"
        print(f"  {name:<18} {mark:<9} pid {pid}  port {info['port']}")
    from .daemon import cluster_ports

    _router, controller_port, _litellm = cluster_ports(cluster)
    try:
        with urllib.request.urlopen(
            f"http://127.0.0.1:{controller_port}/state", timeout=15
        ) as resp:
            ctl = _json.load(resp)
        loaded = sum(
            len(b.get("models", [])) for b in ctl.get("backends", {}).values()
        )
        print(f"  backends reporting: {len(ctl.get('backends', {}))}, models loaded: {loaded}")
        for key, b in ctl.get("backends", {}).items():
            err = b.get("error")
            if err:
                if "refused" in str(err) or "unreachable" in str(err):
                    note = "not running"
                    if b["capabilities"].get("supervise"):
                        note = "supervised, starts on demand"
                    print(f"    {key}: {note}")
                else:
                    print(f"    {key}: unreachable ({err})")
            else:
                n = len(b.get("models", []))
                print(f"    {key}: {n} loaded")
    except Exception:
        print("  controller state unavailable (is the stack up? run `cuttle up`)")
    return 0


def _cmd_top(args: argparse.Namespace) -> int:
    from .tui.app import CuttleTop, print_plain

    if args.plain:
        return print_plain()
    app = CuttleTop()
    app.run()
    return 0


def _advertise_base() -> str:
    """The URL other machines can reach this coordinator on: tailnet if
    present, else the interface that routes to the LAN (UDP-connect trick,
    no packets sent), else loopback."""
    import socket

    try:
        import subprocess

        ts = subprocess.run(
            ["tailscale", "ip", "-4"], capture_output=True, text=True, timeout=3
        )
        ip = ts.stdout.strip().splitlines()[0] if ts.stdout.strip() else ""
        if ip:
            return f"http://{ip}"
    except Exception:  # noqa: BLE001
        pass
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.connect(("10.255.255.255", 1))
        ip = s.getsockname()[0]
        s.close()
        return f"http://{ip}"
    except OSError:
        return "http://127.0.0.1"


def _cmd_node(args: argparse.Namespace) -> int:
    from .daemon import resolve_cluster_path
    from .nodes import issue_join_token, remove_node

    cluster = resolve_cluster_path()
    if not cluster and args.node_cmd != "add":
        print("error: no cluster.yaml here and none recorded.", file=sys.stderr)
        return 1

    if args.node_cmd == "add":
        if not cluster:
            print(
                "error: no cluster to enroll into — run `cuttle up --init` first.",
                file=sys.stderr,
            )
            return 1
        token = issue_join_token()
        base = _advertise_base()
        print("enroll the new machine with one command:")
        print()
        print(f"  cuttle agent join {base}:8099 --token {token} --name <node-name>")
        print()
        print("the token is single-use and expires in 10 minutes.")
        return 0

    if args.node_cmd == "ls":
        from .schema import load_and_validate

        site = load_and_validate(cluster)
        print(f"cluster: {cluster}")
        for name, host in site.hosts.items():
            labels = host.get("labels") or {}
            tag = f" · {', '.join(f'{k}={v}' for k, v in labels.items())}" if labels else ""
            print(f"  {name:<16} {host.get('os', '?'):<8} {host.get('memory_gb', '?')} GB{tag}")
        return 0

    if args.node_cmd == "remove":
        try:
            remove_node(cluster, args.name)
        except ValueError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1
        print(f"removed {args.name} (agent token is void; the machine keeps its slice)")
        return 0
    return 1


def _cmd_agent(args: argparse.Namespace) -> int:
    import asyncio

    if args.agent_cmd == "join":
        from .agent import join

        code, payload = asyncio.run(
            join(args.coordinator, token=args.token, name=args.name, port=args.port)
        )
        if code == 200 and payload.get("slice"):
            from .agent import save_slice

            save_slice(payload["slice"])
            print(f"enrolled as {payload['node']} — slice saved to ~/.cuttle/agent/slice.json")
            print(f"next: run the agent service:  cuttle agent run --token {args.token}")
            return 0
        print(f"join failed ({code}): {payload.get('error', payload)}", file=sys.stderr)
        return 1

    if args.agent_cmd == "run":
        from .agent import run_agent

        run_agent(token=args.token, host=args.host, port=args.port)
        return 0
    return 1


def _cmd_engine(args: argparse.Namespace) -> int:
    from .engines import EngineFetchError, install_llama_cpp, supervised_command

    if args.engine_cmd != "install":
        return 1
    try:
        path = install_llama_cpp()
    except EngineFetchError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    print(f"installed {path}")
    print()
    print("supervised backend entry for cluster.yaml:")
    print(f'  command: \'{supervised_command(path)}\'')
    print("point a model's placement at this backend and cuttle will boot it on demand.")
    return 0


def _cmd_skills(args: argparse.Namespace) -> int:
    from .skills import default_dests, install_skills, skill_names

    if args.skills_cmd == "list":
        for name in skill_names():
            print(f"  {name:<22} skills/{name}/SKILL.md")
        return 0

    if args.skills_cmd == "install":
        dests = [args.dest] if args.dest else default_dests()
        if not dests:
            print(
                "no known skills directory found — pass one explicitly:\n"
                "  cuttle skills install --dest ~/.claude/skills",
                file=sys.stderr,
            )
            return 1
        for dest in dests:
            installed = install_skills(dest=dest)
            print(f"installed {', '.join(installed)} -> {dest}")
        print("your agent now knows how to run cuttle for you.")
        print("the canonical agent prompt:  cuttle install-prompt")
        return 0
    return 1


def _cmd_install_prompt(args: argparse.Namespace) -> int:
    from .skills import INSTALL_PROMPT

    if getattr(args, "out", None):
        from .skills import write_prompt

        path = write_prompt(args.out)
        print(f"wrote {path}")
        return 0
    print(INSTALL_PROMPT)
    return 0


def _cmd_daemon(args: argparse.Namespace) -> int:
    from .daemon import Daemon, install_service, resolve_cluster_path, uninstall_service

    cluster = getattr(args, "cluster", None) or resolve_cluster_path()
    if not cluster and args.daemon_cmd != "uninstall":
        print(
            "error: no cluster.yaml here and none recorded.\n"
            "run from your cluster directory, or start one with: cuttle up --init",
            file=sys.stderr,
        )
        return 1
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
        if result["not_running"]:
            print("not running:", ", ".join(result["not_running"]))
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
    p.add_argument("--docker", action="store_true", help="emit host.docker.internal URLs for a container-based stack (default is native localhost)")
    p.set_defaults(func=lambda args: probe_main(native=not args.docker))

    p = sub.add_parser("up", help="validate, render, and start the native stack")
    p.add_argument("--init", action="store_true", help="create a starter cluster.yaml here (probe + auto-config)")
    p.add_argument("--no-doctor", action="store_false", dest="doctor", default=True, help="skip the health report after start")
    p.add_argument("--dry-run", action="store_true", help="show the plan; write nothing, start nothing")
    p.add_argument("--cluster", help="path to cluster.yaml (default: ./cluster.yaml, then the recorded cluster)")
    p.set_defaults(func=_cmd_up)

    p = sub.add_parser("down", help="stop the native stack (engines keep running)")
    p.add_argument("--cluster", help="path to cluster.yaml (default: ./cluster.yaml, then the recorded cluster)")
    p.set_defaults(func=_cmd_down)

    p = sub.add_parser("status", help="show daemon children and backend health")
    p.add_argument("--cluster", help="path to cluster.yaml (default: ./cluster.yaml, then the recorded cluster)")
    p.set_defaults(func=_cmd_status)

    p = sub.add_parser("skills", help="the cuttle agent skills")
    ssub = p.add_subparsers(dest="skills_cmd", required=True)
    ssub.add_parser("list", help="show the shipped skills")
    inst = ssub.add_parser("install", help="install the skills into a harness skills directory")
    inst.add_argument("--dest", help="target directory (default: every known harness dir)")
    p.set_defaults(func=_cmd_skills)

    p = sub.add_parser("install-prompt", help="print the canonical agent install prompt")
    p.add_argument("--out", help="write it to a file instead of stdout")
    p.set_defaults(func=_cmd_install_prompt)

    p = sub.add_parser("engine", help="engine helpers")
    esub = p.add_subparsers(dest="engine_cmd", required=True)
    esub.add_parser("install", help="fetch the official llama.cpp llama-server binary for supervised backends")
    p.set_defaults(func=_cmd_engine)

    p = sub.add_parser("node", help="manage cluster nodes")
    nsub = p.add_subparsers(dest="node_cmd", required=True)
    nsub.add_parser("add", help="issue a join token and print the enroll command")
    nsub.add_parser("ls", help="list nodes (hosts) in the cluster")
    rm = nsub.add_parser("remove", help="remove a node from cluster.yaml")
    rm.add_argument("name", help="node name to remove")
    p.set_defaults(func=_cmd_node)

    p = sub.add_parser("agent", help="node agent: enroll and serve")
    asub = p.add_subparsers(dest="agent_cmd", required=True)
    join_p = asub.add_parser("join", help="enroll this machine with a coordinator")
    join_p.add_argument("coordinator", help="coordinator URL, e.g. http://10.0.0.30:8099")
    join_p.add_argument("--token", required=True, help="join token from `cuttle node add`")
    join_p.add_argument("--name", required=True, help="this node's name in the cluster")
    join_p.add_argument("--port", type=int, default=8100, help="agent listen port (default 8100)")
    run_p = asub.add_parser("run", help="run the agent service")
    run_p.add_argument("--token", required=True, help="the token issued at join")
    run_p.add_argument("--host", default="0.0.0.0", help="bind address")
    run_p.add_argument("--port", type=int, default=8100, help="listen port (default 8100)")
    p.set_defaults(func=_cmd_agent)

    p = sub.add_parser("daemon", help="manage the cuttled service")
    dsub = p.add_subparsers(dest="daemon_cmd", required=True)
    dsub.add_parser("run", help="supervise children in the foreground")
    dsub.add_parser("stop", help="stop the supervised children")
    dsub.add_parser("install", help="install as a user service (launchd/systemd)")
    dsub.add_parser("uninstall", help="remove the user service")
    p.add_argument("--cluster", help="path to cluster.yaml (default: ./cluster.yaml, then the recorded cluster)")
    p.set_defaults(func=_cmd_daemon)

    p = sub.add_parser("validate", help="validate cluster.yaml")
    p.add_argument("site", help="path to cluster.yaml")
    p.set_defaults(func=_cmd_validate)

    p = sub.add_parser("render", help="render configs (litellm/controller/harness) from cluster.yaml")
    p.add_argument("site", help="path to cluster.yaml")
    p.add_argument("--out", default="rendered", help="output directory (default ./rendered)")
    p.set_defaults(func=_cmd_render)

    p = sub.add_parser("doctor", help="check gateway and backend health")
    p.add_argument("site", help="path to cluster.yaml")
    p.set_defaults(func=_cmd_doctor)

    p = sub.add_parser("controller", help="run the lifecycle controller (normally started by cuttled)")
    p.add_argument("--site", help="path to cluster.yaml (config rendered from it)")
    p.add_argument("--config", help="path to a rendered controller.json instead of --site")
    p.add_argument("--host", default="127.0.0.1", help="bind address")
    p.add_argument("--port", type=int, default=8099, help="listen port")
    p.add_argument("--sweep-seconds", type=float, help="idle sweep interval in seconds (default 60)")
    p.set_defaults(func=_cmd_controller)

    p = sub.add_parser("route", help="show where a prompt would be routed (no completion)")
    p.add_argument("site", help="path to cluster.yaml")
    p.add_argument("--prompt", required=True, help="the prompt to classify")
    p.add_argument("--litellm", default="http://127.0.0.1:4000", help="gateway URL for placement checks")
    p.add_argument("--json", action="store_true", help="machine-readable output")
    p.set_defaults(func=_cmd_route)

    p = sub.add_parser("router", help="run the auto-routing proxy (normally started by cuttled)")
    p.add_argument("site", help="path to cluster.yaml")
    p.add_argument("--litellm", default="http://127.0.0.1:4001", help="upstream LiteLLM URL")
    p.add_argument("--host", default="0.0.0.0", help="bind address")
    p.add_argument("--port", type=int, default=4000, help="listen port")
    p.set_defaults(func=_cmd_router)

    p = sub.add_parser("top", help="the fleet console (TUI)")
    p.add_argument("--plain", action="store_true", help="print one text snapshot and exit (no TUI)")
    p.set_defaults(func=_cmd_top)

    p = sub.add_parser("dashboard", help="run the web dashboard (optional)")
    p.add_argument("--site", help="path to cluster.yaml (enables settings editing)")
    p.add_argument("--controller-url", default="http://127.0.0.1:8099", help="controller API URL")
    p.add_argument("--litellm-url", default="http://127.0.0.1:4000", help="gateway URL")
    p.add_argument("--router-url", default="http://127.0.0.1:4000", help="router URL")
    p.add_argument("--host", default="127.0.0.1", help="bind address")
    p.add_argument("--port", type=int, default=8080, help="listen port")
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
    if argv is None:
        argv = sys.argv[1:]
    if not argv:
        parser.print_help()
        print(
            "\nquick start:   cuttle up --init   (fresh cluster here)  ·  "
            "cuttle status   (see the running stack)"
        )
        return 0
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())

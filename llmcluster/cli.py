"""llmcluster command line."""
from __future__ import annotations

import argparse
import sys

from . import __version__
from .controller import build_config, run_server, Controller
from .doctor import print_report, run_doctor
from .probe import main as probe_main
from .render import render_all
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
    )
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="llmcluster", description=__doc__)
    parser.add_argument("--version", action="version", version=__version__)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("probe", help="detect hardware/backends and print a starter site.yaml")
    p.set_defaults(func=lambda _args: probe_main())

    p = sub.add_parser("validate", help="validate site.yaml")
    p.add_argument("site")
    p.set_defaults(func=_cmd_validate)

    p = sub.add_parser("render", help="render configs from site.yaml")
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

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())

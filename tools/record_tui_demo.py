#!/usr/bin/env python3
"""Record the 8-beat v0.4 cuttle top Rust TUI showcase, including the fullscreen metrics cockpit, to docs/assets/tui-demo-v0.4.cast."""

from __future__ import annotations

import fcntl
import json
import os
import pty
import select
import shutil
import signal
import struct
import subprocess
import termios
import threading
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = Path(os.environ.get("CUTTLE_OUT_CAST", str(ROOT / "docs" / "assets" / "tui-demo-v0.4.cast")))
CLUSTER_DIR = Path(os.environ.get("CUTTLE_CLUSTER_DIR", Path.home() / ".cuttle"))
CONTROLLER_PORT = int(os.environ.get("CUTTLE_CONTROLLER_PORT", "8099"))
ROUTER_PORT = int(os.environ.get("CUTTLE_ROUTER_PORT", "4000"))
CUTTLE_BIN = os.environ.get("CUTTLE_BIN", shutil.which("cuttle") or str(Path.home() / ".local/bin/cuttle"))
MASTER_KEY = os.environ.get("CUTTLE_MASTER_KEY", "sk-local-gateway")

WIDTH, HEIGHT = 168, 42
TOTAL_S = 42.0

# 7 scripted beats: (timestamp_secs, action_or_bytes)
KEYS: list[tuple[float, str]] = [
    # Beat 1 (0.0-3.2s): Boot cleanly into Models-first view with header vitals & historic TOK/S
    (2.0, "\x1b[B"),  # local model
    (2.6, "\x1b[B"),  # glm-4.7-flash
    # Beat 2 (3.2-8.2s): Move to the demo model -> load (Chromatophore rainbow ribbon) + non-blocking nav
    (3.3, "\x1b[B"),  # glm-5.3-flash
    (3.6, "\x1b[B"),  # inkling-2-mini
    (3.9, "\x1b[B"),  # muse-glimmer
    (4.2, "\x1b[B"),  # nomic-embed
    (4.5, "\x1b[B"),  # the demo model
    (5.0, "l"),       # Load the demo model
    (5.8, "\x1b[A"),  # Move up while loading
    (6.8, "\x1b[B"),  # Back to the demo model
    # Beat 3 (8.2-15.0s): Stream live completions + inspect [4] Live tab & active ⚡ tok/s pulse
    (8.6, "4"),       # Switch drawer to [4] Live
    # Beat 4 (15.0-20.5s): Inspect [5] Nodes cluster & per-node hardware vitals + Fleet Inspector
    (15.0, "5"),      # Switch drawer to [5] Nodes
    (18.0, "\t"),     # Focus Fleet (selected backend)
    (18.3, "1"),      # Fleet [1] Inspector shows remote node Silicon/GPU/Temp/Power
    # Beat 5 (20.5-25.5s): Back to Models Inspector (historic + sparkline) -> [t] Route Test
    (20.6, "\t\t"),   # Cycle Drawer -> Models
    (21.4, "t"),      # Open Route Test modal
    (21.7, "architect a caching proxy"),
    (22.4, "\r"),     # Execute /route dry-run
    (24.6, "\x1b"),   # Close Route Test
    # Beat 6 (25.5-29.8s): [2] Decisions -> ':' fuzzy palette -> 'sw' -> sweep toast
    (25.6, "2"),
    (27.2, ":"),
    (27.8, "s"),
    (28.1, "w"),
    (29.0, "\r"),
    # Beat 7 (29.8-36.6s): [m] fullscreen metrics cockpit, bench, live dial & waveform
    (29.8, "m"),
    (30.4, "b"),       # Bench spotlight -> KPI/history update, toast
    (36.2, "\x1b"),    # Back to the dashboard
    # Beat 8 (36.6-42.0s): Help modal '?' -> Esc -> quit
    (37.0, "?"),
    (39.0, "\x1b"),
    (40.0, "q"),
]


def _unload_demo_model(model: str) -> None:
    req = urllib.request.Request(
        f"http://127.0.0.1:{CONTROLLER_PORT}/unload?model={model}",
        data=b"",
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=8):
            pass
    except Exception:
        pass


def _fire_stream(model: str, prompt: str, max_tokens: int = 160) -> None:
    payload = {
        "model": model,
        "stream": True,
        "stream_options": {"include_usage": True},
        "max_tokens": max_tokens,
        "messages": [{"role": "user", "content": prompt}],
    }
    req = urllib.request.Request(
        f"http://127.0.0.1:{ROUTER_PORT}/v1/chat/completions",
        data=json.dumps(payload).encode(),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {MASTER_KEY}",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            resp.read()
    except Exception:
        pass


def main() -> None:
    model = os.environ.get("CUTTLE_DEMO_MODEL")
    if not model:
        raise SystemExit("Set CUTTLE_DEMO_MODEL to the model alias to unload and record")
    _unload_demo_model(model)
    time.sleep(0.5)

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", HEIGHT, WIDTH, 0, 0))
    env = {
        **os.environ,
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
    }
    env.pop("CUTTLE_NO_MOTION", None)
    cwd = str(CLUSTER_DIR if CLUSTER_DIR.exists() else ROOT)
    proc = subprocess.Popen(
        [CUTTLE_BIN, "top"],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        cwd=cwd,
        env=env,
        preexec_fn=os.setsid,
    )
    os.close(slave)

    events: list[tuple[float, str]] = []
    t0 = time.monotonic()
    ki = 0
    fired_streams = False
    fired_cockpit_stream = False

    try:
        while True:
            now = time.monotonic() - t0
            if now >= TOTAL_S or proc.poll() is not None:
                break
            if ki < len(KEYS) and now >= KEYS[ki][0]:
                os.write(master, KEYS[ki][1].encode())
                ki += 1
            if not fired_cockpit_stream and now >= 29.9:
                fired_cockpit_stream = True
                threading.Thread(
                    target=_fire_stream,
                    args=(
                        model,
                        "Write a detailed technical explanation of KV caching in LLM inference, with concrete examples.",
                        900,
                    ),
                    daemon=True,
                ).start()
            if not fired_streams and now >= 8.3:
                fired_streams = True
                threading.Thread(
                    target=_fire_stream,
                    args=(model, "Explain lock-free ring buffers concisely in 5 bullet points.", 220),
                    daemon=True,
                ).start()
                threading.Timer(
                    1.6,
                    _fire_stream,
                    args=("auto", "Write a one-line bash command to list largest files.", 48),
                ).start()

            r, _, _ = select.select([master], [], [], 0.04)
            if r:
                try:
                    data = os.read(master, 65536)
                except OSError:
                    break
                if not data:
                    break
                events.append((now, data.decode("utf-8", "replace")))
    finally:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError):
                try:
                    proc.terminate()
                except OSError:
                    pass
        os.close(master)
        proc.wait(timeout=5)

    header = {
        "version": 2,
        "width": WIDTH,
        "height": HEIGHT,
        "timestamp": int(time.time()),
        "env": {"TERM": "xterm-256color", "SHELL": "/bin/zsh"},
        "title": "cuttle top v0.4 — Live Telemetry, Metrics Cockpit & Cluster Vitals",
    }
    OUT.parent.mkdir(parents=True, exist_ok=True)
    with OUT.open("w") as f:
        f.write(json.dumps(header) + "\n")
        for ts, text in events:
            f.write(json.dumps([round(ts, 4), "o", text]) + "\n")
    print(f"wrote {OUT} ({len(events)} frames, {TOTAL_S}s)")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Record the 7-beat cuttle top Rust TUI showcase to docs/assets/tui-demo-v0.3.cast."""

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
OUT = ROOT / "docs" / "assets" / "tui-demo-v0.3.cast"
CLUSTER_DIR = Path("/Users/saman/dev/local-llm-setup")
CUTTLE_BIN = os.environ.get("CUTTLE_BIN", shutil.which("cuttle") or "/Users/saman/.local/bin/cuttle")
MASTER_KEY = os.environ.get("CUTTLE_MASTER_KEY", "sk-local-gateway")

WIDTH, HEIGHT = 120, 34
TOTAL_S = 28.0

# 7 scripted beats: (timestamp_secs, action_or_bytes)
KEYS: list[tuple[float, str]] = [
    # Beat 1 (0.0-2.3s): Boot cleanly into Models-first layout
    # Beat 2 (2.3-5.0s): Navigate models list updating live Inspector
    (2.3, "\x1b[B"),  # Down -> cloud-qwen4-max
    (3.3, "\x1b[B"),  # Down -> glm-4.7-flash
    # Beat 3 (5.0-11.5s): Load qwen4-35b (34GB -> ~2s Chromatophore rainbow ribbon) + navigate while loading
    (4.3, "\x1b[B"),  # Down -> glm-5.3-flash
    (4.6, "\x1b[B"),  # Down -> inkling-2-mini
    (4.8, "\x1b[B"),  # Down -> muse-glimmer
    (5.0, "\x1b[B"),  # Down -> nomic-embed
    (5.2, "\x1b[B"),  # Down -> qwen4-35b
    (5.6, "l"),       # Load qwen4-35b -> Chromatophore ribbon animates!
    (6.2, "\x1b[A"),  # Up during load (proves non-blocking input)
    (7.2, "\x1b[A"),  # Up during load
    # Beat 4 (11.5-16.5s): Switch to [2] Decisions while firing live auto-route requests
    (11.6, "2"),
    # Beat 5 (16.5-19.5s): Focus Fleet via Tab & open [3] Events
    (16.6, "\t"),
    (17.4, "3"),
    # Beat 6 (19.5-24.0s): Fuzzy command palette ':' -> 'sw' -> Enter (sweep + toast)
    (19.6, ":"),
    (20.4, "s"),
    (20.7, "w"),
    (22.2, "\r"),
    # Beat 7 (24.0-28.0s): Help modal '?' -> Esc -> quit
    (24.2, "?"),
    (26.2, "\x1b"),
    (27.0, "q"),
]


def _unload_demo_model(model: str) -> None:
    req = urllib.request.Request(
        f"http://127.0.0.1:8099/unload?model={model}",
        data=b"",
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=8):
            pass
    except Exception:
        pass


def _fire_auto_route(prompt: str) -> None:
    payload = {
        "model": "auto",
        "max_tokens": 4,
        "messages": [{"role": "user", "content": prompt}],
    }
    req = urllib.request.Request(
        "http://127.0.0.1:4000/v1/chat/completions",
        data=json.dumps(payload).encode(),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {MASTER_KEY}",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as resp:
            resp.read()
    except Exception:
        pass


def main() -> None:
    _unload_demo_model("glm-4.7-flash")
    _unload_demo_model("qwen4-35b")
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
    fired_decisions = False

    try:
        while True:
            now = time.monotonic() - t0
            if now >= TOTAL_S or proc.poll() is not None:
                break
            if ki < len(KEYS) and now >= KEYS[ki][0]:
                os.write(master, KEYS[ki][1].encode())
                ki += 1
            if not fired_decisions and now >= 12.6:
                fired_decisions = True
                threading.Thread(
                    target=_fire_auto_route,
                    args=("Reply with exactly: OK",),
                    daemon=True,
                ).start()
                threading.Timer(
                    1.1,
                    _fire_auto_route,
                    args=("Write a short Rust helper function to merge two sorted slices.",),
                ).start()

            r, _, _ = select.select([master], [], [], 0.05)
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
                proc.wait(timeout=2)
            except Exception:
                proc.kill()
        os.close(master)

    OUT.parent.mkdir(parents=True, exist_ok=True)
    header = {
        "version": 2,
        "width": WIDTH,
        "height": HEIGHT,
        "timestamp": int(time.time()),
        "env": {"TERM": "xterm-256color", "COLORTERM": "truecolor"},
        "title": "cuttle top — Rust fleet, live routing & Chromatophore ribbon",
    }
    with OUT.open("w") as f:
        f.write(json.dumps(header) + "\n")
        for ts, text in events:
            f.write(json.dumps([round(ts, 4), "o", text]) + "\n")
    print(f"wrote {OUT} ({len(events)} frames)")


if __name__ == "__main__":
    main()

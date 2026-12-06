#!/usr/bin/env python3
"""Record a scripted `cuttle top` session as an asciinema cast (for agg).

Drives the real TUI in a pty against the live cluster: boot, load the
selected model, open + fuzzy-filter the command palette, run a sweep, quit.
Output: docs/assets/tui-demo.cast
"""
from __future__ import annotations

import fcntl
import json
import os
import pty
import select
import signal
import struct
import termios
import time
from pathlib import Path

OUT = Path(__file__).resolve().parents[1] / "docs" / "assets" / "tui-demo.cast"
WIDTH, HEIGHT = 110, 32
TOTAL_S = 22.0

KEYS = [
    (3.0, "l"),      # load the selected model (gold wave on the mascot)
    (12.0, ":"),     # open the command palette
    (13.5, "swe"),  # fuzzy-filter -> sweep
    (16.0, "\r"),    # run it
    (19.0, "q"),     # leave
]


def main() -> int:
    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm-256color"
        os.chdir(os.path.expanduser("~"))
        os.execvp("cuttle", ["cuttle", "top"])

    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", HEIGHT, WIDTH, 0, 0))

    events: list[list] = []
    header = {
        "version": 2,
        "width": WIDTH,
        "height": HEIGHT,
        "timestamp": int(time.time()),
        "env": {"TERM": "xterm-256color"},
    }
    start = time.time()
    keys = list(KEYS)
    idx = 0

    try:
        while time.time() - start < TOTAL_S:
            now = time.time() - start
            timeout = 0.2
            if idx < len(keys):
                timeout = min(max(keys[idx][0] - now, 0.0), 0.2)
            r, _, _ = select.select([fd], [], [], timeout)
            if r:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    break
                if not data:
                    break
                events.append([round(time.time() - start, 3), "o", data.decode("utf-8", "replace")])
            if idx < len(keys) and (time.time() - start) >= keys[idx][0]:
                os.write(fd, keys[idx][1].encode())
                idx += 1
    finally:
        try:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
        except OSError:
            pass
        os.close(fd)

    OUT.parent.mkdir(parents=True, exist_ok=True)
    with OUT.open("w", encoding="utf-8") as fh:
        fh.write(json.dumps(header) + "\n")
        for event in events:
            fh.write(json.dumps(event) + "\n")
    print(f"wrote {OUT} ({len(events)} output events, {TOTAL_S}s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

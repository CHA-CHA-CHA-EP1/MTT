#!/usr/bin/env python3
"""Smoke test for a worker command: start it, send `init`, wait for `ready` or `error`.

    smoke_test.py [--timeout SECONDS] COMMAND [ARGS...]

Exit codes: 0 ready, 1 the worker reported an error, 2 it exited, 3 timed out.
Stdlib only, so it also works against a packaged (PyInstaller) worker. The worker's own
stderr is passed through so you can watch it load. Non-JSON stdout lines (library logging)
are ignored, as the app does.
"""
import argparse
import json
import queue
import subprocess
import sys
import threading
import time


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--timeout", type=float, default=300.0)
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    args = ap.parse_args()
    if not args.cmd:
        ap.error("COMMAND required")

    proc = subprocess.Popen(args.cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    lines: "queue.Queue[str | None]" = queue.Queue()

    def pump() -> None:
        for line in proc.stdout:
            lines.put(line)
        lines.put(None)

    threading.Thread(target=pump, daemon=True).start()
    started = time.monotonic()
    proc.stdin.write(json.dumps({"type": "init", "whisper_model": "smoke"}) + "\n")
    proc.stdin.flush()

    code = 3
    while True:
        left = args.timeout - (time.monotonic() - started)
        if left <= 0:
            print(f"TIMEOUT: no ready/error within {args.timeout:.0f}s")
            break
        try:
            line = lines.get(timeout=min(left, 1.0))
        except queue.Empty:
            continue
        if line is None:
            print(f"EXITED: worker ended with code {proc.poll()} before reporting ready")
            code = 2
            break
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        kind = msg.get("type")
        if kind == "ready":
            print(f"OK: ready after {time.monotonic() - started:.1f}s")
            code = 0
            break
        if kind == "error":
            print(f"ERROR: {msg.get('message')}")
            code = 1
            break

    proc.kill()
    return code


if __name__ == "__main__":
    sys.exit(main())

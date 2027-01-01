#!/usr/bin/env python3
"""Byte-for-byte comparison of the radio path of two `somfy` binaries.

Runs each binary with `driver = "rts"` against a recording pigpiod on
127.0.0.1:8888 and a plain file as the SPI device (both binaries accept one
off Linux), sends the same button presses over HTTP, then diffs:

- every pigpiod command (cmd, p1, p2, extension bytes: the whole waveform),
- every byte written to the CC1101 over SPI,
- the resulting rts.json (rolling codes).

Both runs start from the same seeded rts.json, so frames must match exactly.
The only hardware left untested is pigpiod itself and the CC1101 radio, which
the reference binary has already driven on a real Pi.

Usage: scripts/radio-diff.py [REF]   (or: mise run radio-diff [REF])

REF is the hardware-proven git ref to compare against (default: v0.9.3). It is
built once in a temporary worktree and cached under target/radio-diff/<sha>.
The candidate is the working tree, built with `cargo build`.
"""

import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

PIGPIOD = ("127.0.0.1", 8888)
API = "http://127.0.0.1:5002/command"
NAMES = {0: "MODES", 4: "WRITE", 27: "WVCLR", 28: "WVAG", 29: "WVHLT", 32: "WVBSY",
         49: "WVCRE", 50: "WVDEL", 51: "WVTX", 53: "WVNEW"}
WAVE_ID = 7

# (request body, seconds to wait afterwards for timed stops to go out)
SCRIPT = [
    ({"command": "up", "channel": "L1"}, 0),
    ({"command": "down", "channel": "L2"}, 0),
    ({"command": "stop", "channel": "L3"}, 0),
    ({"command": "prog", "channel": "L4"}, 0),
    ({"command": "prog_long", "channel": "ALL"}, 0),
    ({"command": "up", "channel": "ALL"}, 0),
    ({"command": "stop", "channel": "ALL"}, 0),
    # The `stop`s above leave L3 uncertain; partial targets need a full trip first.
    ({"command": "up", "channel": "L3"}, 10.5),
    # A timed move: `down`, then a `stop` on L3 after 5 s (blind at 100, 10 s travel).
    ({"command": "target", "channel": "L3", "value": 50}, 6.5),
]

CONFIG = """driver = "rts"
homekit = false
[rts]
spi_device = "{spi}"
[rts.gpio]
gdo0 = 18
[positioning.l3]
open_ms = 10000
close_ms = 10000
slack_ms = 0
"""

SEED = {
    "schema_version": 1,
    "channels": {
        ch: {"remote_id": rid, "reserved_until": 500}
        for ch, rid in [("L1", 0x1A2B3C), ("L2", 0x2B3C4D), ("L3", 0x3C4D5E), ("L4", 0x4D5E6F), ("ALL", 0x5E6F70)]
    },
}


class FakePigpiod:
    """Answers every command with success and records it."""

    def __init__(self):
        self.log = []
        self.connections = 0
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(PIGPIOD)
        self.sock.listen()
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            conn, _ = self.sock.accept()
            # Counted, not logged: `main` also opens a silent reachability probe.
            self.connections += 1
            threading.Thread(target=self.serve, args=(conn,), daemon=True).start()

    def serve(self, conn):
        def read(n):
            buf = b""
            while len(buf) < n:
                chunk = conn.recv(n - len(buf))
                if not chunk:
                    raise EOFError
                buf += chunk
            return buf

        try:
            while True:
                cmd, p1, p2, p3 = struct.unpack("<IIII", read(16))
                ext = read(p3) if p3 else b""
                self.log.append(f"{NAMES.get(cmd, cmd)} p1={p1} p2={p2} ext={ext.hex()}")
                result = {49: WAVE_ID, 32: 0}.get(cmd, 0)
                conn.sendall(struct.pack("<IIIi", cmd, p1, p2, result))
        except (EOFError, OSError):
            pass


def wait_for_api(proc):
    for _ in range(100):
        if proc.poll() is not None:
            raise SystemExit(f"binary exited early with {proc.returncode}")
        try:
            socket.create_connection(("127.0.0.1", 5002), timeout=0.2).close()
            return
        except OSError:
            time.sleep(0.1)
    raise SystemExit("API did not come up")


def run(binary, pigpiod):
    work = tempfile.mkdtemp(prefix="radio-diff-")
    spi = os.path.join(work, "spi.bin")
    open(spi, "wb").close()
    config = os.path.join(work, "config.toml")
    with open(config, "w") as f:
        f.write(CONFIG.format(spi=spi))
    state = os.path.join(work, "state")
    os.mkdir(state)
    with open(os.path.join(state, "rts.json"), "w") as f:
        json.dump(SEED, f)

    pigpiod.log.clear()
    pigpiod.connections = 0
    env = {k: v for k, v in os.environ.items() if k != "STATE_DIRECTORY"}
    env.update(SOMFY_STATE_DIR=state, RUST_LOG="warn", NO_COLOR="1")
    with open(os.path.join(work, "log"), "w") as log:
        proc = subprocess.Popen([binary, "--config", config, "serve"], env=env, stdout=log, stderr=log)
    try:
        wait_for_api(proc)
        for body, wait in SCRIPT:
            req = urllib.request.Request(API, json.dumps(body).encode(), {"Content-Type": "application/json"})
            with urllib.request.urlopen(req, timeout=30) as resp:
                if resp.status != 200:
                    raise SystemExit(f"{binary}: {body} -> HTTP {resp.status}")
            time.sleep(wait)
    finally:
        proc.send_signal(signal.SIGKILL)
        proc.wait()
    with open(spi, "rb") as f:
        spi_bytes = f.read()
    with open(os.path.join(state, "rts.json")) as f:
        codes = json.load(f)["channels"]
    shutil.rmtree(work)
    print(f"{binary}: {pigpiod.connections} pigpiod connection(s)")
    return list(pigpiod.log), spi_bytes, codes


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout.strip()


def build_reference(ref):
    root = git("rev-parse", "--show-toplevel")
    sha = git("rev-parse", "--verify", f"{ref}^{{commit}}")
    out = os.path.join(root, "target", "radio-diff", sha)
    binary = os.path.join(out, "debug", "somfy")
    if not os.path.exists(binary):
        tree = tempfile.mkdtemp(prefix="radio-diff-ref-")
        os.rmdir(tree)
        git("worktree", "add", "--quiet", "--detach", tree, sha)
        try:
            print(f"building {ref} ({sha[:7]})...", flush=True)
            subprocess.run(["cargo", "build", "--quiet", "--target-dir", out], cwd=tree, check=True)
        finally:
            git("worktree", "remove", "--force", tree)
    return binary


def main():
    if len(sys.argv) > 2 or (len(sys.argv) == 2 and sys.argv[1].startswith("-")):
        raise SystemExit(__doc__)
    ref = sys.argv[1] if len(sys.argv) == 2 else "v0.9.3"
    reference = build_reference(ref)
    subprocess.run(["cargo", "build", "--quiet"], check=True)
    candidate = os.path.join(git("rev-parse", "--show-toplevel"), "target", "debug", "somfy")
    pigpiod = FakePigpiod()
    ref = run(reference, pigpiod)
    cand = run(candidate, pigpiod)

    ok = True
    for name, a, b in [("pigpiod commands", ref[0], cand[0]), ("SPI bytes", ref[1], cand[1]), ("rts.json", ref[2], cand[2])]:
        if a == b:
            size = f"{len(a)} commands" if isinstance(a, list) else f"{len(a)} bytes" if isinstance(a, bytes) else ""
            print(f"identical: {name} {size}".rstrip())
            continue
        ok = False
        print(f"DIFFERENT: {name}")
        if isinstance(a, list):
            for i, (x, y) in enumerate(zip(a, b)):
                if x != y:
                    print(f"  first difference at command {i}:\n    reference: {x[:160]}\n    candidate: {y[:160]}")
                    break
            else:
                print(f"  lengths differ: {len(a)} vs {len(b)}")
        else:
            show = (lambda v: v.hex(" ")) if isinstance(a, bytes) else str
            print(f"  reference: {show(a)[:300]}\n  candidate: {show(b)[:300]}")
    waves = [line for line in ref[0] if line.startswith("WVAG")]
    print(f"({len(waves)} waveforms compared, {sum(len(w) for w in waves) // 2} bytes of pulses)")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()

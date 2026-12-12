import fcntl
import json
import os
import pty
import select
import shutil
import struct
import subprocess
import termios
import time
from pathlib import Path

import pytest
from helpers import build_runtime, running_server

REPO = Path(__file__).resolve().parents[2]
EXTENSION = REPO / "harness" / "pi" / "harness.ts"


def require_pi() -> str:
    pi = shutil.which("pi")
    if not pi:
        pytest.skip("pi binary is not installed")
    return pi


def test_rpc_mode_boots_with_harness_session(tmp_path):
    pi = require_pi()
    root, _ = build_runtime(tmp_path / "runtime")
    env = {**os.environ, "HARNESS_CONFIG": str(root / "client.json")}
    with running_server(root) as server:
        process = subprocess.Popen(
            [pi, "--mode", "rpc", "--no-builtin-tools", "-e", str(EXTENSION),
             "--offline", "--no-session"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        try:
            process.stdin.write(json.dumps({"type": "get_state"}) + "\n")
            process.stdin.flush()
            deadline = time.time() + 20
            response = None
            banner = ""
            while time.time() < deadline:
                ready, _, _ = select.select([process.stdout], [], [], 1)
                if not ready:
                    continue
                line = process.stdout.readline()
                if not line:
                    break
                if "harness: session" in line:
                    banner = line
                try:
                    event = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if event.get("type") == "response" and event.get("command") == "get_state":
                    response = event
                    break
            assert response is not None, "RPC did not answer get_state"
            assert response["success"] is True
            assert "harness: session" in banner
            assert server.app.ledger._connection.execute(
                "SELECT COUNT(*) FROM sessions"
            ).fetchone()[0] == 1
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            process.stdout.close()
            process.stderr.close()


def test_tui_mode_boots_with_harness_session(tmp_path):
    pi = require_pi()
    root, _ = build_runtime(tmp_path / "runtime")
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    env = {**os.environ, "HARNESS_CONFIG": str(root / "client.json"), "TERM": "xterm-256color"}
    with running_server(root) as server:
        process = subprocess.Popen(
            [pi, "--no-builtin-tools", "-e", str(EXTENSION), "--offline", "--no-session"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=env,
            close_fds=True,
        )
        os.close(slave)
        output = b""
        deadline = time.time() + 12
        try:
            while time.time() < deadline:
                ready, _, _ = select.select([master], [], [], 0.5)
                if not ready:
                    continue
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                output += chunk
                if b"harness: session" in output:
                    break
            assert b"harness: session" in output
            assert server.app.ledger._connection.execute(
                "SELECT COUNT(*) FROM sessions"
            ).fetchone()[0] == 1
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            os.close(master)


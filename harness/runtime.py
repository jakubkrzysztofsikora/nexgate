"""One-command runtime bootstrap: keys, server config, client config."""

from __future__ import annotations

import json
import os
from pathlib import Path

from .config import ALL_PERMISSIONS
from .pki import init_pki


def init_runtime(
    root: Path,
    *,
    port: int = 9443,
    model_url: str = "http://127.0.0.1:8119/v1",
    model_id: str = "Bielik-11B-v3.2",
) -> dict:
    root = root.resolve()
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(root, 0o700)
    pki = init_pki(root / "pki")
    server = {
        "schema": 1,
        "control": {
            "host": "127.0.0.1",
            "port": port,
            "tls": {"ca": "pki/ca.crt", "cert": "pki/server.crt", "key": "pki/server.key"},
        },
        "ledger": {"path": "state/ledger.sqlite3", "signing_key": "pki/control-signing.key"},
        "operators": {
            pki["operator_fingerprint"]: {
                "name": "operator",
                "permissions": ALL_PERMISSIONS,
            }
        },
        "session_ttl_s": 3600,
        "sandbox": {
            "docker": "docker",
            "image": "python:3.12-slim",
            "timeout_s": 30,
            "memory": "256m",
            "cpus": "0.5",
            "pids": 64,
            "tmpfs_mb": 16,
            "max_output_bytes": 65536,
        },
        "egress": {
            "allow": ["example.com", "wikipedia.org"],
            "deny": [],
            "allow_http": False,
            "allow_loopback": False,
            "max_bytes": 524288,
            "timeout_s": 10,
            "max_redirects": 3,
        },
    }
    client = {
        "schema": 1,
        "control_url": f"https://127.0.0.1:{port}",
        "ca": "pki/ca.crt",
        "cert": "pki/operator.crt",
        "key": "pki/operator.key",
        "signing_key": "pki/operator-signing.key",
        "control_public_key": "pki/control-signing.pub",
        "model": {"url": model_url, "id": model_id},
    }
    server_path = root / "server.json"
    client_path = root / "client.json"
    server_path.write_text(json.dumps(server, indent=2, sort_keys=True) + "\n")
    client_path.write_text(json.dumps(client, indent=2, sort_keys=True) + "\n")
    os.chmod(server_path, 0o600)
    os.chmod(client_path, 0o600)
    (root / "state").mkdir(mode=0o700, exist_ok=True)
    os.chmod(root / "state", 0o700)
    return {
        "root": str(root),
        "server_config": str(server_path),
        "client_config": str(client_path),
        "operator_fingerprint": pki["operator_fingerprint"],
        "control_key_fingerprint": pki["control_key_fingerprint"],
    }

"""Mutual-TLS Control API: sessions, signed manifests, ledger receipts, sandbox and fetch."""

from __future__ import annotations

import json
import secrets
import time
from collections import defaultdict, deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from .canonical import canonical_bytes, parse_utc, utc_now
from .config import ServerConfig
from .egress import fetch
from .errors import AuthError, HarnessError, LedgerError, RateLimited
from .identity import load_signing_key, parse_public_key
from .ledger import Ledger
from .pki import peer_fingerprint, server_context
from .policy import Policy, sign_manifest
from .sandbox import run_script


class ControlApp:
    def __init__(self, config: ServerConfig):
        self.config = config
        self.ledger = Ledger(config.ledger_path, load_signing_key(config.signing_key))
        self.rate: dict[tuple[str, str], deque[float]] = defaultdict(deque)

    def close(self) -> None:
        self.ledger.close()

    def handle(self, method: str, path: str, body: dict | None, operator_fp: str) -> tuple[int, dict]:
        try:
            return 200, self._route(method, path, body or {}, operator_fp)
        except HarnessError as error:
            return error.status, {"error": {"code": error.code, "message": str(error)}}
        except Exception as error:  # noqa: BLE001 - fail closed, never leak a stack
            return 500, {"error": {"code": "internal_error", "message": str(error)}}

    def _route(self, method: str, path: str, body: dict, operator_fp: str) -> dict:
        operator = self.config.operator(operator_fp)
        if operator is None:
            raise AuthError("client certificate is not a registered operator")
        if path == "/v1/health" and method == "GET":
            return {"ok": True, "operators": len(self.config.operators)}
        if path == "/v1/session" and method == "POST":
            return self._start_session(body, operator_fp, operator.name)
        if path == "/v1/events" and method == "POST":
            return self._append_event(body, operator_fp)
        if path == "/v1/fetch" and method == "POST":
            return self._fetch(body, operator_fp)
        if path == "/v1/sandbox" and method == "POST":
            return self._sandbox(body, operator_fp)
        if path.startswith("/v1/ledger/verify") and method == "GET":
            return self._verify(path, operator_fp)
        raise HarnessError(f"unknown route: {method} {path}")

    def _start_session(self, body: dict, operator_fp: str, operator_name: str) -> dict:
        signing_pem = body.get("signing_public_key")
        if not isinstance(signing_pem, str) or "BEGIN PUBLIC KEY" not in signing_pem:
            raise AuthError("signing_public_key must be an Ed25519 public key")
        parse_public_key(signing_pem)
        model = body.get("model", {})
        if not isinstance(model, dict):
            raise AuthError("model must be an object")
        url = model.get("url")
        if not isinstance(url, str) or not url.startswith(("https://", "http://")):
            raise AuthError("model.url must be an http(s) URL")
        if len(url) > 2048 or not isinstance(model.get("id"), str) or not model["id"]:
            raise AuthError("model.id is required")
        operator = self.config.operator(operator_fp)
        assert operator is not None
        session_id = f"hs-{secrets.token_hex(12)}"
        genesis = secrets.token_hex(32)
        issued = utc_now()
        manifest = Policy.build(
            session_id=session_id,
            operator_name=operator_name,
            operator_fingerprint=operator_fp,
            permissions=list(operator.permissions),
            genesis_hash=genesis,
            model=model,
            ttl_seconds=self.config.session_ttl_s,
            issued_at=issued,
        ).manifest
        envelope = sign_manifest(manifest, self.ledger.signing_key)
        expires = int(parse_utc(manifest["expires_at"]).timestamp())
        self.ledger.start_session(
            session_id=session_id,
            genesis_hash=genesis,
            operator_fp=operator_fp,
            operator_name=operator_name,
            signing_key_pem=signing_pem,
            policy_json=json.dumps(manifest, sort_keys=True),
            expires_at=expires,
        )
        return {
            "session_id": session_id,
            "genesis_hash": genesis,
            "manifest": envelope,
            "expires_at": manifest["expires_at"],
        }

    def _session_for(self, session_id: str, operator_fp: str):
        if not isinstance(session_id, str) or not session_id:
            raise AuthError("session_id is required")
        session = self.ledger.session(session_id)
        if session.operator_fp != operator_fp:
            raise AuthError("session belongs to another operator")
        if session.revoked:
            raise AuthError("session is revoked")
        if int(time.time()) >= session.expires_at:
            raise AuthError("session has expired")
        return session

    def _append_event(self, body: dict, operator_fp: str) -> dict:
        session_id = body.get("session_id")
        event = body.get("event")
        if not isinstance(event, dict):
            raise LedgerError("event must be an object")
        self._session_for(session_id, operator_fp)
        receipt = self.ledger.append(event)
        return {"receipt": receipt}

    def _policy(self, session_id: str, operator_fp: str) -> Policy:
        session = self._session_for(session_id, operator_fp)
        return Policy.from_manifest(json.loads(session.policy_json))

    def _check_rate(self, session_id: str, tool: str, per_minute: int) -> None:
        now = time.monotonic()
        entries = self.rate[(session_id, tool)]
        while entries and now - entries[0] >= 60.0:
            entries.popleft()
        if len(entries) >= per_minute:
            raise RateLimited(f"rate limit reached for {tool}")
        entries.append(now)

    def _fetch(self, body: dict, operator_fp: str) -> dict:
        session_id = body.get("session_id")
        url = body.get("url")
        if not isinstance(url, str):
            raise HarnessError("url is required")
        policy = self._policy(session_id, operator_fp)
        rule = policy.require("harness_fetch")
        self._check_rate(session_id, "harness_fetch", rule.per_minute)
        return fetch(url, self.config.egress)

    def _sandbox(self, body: dict, operator_fp: str) -> dict:
        session_id = body.get("session_id")
        script = body.get("script")
        language = body.get("language", "python")
        if not isinstance(script, str) or not isinstance(language, str):
            raise HarnessError("script and language are required")
        policy = self._policy(session_id, operator_fp)
        rule = policy.require("harness_script")
        self._check_rate(session_id, "harness_script", rule.per_minute)
        return run_script(script, self.config.sandbox, language=language)

    def _verify(self, path: str, operator_fp: str) -> dict:
        from urllib.parse import parse_qs, urlsplit

        query = parse_qs(urlsplit(path).query)
        session_id = (query.get("session_id") or [""])[0]
        self._session_for(session_id, operator_fp)
        result = self.ledger.verify_chain(session_id)
        seq, head = self.ledger.head(session_id)
        return {**result, "seq": seq, "head_hash": head}


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "harness-control/1"

    def do_GET(self) -> None:
        self._handle("GET")

    def do_POST(self) -> None:
        self._handle("POST")

    def log_message(self, format: str, *args: Any) -> None:
        return

    def _handle(self, method: str) -> None:
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            length = 0
        if length > self.server.config.max_body_bytes:  # type: ignore[attr-defined]
            self._send(413, {"error": {"code": "body_too_large", "message": "request body too large"}})
            return
        raw = self.rfile.read(length) if length else b""
        try:
            body = json.loads(raw) if raw else {}
            if not isinstance(body, dict):
                raise TypeError("body must be a JSON object")
        except (ValueError, json.JSONDecodeError):
            self._send(400, {"error": {"code": "bad_request", "message": "invalid JSON body"}})
            return
        try:
            fingerprint = peer_fingerprint(self.connection)
        except (ValueError, OSError):
            self._send(401, {"error": {"code": "auth_error", "message": "client certificate required"}})
            return
        status, response = self.server.app.handle(  # type: ignore[attr-defined]
            method, self.path, body, fingerprint
        )
        self._send(status, response)

    def _send(self, status: int, payload: dict) -> None:
        data = canonical_bytes(payload)
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)


def make_server(config: ServerConfig) -> ThreadingHTTPServer:
    context = server_context(config.tls.ca, config.tls.cert, config.tls.key)
    server = ThreadingHTTPServer((config.host, config.port), _Handler)
    server.daemon_threads = True
    server.app = ControlApp(config)  # type: ignore[attr-defined]
    server.config = config  # type: ignore[attr-defined]
    server.socket = context.wrap_socket(server.socket, server_side=True)
    return server


def serve(config_path: Path) -> None:
    config = ServerConfig.load(config_path)
    server = make_server(config)
    host, port = server.server_address[:2]
    print(f"harness control API listening on https://{host}:{port}")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.app.close()  # type: ignore[attr-defined]
        server.server_close()

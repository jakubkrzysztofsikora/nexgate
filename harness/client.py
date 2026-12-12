"""mTLS Control API client used by tests, operators and the Pi extension contract."""

from __future__ import annotations

import http.client
import json
import secrets
import ssl
from dataclasses import dataclass
from urllib.parse import urlsplit

from .canonical import canonical_bytes, digest, parse_utc, utc_now
from .config import ClientConfig
from .errors import AuthError, HarnessError, LedgerError, PolicyError
from .identity import (
    load_signing_key,
    parse_public_key,
    public_key_fingerprint,
    public_key_pem,
    sign_b64,
    verify_b64,
)
from .policy import Policy, verify_manifest

ERROR_TYPES = {
    "auth_error": AuthError,
    "policy_error": PolicyError,
    "ledger_error": LedgerError,
    "rate_limited": HarnessError,
}


class ControlClient:
    def __init__(self, config: ClientConfig):
        self.config = config
        parsed = urlsplit(config.control_url)
        self.host = parsed.hostname or "127.0.0.1"
        self.port = parsed.port or 443
        self.context = ssl.create_default_context(
            cafile=str(config.ca),
        )
        self.context.minimum_version = ssl.TLSVersion.TLSv1_3
        self.context.load_cert_chain(certfile=str(config.cert), keyfile=str(config.key))
        self.signing_key = load_signing_key(config.signing_key)
        self.control_key = parse_public_key(config.control_public_key.read_bytes())
        self.control_key_fingerprint = public_key_fingerprint(self.control_key)

    def request(self, method: str, path: str, body: dict | None = None) -> dict:
        connection = http.client.HTTPSConnection(
            self.host, self.port, context=self.context, timeout=15
        )
        payload = None if body is None else json.dumps(body).encode("utf-8")
        headers = {"Content-Type": "application/json", "Accept": "application/json"}
        try:
            connection.request(method, path, body=payload, headers=headers)
            response = connection.getresponse()
            raw = response.read()
            data = json.loads(raw.decode("utf-8")) if raw else {}
            if response.status >= 300:
                error = data.get("error", {})
                raise ERROR_TYPES.get(error.get("code"), HarnessError)(
                    error.get("message", f"control API returned {response.status}")
                )
            return data
        finally:
            connection.close()

    def start_session(self, model: dict | None = None) -> Session:
        response = self.request(
            "POST",
            "/v1/session",
            {
                "client_nonce": secrets.token_hex(16),
                "signing_public_key": public_key_pem(self.signing_key).decode("ascii"),
                "model": model or self.config.model,
            },
        )
        envelope = response["manifest"]
        manifest = verify_manifest(
            envelope,
            self.control_key,
            expected_fingerprint=self.control_key_fingerprint,
        )
        if manifest["session_id"] != response["session_id"]:
            raise PolicyError("manifest session does not match the issued session")
        if manifest["genesis_hash"] != response["genesis_hash"]:
            raise PolicyError("manifest genesis does not match the issued genesis")
        if parse_utc(manifest["expires_at"]).timestamp() < parse_utc(utc_now()).timestamp():
            raise PolicyError("issued manifest is already expired")
        return Session(self, response["session_id"], response["genesis_hash"], manifest)

    def verify_receipt(self, receipt: dict) -> None:
        if receipt.get("key_fingerprint") != self.control_key_fingerprint:
            raise LedgerError("receipt was not signed by the pinned control key")
        body = {
            "schema": receipt.get("schema"),
            "session_id": receipt.get("session_id"),
            "seq": receipt.get("seq"),
            "event_hash": receipt.get("event_hash"),
            "received_at": receipt.get("received_at"),
        }
        if not verify_b64(self.control_key, canonical_bytes(body), str(receipt.get("server_sig", ""))):
            raise LedgerError("receipt signature is invalid")


@dataclass
class Session:
    client: ControlClient
    session_id: str
    genesis_hash: str
    manifest: dict
    seq: int = 0
    prev_hash: str = ""
    policy: Policy | None = None

    def __post_init__(self) -> None:
        self.policy = Policy.from_manifest(self.manifest)
        self.prev_hash = self.genesis_hash

    def append(self, event_type: str, payload: dict, *, actor: str = "agent") -> dict:
        body = {
            "session_id": self.session_id,
            "seq": self.seq + 1,
            "timestamp_utc": utc_now(),
            "prev_hash": self.prev_hash,
            "event_type": event_type,
            "actor": actor,
            "payload": payload,
            "payload_hash": digest(payload),
        }
        event = {**body, "client_sig": sign_b64(self.client.signing_key, canonical_bytes(body))}
        response = self.client.request(
            "POST", "/v1/events", {"session_id": self.session_id, "event": event}
        )
        receipt = response["receipt"]
        self.client.verify_receipt(receipt)
        self.seq += 1
        self.prev_hash = receipt["event_hash"]
        return receipt

    def fetch(self, url: str) -> dict:
        response = self.client.request(
            "POST", "/v1/fetch", {"session_id": self.session_id, "url": url}
        )
        self.append(
            "fetch",
            {
                "url": url,
                "final_url": response.get("url"),
                "status": response.get("status"),
                "body_sha256": response.get("body_sha256"),
                "bytes": response.get("bytes"),
            },
        )
        return response

    def sandbox(self, script: str, *, language: str = "python") -> dict:
        response = self.client.request(
            "POST",
            "/v1/sandbox",
            {"session_id": self.session_id, "script": script, "language": language},
        )
        self.append(
            "script",
            {
                "language": language,
                "script_sha256": response.get("script_sha256"),
                "exit_code": response.get("exit_code"),
                "timed_out": response.get("timed_out"),
                "stdout_sha256": response.get("stdout_sha256"),
                "stderr_sha256": response.get("stderr_sha256"),
                "truncated": response.get("truncated"),
                "body_sha256": digest({k: response.get(k) for k in ("exit_code", "stdout", "stderr")}),
            },
        )
        return response

    def verify_chain(self) -> dict:
        return self.client.request(
            "GET", f"/v1/ledger/verify?session_id={self.session_id}"
        )

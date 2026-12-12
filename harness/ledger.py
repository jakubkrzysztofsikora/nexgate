"""Append-only, hash-chained action ledger with signed server receipts."""

from __future__ import annotations

import json
import sqlite3
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from cryptography.hazmat.primitives.asymmetric.ed25519 import (
    Ed25519PrivateKey,
    Ed25519PublicKey,
)

from .canonical import canonical_bytes, digest, dumps, parse_utc, sha256_hex, utc_now
from .errors import LedgerError
from .identity import parse_public_key, public_key_fingerprint, sign_b64, verify_b64

EVENT_KEYS = {
    "session_id",
    "seq",
    "timestamp_utc",
    "prev_hash",
    "event_type",
    "actor",
    "payload",
    "payload_hash",
    "client_sig",
}
ACTORS = {"agent", "operator"}
RECEIPT_SCHEMA = 1
LEDGER_SCHEMA = """
CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    genesis_hash TEXT NOT NULL,
    operator_fp TEXT NOT NULL,
    operator_name TEXT NOT NULL,
    signing_key_pem TEXT NOT NULL,
    policy_json TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    revoked INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS events (
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    event_json TEXT NOT NULL,
    event_hash TEXT NOT NULL,
    prev_hash TEXT NOT NULL,
    received_at TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (session_id, seq),
    FOREIGN KEY (session_id) REFERENCES sessions(session_id)
);
CREATE INDEX IF NOT EXISTS events_session ON events(session_id, seq);
"""


@dataclass(frozen=True)
class Session:
    session_id: str
    genesis_hash: str
    operator_fp: str
    operator_name: str
    signing_key_pem: str
    policy_json: str
    expires_at: int
    revoked: bool
    created_at: str

    def signing_key(self) -> Ed25519PublicKey:
        return parse_public_key(self.signing_key_pem)


class Ledger:
    def __init__(self, path: Path | str, signing_key: Ed25519PrivateKey):
        self.path = str(path)
        self.signing_key = signing_key
        self.key_fingerprint = public_key_fingerprint(signing_key.public_key())
        Path(self.path).parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        self._lock = threading.RLock()
        self._connection = sqlite3.connect(self.path, isolation_level=None, check_same_thread=False)
        self._connection.execute("PRAGMA journal_mode=WAL")
        self._connection.execute("PRAGMA synchronous=FULL")
        self._connection.executescript(LEDGER_SCHEMA)

    def close(self) -> None:
        self._connection.close()

    def start_session(
        self,
        *,
        session_id: str,
        genesis_hash: str,
        operator_fp: str,
        operator_name: str,
        signing_key_pem: str,
        policy_json: str,
        expires_at: int,
    ) -> None:
        with self._lock, self._connection:
            self._connection.execute(
                "INSERT INTO sessions VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?)",
                (
                    session_id,
                    genesis_hash,
                    operator_fp,
                    operator_name,
                    signing_key_pem,
                    policy_json,
                    expires_at,
                    utc_now(),
                ),
            )

    def session(self, session_id: str) -> Session:
        with self._lock:
            row = self._connection.execute(
                "SELECT session_id, genesis_hash, operator_fp, operator_name, signing_key_pem,"
                " policy_json, expires_at, revoked, created_at FROM sessions WHERE session_id = ?",
                (session_id,),
            ).fetchone()
        if row is None:
            raise LedgerError("unknown session")
        return Session(
            session_id=row[0],
            genesis_hash=row[1],
            operator_fp=row[2],
            operator_name=row[3],
            signing_key_pem=row[4],
            policy_json=row[5],
            expires_at=int(row[6]),
            revoked=bool(row[7]),
            created_at=row[8],
        )

    def head(self, session_id: str) -> tuple[int, str]:
        with self._lock:
            row = self._connection.execute(
                "SELECT seq, event_hash FROM events WHERE session_id = ? ORDER BY seq DESC LIMIT 1",
                (session_id,),
            ).fetchone()
        if row is None:
            return 0, self.session(session_id).genesis_hash
        return int(row[0]), row[1]

    def append(self, event: dict[str, Any], *, now: str | None = None) -> dict[str, Any]:
        received_at = now or utc_now()
        session = self.session(event.get("session_id", ""))
        _validate_session(session, received_at)
        _validate_event(event, session)

        body = {key: event[key] for key in EVENT_KEYS if key != "client_sig"}
        if not verify_b64(session.signing_key(), _event_bytes(body), event["client_sig"]):
            raise LedgerError("event signature is invalid")

        with self._lock:
            self._connection.execute("BEGIN IMMEDIATE")
            try:
                expected_seq, expected_prev = self.head(session.session_id)
                if event["seq"] != expected_seq + 1:
                    raise LedgerError(f"sequence gap: expected {expected_seq + 1}")
                if event["prev_hash"] != expected_prev:
                    raise LedgerError("previous hash does not match the ledger head")
                event_hash = sha256_hex(_event_bytes(event))
                receipt = self._receipt(session.session_id, event["seq"], event_hash, received_at)
                self._connection.execute(
                    "INSERT INTO events VALUES (?, ?, ?, ?, ?, ?, ?)",
                    (
                        session.session_id,
                        event["seq"],
                        _dump(event),
                        event_hash,
                        event["prev_hash"],
                        received_at,
                        _dump(receipt),
                    ),
                )
                self._connection.execute("COMMIT")
                return receipt
            except Exception:
                self._connection.execute("ROLLBACK")
                raise

    def verify_chain(self, session_id: str) -> dict[str, Any]:
        session = self.session(session_id)
        with self._lock:
            rows = self._connection.execute(
                "SELECT seq, event_json, event_hash, prev_hash FROM events WHERE session_id = ?"
                " ORDER BY seq ASC",
                (session_id,),
            ).fetchall()
        errors: list[str] = []
        prev = session.genesis_hash
        for index, (seq, event_json, event_hash, prev_hash) in enumerate(rows, start=1):
            event = _load(event_json)
            if seq != index:
                errors.append(f"row {index}: sequence {seq} is not contiguous")
            if prev_hash != prev:
                errors.append(f"seq {seq}: prev_hash does not match the prior event")
            if digest(event) != event_hash:
                errors.append(f"seq {seq}: stored hash does not match the event body")
            if not verify_b64(session.signing_key(), _event_bytes(
                {key: event[key] for key in EVENT_KEYS if key != "client_sig"}
            ), event.get("client_sig", "")):
                errors.append(f"seq {seq}: client signature is invalid")
            prev = event_hash
        return {"ok": not errors, "errors": errors, "events": len(rows), "head_hash": prev}

    def verify_receipt(self, receipt: dict[str, Any], public_key: Ed25519PublicKey) -> bool:
        if receipt.get("schema") != RECEIPT_SCHEMA:
            return False
        body = _receipt_body(receipt)
        return verify_b64(public_key, _event_bytes(body), str(receipt.get("server_sig", "")))

    def revoke_session(self, session_id: str) -> None:
        with self._lock, self._connection:
            self._connection.execute("UPDATE sessions SET revoked = 1 WHERE session_id = ?", (session_id,))

    def _receipt(self, session_id: str, seq: int, event_hash: str, received_at: str) -> dict[str, Any]:
        body = {
            "schema": RECEIPT_SCHEMA,
            "session_id": session_id,
            "seq": seq,
            "event_hash": event_hash,
            "received_at": received_at,
        }
        return {
            **body,
            "key_fingerprint": self.key_fingerprint,
            "server_sig": sign_b64(self.signing_key, _event_bytes(body)),
        }


def _validate_session(session: Session, now: str) -> None:
    if session.revoked:
        raise LedgerError("session is revoked")
    if parse_utc(now).timestamp() >= session.expires_at:
        raise LedgerError("session has expired")


def _validate_event(event: dict[str, Any], session: Session) -> None:
    if not isinstance(event, dict):
        raise LedgerError("event must be an object")
    missing = EVENT_KEYS - set(event)
    extra = set(event) - EVENT_KEYS
    if missing or extra:
        raise LedgerError(f"event fields mismatch (missing={sorted(missing)}, extra={sorted(extra)})")
    if event["session_id"] != session.session_id:
        raise LedgerError("event session does not match the request session")
    if not isinstance(event["seq"], int) or event["seq"] < 1:
        raise LedgerError("seq must be a positive integer")
    if not isinstance(event["timestamp_utc"], str) or not event["timestamp_utc"]:
        raise LedgerError("timestamp_utc is required")
    if not isinstance(event["prev_hash"], str) or len(event["prev_hash"]) != 64:
        raise LedgerError("prev_hash must be a sha256 hex string")
    if not isinstance(event["event_type"], str) or not event["event_type"]:
        raise LedgerError("event_type is required")
    if event["actor"] not in ACTORS:
        raise LedgerError("actor must be agent or operator")
    if not isinstance(event["payload"], dict):
        raise LedgerError("payload must be an object")
    if event["payload_hash"] != digest(event["payload"]):
        raise LedgerError("payload_hash does not match the payload")
    if not isinstance(event["client_sig"], str) or not event["client_sig"]:
        raise LedgerError("client_sig is required")


def _event_bytes(value: dict[str, Any]) -> bytes:
    return canonical_bytes(value)


def _dump(value: dict[str, Any]) -> str:
    return dumps(value)


def _load(value: str) -> dict[str, Any]:
    return json.loads(value)


def _receipt_body(receipt: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema": receipt.get("schema"),
        "session_id": receipt.get("session_id"),
        "seq": receipt.get("seq"),
        "event_hash": receipt.get("event_hash"),
        "received_at": receipt.get("received_at"),
    }

import sqlite3
import time

import pytest
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

from harness.canonical import canonical_bytes, digest, utc_now
from harness.errors import LedgerError, PolicyError
from harness.identity import generate_signing_key, public_key_pem, sign_b64
from harness.ledger import Ledger
from harness.policy import Policy, sign_manifest, verify_manifest


def event(session_id: str, seq: int, prev: str, key: Ed25519PrivateKey, payload: dict) -> dict:
    body = {
        "session_id": session_id,
        "seq": seq,
        "timestamp_utc": utc_now(),
        "prev_hash": prev,
        "event_type": "note",
        "actor": "agent",
        "payload": payload,
        "payload_hash": digest(payload),
    }
    return {**body, "client_sig": sign_b64(key, canonical_bytes(body))}


def make_ledger(tmp_path, ttl: int = 600) -> tuple[Ledger, Ed25519PrivateKey, str, str]:
    control = generate_signing_key()
    client = generate_signing_key()
    genesis = "a" * 64
    session_id = "hs-test0001"
    ledger = Ledger(tmp_path / "ledger.sqlite3", control)
    ledger.start_session(
        session_id=session_id,
        genesis_hash=genesis,
        operator_fp="f" * 64,
        operator_name="operator",
        signing_key_pem=public_key_pem(client).decode("ascii"),
        policy_json="{}",
        expires_at=int(time.time()) + ttl,
    )
    return ledger, client, session_id, genesis


def test_manifest_signs_and_verifies():
    key = generate_signing_key()
    policy = Policy.build(
        session_id="hs-abc",
        operator_name="operator",
        operator_fingerprint="f" * 64,
        permissions=["read_only", "triage_only"],
        genesis_hash="b" * 64,
        model={"url": "http://127.0.0.1:8119/v1", "id": "Bielik"},
        ttl_seconds=60,
    )
    envelope = sign_manifest(policy.manifest, key)
    verified = verify_manifest(envelope, key.public_key())
    assert verified["session_id"] == "hs-abc"
    assert policy.allowed("harness_fetch")
    assert policy.allowed("harness_triage")
    assert not policy.allowed("bash")

    tampered = {"manifest": dict(verified), "signature": envelope["signature"],
                "key_fingerprint": envelope["key_fingerprint"]}
    tampered["manifest"]["permissions"] = ["can_hide_comment"]
    with pytest.raises(PolicyError):
        verify_manifest(tampered, key.public_key())

    other = generate_signing_key()
    with pytest.raises(PolicyError):
        verify_manifest(envelope, other.public_key())


def test_expired_manifest_is_refused():
    key = generate_signing_key()
    policy = Policy.build(
        session_id="hs-expired",
        operator_name="operator",
        operator_fingerprint="f" * 64,
        permissions=["read_only"],
        genesis_hash="b" * 64,
        model={"url": "https://example.com/v1", "id": "m"},
        ttl_seconds=1,
        issued_at="2020-01-01T00:00:00Z",
    )
    with pytest.raises(PolicyError):
        verify_manifest(sign_manifest(policy.manifest, key), key.public_key())


def test_ledger_appends_and_verifies_chain(tmp_path):
    ledger, client, session_id, genesis = make_ledger(tmp_path)
    prev = genesis
    for seq in (1, 2, 3):
        e = event(session_id, seq, prev, client, {"n": seq})
        receipt = ledger.append(e)
        assert receipt["seq"] == seq
        prev = receipt["event_hash"]
    result = ledger.verify_chain(session_id)
    assert result["ok"], result
    assert result["events"] == 3

    receipt = ledger.append(event(session_id, 4, prev, client, {"n": 4}))
    assert ledger.verify_receipt(receipt, ledger.signing_key.public_key())
    tampered = dict(receipt)
    tampered["seq"] = 3
    assert not ledger.verify_receipt(tampered, ledger.signing_key.public_key())


def test_ledger_rejects_bad_signature_and_gaps(tmp_path):
    ledger, client, session_id, genesis = make_ledger(tmp_path)
    bad = event(session_id, 1, genesis, client, {"n": 1})
    bad["client_sig"] = sign_b64(client, b"other")
    with pytest.raises(LedgerError):
        ledger.append(bad)

    gap = event(session_id, 2, genesis, client, {"n": 2})
    with pytest.raises(LedgerError):
        ledger.append(gap)

    ledger.append(event(session_id, 1, genesis, client, {"n": 1}))
    replay = event(session_id, 1, genesis, client, {"n": 1})
    with pytest.raises(LedgerError):
        ledger.append(replay)


def test_ledger_detects_tampering(tmp_path):
    ledger, client, session_id, genesis = make_ledger(tmp_path)
    ledger.append(event(session_id, 1, genesis, client, {"n": 1}))
    ledger.append(event(session_id, 2, ledger.head(session_id)[1], client, {"n": 2}))
    assert ledger.verify_chain(session_id)["ok"]

    connection = sqlite3.connect(ledger.path)
    connection.execute(
        "UPDATE events SET event_json = replace(event_json, '\"n\":1', '\"n\":9') WHERE seq = 1"
    )
    connection.commit()
    connection.close()
    result = ledger.verify_chain(session_id)
    assert not result["ok"]
    assert any("hash" in error for error in result["errors"])


def test_revoked_session_refuses_appends(tmp_path):
    ledger, client, session_id, genesis = make_ledger(tmp_path)
    ledger.append(event(session_id, 1, genesis, client, {"n": 1}))
    ledger.revoke_session(session_id)
    with pytest.raises(LedgerError):
        ledger.append(event(session_id, 2, ledger.head(session_id)[1], client, {"n": 2}))

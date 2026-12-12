import http.client
import ssl

import pytest
from helpers import build_runtime, client_for, running_server

from harness.errors import AuthError, PolicyError
from harness.pki import file_fingerprint


def test_mtls_is_required(tmp_path):
    root, port = build_runtime(tmp_path / "runtime")
    with running_server(root):
        context = ssl.create_default_context(cafile=str(root / "pki" / "ca.crt"))
        connection = http.client.HTTPSConnection("127.0.0.1", port, context=context)
        with pytest.raises((ssl.SSLError, ConnectionError, OSError)):
            connection.request("GET", "/v1/health")
            connection.getresponse()


def test_session_manifest_and_ledger_roundtrip(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime")
    with running_server(root):
        client = client_for(root)
        session = client.start_session()
        assert session.policy.allowed("harness_fetch")
        assert session.policy.allowed("harness_triage")
        receipt = session.append("session_start", {"purpose": "test"})
        assert receipt["seq"] == 1
        second = session.append("note", {"text": "hello"})
        assert second["seq"] == 2
        result = session.verify_chain()
        assert result["ok"], result
        assert result["events"] == 2

        server = client_for(root)  # a second client with its own nonce
        other = server.start_session()
        assert other.session_id != session.session_id


def test_operator_permissions_are_enforced(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime", permissions=["triage_only"])
    with running_server(root):
        session = client_for(root).start_session()
        assert session.policy.allowed("harness_triage")
        assert not session.policy.allowed("harness_fetch")
        with pytest.raises(PolicyError):
            session.fetch("https://example.com/")


def test_revoked_and_expired_sessions_refuse_appends(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime")
    with running_server(root) as server:
        session = client_for(root).start_session()
        session.append("session_start", {"purpose": "test"})
        server.app.ledger.revoke_session(session.session_id)
        with pytest.raises(AuthError):
            session.append("note", {"text": "after revoke"})

        fresh = client_for(root).start_session()
        server.app.ledger._connection.execute(
            "UPDATE sessions SET expires_at = 0 WHERE session_id = ?", (fresh.session_id,)
        )
        with pytest.raises(AuthError):
            fresh.append("note", {"text": "after expiry"})


def test_session_operator_must_match_certificate(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime")
    with running_server(root) as server:
        session = client_for(root).start_session()
        fingerprint = file_fingerprint(root / "pki" / "operator.crt")
        assert server.app.config.operator(fingerprint) is not None
        assert server.app.config.operator("0" * 64) is None
        # The session is bound to the cert fingerprint; a forged request from the same cert
        # cannot move a session to another operator because there is only one operator.
        assert server.app.ledger.session(session.session_id).operator_fp == fingerprint

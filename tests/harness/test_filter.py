import json
import threading

import httpx
from helpers import build_runtime, running_server, stub_model_server

from harness.config import ClientConfig
from harness.filter import FilterThresholds, make_filter_server

TOKEN = "test-filter-token"


def start_filter(root, thresholds=None):
    config = ClientConfig.load(root / "client.json")
    server = make_filter_server(config, token=TOKEN, port=0, thresholds=thresholds)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread, f"http://127.0.0.1:{server.server_address[1]}"


def classify(url: str, text: str, token: str = TOKEN) -> httpx.Response:
    return httpx.post(
        f"{url}/classify",
        json={"text": text},
        headers={"X-Harness-Token": token},
        timeout=20,
    )


def test_filter_decisions_are_recorded(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime")
    with stub_model_server() as model_url, running_server(root) as control:
        client_path = root / "client.json"
        config = json.loads(client_path.read_text())
        config["model"]["url"] = model_url
        client_path.write_text(json.dumps(config))

        server, thread, url = start_filter(root)
        try:
            low = classify(url, "low risk text")
            assert low.status_code == 200, low.text
            assert low.json()["decision"] == "ALLOW"
            assert low.json()["probability"] == 0.05

            mid = classify(url, "mid risk text")
            assert mid.json()["decision"] == "HOLD_FOR_AGENT"

            high = classify(url, "high risk disinfo")
            assert high.status_code == 200
            assert high.json()["proposed"] == "BLOCK"
            assert high.json()["decision"] == "HOLD_FOR_AGENT"

            bad = classify(url, "badjson response")
            assert bad.status_code == 200
            assert bad.json()["degraded"] is True
            assert bad.json()["decision"] == "HOLD_FOR_AGENT"
            assert bad.json()["receipt"]["seq"] > 0

            assert classify(url, "low risk", token="wrong").status_code == 401

            session_id = high.json()["session_id"]
            result = control.app.ledger.verify_chain(session_id)
            assert result["ok"], result
            assert result["events"] == 4
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


def test_enforce_mode_blocks_high_risk(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime")
    with stub_model_server() as model_url, running_server(root):
        client_path = root / "client.json"
        config = json.loads(client_path.read_text())
        config["model"]["url"] = model_url
        client_path.write_text(json.dumps(config))

        server, thread, url = start_filter(root, FilterThresholds(enforce_block=True))
        try:
            response = classify(url, "high risk disinfo")
            assert response.status_code == 200
            assert response.json()["decision"] == "BLOCK"
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


def test_revoked_ledger_refuses_decisions(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime")
    with stub_model_server() as model_url, running_server(root) as control:
        client_path = root / "client.json"
        config = json.loads(client_path.read_text())
        config["model"]["url"] = model_url
        client_path.write_text(json.dumps(config))

        server, thread, url = start_filter(root)
        try:
            first = classify(url, "low risk")
            assert first.status_code == 200
            control.app.ledger.revoke_session(first.json()["session_id"])
            second = classify(url, "low risk again")
            assert second.status_code == 503
            assert second.json()["error"] == "ledger_unavailable"
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


def test_filter_refuses_without_triage_permission(tmp_path):
    root, _ = build_runtime(tmp_path / "runtime", permissions=["read_only"])
    with stub_model_server() as model_url, running_server(root):
        client_path = root / "client.json"
        config = json.loads(client_path.read_text())
        config["model"]["url"] = model_url
        client_path.write_text(json.dumps(config))

        server, thread, url = start_filter(root)
        try:
            response = classify(url, "low risk")
            assert response.status_code == 503
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

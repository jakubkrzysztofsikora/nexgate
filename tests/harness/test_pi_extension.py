import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest
from helpers import build_runtime, local_http, running_server

from harness.identity import generate_signing_key, public_key_pem
from harness.policy import Policy, sign_manifest

REPO = Path(__file__).resolve().parents[2]
PI_PACKAGE = Path("/opt/homebrew/lib/node_modules/@earendil-works/pi-coding-agent")
PI_MODULES = PI_PACKAGE / "node_modules"


def require_node() -> str:
    node = shutil.which("node")
    if not node:
        pytest.skip("node is not installed")
    if not (PI_MODULES / "jiti").exists():
        pytest.skip("pi node_modules with jiti is not installed")
    return node


@pytest.fixture
def ts_bundle(tmp_path):
    node = require_node()
    source = REPO / "harness" / "pi"
    target = tmp_path / "pi"
    target.mkdir()
    for path in source.glob("*.ts"):
        shutil.copy2(path, target / path.name)
    (target / "node_modules").symlink_to(PI_MODULES)
    return node, target


def run_stub(node: str, ts_file: Path, env: dict) -> dict:
    stub = Path(__file__).resolve().parent / "pi_stub.cjs"
    result = subprocess.run(
        [node, str(stub)],
        env={**os.environ, **env},
        capture_output=True,
        text=True,
        timeout=180,
        check=False,
    )
    if result.returncode != 0:
        pytest.fail(f"extension stub failed: {result.stderr}")
    return json.loads(result.stdout)


def test_extension_registers_and_verifies_python_manifest(tmp_path, ts_bundle):
    node, target = ts_bundle
    root, _ = build_runtime(tmp_path / "runtime")
    control_key = generate_signing_key()
    policy = Policy.build(
        session_id="hs-verify0001",
        operator_name="operator",
        operator_fingerprint="f" * 64,
        permissions=["read_only", "triage_only"],
        genesis_hash="b" * 64,
        model={"url": "https://example.com/v1", "id": "Bielik"},
        ttl_seconds=600,
    )
    envelope = sign_manifest(policy.manifest, control_key)
    manifest_file = tmp_path / "manifest.json"
    manifest_file.write_text(json.dumps(envelope))
    control_pub = tmp_path / "control.pub"
    control_pub.write_text(public_key_pem(control_key).decode("ascii"))

    output = run_stub(
        node,
        target / "harness.ts",
        {
            "HARNESS_CONFIG": str(root / "client.json"),
            "JITI_ENTRY": str(PI_MODULES / "jiti"),
            "TS_FILE": str(target / "harness.ts"),
            "MANIFEST_FILE": str(manifest_file),
            "CONTROL_PUB": str(control_pub),
        },
    )
    assert output["tools"] == [
        "harness_fetch",
        "harness_script",
        "harness_triage",
        "harness_moderation_preview",
    ]
    assert output["commands"] == ["harness-status"]
    assert output["gateWithoutSession"]["block"] is True
    assert output["manifestSession"] == "hs-verify0001"


def test_real_pi_loads_extension(tmp_path, ts_bundle):
    node, target = ts_bundle
    del node
    pi = shutil.which("pi")
    if not pi:
        pytest.skip("pi binary is not installed")
    root, _ = build_runtime(tmp_path / "runtime")
    result = subprocess.run(
        [pi, "-e", str(target / "harness.ts"), "--list-models", "--offline"],
        env={**os.environ, "HARNESS_CONFIG": str(root / "client.json")},
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    assert "extension failed" not in result.stderr.lower()


def test_extension_session_sandbox_and_ledger(tmp_path, ts_bundle):
    node, target = ts_bundle
    root, _ = build_runtime(
        tmp_path / "runtime",
        egress={"allow": ["127.0.0.1"], "allow_loopback": True, "allow_http": True},
    )
    with local_http(body=b"<html>fixture-ok</html>") as url, running_server(root) as server:
        output = run_stub(
            node,
            target / "harness.ts",
            {
                "HARNESS_CONFIG": str(root / "client.json"),
                "JITI_ENTRY": str(PI_MODULES / "jiti"),
                "TS_FILE": str(target / "harness.ts"),
                "EXECUTE": "1",
                "FETCH_URL": url + "/evidence",
            },
        )
        assert any(item["level"] == "info" for item in output["notifications"]), output
        assert "4" in output["scriptText"]
        assert "fixture-ok" in output["fetchText"]
        assert output["afterSessionGate"]["block"] is True
        receipt = output["scriptReceipt"]
        session_id = receipt["session_id"]
        result = server.app.ledger.verify_chain(session_id)
        assert result["ok"], result
        assert result["events"] >= 3
        assert output["moderationReceipt"]["seq"] > output["scriptReceipt"]["seq"]


def test_concurrent_sibling_tools_serialize_ledger_appends(tmp_path, ts_bundle):
    node, target = ts_bundle
    root, _ = build_runtime(tmp_path / "runtime")
    with running_server(root) as server:
        output = run_stub(
            node,
            target / "harness.ts",
            {
                "HARNESS_CONFIG": str(root / "client.json"),
                "JITI_ENTRY": str(PI_MODULES / "jiti"),
                "TS_FILE": str(target / "harness.ts"),
                "EXECUTE": "1",
                "CONCURRENT": "1",
            },
        )
        receipts = output["concurrent"]
        assert sorted(receipt["seq"] for receipt in receipts) == [1, 2, 3]
        result = server.app.ledger.verify_chain(receipts[0]["session_id"])
        assert result["ok"], result
        assert result["events"] == 3


def test_manifest_cannot_enable_unknown_tool(tmp_path, ts_bundle):
    node, target = ts_bundle
    root, _ = build_runtime(tmp_path / "runtime")
    control_key = generate_signing_key()
    policy = Policy.build(
        session_id="hs-unknown01",
        operator_name="operator",
        operator_fingerprint="f" * 64,
        permissions=["read_only", "triage_only"],
        genesis_hash="b" * 64,
        model={"url": "https://example.com/v1", "id": "Bielik"},
        ttl_seconds=600,
    )
    manifest = json.loads(json.dumps(policy.manifest))
    manifest["tools"]["bash"] = {"enabled": True, "per_minute": 999}
    envelope = sign_manifest(manifest, control_key)
    unknown_file = tmp_path / "unknown-manifest.json"
    unknown_file.write_text(json.dumps(envelope))
    control_pub = tmp_path / "control.pub"
    control_pub.write_text(public_key_pem(control_key).decode("ascii"))

    output = run_stub(
        node,
        target / "harness.ts",
        {
            "HARNESS_CONFIG": str(root / "client.json"),
            "JITI_ENTRY": str(PI_MODULES / "jiti"),
            "TS_FILE": str(target / "harness.ts"),
            "MANIFEST_UNKNOWN": str(unknown_file),
            "CONTROL_PUB": str(control_pub),
        },
    )
    assert "bash" not in output["unknownToolNames"]
    assert "harness_fetch" in output["unknownToolNames"]

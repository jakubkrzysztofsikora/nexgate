import json
import os
from pathlib import Path

import pytest
from helpers import build_runtime, running_server, stub_model_server

from harness.config import ClientConfig
from harness.errors import HarnessError
from harness.filter import FilterApp, FilterThresholds
from harness.shadow import shadow_file


def prepare(tmp_path, *, enforce_block=False):
    root, _ = build_runtime(tmp_path / "runtime")
    return root, FilterThresholds(enforce_block=enforce_block)


def write_posts(tmp_path, posts) -> Path:
    path = tmp_path / "posts.jsonl"
    path.write_text("\n".join(json.dumps(post) for post in posts) + "\n")
    return path


def test_shadow_rollout_records_decisions_without_blocks(tmp_path):
    root, thresholds = prepare(tmp_path)
    with stub_model_server() as model_url, running_server(root) as control:
        client_path = root / "client.json"
        config = json.loads(client_path.read_text())
        config["model"]["url"] = model_url
        client_path.write_text(json.dumps(config))

        input_path = write_posts(
            tmp_path,
            [
                {"id": "p1", "text": "low risk text"},
                {"id": "p2", "text": "mid risk text"},
                {"id": "p3", "text": "high risk disinfo"},
                {"id": "p4", "text": "badjson response"},
            ],
        )
        output_path = tmp_path / "shadow.jsonl"
        app = FilterApp(ClientConfig.load(client_path), thresholds=thresholds)
        result = shadow_file(input_path, output_path, app)

        assert result["shadow"] is True
        assert result["external_effects"] == 0
        assert result["counts"] == {"ALLOW": 1, "HOLD_FOR_AGENT": 3}
        rows = [json.loads(line) for line in output_path.read_text().splitlines()]
        assert [row["id"] for row in rows] == ["p1", "p2", "p3", "p4"]
        assert all(row["decision"] != "BLOCK" for row in rows)
        assert rows[2]["proposed"] == "BLOCK"
        assert rows[3]["degraded"] is True
        chain = control.app.ledger.verify_chain(rows[0]["session_id"])
        assert chain["ok"], chain
        assert chain["events"] == 4


def test_shadow_enforce_mode_can_block(tmp_path):
    root, thresholds = prepare(tmp_path, enforce_block=True)
    with stub_model_server() as model_url, running_server(root):
        client_path = root / "client.json"
        config = json.loads(client_path.read_text())
        config["model"]["url"] = model_url
        client_path.write_text(json.dumps(config))

        input_path = write_posts(tmp_path, [{"id": "p1", "text": "high risk disinfo"}])
        result = shadow_file(
            input_path, tmp_path / "out.jsonl", FilterApp(ClientConfig.load(client_path), thresholds=thresholds)
        )
        assert result["counts"] == {"BLOCK": 1}


def test_shadow_invalid_post_is_reported_without_ledger_event(tmp_path):
    root, thresholds = prepare(tmp_path)
    with stub_model_server() as model_url, running_server(root) as control:
        client_path = root / "client.json"
        config = json.loads(client_path.read_text())
        config["model"]["url"] = model_url
        client_path.write_text(json.dumps(config))

        input_path = write_posts(tmp_path, [{"id": "p1", "text": "   "}])
        result = shadow_file(
            input_path, tmp_path / "out.jsonl", FilterApp(ClientConfig.load(client_path), thresholds=thresholds)
        )
        assert result["counts"] == {"error": 1}
        rows = [json.loads(line) for line in (tmp_path / "out.jsonl").read_text().splitlines()]
        assert rows[0]["status"] == "error"
        count = control.app.ledger._connection.execute("SELECT COUNT(*) FROM events").fetchone()[0]
        assert count == 0


def test_shadow_refuses_to_overwrite_its_input(tmp_path):
    posts = write_posts(tmp_path, [{"id": "p1", "text": "low risk"}])
    original = posts.read_text()
    with pytest.raises(HarnessError, match="overwrite"):
        shadow_file(posts, posts, None)
    assert posts.read_text() == original


def test_shadow_refuses_symlink_alias_of_input(tmp_path):
    posts = write_posts(tmp_path, [{"id": "p1", "text": "low risk"}])
    alias = tmp_path / "alias.jsonl"
    alias.symlink_to(posts)
    with pytest.raises(HarnessError, match="overwrite"):
        shadow_file(posts, alias, None)
    assert posts.read_text()


def test_shadow_refuses_hardlink_alias_of_input(tmp_path):
    posts = write_posts(tmp_path, [{"id": "p1", "text": "low risk"}])
    alias = tmp_path / "hardlink.jsonl"
    os.link(posts, alias)
    with pytest.raises(HarnessError, match="alias"):
        shadow_file(posts, alias, None)
    assert posts.read_text()

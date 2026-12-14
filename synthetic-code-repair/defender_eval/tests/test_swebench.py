import json

import defender_pins as pins
import defender_swebench as drv
import pytest

ROWS = [
    {
        "instance_id": "b__b-2",
        "repo": "b/b",
        "base_commit": "bbb",
        "problem_statement": "second bug",
        "hints_text": "",
        "created_at": "2024-01-02",
        "version": "1.0",
    },
    {
        "instance_id": "a__a-1",
        "repo": "a/a",
        "base_commit": "aaa",
        "problem_statement": "first bug",
        "hints_text": "hint",
        "created_at": "2024-01-01",
        "version": "1.0",
    },
]


def write_materialized(root, rows=ROWS):
    instances = root / "instances.jsonl"
    instances.write_text("\n".join(json.dumps(row) for row in rows) + "\n")
    meta = {
        "dataset": "princeton-nlp/SWE-bench_Verified",
        "revision": "r1",
        "split": "test",
        "rows": len(rows),
        "instances_sha256": pins.sha256_bytes(instances.read_bytes()),
    }
    materialization = root / "materialization.json"
    materialization.write_text(json.dumps(meta))
    return instances, materialization


def lock_for(rows=ROWS, digest=None, revision="r1"):
    return {
        "datasets": [
            {
                "name": "princeton-nlp/SWE-bench_Verified",
                "config": "default",
                "split": "test",
                "rows": len(rows),
                "revision": revision,
                "instance_ids_sha256": digest or pins.sha256_ids(r["instance_id"] for r in rows),
            }
        ]
    }


class FakeChat:
    def __init__(self, content="```diff\ndiff --git a/x b/x\n+fix\n```"):
        self.content = content
        self.calls = []

    def __call__(self, **kwargs):
        self.calls.append(kwargs["messages"][-1]["content"])
        return self.content, {"total_tokens": 5}


def read_predictions(path):
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def generate(tmp_path, chat, lock=None, extra=None):
    instances, materialization = write_materialized(tmp_path)
    return drv.generate(
        lock=lock or lock_for(),
        dataset="princeton-nlp/SWE-bench_Verified",
        out_dir=tmp_path,
        instances_path=instances,
        materialization_path=materialization,
        base_url="http://gw",
        api_key="k",
        model="circitron-defender/circitron-defender",
        limit=2,
        chat=chat,
        extra=extra,
    )


def test_generate_writes_schema_and_meta(tmp_path):
    chat = FakeChat()
    summary = generate(tmp_path, chat)
    records = read_predictions(tmp_path / "predictions.jsonl")
    assert summary["generated"] == 2
    assert [r["instance_id"] for r in records] == ["a__a-1", "b__b-2"]
    assert set(records[0]) == {"instance_id", "model_name_or_path", "model_patch"}
    assert records[0]["model_patch"].startswith("diff --git")
    meta = json.loads((tmp_path / "run-meta.json").read_text())
    assert len(meta["instances"]) == 2
    assert meta["lockfile"]["rows"] == 2


def test_generate_resume_skips_existing(tmp_path):
    chat = FakeChat()
    generate(tmp_path, chat)
    second = generate(tmp_path, chat)
    assert second["generated"] == 0
    assert len(chat.calls) == 2
    assert len(read_predictions(tmp_path / "predictions.jsonl")) == 2


def test_generate_forwards_extra(tmp_path):
    seen = {}

    def chat(**kwargs):
        seen.update(kwargs)
        return "diff --git a/x b/x\n+1\n", {}

    generate(tmp_path, chat, extra={"chat_template_kwargs": {"enable_thinking": False}})
    assert seen["extra"] == {"chat_template_kwargs": {"enable_thinking": False}}
    meta = json.loads((tmp_path / "run-meta.json").read_text())
    assert meta["sampling"]["extra"]["chat_template_kwargs"]["enable_thinking"] is False


def test_empty_patch_is_recorded(tmp_path):
    generate(tmp_path, FakeChat("I cannot fix this."))
    record = read_predictions(tmp_path / "predictions.jsonl")[0]
    assert record["model_patch"] == ""


def test_changed_prompt_with_same_ids_is_refused(tmp_path):
    instances, materialization = write_materialized(tmp_path)
    instances.write_text(
        instances.read_text().replace("first bug", "different bug")
    )
    with pytest.raises(SystemExit):
        drv.load_instances(
            instances, materialization, lock_for()["datasets"][0]
        )


def test_id_drift_is_refused(tmp_path):
    instances, materialization = write_materialized(tmp_path)
    with pytest.raises(SystemExit):
        drv.load_instances(
            instances, materialization, lock_for(digest="0" * 64)["datasets"][0]
        )


def test_revision_mismatch_is_refused(tmp_path):
    instances, materialization = write_materialized(tmp_path)
    with pytest.raises(SystemExit):
        drv.load_instances(
            instances, materialization, lock_for(revision="r2")["datasets"][0]
        )


def test_plan_uses_local_dataset_and_command(tmp_path):
    instances, materialization = write_materialized(tmp_path)
    summary = drv.plan(
        lock=lock_for(),
        dataset="princeton-nlp/SWE-bench_Verified",
        out_dir=tmp_path / "run",
        instances_path=instances,
        materialization_path=materialization,
        limit=1,
        run_id="p0",
        max_workers=8,
    )
    command = (tmp_path / "run" / "harness-command.txt").read_text()
    assert f"--dataset_name {instances}" in command
    assert "run_evaluation" in command
    assert summary["instances"] == 1


def test_generate_stops_cleanly_when_budget_runs_out(tmp_path):
    instances, materialization = write_materialized(tmp_path)

    class StubLedger:
        def remaining(self):
            return 0.0

    class StopClient:
        def __init__(self):
            self.calls = 0
            self.ledger = StubLedger()

        def complete(self, messages):
            self.calls += 1
            if self.calls == 1:
                return "```diff\ndiff --git a/x b/x\n+fix\n```", {}, 1.0
            raise drv.BudgetExceeded(10.0, 120.0)

    summary = drv.generate(
        lock=lock_for(),
        dataset="princeton-nlp/SWE-bench_Verified",
        out_dir=tmp_path,
        instances_path=instances,
        materialization_path=materialization,
        base_url="http://gw",
        api_key="k",
        model="m",
        client=StopClient(),
    )
    assert summary["generated"] == 1
    assert summary["stopped"] == "budget"
    assert summary["budget_remaining"] == 0.0
    assert len(read_predictions(tmp_path / "predictions.jsonl")) == 1


def test_extract_patch_handles_fenced_raw_and_prose():
    assert drv.extract_patch("```diff\ndiff --git a/x b/x\n+1\n```").startswith("diff --git")
    assert drv.extract_patch("--- a/x\n+++ b/x\n+1\n").startswith("--- a/x")
    assert drv.extract_patch("no patch here") == ""


def test_build_messages_includes_context():
    messages = drv.build_messages(ROWS[0], "def f(): ...")
    assert messages[0]["role"] == "system"
    assert "Relevant code context" in messages[1]["content"]
    assert "second bug" in messages[1]["content"]

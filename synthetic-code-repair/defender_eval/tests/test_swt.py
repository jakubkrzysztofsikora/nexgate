import json

import defender_pins as pins
import defender_swt as swt

ROWS = [
    {
        "instance_id": "a__a-1",
        "repo": "a/a",
        "base_commit": "aaa",
        "problem_statement": "first bug",
        "hints_text": "hint",
    },
    {
        "instance_id": "b__b-2",
        "repo": "b/b",
        "base_commit": "bbb",
        "problem_statement": "second bug",
        "hints_text": "",
    },
]


def write_materialized(root):
    instances = root / "instances.jsonl"
    instances.write_text("\n".join(json.dumps(row) for row in ROWS) + "\n")
    meta = {
        "dataset": "eth-sri/SWT-bench_Verified_bm25_27k_zsb",
        "revision": "r1",
        "rows": len(ROWS),
        "instances_sha256": pins.sha256_bytes(instances.read_bytes()),
    }
    (root / "materialization.json").write_text(json.dumps(meta))
    return instances, root / "materialization.json"


def lock_for():
    return {
        "datasets": [
            {
                "name": "eth-sri/SWT-bench_Verified_bm25_27k_zsb",
                "config": "default",
                "split": "test",
                "rows": len(ROWS),
                "revision": "r1",
                "instance_ids_sha256": pins.sha256_ids(row["instance_id"] for row in ROWS),
            }
        ]
    }


def test_test_prompt_asks_for_tests_only():
    messages = swt.build_test_messages(ROWS[0])
    assert "regression test" in messages[0]["content"]
    assert "Do not modify production code" in messages[0]["content"]
    assert "first bug" in messages[1]["content"]


def test_plan_uses_local_dataset(tmp_path):
    instances, materialization = write_materialized(tmp_path)
    summary = swt.plan(
        lock=lock_for(),
        dataset="eth-sri/SWT-bench_Verified_bm25_27k_zsb",
        out_dir=tmp_path / "run",
        instances_path=instances,
        materialization_path=materialization,
        limit=1,
        run_id="swt-p0",
        max_workers=4,
    )
    command = (tmp_path / "run" / "harness-command.txt").read_text()
    local_dataset = tmp_path / "run" / "instances.json"
    assert "python -m src.main" in command
    assert f"--dataset_name {local_dataset}" in command
    assert "--is_swt true" in command
    assert "--run_id swt-p0" in command
    assert isinstance(json.loads(local_dataset.read_text()), list)
    assert summary["instances"] == 1


def test_generate_uses_test_builder(tmp_path):
    instances, materialization = write_materialized(tmp_path)
    seen = {}

    def chat(**kwargs):
        seen["content"] = kwargs["messages"][0]["content"]
        return "```diff\ndiff --git a/tests/test_a.py b/tests/test_a.py\n+assert False\n```", {}

    from defender_swebench import generate

    summary = generate(
        lock=lock_for(),
        dataset="eth-sri/SWT-bench_Verified_bm25_27k_zsb",
        out_dir=tmp_path,
        instances_path=instances,
        materialization_path=materialization,
        base_url="http://gw",
        api_key="k",
        model="m",
        limit=1,
        chat=chat,
        messages_builder=swt.build_test_messages,
    )
    assert summary["generated"] == 1
    assert "regression test" in seen["content"]

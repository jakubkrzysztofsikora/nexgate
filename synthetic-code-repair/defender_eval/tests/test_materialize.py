import json

import defender_materialize as mat
import defender_pins as pins
import pytest

ROWS = [
    {"instance_id": "b__b-2", "problem_statement": "two", "test_patch": "t2"},
    {"instance_id": "a__a-1", "problem_statement": "one", "test_patch": "t1"},
]


def lock_for(rows=ROWS, digest=None):
    return {
        "datasets": [
            {
                "name": "princeton-nlp/SWE-bench_Verified",
                "resolved_id": "princeton-nlp/SWE-bench_Verified",
                "config": "default",
                "split": "test",
                "rows": len(rows),
                "revision": "r1",
                "instance_ids_sha256": digest or pins.sha256_ids(r["instance_id"] for r in rows),
            }
        ]
    }


def fake_tree(dataset, revision):
    return ["data/test-00000-of-00001.jsonl", "README.md"]


def fake_fetch(url):
    return ("\n".join(json.dumps(row) for row in ROWS) + "\n").encode()


def test_materialize_writes_split_and_sidecar(tmp_path):
    meta = mat.materialize(
        lock_for(), "princeton-nlp/SWE-bench_Verified", tmp_path, fetch=fake_fetch, tree=fake_tree
    )
    assert meta["rows"] == 2
    assert meta["revision"] == "r1"
    instances = tmp_path / "instances.jsonl"
    written = [json.loads(line) for line in instances.read_text().splitlines()]
    assert [row["instance_id"] for row in written] == ["a__a-1", "b__b-2"]
    assert meta["instances_sha256"] == pins.sha256_bytes(instances.read_bytes())
    assert meta["files"][0]["path"] == "data/test-00000-of-00001.jsonl"
    assert json.loads((tmp_path / "materialization.json").read_text())["rows_sha256"]


def test_materialize_prefers_split_named_files(tmp_path):
    def tree(dataset, revision):
        return ["data/dev-00000-of-00001.jsonl", "data/test-00000-of-00001.jsonl"]

    def fetch(url):
        if "dev-" in url:
            return (json.dumps({"instance_id": "dev__dev-1", "problem_statement": "d"}) + "\n").encode()
        return ("\n".join(json.dumps(row) for row in ROWS) + "\n").encode()

    meta = mat.materialize(
        lock_for(), "princeton-nlp/SWE-bench_Verified", tmp_path, fetch=fetch, tree=tree
    )
    assert [entry["path"] for entry in meta["files"]] == ["data/test-00000-of-00001.jsonl"]


def test_materialize_rejects_row_count_drift(tmp_path):
    with pytest.raises(SystemExit):
        mat.materialize(
            lock_for(rows=ROWS[:1]),
            "princeton-nlp/SWE-bench_Verified",
            tmp_path,
            fetch=fake_fetch,
            tree=fake_tree,
        )


def test_materialize_rejects_id_drift(tmp_path):
    with pytest.raises(SystemExit):
        mat.materialize(
            lock_for(digest="0" * 64),
            "princeton-nlp/SWE-bench_Verified",
            tmp_path,
            fetch=fake_fetch,
            tree=fake_tree,
        )

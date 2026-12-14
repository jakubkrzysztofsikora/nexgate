import json

import defender_taxonomy as taxonomy

PATCH = {"model_patch": "diff --git a/x b/x\n+1\n"}
EMPTY = {"model_patch": ""}


def test_each_primary_cause():
    assert taxonomy.classify({"error": "boom"}, PATCH) == "harness_error"
    assert taxonomy.classify({"timed_out": True}, PATCH) == "timeout"
    assert taxonomy.classify({}, EMPTY) == "empty_patch"
    assert taxonomy.classify({}, {"model_patch": "not a diff"}) == "malformed_patch"
    assert taxonomy.classify({"p2p_ok": False}, PATCH) == "p2p_regression"
    assert taxonomy.classify({"resolved": False}, PATCH) == "fail_to_pass_missed"
    assert taxonomy.classify({"resolved": True}, PATCH) == "resolved"


def test_patch_apply_failure_is_its_own_cause():
    cause = taxonomy.classify(
        {"patch_applied": False, "error": "patch_apply_failed"}, PATCH
    )
    assert cause == "patch_apply_failed"


def test_error_wins_over_other_signals():
    assert taxonomy.classify({"error": "docker", "timed_out": True}, EMPTY) == "harness_error"


def test_build_taxonomy_counts(tmp_path):
    predictions = tmp_path / "predictions.jsonl"
    predictions.write_text(
        "\n".join(
            [
                json.dumps({"instance_id": "a", "model_patch": PATCH["model_patch"]}),
                json.dumps({"instance_id": "b", "model_patch": ""}),
            ]
        )
        + "\n"
    )
    results = tmp_path / "results.jsonl"
    results.write_text(
        "\n".join(
            [
                json.dumps({"instance_id": "a", "resolved": True}),
                json.dumps({"instance_id": "b", "resolved": False}),
            ]
        )
        + "\n"
    )
    summary = taxonomy.build_taxonomy(predictions, results, tmp_path / "taxonomy.json")
    assert summary["counts"] == {"resolved": 1, "empty_patch": 1}
    payload = json.loads((tmp_path / "taxonomy.json").read_text())
    assert len(payload["rows"]) == 2

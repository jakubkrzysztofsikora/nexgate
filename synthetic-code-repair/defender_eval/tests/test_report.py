import json

import defender_report as report
import pytest

LOCK = {"dataset": "princeton-nlp/SWE-bench_Verified", "revision": "r1", "instance_ids_sha256": "h1"}


def write_run(root, outcomes, lock=LOCK, p2p=None, empty=None, timed_out=None):
    root.mkdir(parents=True, exist_ok=True)
    p2p = p2p or [True] * len(outcomes)
    empty = empty or [False] * len(outcomes)
    timed_out = timed_out or [False] * len(outcomes)
    rows = [
        {
            "instance_id": f"i{index}",
            "resolved": bool(outcome),
            "p2p_ok": p2p[index],
            "empty_patch": empty[index],
            "timed_out": timed_out[index],
        }
        for index, outcome in enumerate(outcomes)
    ]
    (root / "results.jsonl").write_text("\n".join(json.dumps(row) for row in rows) + "\n")
    (root / "run-meta.json").write_text(json.dumps({"lockfile": lock}))
    return root


def test_summary_rates_and_ci(tmp_path):
    run = write_run(tmp_path / "run", [1, 0, 0, 0], p2p=[True, False, True, True], empty=[False, True, False, False])
    summary = report.run_summary(run)
    assert summary["resolved_rate"] == pytest.approx(0.25)
    assert summary["p2p_regression_rate"] == pytest.approx(0.25)
    assert summary["empty_patch_rate"] == pytest.approx(0.25)
    low, high = summary["resolved_ci95"]
    assert 0.0 <= low <= summary["resolved_rate"] <= high <= 1.0


def test_paired_compare_delta_and_ci(tmp_path):
    base = write_run(tmp_path / "base", [1, 0, 0, 0])
    candidate = write_run(tmp_path / "cand", [1, 1, 0, 0])
    result = report.paired_compare(base, candidate, iterations=500)
    assert result["delta_pp"] == pytest.approx(25.0)
    assert result["delta_ci95_pp"][0] <= result["delta_pp"] <= result["delta_ci95_pp"][1]
    assert result["paired_instances"] == 4


def test_compare_refuses_lockfile_mismatch(tmp_path):
    base = write_run(tmp_path / "base", [1, 0])
    other = {**LOCK, "revision": "r2"}
    candidate = write_run(tmp_path / "cand", [1, 0], lock=other)
    with pytest.raises(SystemExit):
        report.paired_compare(base, candidate)


def test_compare_refuses_instance_set_mismatch(tmp_path):
    base = write_run(tmp_path / "base", [1, 0])
    candidate = write_run(tmp_path / "cand", [1, 0, 0])
    with pytest.raises(SystemExit):
        report.paired_compare(base, candidate)


def test_missing_lockfile_is_not_evidence(tmp_path):
    run = write_run(tmp_path / "run", [1, 0])
    (run / "run-meta.json").write_text(json.dumps({}))
    base = write_run(tmp_path / "base", [1, 0])
    with pytest.raises(SystemExit):
        report.paired_compare(base, run)

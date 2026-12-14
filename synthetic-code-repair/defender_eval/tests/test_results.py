import json

import defender_results as results


def test_row_from_report_marks_p2p_failure_and_empty_patch():
    report = {
        "instance_id": "i1",
        "resolved": False,
        "tests_status": {
            "FAIL_TO_PASS": {"success": [], "failure": ["t1"]},
            "PASS_TO_PASS": {"success": ["t0"], "failure": ["t2"]},
        },
    }
    row = results.row_from_report(report, {"model_patch": ""})
    assert row["p2p_ok"] is False
    assert row["p2p_failures"] == ["t2"]
    assert row["empty_patch"] is True
    assert row["resolved"] is False


def test_row_from_report_marks_timeout_error():
    row = results.row_from_report({"resolved": False, "error": "Timeout after 900s"}, None)
    assert row["timed_out"] is True
    assert row["error"].startswith("Timeout")


def test_log_only_instance_is_not_a_harness_error(tmp_path):
    instance = tmp_path / "a__a-1"
    instance.mkdir()
    (instance / "run_instance.log").write_text(".......\n>>>>> Patch Apply Failed:\npatching file x\n")
    row = results.row_from_log("a__a-1", {"model_patch": "diff --git a/x b/x\n+1\n"}, instance)
    assert row["error"] == "patch_apply_failed"
    assert row["patch_applied"] is False
    assert row["tests_ran"] is False


def test_wrapped_new_harness_report_and_pass_to_fail():
    payload = {
        "a__a-1": {
            "resolved": False,
            "infra_failure": False,
            "patch_exists": True,
            "tests_status": {
                "FAIL_TO_PASS": {"success": [], "failure": ["f"]},
                "PASS_TO_PASS": {"success": ["p"], "failure": []},
                "PASS_TO_FAIL": {"success": ["p2"], "failure": []},
            },
        }
    }
    rows = results.unwrap_reports(payload, "fallback")
    assert len(rows) == 1
    row = results.row_from_report(rows[0][1], None)
    assert row["p2p_ok"] is False
    assert row["p2p_failures"] == ["p2"]
    assert row["empty_patch"] is False


def test_collect_writes_results_jsonl(tmp_path):
    reports = tmp_path / "reports"
    (reports / "i1").mkdir(parents=True)
    (reports / "i1" / "report.json").write_text(
        json.dumps(
            {
                "resolved": True,
                "patch_successfully_applied": True,
                "tests_status": {"PASS_TO_PASS": {"success": ["t"], "failure": []}},
            }
        )
    )
    predictions = tmp_path / "predictions.jsonl"
    predictions.write_text(
        json.dumps({"instance_id": "i1", "model_patch": "diff --git a/x b/x\n+1\n"}) + "\n"
    )
    summary = results.collect(reports, predictions, tmp_path / "results.jsonl")
    assert summary["instances"] == 1
    row = json.loads((tmp_path / "results.jsonl").read_text().splitlines()[0])
    assert row["instance_id"] == "i1"
    assert row["resolved"] is True
    assert row["p2p_ok"] is True
    assert row["empty_patch"] is False

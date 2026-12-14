"""Convert SWE-bench/SWT harness report dirs into a single results.jsonl."""

from __future__ import annotations

import argparse
import json
from pathlib import Path


def load_predictions(path: Path) -> dict[str, dict]:
    records = {}
    if not path.exists():
        return records
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.strip():
            record = json.loads(line)
            records[record["instance_id"]] = record
    return records


def row_from_report(report: dict, prediction: dict | None) -> dict:
    tests = report.get("tests_status") or {}
    p2p = tests.get("PASS_TO_PASS") or {}
    p2f = tests.get("PASS_TO_FAIL") or {}
    p2p_failures = list(p2p.get("failure") or [])
    for test in p2f.get("success") or []:
        if test not in p2p_failures:
            p2p_failures.append(test)
    patch = (prediction or {}).get("model_patch") or ""
    error = report.get("error") or ("infra_failure" if report.get("infra_failure") else None)
    empty = not patch.strip() if prediction is not None else not report.get("patch_exists", True)
    timed_out = bool(report.get("timed_out")) or "timeout" in str(error or "").lower()
    return {
        "instance_id": report.get("instance_id"),
        "resolved": bool(report.get("resolved")),
        "p2p_ok": not p2p_failures,
        "p2p_failures": p2p_failures,
        "empty_patch": empty,
        "timed_out": timed_out,
        "error": error,
        "patch_applied": report.get("patch_successfully_applied"),
        "tests_ran": True,
    }


def unwrap_reports(payload: dict, fallback_id: str) -> list[tuple[str, dict]]:
    """Accept both a bare report and the `{instance_id: report}` wrapper."""
    if "resolved" in payload:
        return [(fallback_id, payload)]
    wrapped = [
        (key, value)
        for key, value in payload.items()
        if isinstance(value, dict) and "resolved" in value
    ]
    if wrapped:
        return wrapped
    return [(fallback_id, payload)]


def row_from_log(instance_id: str, prediction: dict | None, instance_dir: Path) -> dict:
    log = instance_dir / "run_instance.log"
    text = log.read_text(encoding="utf-8", errors="replace")[-40_000:] if log.exists() else ""
    patch = (prediction or {}).get("model_patch") or ""
    error = None
    if "Patch Apply Failed" in text or "malformed patch" in text.lower():
        error = "patch_apply_failed"
    return {
        "instance_id": instance_id,
        "resolved": False,
        "p2p_ok": True,
        "p2p_failures": [],
        "empty_patch": not patch.strip(),
        "timed_out": "timeout" in text.lower(),
        "error": error,
        "patch_applied": False if error else None,
        "tests_ran": False,
    }


def collect(reports_dir: Path, predictions_path: Path, out_path: Path) -> dict:
    predictions = load_predictions(predictions_path)
    rows = []
    for instance_dir in sorted(path for path in reports_dir.iterdir() if path.is_dir()):
        report_path = instance_dir / "report.json"
        if not report_path.exists():
            instance_id = instance_dir.name
            rows.append(row_from_log(instance_id, predictions.get(instance_id), instance_dir))
            continue
        payload = json.loads(report_path.read_text(encoding="utf-8"))
        for instance_id, report in unwrap_reports(payload, instance_dir.name):
            report.setdefault("instance_id", instance_id)
            row = row_from_report(report, predictions.get(instance_id))
            row["tests_ran"] = True
            rows.append(row)
    if not rows:
        raise SystemExit(f"{reports_dir}: no instance directories found")
    out_path.write_text("\n".join(json.dumps(row) for row in rows) + "\n", encoding="utf-8")
    return {"instances": len(rows), "out": str(out_path)}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reports-dir", type=Path, required=True)
    parser.add_argument("--predictions", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)
    print(json.dumps(collect(args.reports_dir, args.predictions, args.out), indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

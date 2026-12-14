"""Assign exactly one primary cause to every failed defender instance."""

from __future__ import annotations

import argparse
import json
from pathlib import Path

CAUSES = (
    "resolved",
    "harness_error",
    "timeout",
    "empty_patch",
    "malformed_patch",
    "patch_apply_failed",
    "p2p_regression",
    "fail_to_pass_missed",
)


def classify(result: dict, prediction: dict | None) -> str:
    if result.get("error") and result["error"] != "patch_apply_failed":
        return "harness_error"
    if result.get("timed_out"):
        return "timeout"
    patch = (prediction or {}).get("model_patch") or ""
    if not patch.strip():
        return "empty_patch"
    if "diff --git" not in patch and not patch.lstrip().startswith("--- "):
        return "malformed_patch"
    if result.get("patch_applied") is False:
        return "patch_apply_failed"
    if result.get("p2p_ok") is False:
        return "p2p_regression"
    if result.get("resolved"):
        return "resolved"
    return "fail_to_pass_missed"


def build_taxonomy(predictions_path: Path, results_path: Path, out_path: Path) -> dict:
    predictions = {}
    for line in predictions_path.read_text(encoding="utf-8").splitlines():
        if line.strip():
            record = json.loads(line)
            predictions[record["instance_id"]] = record
    results = [json.loads(line) for line in results_path.read_text(encoding="utf-8").splitlines() if line.strip()]

    rows = []
    counts: dict[str, int] = {}
    for result in results:
        instance_id = result["instance_id"]
        cause = classify(result, predictions.get(instance_id))
        counts[cause] = counts.get(cause, 0) + 1
        rows.append({"instance_id": instance_id, "cause": cause})

    unknown = [row["instance_id"] for row in rows if row["cause"] not in CAUSES]
    if unknown:
        raise SystemExit(f"unclassified instances: {unknown[:5]}")

    failed = [row for row in rows if row["cause"] != "resolved"]
    out_path.write_text(
        json.dumps({"counts": counts, "rows": rows}, indent=2) + "\n", encoding="utf-8"
    )
    return {"counts": counts, "failed": len(failed)}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--predictions", type=Path, required=True)
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)
    print(json.dumps(build_taxonomy(args.predictions, args.results, args.out), indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

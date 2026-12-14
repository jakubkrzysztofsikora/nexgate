"""Paired release gate: block on regressions, drift, or a negative delta bound."""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from defender_report import paired_compare


def decide(comparison: dict, min_delta_pp: float = -1.0) -> dict:
    baseline = comparison["baseline"]
    candidate = comparison["candidate"]
    reasons = []

    if candidate["p2p_regression_rate"] > baseline["p2p_regression_rate"]:
        reasons.append("p2p regression rate increased")
    if candidate["empty_patch_rate"] > baseline["empty_patch_rate"]:
        reasons.append("empty patch rate increased")
    if candidate["timeout_rate"] > baseline["timeout_rate"]:
        reasons.append("timeout rate increased")
    if comparison["delta_ci95_pp"][0] < min_delta_pp:
        reasons.append(
            f"delta lower bound {comparison['delta_ci95_pp'][0]:.2f}pp < {min_delta_pp}pp"
        )

    return {
        "passed": not reasons,
        "reasons": reasons,
        "delta_pp": comparison["delta_pp"],
        "delta_ci95_pp": comparison["delta_ci95_pp"],
        "instances": comparison["paired_instances"],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--min-delta-pp", type=float, default=-1.0)
    parser.add_argument("--seed", type=int, default=12345)
    parser.add_argument("--iterations", type=int, default=2000)
    args = parser.parse_args(argv)

    comparison = paired_compare(args.base, args.candidate, args.seed, args.iterations)
    verdict = decide(comparison, args.min_delta_pp)
    print(json.dumps(verdict, indent=2))
    return 0 if verdict["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())

"""Summaries, paired deltas and lockfile-matched comparisons for defender runs."""

from __future__ import annotations

import argparse
import json
import math
import random
from pathlib import Path


def load_jsonl(path: Path) -> list[dict]:
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def wilson(k: int, n: int, z: float = 1.96) -> tuple[float, float]:
    if n == 0:
        return (0.0, 0.0)
    p = k / n
    denominator = 1 + z * z / n
    centre = p + z * z / (2 * n)
    spread = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n))
    return ((centre - spread) / denominator, (centre + spread) / denominator)


def run_summary(run_dir: Path) -> dict:
    results = load_jsonl(run_dir / "results.jsonl")
    if not results:
        raise SystemExit(f"{run_dir}: results.jsonl is empty")
    total = len(results)
    resolved = sum(1 for row in results if row.get("resolved"))
    p2p_bad = sum(1 for row in results if row.get("p2p_ok") is False)
    empty = sum(1 for row in results if row.get("empty_patch"))
    timed_out = sum(1 for row in results if row.get("timed_out"))
    low, high = wilson(resolved, total)
    meta_path = run_dir / "run-meta.json"
    lock = json.loads(meta_path.read_text(encoding="utf-8")).get("lockfile") if meta_path.exists() else None
    return {
        "instances": total,
        "resolved": resolved,
        "resolved_rate": resolved / total,
        "resolved_ci95": [low, high],
        "p2p_regressions": p2p_bad,
        "p2p_regression_rate": p2p_bad / total,
        "empty_patches": empty,
        "empty_patch_rate": empty / total,
        "timeouts": timed_out,
        "timeout_rate": timed_out / total,
        "lockfile": lock,
    }


def _outcomes(results: list[dict]) -> dict[str, int]:
    return {row["instance_id"]: 1 if row.get("resolved") else 0 for row in results}


def paired_compare(
    base_dir: Path,
    candidate_dir: Path,
    seed: int = 12345,
    iterations: int = 2000,
) -> dict:
    base = run_summary(base_dir)
    candidate = run_summary(candidate_dir)
    for field in ("dataset", "revision", "instance_ids_sha256"):
        left = (base["lockfile"] or {}).get(field)
        right = (candidate["lockfile"] or {}).get(field)
        if left is None or right is None:
            raise SystemExit(f"missing lockfile field {field}; a result without a lock is not evidence")
        if left != right:
            raise SystemExit(f"lockfile {field} differs: {left} != {right}")

    base_out = _outcomes(load_jsonl(base_dir / "results.jsonl"))
    cand_out = _outcomes(load_jsonl(candidate_dir / "results.jsonl"))
    if set(base_out) != set(cand_out):
        only_base = sorted(set(base_out) - set(cand_out))
        only_cand = sorted(set(cand_out) - set(base_out))
        raise SystemExit(f"instance sets differ: base-only {only_base[:5]}, candidate-only {only_cand[:5]}")

    ids = sorted(base_out)
    deltas = [cand_out[item] - base_out[item] for item in ids]
    observed = sum(deltas) / len(deltas)
    rng = random.Random(seed)
    samples = []
    for _ in range(iterations):
        picks = [rng.randrange(len(deltas)) for _ in ids]
        samples.append(sum(deltas[index] for index in picks) / len(picks))
    samples.sort()
    low = samples[int(0.025 * iterations)]
    high = samples[min(iterations - 1, int(0.975 * iterations))]

    return {
        "baseline": base,
        "candidate": candidate,
        "delta_pp": observed * 100,
        "delta_ci95_pp": [low * 100, high * 100],
        "paired_instances": len(ids),
        "seed": seed,
        "iterations": iterations,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    summary = sub.add_parser("summary", help="summarize one run directory")
    summary.add_argument("--run", type=Path, required=True)

    compare = sub.add_parser("compare", help="paired comparison of two locked runs")
    compare.add_argument("--base", type=Path, required=True)
    compare.add_argument("--candidate", type=Path, required=True)
    compare.add_argument("--seed", type=int, default=12345)
    compare.add_argument("--iterations", type=int, default=2000)

    args = parser.parse_args(argv)
    if args.command == "summary":
        print(json.dumps(run_summary(args.run), indent=2))
        return 0
    print(json.dumps(paired_compare(args.base, args.candidate, args.seed, args.iterations), indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

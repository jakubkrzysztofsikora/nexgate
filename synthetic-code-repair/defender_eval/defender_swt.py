"""SWT-Bench driver: test-patch generation against a revision-materialized split."""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path

from defender_client import BudgetLedger, DefenderClient
from defender_swebench import (
    generate,
    load_instances,
    load_json,
    lock_entry,
)

TEST_SYSTEM = (
    "You are a software engineer writing a regression test for a bug report. "
    "Return only a unified diff (git diff) that adds or modifies test files so the "
    "test fails on the current code and passes after the fix. "
    "Do not modify production code. If you cannot produce a test patch, return an empty response."
)


def build_test_messages(instance: dict, context: str | None = None) -> list[dict]:
    lines = [
        f"Repository: {instance['repo']}",
        f"Base commit: {instance['base_commit']}",
        "",
        "Issue:",
        instance["problem_statement"].strip(),
    ]
    hints = (instance.get("hints_text") or "").strip()
    if hints:
        lines += ["", "Hints:", hints]
    if context:
        lines += ["", "Relevant code context:", context.strip()]
    return [
        {"role": "system", "content": TEST_SYSTEM},
        {"role": "user", "content": "\n".join(lines)},
    ]


def plan(
    *,
    lock: dict,
    dataset: str,
    out_dir: Path,
    instances_path: Path,
    materialization_path: Path,
    limit: int | None,
    run_id: str,
    max_workers: int,
) -> dict:
    out_dir.mkdir(parents=True, exist_ok=True)
    entry = lock_entry(lock, dataset)
    instances = load_instances(instances_path, materialization_path, entry)
    if limit:
        instances = instances[:limit]
    # This harness json.loads a local dataset, so it needs a JSON array, not JSONL.
    local_dataset = out_dir / "instances.json"
    local_dataset.write_text(
        json.dumps(instances, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    predictions = out_dir / "predictions.jsonl"
    command = (
        "python -m src.main"
        f" --dataset_name {local_dataset}"
        f" --split {entry['split']}"
        f" --is_swt true"
        f" --predictions_path {predictions}"
        f" --max_workers {max_workers}"
        f" --run_id {run_id}"
    )
    (out_dir / "harness-command.txt").write_text(command + "\n", encoding="utf-8")
    return {"instances": len(instances), "command": command}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    def add_common(parser: argparse.ArgumentParser) -> None:
        parser.add_argument("--lock", type=Path, required=True)
        parser.add_argument("--dataset", required=True)
        parser.add_argument("--out", type=Path, required=True)
        parser.add_argument("--instances-file", type=Path, required=True)
        parser.add_argument("--materialization", type=Path)
        parser.add_argument("--limit", type=int)

    plan_parser = sub.add_parser("plan", help="write the harness command")
    add_common(plan_parser)
    plan_parser.add_argument("--run-id", required=True)
    plan_parser.add_argument("--max-workers", type=int, default=4)

    gen = sub.add_parser("generate", help="call the model and write predictions.jsonl")
    add_common(gen)
    gen.add_argument("--base-url", required=True)
    gen.add_argument("--model", required=True)
    gen.add_argument("--api-key-env", default="OPENAI_KEY")
    gen.add_argument("--context-file", type=Path)
    gen.add_argument("--max-tokens", type=int)
    gen.add_argument("--timeout", type=int, default=900)
    gen.add_argument("--ledger", type=Path)
    gen.add_argument("--budget-seconds", type=float, default=7200.0)
    gen.add_argument("--reserve-seconds", type=float, default=120.0)

    args = parser.parse_args(argv)
    lock = load_json(args.lock)
    materialization = args.materialization or (args.instances_file.parent / "materialization.json")

    if args.command == "plan":
        print(
            json.dumps(
                plan(
                    lock=lock,
                    dataset=args.dataset,
                    out_dir=args.out,
                    instances_path=args.instances_file,
                    materialization_path=materialization,
                    limit=args.limit,
                    run_id=args.run_id,
                    max_workers=args.max_workers,
                ),
                indent=2,
            )
        )
        return 0

    api_key = os.environ.get(args.api_key_env)
    if not api_key:
        print(f"{args.api_key_env} is not set", file=sys.stderr)
        return 2
    client = DefenderClient(
        base_url=args.base_url,
        api_key=api_key,
        model=args.model,
        ledger=BudgetLedger(
            args.ledger or (args.out / "ledger.json"), budget_seconds=args.budget_seconds
        ),
        min_remaining=args.reserve_seconds,
        timeout=args.timeout,
        max_tokens=args.max_tokens,
    )
    summary = generate(
        lock=lock,
        dataset=args.dataset,
        out_dir=args.out,
        instances_path=args.instances_file,
        materialization_path=materialization,
        base_url=args.base_url,
        api_key=api_key,
        model=args.model,
        limit=args.limit,
        client=client,
        messages_builder=build_test_messages,
        context=load_json(args.context_file) if args.context_file else None,
        max_tokens=args.max_tokens,
        timeout=args.timeout,
    )
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

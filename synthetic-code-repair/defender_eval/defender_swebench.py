"""SWE-bench driver for defender: operate on a revision-materialized split.

The driver never reads the mutable HF viewer. It requires `instances.jsonl` plus
`materialization.json` produced by `defender_materialize.py`, and emits a harness
command that points at that local file.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
from pathlib import Path

import defender_pins
from defender_client import (
    BudgetExceeded,
    BudgetLedger,
    DefenderClient,
    chat_completion,
    cold_start_retry,
)

DEFAULT_SYSTEM = (
    "You are a software engineer fixing a bug in a Python repository. "
    "Return only a unified diff (git diff) that resolves the issue. "
    "Do not modify tests. If you cannot produce a patch, return an empty response."
)

FENCE = re.compile(r"```(?:diff|patch)?\s*\n(.*?)```", re.DOTALL)
UNIFIED = re.compile(r"^--- .*\n\+\+\+ .*$", re.MULTILINE)


def load_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def lock_entry(lock: dict, dataset: str) -> dict:
    for entry in lock["datasets"]:
        if entry["name"] == dataset:
            return entry
    raise SystemExit(f"{dataset}: not in lockfile")


def load_instances(instances_path: Path, materialization_path: Path, entry: dict) -> list[dict]:
    meta = load_json(materialization_path)
    if meta.get("dataset") != entry["name"]:
        raise SystemExit(f"{instances_path}: dataset {meta.get('dataset')} != {entry['name']}")
    if meta.get("revision") != entry["revision"]:
        raise SystemExit(f"{instances_path}: revision {meta.get('revision')} != {entry['revision']}")
    payload = instances_path.read_bytes()
    if defender_pins.sha256_bytes(payload) != meta.get("instances_sha256"):
        raise SystemExit(f"{instances_path}: file hash does not match materialization.json")
    rows = [json.loads(line) for line in payload.decode("utf-8").splitlines() if line.strip()]
    if len(rows) != entry["rows"]:
        raise SystemExit(f"{instances_path}: {len(rows)} rows, lock pins {entry['rows']}")
    ids_hash = defender_pins.sha256_ids(row["instance_id"] for row in rows)
    if ids_hash != entry["instance_ids_sha256"]:
        raise SystemExit(f"{instances_path}: instance IDs do not match the lock")
    return sorted(rows, key=lambda row: row["instance_id"])


def build_messages(instance: dict, context: str | None = None) -> list[dict]:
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
        {"role": "system", "content": DEFAULT_SYSTEM},
        {"role": "user", "content": "\n".join(lines)},
    ]


def extract_patch(text: str) -> str:
    match = FENCE.search(text)
    body = match.group(1) if match else text
    start = body.find("diff --git")
    if start == -1:
        unified = UNIFIED.search(body)
        if not unified:
            return ""
        start = unified.start()
    patch = body[start:].strip("\n")
    return patch + "\n" if patch else ""


def _load_predictions(path: Path) -> set[str]:
    if not path.exists():
        return set()
    done = set()
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        try:
            done.add(json.loads(line)["instance_id"])
        except (json.JSONDecodeError, KeyError):
            raise SystemExit(f"{path}: malformed existing predictions line")
    return done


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
    selected = [
        {
            key: instance.get(key)
            for key in (
                "instance_id",
                "repo",
                "base_commit",
                "problem_statement",
                "hints_text",
                "created_at",
                "version",
            )
        }
        for instance in instances
    ]
    (out_dir / "instances.json").write_text(
        json.dumps(selected, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    predictions = out_dir / "predictions.jsonl"
    command = (
        "python -m swebench.harness.run_evaluation"
        f" --dataset_name {instances_path}"
        f" --split {entry['split']}"
        f" --predictions_path {predictions}"
        f" --max_workers {max_workers}"
        f" --run_id {run_id}"
    )
    (out_dir / "harness-command.txt").write_text(command + "\n", encoding="utf-8")
    return {"instances": len(selected), "command": command}


def generate(
    *,
    lock: dict,
    dataset: str,
    out_dir: Path,
    instances_path: Path,
    materialization_path: Path,
    base_url: str,
    api_key: str,
    model: str,
    limit: int | None = None,
    chat=chat_completion,
    client: DefenderClient | None = None,
    messages_builder=build_messages,
    context: dict[str, str] | None = None,
    max_tokens: int | None = None,
    timeout: int = 900,
    resume: bool = True,
    cold_start_timeout: float = 0.0,
    extra: dict | None = None,
) -> dict:
    tracker = None
    call_timeout = timeout
    if cold_start_timeout > 0 and client is None:
        chat = cold_start_retry(chat, cold_start_timeout=cold_start_timeout)
        tracker = chat.state
        # Cold start is its own bucket; the wrapped call still clamps attempts.
        call_timeout = timeout + cold_start_timeout
    out_dir.mkdir(parents=True, exist_ok=True)
    entry = lock_entry(lock, dataset)
    instances = load_instances(instances_path, materialization_path, entry)
    if limit:
        instances = instances[:limit]

    predictions_path = out_dir / "predictions.jsonl"
    done = _load_predictions(predictions_path) if resume else set()
    meta_path = out_dir / "run-meta.json"
    if meta_path.exists() and resume:
        meta = load_json(meta_path)
    else:
        meta = {
            "created": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "dataset": dataset,
            "model": model,
            "limit": limit,
            "lockfile": entry,
            "materialization": str(materialization_path),
            "instances": [],
        }
    seen = {record["instance_id"] for record in meta["instances"]}
    calls = 0
    stopped = None

    with predictions_path.open("a", encoding="utf-8") as sink:
        for instance in instances:
            instance_id = instance["instance_id"]
            if instance_id in done:
                continue
            messages = messages_builder(instance, (context or {}).get(instance_id))
            if client is not None:
                try:
                    content, usage, elapsed = client.complete(messages)
                except BudgetExceeded:
                    stopped = "budget"
                    break
                elapsed = round(elapsed, 3)
            else:
                started = time.monotonic()
                content, usage = chat(
                    base_url=base_url,
                    api_key=api_key,
                    model=model,
                    messages=messages,
                    timeout=call_timeout,
                    max_tokens=max_tokens,
                    extra=extra,
                )
                elapsed = round(time.monotonic() - started, 3)
            calls += 1
            patch = extract_patch(content)
            sink.write(
                json.dumps(
                    {
                        "instance_id": instance_id,
                        "model_name_or_path": model,
                        "model_patch": patch,
                    }
                )
                + "\n"
            )
            sink.flush()
            if instance_id not in seen:
                meta["instances"].append(
                    {
                        "instance_id": instance_id,
                        "latency_s": elapsed,
                        "usage": usage,
                        "patch_bytes": len(patch),
                    }
                )
            meta_path.write_text(
                json.dumps(meta, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
            )

    tracker = tracker or getattr(client, "cold_start_state", None)
    meta["sampling"] = {
        "temperature": 0,
        "max_tokens": max_tokens,
        "extra": extra or {},
    }
    if tracker is not None:
        meta["cold_start_seconds"] = round(tracker["cold_start_s"], 1)
    meta_path.write_text(
        json.dumps(meta, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    summary = {
        "generated": calls,
        "skipped_existing": len([i for i in instances if i["instance_id"] in done]),
        "predictions": str(predictions_path),
        "stopped": stopped,
    }
    if client is not None:
        summary["budget_remaining"] = round(client.ledger.remaining(), 1)
    return summary


def _read_context(path: Path | None) -> dict[str, str] | None:
    return load_json(path) if path else None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    def add_common(parser: argparse.ArgumentParser) -> None:
        parser.add_argument("--lock", type=Path, required=True)
        parser.add_argument("--dataset", required=True)
        parser.add_argument("--out", type=Path, required=True)
        parser.add_argument("--instances-file", type=Path, required=True)
        parser.add_argument(
            "--materialization",
            type=Path,
            help="default: materialization.json next to --instances-file",
        )
        parser.add_argument("--limit", type=int)

    plan_parser = sub.add_parser("plan", help="write instances and the harness command")
    add_common(plan_parser)
    plan_parser.add_argument("--run-id", default="defender-p0")
    plan_parser.add_argument("--max-workers", type=int, default=8)

    gen = sub.add_parser("generate", help="call the model and write predictions.jsonl")
    add_common(gen)
    gen.add_argument("--base-url", required=True)
    gen.add_argument("--model", required=True)
    gen.add_argument("--api-key-env", default="OPENAI_KEY")
    gen.add_argument("--context-file", type=Path)
    gen.add_argument("--max-tokens", type=int)
    gen.add_argument(
        "--extra-json",
        default=None,
        help="JSON object merged into each chat request (e.g. chat_template_kwargs)",
    )
    gen.add_argument("--timeout", type=int, default=900)
    gen.add_argument(
        "--cold-start-timeout",
        type=float,
        default=0.0,
        help="wait out 503 engine-starting status for at most this many seconds",
    )
    gen.add_argument("--ledger", type=Path, help="default: <out>/ledger.json")
    gen.add_argument("--budget-seconds", type=float, default=7200.0)
    gen.add_argument(
        "--reserve-seconds",
        type=float,
        default=120.0,
        help="minimum remaining budget required to start a request",
    )

    args = parser.parse_args(argv)
    lock = load_json(args.lock)
    materialization = args.materialization or (args.instances_file.parent / "materialization.json")

    if args.command == "plan":
        summary = plan(
            lock=lock,
            dataset=args.dataset,
            out_dir=args.out,
            instances_path=args.instances_file,
            materialization_path=materialization,
            limit=args.limit,
            run_id=args.run_id,
            max_workers=args.max_workers,
        )
        print(json.dumps(summary, indent=2))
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
            args.ledger or (args.out / "ledger.json"),
            budget_seconds=args.budget_seconds,
        ),
        min_remaining=args.reserve_seconds,
        timeout=args.timeout,
        max_tokens=args.max_tokens,
        cold_start_timeout=args.cold_start_timeout,
        extra=json.loads(args.extra_json) if args.extra_json else None,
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
        context=_read_context(args.context_file),
        max_tokens=args.max_tokens,
        timeout=args.timeout,
        cold_start_timeout=args.cold_start_timeout,
        extra=json.loads(args.extra_json) if args.extra_json else None,
    )
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

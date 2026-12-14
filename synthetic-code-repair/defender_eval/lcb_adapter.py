"""Generate LiveCodeBench custom outputs with defender.

Run inside a LiveCodeBench checkout at the pinned commit, with this directory on
PYTHONPATH:

    DEFENDER_BASE_URL=... OPENAI_KEY=... DEFENDER_MODEL=... \
    python lcb_adapter.py --scenario codegeneration --release_version release_v6 \
      --custom_output_file custom_outputs.json

The LCB parser consumes its own flags; defender settings come from environment
variables. This script writes outputs only; grading is a separate command from
`defender_lcb.grade_command`.
"""

from __future__ import annotations

import json
import os
import sys
import time
from pathlib import Path


def main() -> int:
    from lcb_runner.lm_styles import LMStyle  # noqa: I001
    from lcb_runner.runner.parser import get_args
    from lcb_runner.runner.scenario_router import build_prompt_benchmark
    from lcb_runner.utils.extraction_utils import extract_code

    from defender_client import BudgetExceeded, BudgetLedger, DefenderClient
    from defender_lcb import write_custom_outputs

    args = get_args()
    scenario = getattr(args.scenario, "value", str(args.scenario))
    if scenario != "codegeneration":
        raise SystemExit("lcb_adapter supports only the codegeneration scenario")
    benchmark, format_prompt = build_prompt_benchmark(args)
    if args.debug:
        # Mirrors lcb_runner.runner.main: debug keeps the first 15 sorted problems.
        benchmark = benchmark[:15]

    base_url = os.environ.get("DEFENDER_BASE_URL")
    model = os.environ.get("DEFENDER_MODEL")
    api_key = os.environ.get("OPENAI_KEY")
    if not (base_url and model and api_key):
        print("DEFENDER_BASE_URL, DEFENDER_MODEL and OPENAI_KEY are required", file=sys.stderr)
        return 2

    budget_seconds = float(os.environ.get("DEFENDER_BUDGET_SECONDS", "7200"))
    min_remaining = float(os.environ.get("DEFENDER_MIN_REMAINING", "120"))
    if min_remaining >= budget_seconds:
        raise SystemExit(
            f"DEFENDER_MIN_REMAINING ({min_remaining}) must be < "
            f"DEFENDER_BUDGET_SECONDS ({budget_seconds})"
        )
    ledger = BudgetLedger(
        Path(os.environ.get("DEFENDER_LEDGER", "defender-ledger.json")),
        budget_seconds=budget_seconds,
    )
    raw_extra = os.environ.get("DEFENDER_EXTRA_JSON")
    extra = json.loads(raw_extra) if raw_extra else {}
    max_tokens_env = os.environ.get("DEFENDER_MAX_TOKENS")
    client = DefenderClient(
        base_url=base_url,
        api_key=api_key,
        model=model,
        ledger=ledger,
        min_remaining=min_remaining,
        timeout=int(os.environ.get("DEFENDER_TIMEOUT", "900")),
        max_tokens=int(max_tokens_env) if max_tokens_env else None,
        cold_start_timeout=float(os.environ.get("DEFENDER_COLD_START_TIMEOUT", "0")),
        extra=extra,
    )

    outputs = []
    instances = []
    for instance in benchmark:
        prompt = format_prompt(instance, LMStyle.OpenAIChat)
        if not isinstance(prompt, list):
            raise SystemExit("expected chat-formatted prompts; use a chat scenario")
        cold_before = float((client.cold_start_state or {}).get("cold_start_s", 0.0))
        try:
            content, usage, elapsed = client.complete(prompt)
        except BudgetExceeded as error:
            print(f"budget stop: {error}; no outputs written", file=sys.stderr)
            return 3
        cold_after = float((client.cold_start_state or {}).get("cold_start_s", 0.0))
        code = extract_code(content, LMStyle.OpenAIChat)
        if not code.strip():
            print(
                f"warning: extraction produced empty code for {instance.question_id}",
                file=sys.stderr,
            )
        outputs.append({"question_id": instance.question_id, "code_list": [code]})
        instances.append(
            {
                "question_id": instance.question_id,
                "latency_s": round(elapsed, 3),
                "cold_start_s": round(cold_after - cold_before, 3),
                "usage": usage,
                "answer_bytes": len(content.encode("utf-8")),
                "code_bytes": len(code.encode("utf-8")),
            }
        )

    target = Path(args.custom_output_file or "custom_outputs.json")
    write_custom_outputs(outputs, target)
    meta = {
        "created": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "model": model,
        "base_url": base_url,
        "scenario": scenario,
        "release_version": args.release_version,
        "start_date": args.start_date,
        "end_date": args.end_date,
        "debug": bool(args.debug),
        "problems": len(outputs),
        "sampling": {
            "temperature": 0,
            "max_tokens": client.max_tokens,
            "extra": extra,
        },
        "instances": instances,
    }
    meta_path = Path(
        os.environ.get("DEFENDER_RUN_META") or target.with_name("run-meta.json")
    )
    if meta_path.is_dir():
        meta_path = meta_path / "run-meta.json"
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {target} ({len(outputs)} problems)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

"""LiveCodeBench helpers: external outputs and scoring commands.

LiveCodeBench's runner requires a registered `LanguageModelStore` entry. The
supported route for defender is external outputs graded by
`lcb_runner.runner.custom_evaluator`; `lcb_adapter.py` generates those outputs
inside the LCB checkout.
"""

from __future__ import annotations

import json
from pathlib import Path


def make_custom_outputs(records) -> list[dict]:
    outputs = []
    seen = set()
    for record in records:
        question_id = str(record["question_id"])
        if question_id in seen:
            raise SystemExit(f"duplicate question_id {question_id}")
        seen.add(question_id)
        code_list = record.get("code_list") or []
        if not isinstance(code_list, list) or not all(isinstance(item, str) for item in code_list):
            raise SystemExit(f"{question_id}: code_list must be a list of strings")
        outputs.append({"question_id": question_id, "code_list": code_list})
    return sorted(outputs, key=lambda item: item["question_id"])


def write_custom_outputs(records, path: Path) -> list[dict]:
    outputs = make_custom_outputs(records)
    path.write_text(json.dumps(outputs, indent=2) + "\n", encoding="utf-8")
    return outputs


def compute_scores_command(eval_all_file: Path, start: str | None = None, end: str | None = None) -> str:
    command = (
        "python -m lcb_runner.evaluation.compute_scores"
        f" --eval_all_file {eval_all_file}"
    )
    if start:
        command += f" --start_date {start}"
    if end:
        command += f" --end_date {end}"
    return command


def grade_command(custom_outputs: Path, release_version: str = "release_v6") -> str:
    return (
        "python -m lcb_runner.runner.custom_evaluator"
        f" --custom_output_file {custom_outputs}"
        " --scenario codegeneration"
        f" --release_version {release_version}"
    )

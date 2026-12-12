"""Read-only shadow rollout: classify a corpus and record proposals without side effects."""

from __future__ import annotations

import json
import os
import uuid
from collections import Counter
from collections.abc import Iterable
from pathlib import Path
from typing import TextIO

from .errors import AuthError, HarnessError
from .filter import FilterApp, FilterThresholds


def run_shadow(
    posts: Iterable[dict],
    app: FilterApp,
    *,
    limit: int | None = None,
    sink: TextIO | None = None,
) -> dict:
    """Classify posts through the filter and its ledger. Never performs moderation."""
    rows: list[dict] = []
    counts: Counter[str] = Counter()
    for index, post in enumerate(posts):
        if limit is not None and index >= limit:
            break
        if not isinstance(post, dict):
            rows.append({"id": None, "status": "error", "error": "post is not an object"})
            counts["error"] += 1
            continue
        post_id = post.get("id", index)
        text = post.get("text")
        try:
            result = app.classify(text)
        except AuthError as error:
            raise HarnessError(f"shadow rollout refused by the ledger: {error}") from error
        except HarnessError as error:
            row = {"id": post_id, "status": "error", "error": str(error)}
            rows.append(row)
            counts["error"] += 1
            if sink is not None:
                sink.write(json.dumps(row, ensure_ascii=False, sort_keys=True) + "\n")
            continue
        row = {
            "id": post_id,
            "status": "ok",
            "decision": result["decision"],
            "proposed": result["proposed"],
            "probability": result["probability"],
            "degraded": result["degraded"],
            "session_id": result["session_id"],
            "seq": result["seq"],
            "event_hash": result["event_hash"],
        }
        rows.append(row)
        counts[result["decision"]] += 1
        if sink is not None:
            sink.write(json.dumps(row, ensure_ascii=False, sort_keys=True) + "\n")
    return {
        "n": len(rows),
        "counts": dict(sorted(counts.items())),
        "decisions": rows,
        "shadow": True,
        "external_effects": 0,
    }


def read_posts(path: Path) -> list[dict]:
    posts: list[dict] = []
    with path.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            posts.append(json.loads(line))
    return posts


def _ensure_distinct(input_path: Path, output_path: Path) -> None:
    """Refuse a corpus/output collision before any truncation.

    samefile catches hardlinks and symlinks; resolve catches a not-yet-created
    output that names the same path. Both checks run before the output is touched.
    """
    if input_path.resolve() == output_path.resolve():
        raise HarnessError("shadow output must not overwrite the input corpus")
    if os.path.lexists(output_path) and os.path.samefile(input_path, output_path):
        raise HarnessError("shadow output must not alias the input corpus")


def shadow_file(
    input_path: Path,
    output_path: Path,
    app: FilterApp,
    *,
    limit: int | None = None,
) -> dict:
    input_path = Path(input_path)
    output_path = Path(output_path)
    if not input_path.is_file():
        raise HarnessError(f"shadow input is not a file: {input_path}")
    _ensure_distinct(input_path, output_path)
    posts = read_posts(input_path)
    output_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    temporary = output_path.with_name(f".{output_path.name}.{uuid.uuid4().hex}.tmp")
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as sink:
            result = run_shadow(posts, app, limit=limit, sink=sink)
        os.replace(temporary, output_path)
        return result
    except BaseException:
        try:
            temporary.unlink()
        except OSError:
            pass
        raise


def shadow_app(
    config,
    *,
    thresholds: FilterThresholds | None = None,
) -> FilterApp:
    return FilterApp(config, thresholds=thresholds)

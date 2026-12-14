"""Materialize a locked dataset split from its exact revision into a local JSONL.

The SWE-bench harness accepts a local .jsonl through --dataset_name, so the split
that was hashed at lock time is exactly the split the harness grades.
"""

from __future__ import annotations

import argparse
import io
import json
from pathlib import Path

import defender_pins

CANDIDATE_SUFFIXES = (".parquet", ".jsonl", ".json")


def canonical_rows_sha256(rows: list[dict]) -> str:
    ordered = sorted(rows, key=lambda row: row["instance_id"])
    payload = "\n".join(json.dumps(row, sort_keys=True, ensure_ascii=False) for row in ordered)
    return defender_pins.sha256_bytes(payload.encode("utf-8"))


def parquet_to_rows(data: bytes) -> list[dict]:
    try:
        import pyarrow.parquet as pq  # type: ignore
    except ImportError as error:
        raise SystemExit("parquet split needs pyarrow: pip install pyarrow") from error
    return pq.read_table(io.BytesIO(data)).to_pylist()


def split_paths(paths: list[str], split: str) -> list[str]:
    """Prefer files named after the split when a dataset ships several splits.

    SWE-bench Lite stores `test-*.parquet` and `dev-*.parquet` in one repo; a
    dataset with a single unnamed artifact keeps all candidates.
    """
    named = [
        path
        for path in paths
        if Path(path).name.startswith(f"{split}-") or Path(path).name.startswith(f"{split}.")
    ]
    return named or paths


def decode_rows(path: str, data: bytes) -> list[dict]:
    if path.endswith(".parquet"):
        return parquet_to_rows(data)
    text = data.decode("utf-8")
    if path.endswith(".jsonl"):
        return [json.loads(line) for line in text.splitlines() if line.strip()]
    payload = json.loads(text)
    if isinstance(payload, dict) and "data" in payload:
        return payload["data"]
    if isinstance(payload, list):
        return payload
    raise SystemExit(f"{path}: unsupported JSON shape")


def materialize(
    lock: dict,
    dataset: str,
    out_dir: Path,
    fetch=defender_pins.download_bytes,
    tree=defender_pins.hf_tree,
) -> dict:
    entry = next((item for item in lock["datasets"] if item["name"] == dataset), None)
    if entry is None:
        raise SystemExit(f"{dataset}: not in lockfile")
    if not entry.get("instance_ids_sha256"):
        raise SystemExit(f"{dataset}: lock has no instance-ID hash")

    paths = split_paths(
        [
            path
            for path in tree(entry["resolved_id"], entry["revision"])
            if path.endswith(CANDIDATE_SUFFIXES)
        ],
        entry["split"],
    )
    if not paths:
        raise SystemExit(f"{dataset}: no parquet/json artifact at {entry['revision']}")

    rows: list[dict] = []
    files = []
    for path in paths:
        url = defender_pins.HF_RESOLVE.format(
            dataset=entry["resolved_id"], revision=entry["revision"], path=path
        )
        data = fetch(url)
        files.append({"path": path, "url": url, "sha256": defender_pins.sha256_bytes(data)})
        rows.extend(decode_rows(path, data))

    rows.sort(key=lambda row: row["instance_id"])
    if len(rows) != entry["rows"]:
        raise SystemExit(f"{dataset}: materialized {len(rows)} rows, lock pins {entry['rows']}")
    ids_hash = defender_pins.sha256_ids(row["instance_id"] for row in rows)
    if ids_hash != entry["instance_ids_sha256"]:
        raise SystemExit(f"{dataset}: materialized IDs do not match the lock")

    out_dir.mkdir(parents=True, exist_ok=True)
    instances = out_dir / "instances.jsonl"
    instances.write_text(
        "\n".join(json.dumps(row, ensure_ascii=False) for row in rows) + "\n", encoding="utf-8"
    )
    meta = {
        "dataset": entry["name"],
        "revision": entry["revision"],
        "config": entry["config"],
        "split": entry["split"],
        "rows": len(rows),
        "instance_ids_sha256": ids_hash,
        "rows_sha256": canonical_rows_sha256(rows),
        "instances_sha256": defender_pins.sha256_bytes(instances.read_bytes()),
        "files": files,
    }
    (out_dir / "materialization.json").write_text(
        json.dumps(meta, indent=2) + "\n", encoding="utf-8"
    )
    return meta


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lock", type=Path, required=True)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)
    lock = json.loads(args.lock.read_text(encoding="utf-8"))
    meta = materialize(lock, args.dataset, args.out)
    print(json.dumps({key: meta[key] for key in ("dataset", "revision", "rows", "rows_sha256")}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

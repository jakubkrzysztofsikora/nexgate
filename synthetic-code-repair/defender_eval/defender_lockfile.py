"""Build and verify the defender evaluation suite lockfile."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

import defender_pins

SPEC = "synthetic-code-repair/defender-eval-suite-spec.md"


def load_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path: Path, payload: dict) -> None:
    path.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


class Resolver:
    def hf_revision(self, dataset: str) -> dict:
        return defender_pins.hf_revision(dataset)

    def hf_split_rows(self, dataset: str, config: str, split: str) -> int:
        return defender_pins.hf_split_rows(dataset, config, split)

    def hf_instance_ids(self, dataset: str, config: str, split: str) -> list[str]:
        return defender_pins.hf_instance_ids(dataset, config, split)

    def github_head(self, repo: str) -> dict:
        return defender_pins.github_head(repo)


def resolve(manifest: dict, resolver: Resolver | None = None) -> dict:
    resolver = resolver or Resolver()

    harness = [resolver.github_head(entry["repo"]) for entry in manifest["harness"]]

    datasets = []
    for entry in manifest["datasets"]:
        name = entry["name"]
        config = entry.get("config", "default")
        split = entry["split"]
        revision = resolver.hf_revision(name)
        enumerable = entry.get("enumerable", True)
        if enumerable:
            rows = resolver.hf_split_rows(name, config, split)
            declared = entry.get("rows")
            if declared is not None and declared != rows:
                raise SystemExit(
                    f"{name}: manifest declares {declared} rows, pinned split has {rows}"
                )
        else:
            rows = entry.get("rows")
            if rows is None:
                raise SystemExit(f"{name}: non-enumerable dataset needs a declared row count")
        record = {
            "name": name,
            "resolved_id": revision["resolved_id"],
            "config": config,
            "split": split,
            "rows": rows,
            "revision": revision["revision"],
        }
        if entry.get("dev_rows") is not None:
            record["dev_rows"] = entry["dev_rows"]
        if enumerable:
            ids = resolver.hf_instance_ids(name, config, split)
            if len(ids) != rows:
                raise SystemExit(f"{name}: fetched {len(ids)} ids for {rows} rows")
            record["instance_ids_sha256"] = defender_pins.sha256_ids(ids)
        else:
            record["instance_ids_sha256"] = None
            if entry.get("note"):
                record["note"] = entry["note"]
        datasets.append(record)

    return {
        "status": "pinned; not an executed run",
        "spec": SPEC,
        "defender": manifest["defender"],
        "harness": harness,
        "datasets": datasets,
        "docker": manifest.get("docker", {"images": []}),
        "sampling": manifest.get("sampling", {}),
        "limits": manifest.get("limits", {}),
    }


def verify(lock: dict, resolver: Resolver | None = None, strict_harness: bool = False) -> list[str]:
    resolver = resolver or Resolver()
    drift: list[str] = []

    for entry in lock["datasets"]:
        name = entry["name"]
        config = entry.get("config", "default")
        split = entry["split"]
        revision = resolver.hf_revision(name)
        if revision["revision"] != entry["revision"]:
            drift.append(f"{name}: revision {revision['revision']} != {entry['revision']}")
        expected = entry.get("instance_ids_sha256")
        if expected:
            rows = resolver.hf_split_rows(name, config, split)
            if rows != entry["rows"]:
                drift.append(f"{name}: rows {rows} != {entry['rows']}")
        if expected:
            ids = resolver.hf_instance_ids(name, config, split)
            actual = defender_pins.sha256_ids(ids)
            if actual != expected:
                drift.append(f"{name}: instance id hash {actual} != {expected}")

    if strict_harness:
        for entry in lock["harness"]:
            repo = entry["repo"].removeprefix("https://github.com/")
            head = resolver.github_head(repo)
            if head["commit"] != entry["commit"]:
                drift.append(f"{repo}: head {head['commit']} != {entry['commit']}")

    return drift


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    build = sub.add_parser("build", help="resolve pins and write the lockfile")
    build.add_argument("--manifest", type=Path, required=True)
    build.add_argument("--out", type=Path, required=True)

    check = sub.add_parser("verify", help="compare the lockfile with live pins")
    check.add_argument("--lock", type=Path, required=True)
    check.add_argument("--strict-harness", action="store_true")

    args = parser.parse_args(argv)

    if args.command == "build":
        lock = resolve(load_json(args.manifest))
        write_json(args.out, lock)
        print(f"wrote {args.out}: {len(lock['datasets'])} datasets, {len(lock['harness'])} harnesses")
        return 0

    drift = verify(load_json(args.lock), strict_harness=args.strict_harness)
    if drift:
        for item in drift:
            print(f"DRIFT {item}", file=sys.stderr)
        return 1
    print("lockfile matches live pins")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

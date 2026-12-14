"""Resolve Hugging Face dataset revisions, split counts and instance IDs.

The datasets-server viewer API is not revision-addressed, so callers must treat
the returned instance-ID hash as the pin enforcement, not the API URL.
"""

from __future__ import annotations

import hashlib
import json
import urllib.request

HF_API = "https://huggingface.co/api/datasets/{dataset}"
HF_SPLITS = "https://datasets-server.huggingface.co/splits?dataset={dataset}"
HF_ROWS = (
    "https://datasets-server.huggingface.co/rows?dataset={dataset}"
    "&config={config}&split={split}&offset={offset}&length={length}"
)
GH_HEAD = "https://api.github.com/repos/{repo}/commits?per_page=1"
HF_TREE = "https://huggingface.co/api/datasets/{dataset}/tree/{revision}?recursive=true"
HF_RESOLVE = "https://huggingface.co/datasets/{dataset}/resolve/{revision}/{path}"
PAGE = 100


def _get_json(url: str, timeout: int = 30) -> dict:
    request = urllib.request.Request(
        url,
        headers={
            "User-Agent": "defender-eval/0.1",
            "Accept": "application/json",
        },
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.load(response)


def hf_revision(dataset: str) -> dict:
    meta = _get_json(HF_API.format(dataset=dataset))
    return {"resolved_id": meta["id"], "revision": meta["sha"]}


def hf_splits(dataset: str) -> list[tuple[str, str]]:
    data = _get_json(HF_SPLITS.format(dataset=dataset))
    return [(entry["config"], entry["split"]) for entry in data["splits"]]


def hf_split_rows(dataset: str, config: str, split: str) -> int:
    data = _get_json(
        HF_ROWS.format(
            dataset=dataset, config=config, split=split, offset=0, length=1
        )
    )
    if "num_rows_total" not in data:
        raise RuntimeError(f"no row total for {dataset}/{config}/{split}: {data}")
    return int(data["num_rows_total"])


def iter_rows(dataset: str, config: str, split: str):
    offset = 0
    while True:
        data = _get_json(
            HF_ROWS.format(
                dataset=dataset, config=config, split=split, offset=offset, length=PAGE
            )
        )
        page = data.get("rows") or []
        for entry in page:
            yield entry["row"]
        if not page:
            return
        offset += len(page)


def hf_rows(dataset: str, config: str, split: str) -> list[dict]:
    return list(iter_rows(dataset, config, split))


def hf_instance_ids(dataset: str, config: str, split: str) -> list[str]:
    return [row["instance_id"] for row in iter_rows(dataset, config, split)]


def sha256_ids(instance_ids) -> str:
    ordered = "\n".join(sorted(instance_ids))
    return hashlib.sha256(ordered.encode("utf-8")).hexdigest()


def hf_tree(dataset: str, revision: str) -> list[str]:
    data = _get_json(HF_TREE.format(dataset=dataset, revision=revision))
    return [entry["path"] for entry in data if entry.get("type") == "file"]


def download_bytes(url: str, timeout: int = 60) -> bytes:
    request = urllib.request.Request(url, headers={"User-Agent": "defender-eval/0.1"})
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return response.read()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def github_head(repo: str) -> dict:
    data = _get_json(GH_HEAD.format(repo=repo))
    commit = data[0]["commit"]
    return {"repo": f"https://github.com/{repo}", "commit": data[0]["sha"], "commit_date": commit["committer"]["date"]}

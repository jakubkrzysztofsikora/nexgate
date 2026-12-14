import defender_lockfile as lf
import defender_pins as pins
import pytest

MANIFEST = {
    "defender": {"catalog": "circitron-defender/circitron-defender"},
    "harness": [{"repo": "SWE-bench/SWE-bench"}],
    "datasets": [
        {"name": "princeton-nlp/SWE-bench_Verified", "split": "test", "rows": 2},
        {
            "name": "livecodebench/code_generation_lite",
            "split": "test",
            "rows": 7,
            "enumerable": False,
            "note": "script dataset",
        },
    ],
    "sampling": {"temperature": 0},
    "limits": {"request_timeout_s": 900},
}


class FakeResolver:
    def __init__(self, revision="r1", rows=2, ids=("b", "a"), head="h1"):
        self.revision = revision
        self.rows = rows
        self.ids = list(ids)
        self.head = head

    def hf_revision(self, dataset):
        return {"resolved_id": dataset, "revision": self.revision}

    def hf_split_rows(self, dataset, config, split):
        return self.rows if "Verified" in dataset else 7

    def hf_instance_ids(self, dataset, config, split):
        return self.ids

    def github_head(self, repo):
        return {"repo": f"https://github.com/{repo}", "commit": self.head, "commit_date": "2026-01-01"}


def test_resolve_is_deterministic_and_hashes_ids():
    first = lf.resolve(MANIFEST, FakeResolver())
    second = lf.resolve(MANIFEST, FakeResolver())
    assert first == second
    verified = first["datasets"][0]
    assert verified["instance_ids_sha256"] == pins.sha256_ids(["a", "b"])
    assert verified["rows"] == 2
    assert first["datasets"][1]["instance_ids_sha256"] is None
    assert first["harness"][0]["commit"] == "h1"


def test_resolve_rejects_row_count_mismatch():
    manifest = {**MANIFEST, "datasets": [{"name": "princeton-nlp/SWE-bench_Verified", "split": "test", "rows": 3}]}
    with pytest.raises(SystemExit):
        lf.resolve(manifest, FakeResolver(rows=2))


def test_verify_clean():
    lock = lf.resolve(MANIFEST, FakeResolver())
    assert lf.verify(lock, FakeResolver()) == []


def test_verify_detects_revision_and_rows_and_hash():
    lock = lf.resolve(MANIFEST, FakeResolver())
    assert any("revision" in item for item in lf.verify(lock, FakeResolver(revision="r2")))
    assert any("rows" in item for item in lf.verify(lock, FakeResolver(rows=3)))
    assert any("instance id hash" in item for item in lf.verify(lock, FakeResolver(ids=("a", "c"))))


def test_verify_harness_only_when_strict():
    lock = lf.resolve(MANIFEST, FakeResolver())
    assert lf.verify(lock, FakeResolver(head="h2")) == []
    assert lf.verify(lock, FakeResolver(head="h2"), strict_harness=True)

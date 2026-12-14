# defender_eval

Implementation of backlog tasks 1–2 from `../defender-eval-suite-spec.md`: pinned suite lockfile, and the SWE-bench plan/generate driver.

## Files

| File | Role |
|---|---|
| `manifest.json` | What to pin: datasets, splits, harness repos, limits |
| `defender_pins.py` | HF revision/split/row/instance-ID resolution, GitHub head |
| `defender_lockfile.py` | `build` and `verify` the lockfile |
| `defender_materialize.py` | Download the split from its exact revision and write local JSONL |
| `defender_client.py` | Budget ledger and inference client; only `/chat/completions` |
| `defender_swebench.py` | SWE-bench `plan` and `generate` |
| `defender_swt.py` | SWT-Bench `plan` and `generate` (test patches) |
| `defender_lcb.py` | LiveCodeBench custom-output helpers and scoring commands |
| `lcb_adapter.py` | Generates LiveCodeBench outputs inside an LCB checkout |
| `defender_results.py` | Harness report dirs → `results.jsonl` |
| `defender_report.py` | Run summaries, paired deltas, lockfile checks |
| `defender_taxonomy.py` | Exactly one primary cause per failed instance |
| `defender_gate.py` | Paired release gate; exit 1 on a block |

## Build and verify the lockfile

```bash
cd synthetic-code-repair/defender_eval
PYTHONPATH=. python3 -m defender_lockfile build --manifest manifest.json --out suite-lock.json
PYTHONPATH=. python3 -m defender_lockfile verify --lock suite-lock.json
```

`build` resolves revisions and exact split counts, fetches instance IDs for enumerable datasets and stores their SHA-256. `verify` re-fetches and exits non-zero on revision, row-count or instance-ID drift; add `--strict-harness` to compare harness heads too.

The datasets-server viewer is not revision-addressed and is only used to pin IDs at build time. Content is enforced by materialization.

## Materialize the split

```bash
PYTHONPATH=. python3 -m defender_materialize \
  --lock suite-lock.json \
  --dataset SWE-bench/SWE-bench_Verified \
  --out runs/p0
```

Downloads the split's parquet/json file from `resolve/<revision>` and writes `instances.jsonl` plus `materialization.json` (file hashes, row count, canonical row hash). Parquet needs `pyarrow`. The driver refuses any local file whose bytes, revision or IDs differ from the lock.

## Plan a run

```bash
PYTHONPATH=. python3 -m defender_swebench plan \
  --lock suite-lock.json \
  --dataset SWE-bench/SWE-bench_Verified \
  --instances-file runs/p0/instances.jsonl \
  --out runs/p0 --limit 10 --run-id defender-p0
```

Writes `instances.json` and `harness-command.txt`. The command passes the local `instances.jsonl` as `--dataset_name`, so the harness grades the revision-pinned split, not a mutable HF name. It never runs Docker or the harness. P0 and gold-sanity acceptance are still pending an execution host.

## Generate predictions

```bash
export OPENAI_KEY=...
PYTHONPATH=. python3 -m defender_swebench generate \
  --lock suite-lock.json \
  --dataset SWE-bench/SWE-bench_Verified \
  --instances-file runs/p0/instances.jsonl \
  --out runs/p0 --limit 10 \
  --base-url https://gateway.circit.ai/v1 \
  --model circitron-defender/circitron-defender
```

Writes `predictions.jsonl` in the SWE-bench schema plus `run-meta.json` with latency, usage and the dataset lock entry. Re-running resumes by `instance_id`. An empty model response is recorded as an empty patch, never silently dropped.

Budget: `--ledger <out>/ledger.json` (default), `--budget-seconds 7200`, `--reserve-seconds 120`. Each request reserves its granted deadline, `min(request timeout, remaining budget)`, and the HTTP timeout is clamped to that same value, so one call cannot outrun its reservation. Settlement is bound to the reservation's UTC date: a request that spans midnight cannot subtract yesterday's hold from today's charges. `--reserve-seconds` is the minimum remaining budget needed to start. When it is not met the driver stops with `"stopped": "budget"` and leaves existing predictions intact. Failed or crashed attempts stay charged. The ledger is a conservative local guard, not a replacement for the gateway's Postgres reserve. The client issues only `POST /chat/completions`; it never calls health or status endpoints.

No-tools limitation: the prompt contains the issue, repo and base commit, plus optional retrieved snippets via `--context-file` (JSON object keyed by `instance_id`). It does not contain a full repository snapshot, so P0 measures issue-to-patch ability, not repository navigation.

## SWT-Bench

Same materialize step with an SWT dataset, then:

```bash
PYTHONPATH=. python3 -m defender_swt plan \
  --lock suite-lock.json --dataset eth-sri/SWT-bench_Verified_bm25_27k_zsb \
  --instances-file runs/swt/instances.jsonl --out runs/swt \
  --run-id swt-p0 --max-workers 4

PYTHONPATH=. python3 -m defender_swt generate \
  --lock suite-lock.json --dataset eth-sri/SWT-bench_Verified_bm25_27k_zsb \
  --instances-file runs/swt/instances.jsonl --out runs/swt --limit 10 \
  --base-url https://gateway.circit.ai/v1 \
  --model circitron-defender/circitron-defender
```

The harness command is `python -m src.main --dataset_name <instances.jsonl> --split test --predictions_path ... --run_id ...`. Defender-authored tests are auxiliary evidence only; hidden maintainer tests plus pass-to-pass decide acceptance.

## LiveCodeBench

LiveCodeBench needs an unregistered-model path. Check out the pinned commit, then pin its dataset loader to the lockfile revision (`load_code_generation_dataset` does not accept a revision; patch the `load_dataset` call in `lcb_runner/benchmarks/code_generation.py` to pass `revision="0fe84c3912ea0c4d4a78037083943e8f0c4dd505"`). Install the locked provider SDK versions: the pinned commit imports `HUMAN_PROMPT` from `anthropic==0.49.0` (newer anthropic fails at import), with `datasets==3.5.0`, `openai==1.75.0`, `cohere==5.15.0`, `google-genai==1.11.0`, `together==1.5.5`, `pebble==5.1.1`, and a CPU or CUDA `torch`. Run the adapter inside the checkout with this directory on `PYTHONPATH`:

```bash
DEFENDER_BASE_URL=... \
DEFENDER_MODEL=circitron-defender \
OPENAI_KEY=... \
DEFENDER_EXTRA_JSON='{"chat_template_kwargs":{"enable_thinking":false}}' \
DEFENDER_MAX_TOKENS=4096 \
python lcb_adapter.py --scenario codegeneration --release_version release_v6 \
  --custom_output_file custom_outputs.json
```

`DEFENDER_MAX_TOKENS` is optional; unset uses the server default and records `null` in run-meta. `DEFENDER_RUN_META` may name a file or an existing directory (the adapter appends `run-meta.json` for a directory).

For a 15-problem smoke run use a date window both the adapter and `custom_evaluator` honor (`--start_date 2023-06-03 --end_date 2023-06-10` selects 15 `release_v6` problems). `--debug` slices the adapter/runner to 15 problems, but the pinned `custom_evaluator` ignores it and asserts its outputs match the full selected benchmark, so do not mix `--debug` outputs with the stock evaluator. The adapter writes `run-meta.json` beside the outputs with latency, usage and cold-start seconds per problem. The direct gateway endpoint is behind an ingress IP allowlist; from a non-allowlisted VM, tunnel HTTPS through an allowed host or use the gateway route.

Then grade and score with date windows:

```bash
python -m lcb_runner.runner.custom_evaluator \
  --custom_output_file custom_outputs.json --scenario codegeneration --release_version release_v6
python -m lcb_runner.evaluation.compute_scores \
  --eval_all_file <eval_all.json> --start_date 2023-09-01 --end_date 2024-05-01
```

`defender_lcb` exposes the same commands as `grade_command` and `compute_scores_command`. A budget stop writes no partial outputs because the evaluator asserts full length.

## Results, taxonomy, gate

Convert harness per-instance reports:

```bash
PYTHONPATH=. python3 -m defender_results \
  --reports-dir <run_id> --predictions runs/p0/predictions.jsonl --out runs/p0/results.jsonl
```

`results.jsonl` rows: `instance_id`, `resolved`, `p2p_ok`, `p2p_failures`, `empty_patch`, `timed_out`, `error`, `patch_applied`.

```bash
PYTHONPATH=. python3 -m defender_report summary --run runs/p0
PYTHONPATH=. python3 -m defender_report compare --base runs/base --candidate runs/cand
PYTHONPATH=. python3 -m defender_taxonomy \
  --predictions runs/p0/predictions.jsonl --results runs/p0/results.jsonl --out runs/p0/taxonomy.json
PYTHONPATH=. python3 -m defender_gate --base runs/base --candidate runs/cand --min-delta-pp -1
```

`compare` refuses runs whose lockfile dataset, revision or instance-ID hash differ. `gate` exits 1 when p2p regressions, empty patches or timeouts rise, or when the paired delta lower bound is below the floor.

## Executed P0 (2026-12-14)

First runner: Scaleway DEV1-L, Ubuntu 24.04, Docker 29.1.3. Harness pinned at `02e7a74`, dataset `SWE-bench/SWE-bench_Verified` at `78f471b`. Second runner for SWT/LCB: Scaleway BASIC3-X8C-32G, 300GB sbs root, Ubuntu 24.04, Docker 29.1.3.

- Gold sanity: 2/2 resolved, pass-to-pass clean, patches applied (`runs/gold/`).
- Defender P0 (the first 10 sorted instance IDs, all astropy): 0/10 resolved, 10/10 `patch_apply_failed`, 0 infrastructure failures, 0 pass-to-pass regressions, 0 empty patches, 0 timeouts (`runs/p0/`).
- Scale-to-zero cold start measured at 272 s; warm calls took 2.5–20 s.
- With thinking enabled the model spent 4,096 and 8,192 completion tokens on `reasoning_content` and returned empty `content`. Requests now send `chat_template_kwargs.enable_thinking=false` via `--extra-json`.
- This harness writes reports as `{instance_id: report}` and writes no `report.json` when patch application fails; `defender_results` unwraps the first and reads `run_instance.log` for the second.
- The legacy `princeton-nlp/...` dataset revision does not carry `image`/`eval_script`/`FAIL_TO_PASS`; the pinned harness needs the `SWE-bench/...` revision. The lockfile now pins those.
- SWT-Lite P0 (`runs/swt-p0/`, 10 predictions, 2 empty) was graded on the larger VM: 0/10 resolved, 9/10 `patch_apply_failed`, 1 patch applied but its added test module failed to import (`unittest.loader._FailedTest`) so `added_f2p` was 0, 0 harness errors. Duration 59:36 at `--max_workers 2`; per-instance reports and `results.jsonl` are in the run directory. The aggregate's `completed_instances: 0` is a harness report-order bug; its `unresolved_ids` list is authoritative. Empty predictions are evaluated as a newline patch (`remove_binary_diffs("")` returns `"\n"`), so they run full test suites and dominate duration.
- SWT gold sanity (`runs/swt-gold/`, 2 astropy instances, same pinned harness): 2/2 resolved, patches applied, mean coverage 1.0, mean coverage delta 0.8636. This validates the SWT harness on the larger VM; the earlier DEV1-L hang did not reproduce.
- LCB `release_v6` smoke (`runs/lcb-smoke/`, 15 problems selected by the 2023-06-03..2023-06-10 window): pass@1 0.6667 (10/15; easy 7/7, medium 2/4, hard 1/4), 0 harness errors. Warm generation took 102.167 s for all 15 (10,777 completion / 10,101 prompt tokens); the first attempt hit a 120 s cold start but completed. Dataset revision `0fe84c39...` and harness `28fef95...`; the LCB loader must be patched to accept that revision, and the locked `anthropic==0.49.0` is required for import. The evaluator needs already-extracted code in `code_list`; the adapter initially wrote fenced markdown and scored 0, then was fixed to call `extract_code` and re-run. Because the VM IP is not on the ACA ingress allowlist, generation was tunnelled through an allowlisted host on port 8443.
- P1 and later phases remain unexecuted: 300–500 SWE-bench instances need multi-hour inference plus per-instance Docker grading; the 2h/day cap fits smoke batches only.

## Tests

```bash
python3 -m pytest synthetic-code-repair/defender_eval/tests -q
```

Tests are offline: they inject a fake resolver, a fake chat function and a fake HTTP opener; no HF, GitHub or gateway calls.

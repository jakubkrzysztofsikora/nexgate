# Bielik regulated harness (MVP)

Fail-closed runtime around Pi for disinformation triage. The model is untrusted: every tool
is authorised by a signed policy manifest and recorded in a hash-chained ledger before a result
is returned.

## Components

| Path | Purpose |
|---|---|
| `harness/pki.py` | Internal CA, server/operator certificates, TLS 1.3 mTLS contexts |
| `harness/policy.py` | Signed policy manifest and the audited tool catalog |
| `harness/ledger.py` | Append-only SQLite hash chain, client signatures, server receipts |
| `harness/control.py` | mTLS Control API: session, manifest, ledger, fetch, sandbox |
| `harness/egress.py` | Allowlisted fetch with SSRF guards and DNS pinning |
| `harness/sandbox.py` | Docker sandbox: no network, read-only root, caps/timeouts |
| `harness/client.py` | Python mTLS client (tests and operators) |
| `harness/pi/harness.ts` | Pi extension: tool gate, tools, receipts, fail-closed startup |
| `harness/cli.py` | `init`, `serve`, `verify`, `fingerprint`, `fetch`, `sandbox` |

## Quick start

```sh
.venv/bin/python -m harness.cli init --dir harness-runtime
.venv/bin/python -m harness.cli serve --config harness-runtime/server.json
```

Run Pi with only the harness tools:

```sh
HARNESS_CONFIG=harness-runtime/client.json \
  pi --no-builtin-tools -e harness/pi/harness.ts \
     --provider <provider> --model <model>
```

Tools exposed: `harness_fetch`, `harness_script`, `harness_triage`,
`harness_moderation_preview` (shadow mode, no external side effect). `/harness-status` shows
the session, sequence number and enabled tools.

## Deployment modes

- **TUI** (analyst): `HARNESS_CONFIG=... pi --no-builtin-tools -e harness/pi/harness.ts`
- **RPC daemon**: add `--mode rpc`; commands and events are JSONL (see Pi `docs/rpc.md`).
- **Inline HTTP filter**:
  ```sh
  python -m harness.cli filter --config harness-runtime/client.json \
    --token-file harness-runtime/filter.token --port 8787
  curl -s localhost:8787/classify -H "X-Harness-Token: $TOKEN" \
    -H 'Content-Type: application/json' -d '{"text":"..."}'
  ```
  Returns `ALLOW`, `HOLD_FOR_AGENT` or `BLOCK` plus the signed ledger receipt. Shadow mode is
  the default: a high-risk item is reported as `proposed=BLOCK`, `decision=HOLD_FOR_AGENT`;
  pass `--enforce-block` to allow blocking. Model failure or an unparseable reply degrades to
  `HOLD_FOR_AGENT`. No receipt means the filter returns 503, never a decision.
- **Read-only shadow rollout**:
  ```sh
  python -m harness.cli shadow --config harness-runtime/client.json \
    --input posts.jsonl --output shadow-decisions.jsonl --limit 500
  ```
  Classifies each `{"id","text"}` post, records a ledger event per decision, writes decisions
  and receipts to the output, and performs zero external effects. Blocking is only proposed
  unless `--enforce-block` is set.

## Security invariants

- **No session, no tools.** The Pi gate blocks every tool until the Control API issues a
  signed manifest over mTLS. An expired/stale session blocks too.
- **The manifest is the only authority.** Unknown tools and disabled tools are blocked in
  `tool_call`; built-ins stay disabled with `--no-builtin-tools`.
- **No receipt, no result.** Every executed tool appends a client-signed event; the server
  verifies sequence, previous hash, payload hash and signature, then returns a signed receipt
  that the extension verifies before returning output.
- **Sandbox failures fail closed.** No Docker means `sandbox_unavailable`, never host exec.
- **Egress is allowlist-only.** IP literals, loopback, private/link-local/metadata addresses
  and non-allowlisted hosts are rejected; redirects are re-validated; DNS answers are pinned
  to the connected IP.
- **Model endpoint is untrusted.** The model URL and ID are logged; the model never receives
  operator certificates, signing keys or Control API tokens.

## Current limits (by design for the MVP)

- No certificate revocation list/OCSP; revoke sessions in the ledger instead, and remove the
  operator fingerprint from the server config to disable an operator.
- The ledger is a local hash chain with signed receipts; Merkle anchoring is a later upgrade
  of the same receipt interface.
- Moderation is shadow-only (`harness_moderation_preview`); no platform write adapter yet.
- Ledger payloads contain evidence URLs and hashes; keep `harness-runtime/` at `0700`.

## Red-team coverage

Deterministic tests cover the enforcement boundary: unknown tools in a signed manifest are
dropped, a manifest that enables `bash` cannot widen the bundle, the sandbox cannot write its
root filesystem or see host paths/the Docker socket, the pids limit is enforced, SSRF/redirect/
metadata egress is rejected, and ledger tampering/replay/receipt forgery are refused.

## Verification

```sh
.venv/bin/python -m pytest tests/harness -q      # 26 tests, includes a real Pi load and an
                                                 # extension session -> sandbox -> ledger run
uvx ruff check harness tests/harness
```

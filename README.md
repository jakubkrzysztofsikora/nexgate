# NexGate

[![Validate](https://github.com/jakubkrzysztofsikora/nexgate/actions/workflows/validate.yml/badge.svg)](https://github.com/jakubkrzysztofsikora/nexgate/actions/workflows/validate.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-0f766e.svg)](LICENSE)

**One local endpoint. Explicit model routes. No web UI. No required Docker,
Python, PostgreSQL or Redis.**

NexGate is now a local-first Rust AI gateway for agent CLIs. It accepts native
OpenAI-compatible chat and Anthropic-compatible messages, routes them through
your configured targets, and provides a keyboard-driven ASCII control plane.

```text
┌ A/ CONTROL PLANE ──────────────────────────────────────────────┐
│ NEXGATE ░▒▓ LOCAL AI GATEWAY                                  │
│ LOOPBACK-FIRST   RAM CACHE   127.0.0.1:4000                    │
└────────────────────────────────────────────────────────────────┘
│ SIGNAL │ MODELS │ ROUTERS │ CACHE │ SETTINGS │ EVENTS │ HELP  │
```

The terminal design follows [ASCII Studio](https://ascii.jakub.team): sharp
panels, badges, cards, alerts, tables, progress and the void/minion/slime/sky
palette — translated to native terminal widgets, not a browser embedded in a
shell.

## Why the rewrite

The LiteLLM baseline proved the product and its compatibility fixtures, but a
personal gateway does not need the entire enterprise control plane. The Rust
path prioritizes bounded memory, streaming lifetime, credential isolation and
an inspectable request path.

Read the [LiteLLM/Bifrost audit, adopted patterns and rollout plan](docs/RUST-MIGRATION.md).
It includes direct links to concrete failure modes and explains why this core
does not hide cross-provider or cross-protocol substitutions.

## Quickstart

Requires a Rust toolchain with Cargo 1.88 or newer.

```bash
cargo install --locked --path .
nexgate init
nexgate check
nexgate            # HTTP server + interactive TUI
```

The default config is `~/.config/nexgate/config.toml`. `init` creates it with
mode `0600` and never overwrites an existing file. To start from documented
provider examples instead:

```bash
mkdir -p ~/.config/nexgate
cp config/nexgate.example.toml ~/.config/nexgate/config.toml
nexgate check
```

For a local Ollama-compatible server:

```bash
export OLLAMA_API_KEY=local
nexgate tui
```

Then press `:` and enter:

```text
provider add ollama openai http://127.0.0.1:11434/v1 OLLAMA_API_KEY
model add local openai priority ollama/qwen3
save
```

Use `nexgate serve` for headless operation and `nexgate --config PATH ...` for
an alternate config. `nexgate status` probes `/healthz`, `/health/readiness`
and `/metrics` on the configured bind addresses with a 3-second total timeout
per request and exits nonzero when liveness or readiness is unhealthy.

## Client request

Set a gateway credential of at least 16 characters. It is mandatory for a
non-loopback bind and recommended on loopback:

```bash
export NEXGATE_TOKEN='replace-with-a-long-random-local-token'
```

Then start NexGate in the same environment and call it:

```bash
curl http://127.0.0.1:4000/v1/chat/completions \
  -H "Authorization: Bearer $NEXGATE_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"model":"local","messages":[{"role":"user","content":"hello"}],"max_tokens":32}'
```

Available endpoints:

| Endpoint | Purpose |
| --- | --- |
| `POST /v1/chat/completions` | Native OpenAI-compatible upstream routes, including SSE |
| `POST /v1/embeddings` | Native OpenAI-compatible embeddings |
| `POST /v1/messages` | Native Anthropic-compatible upstream routes, including SSE |
| `POST /v1/messages/count_tokens` | Native Anthropic token counting |
| `POST /v1/responses` | Responses API bridged to chat completions for OpenAI-protocol models |
| `GET /v1/models` | Enabled local aliases and routing metadata |
| `GET /model/info` | LiteLLM-shaped catalog (`model_name`, `litellm_params`, `model_info`) |
| `GET /metrics` | Prometheus exposition, without credentials |
| `GET /healthz` | Minimal health response without credentials |
| `GET /health/liveliness` | Liveness (`"I'm alive!"`) without credentials |
| `GET /health/readiness` | Readiness (`status`, `db`) without credentials |

A model's protocol must match its providers. OpenAI↔Anthropic conversion and
Responses API bridging remain migration work, not silent best-effort behavior.

Credentials are accepted as `Authorization: Bearer <token>`, `x-api-key:
<token>` or `x-litellm-api-key: <token>` (with or without a `Bearer ` prefix),
so LiteLLM-style client wiring keeps working. Errors use the
OpenAI/LiteLLM object shape
`{"error":{"message":…,"type":…,"param":null,"code":<status>}}` with
`auth_error`, `not_found_error` or `invalid_request_error` types.

`server.extra_hosts` binds additional addresses on the same port, for example a
tailnet IP; startup fails if any single bind fails, and a token is required as
soon as one address is non-loopback. `server.stream_timeout_secs` bounds each
read of a streamed response, while `request_timeout_secs` bounds non-streaming
requests only. A concurrency slot is held for the whole lifetime of a streamed
response, so `max_concurrent_requests` bounds in-flight streams as well as
buffered responses. `SIGINT` and `SIGTERM` both start a graceful shutdown:
the listener stops accepting, in-flight requests and streams drain, then the
process exits.

`POST /v1/responses` translates the Responses API to chat completions for
OpenAI-protocol models: `instructions` and `input` become messages, Responses
tools and `tool_choice` become chat tools, and chat responses and SSE chunks
become Responses objects and events (`response.created` …
`response.completed`, including `response.output_text.delta` and
`response.function_call_arguments.delta`). Models whose upstream speaks the
Responses API natively are not served by this bridge.

`[aliases]` maps an extra public model name onto an existing model alias.
`[models.X].fallback_statuses` lists extra upstream statuses that advance the
chain beyond the built-in 408/425/429/500/502/503/504 set.
`[providers.X].header_env` maps a header name to the environment variable
holding its value, so provider-specific headers never land in the config file.
Anthropic providers may point `base_url` at the API root; `/v1` is appended when
the base does not already end with it.

## TUI controls

| Key | Action |
| --- | --- |
| `Tab`, `←`, `→`, `1`…`7` | Switch view |
| `j`, `k`, arrows | Select model |
| `Enter` | Enable/disable selected model |
| `p` | Cycle priority → round-robin → least-latency |
| `c` | Clear in-memory cache |
| `s` / `r` | Save / reload config |
| `:` | Open command palette |
| `?` / `q` | Help / quit |

The command palette supports provider/model add/remove, route add/remove,
strategy changes, enable/disable, cache on/off/clear, save and reload. It uses
argument parsing only; it never invokes a shell.

Route and policy changes are live. Listen address, connection limits and cache
allocation limits apply after restart. Secrets always come from the process
environment; TOML stores only variable names.

## Routing and cache rules

- **Priority:** ordered explicit fallback; cooling targets are skipped when a
  healthy target exists.
- **Round-robin:** rotates healthy targets.
- **Least-latency:** uses time-to-headers EWMA, with exploration of new targets.
- Network errors, timeouts, 408, 425, 429 and selected 5xx can advance the
  chain. Ordinary 4xx responses do not trigger fallback.
- Fallback stops once a successful stream starts. A later stream failure is
  surfaced, never retried into duplicate tokens or tool calls.
- Exact cache covers only non-streaming successful responses. It uses full
  BLAKE3 keys, TTL, LRU eviction and hard byte limits. Nothing is written to
  disk.
- Responses expose `x-nexgate-provider`, `x-nexgate-cache` and
  `x-nexgate-fallbacks`; `x-nexgate-cache: bypass` or `refresh` controls a
  request.

## Security posture

- Loopback-only bind by default; non-loopback requires an inbound token.
- Constant-time gateway token comparison; provider credentials replace inbound
  credentials upstream. Inbound credential headers are never forwarded; only
  `anthropic-beta` and `openai-beta` pass through to the provider.
- Remote providers require HTTPS. Plain HTTP is accepted only for loopback.
- No redirects, credentialed URLs, prompt logs or response-body logs.
- Request, response, concurrency, cache and event-history limits.
- Atomic config replacement: the mode is set on the open file handle before
  rename, so config writes never follow symlinks.
- `unsafe` Rust is forbidden in the crate.

This is a single-user local gateway, not a hosted multi-tenant control plane.
Read [SECURITY.md](SECURITY.md) before reporting a vulnerability.

## Validate

```bash
cargo fmt --all --check
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

Tests use local fake providers and require no external account or network API.

The [measured local benchmark](docs/BENCHMARK-LOCAL.md) records the exact
commit, command, fixture, hardware and limitations. On that two-CPU fixture,
NexGate achieved 13.4–18.7x LiteLLM's non-streaming throughput, 6.1x its
streaming throughput, and 5.97 MiB vs 297.68 MiB idle RSS. These are local
gateway-overhead results, not universal real-provider latency claims.

For a private Tailnet installation, the [Forgejo Actions guide](docs/FORGEJO-ACTIONS.md)
covers isolated Cargo/PyPI feed proxies, verified supply-core scans, SBOM evidence,
and the manually gated rootless deployment with automatic rollback.

## Legacy LiteLLM baseline

The previous Python/Docker implementation and its fixtures remain in the tree
for migration parity. Its original commands (`make up`, `make validate`,
`make demo-smoke`) still describe that path. Do not run old and new gateways on
the same port. The Rust path is the new primary development direction; the
[migration plan](docs/RUST-MIGRATION.md) defines the remaining compatibility
work before removing legacy components.

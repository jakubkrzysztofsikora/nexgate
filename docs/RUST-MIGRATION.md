# NexGate Rust migration: audit, decisions and rollout

## Executive summary

Keep the original NexGate promise — one local endpoint for agent CLIs — but
remove the default LiteLLM + Python + Docker + PostgreSQL + Redis runtime from
the request path. The Rust implementation is a native-protocol, local-first
gateway with an interactive ASCII terminal control plane.

This is intentionally not a feature-for-feature rewrite of LiteLLM or Bifrost.
The lightweight core handles OpenAI-compatible and Anthropic-compatible
upstream APIs separately. It does not silently translate between them, infer a
different provider, run a semantic cache, or expose a web administration API.

## LiteLLM: what to keep and what to leave

### Strong points

- Exceptional provider and endpoint coverage, with SDK and proxy deployment.
- A large model price/context catalog and mature integrations for cost,
  authentication, guardrails, callbacks and observability.
- Flexible routing, fallbacks, virtual keys and management surfaces.
- Existing NexGate fixtures already cover important provider quirks.

### Weak points for a personal local gateway

- A broad Python dependency graph and many optional subsystems increase cold
  start, memory, upgrade and security-review cost.
- Dynamic callbacks, multiple worker models and external stores make failure
  reasoning harder than a single-process request path.
- Compatibility translation is deep and necessarily complex; streaming,
  usage accounting and provider-specific features are common regression seams.
- Adding a Rust extension to parts of LiteLLM does not make the whole proxy a
  small Rust program.

### Recurring issue patterns worth designing against

These are concrete examples, not claims that every release is affected:

- Stream lifetimes and garbage-collection retention:
  [class-per-stream retention](https://github.com/BerriAI/litellm/issues/51936),
  [failure-hook reference cycle](https://github.com/BerriAI/litellm/issues/51277).
- Stream bookkeeping and connection-pool lifecycle:
  [parallel-request slot leak](https://github.com/BerriAI/litellm/issues/42819),
  [pooled client closed under live SSE](https://github.com/BerriAI/litellm/issues/38957).
- Fallback and deferred-stream edge cases:
  [null body after successful fallback](https://github.com/BerriAI/litellm/issues/43165),
  [deferred stream skips cooldown callback](https://github.com/BerriAI/litellm/issues/42757).
- Adaptive routing depends on reliable telemetry:
  [latency callback registration](https://github.com/BerriAI/litellm/issues/44575).

## Bifrost: what to keep and what to leave

### Strong points

- A compiled Go core, modular providers/transports/plugins, and easy SDK or
  HTTP gateway use.
- Explicit attention to pooling, queueing and benchmark methodology.
- Broad drop-in integrations, native streaming and optional governance.
- Useful separation between core routing, persistence and transports.

### Weak points for this use case

- The full product still includes a web UI, configuration/log stores, plugins
  and enterprise surfaces that a single-user local gateway does not need.
- High throughput alone is not the target: provider time-to-first-token,
  cancellation, stream lifetime and bounded memory matter more locally.
- Semantic caching adds embedding/vector infrastructure and answer-correctness
  risk; it is not a free latency win.

### Recurring issue patterns worth designing against

- Pooled request/stream object lifetime:
  [requestStream released while SSE is reading](https://github.com/maximhq/bifrost/issues/6143).
- Cache concurrency and stream attribution:
  [cache serialization race/panic](https://github.com/maximhq/bifrost/issues/7233),
  [streaming cache debug lost](https://github.com/maximhq/bifrost/issues/3049).
- Deferred telemetry needs bounded retention:
  [orphaned spans without TTL sweep](https://github.com/maximhq/bifrost/issues/4868).
- Buffering can erase streaming latency benefits:
  [Bedrock TTFB buffered until generation completes](https://github.com/maximhq/bifrost/issues/4542).
- Usage accounting is provider- and cache-sensitive:
  [Anthropic cache-read double count](https://github.com/maximhq/bifrost/issues/5354).

Bifrost's published gateway-overhead figures are vendor benchmarks under their
stated test setup. Do not turn them into an end-to-end latency claim. Compare
identical local mock upstreams, payload sizes, stream shapes, concurrency,
cache state and release binaries before drawing conclusions.

## Patterns adopted

1. **One process, one runtime.** No required database, cache daemon, container
   runtime, Node process or web assets.
2. **Loopback by default.** A non-loopback bind requires `NEXGATE_TOKEN` (or
   the configured token environment variable).
3. **Environment-held secrets.** TOML stores only environment variable names;
   redirects are disabled and inbound credentials are replaced upstream.
4. **Bounded work.** Request bodies, non-streaming responses, cache bytes,
   event history, route count and concurrent handlers all have limits.
5. **Streaming is a pipe.** Successful SSE is forwarded chunk by chunk. Once
   response delivery starts, fallback is forbidden.
6. **Fallback before bytes only.** Network errors, timeouts, 408, 425, 429 and
   selected 5xx responses can advance the explicit chain. Authentication and
   ordinary client errors do not.
7. **Explicit model policy.** `priority`, `round_robin` and `least_latency` are
   inspectable. There is no opaque quality prediction or automatic
   Claude→GPT→Kimi substitution.
8. **Exact, ephemeral cache.** Full BLAKE3 request keys, TTL and LRU byte
   eviction. No semantic similarity, streams, errors or disk persistence.
9. **No prompt logs.** Events contain only route/provider names, status class
   and timing. Provider error bodies are returned to the caller but not logged.
10. **Fixture-first compatibility.** Tests use local fake upstreams and no real
    accounts, prompts, private endpoints or provider responses.

## Patterns deliberately avoided

- Per-request dynamic types, detached hooks or unbounded stream wrappers.
- Retries after a stream has started, or automatic retries of non-idempotent
  endpoints outside the two supported native inference paths.
- Cross-protocol conversion hidden inside a router decision.
- Prompt/response logging, provider keys in config, credentialed URLs,
  redirects with API keys, or remote plain HTTP.
- Semantic cache in the core, cache writes for streams/errors, and unbounded
  response buffering.
- Treating a healthy HTTP 200 from an unknown fallback as proof that a specific
  provider worked. Responses expose `x-nexgate-provider` and
  `x-nexgate-fallbacks` for diagnostics.

## ASCII terminal design

The TUI translates the visual grammar of [ASCII Studio](https://ascii.jakub.team)
to terminal widgets rather than embedding browser components:

- `arc-nav` → keyboard-driven tab navigation.
- `arc-card` → request, fallback and cache cards.
- `arc-badge` → loopback, RAM-cache and section status badges.
- `arc-alert` → colored operational event markers and command errors.
- table/progress primitives → model/target tables and byte-budget gauge.
- panel/grid/stack/depth rules → sharp bordered terminal regions.

The palette preserves void `#0b0b0e`, paper `#f4efe2`, minion `#fdd049`,
slime `#02d896`, sky `#70a8ff` and signal red `#fd5169`. There are no web UI,
mouse requirement or mandatory animation.

## Rollout plan

### M0 — lightweight core (this branch)

- Native OpenAI `/v1/chat/completions` and Anthropic `/v1/messages` proxying.
- `/v1/models`, `/healthz`, explicit fallback, three router strategies.
- Bounded exact RAM cache and operational metrics/events.
- TUI configuration commands, atomic config save, reload and headless mode.
- Offline unit and local integration tests.

### M1 — migration parity

- Replay sanitized existing OpenAI/Anthropic streaming, tool-call and error
  fixtures against the Rust core.
- Add a converter for the public provider catalog, keeping every remote route
  disabled until its environment contract is satisfied.
- Preserve `bin/nexgate install` / `restore` client wiring, changing only the
  endpoint/token source after an explicit operator migration.
- Document unsupported LiteLLM-only routes and parameters instead of silently
  dropping them.

### M2 — controlled provider extensions

- Add one provider family at a time behind sanitized contract fixtures.
- Keep subscription/OAuth credential refresh outside the proxy hot path; use a
  small local credential broker with expiring reads and no token logging.
- Add optional cost aggregation only after usage fixtures prove no
  double-counting. Store aggregates, not prompts or responses.

### M3 — measured release

- Compare release binaries against a local mock upstream at fixed concurrency,
  payload and SSE schedules.
- Record gateway-added latency, TTFB, RSS, allocation counts, cancellation and
  memory after repeated streams.
- Test process restart, config rollback, full cache, all-target cooldown and
  non-loopback authentication before replacing the legacy deployment.

## Local benchmark contract

Use a local mock provider, never a public API, for gateway comparisons. Keep
CPU governor, binary profile, provider response schedule and payload fixtures
constant. Measure at least:

- non-streaming added latency at concurrency 1, 16 and 64;
- streaming TTFB and inter-chunk delay;
- idle RSS and post-10,000-stream RSS after stabilization;
- cache hit/miss latency and maximum resident bytes;
- cancelled-stream memory and in-flight request count.

No performance number belongs in the README until the exact command, fixture,
hardware and commit are recorded with it.

The first measured release is documented in [Local gateway benchmark](BENCHMARK-LOCAL.md),
with [raw JSON results](BENCHMARK-LOCAL-2026-12-07.json) and the
[repeatable harness](../scripts/benchmark/local_gateway_benchmark.py). It covers
all metrics above except allocation counts, which remain uninstrumented.

## Current limits

- No OpenAI↔Anthropic translation, Responses API, embeddings, audio, MCP, A2A,
  semantic cache, budgets, OIDC, multi-user virtual keys or web UI in M0.
- TUI route changes are live. Listen address, client pool/concurrency and cache
  allocation limits require restart after save.
- Exact cache is shared by the single local gateway identity. It is not a
  multi-tenant cache.
- A streaming upstream failure after the first byte surfaces as a terminated
  stream; retrying it could duplicate visible tokens or tool calls.

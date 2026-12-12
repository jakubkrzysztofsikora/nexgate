# Local gateway benchmark: NexGate Rust vs LiteLLM

## Result at a glance

A release build of NexGate was compared with LiteLLM 1.100.1 against the same
loopback OpenAI mock, with identical fixed requests and SSE schedules. In this
single two-CPU environment, NexGate delivered:

- **18.7x / 15.8x / 13.4x** non-streaming throughput at concurrency 1 / 16 / 64;
- **6.1x** streaming throughput at concurrency 16;
- **5.97 MiB idle RSS**, compared with **297.68 MiB** for LiteLLM;
- no measured RSS growth after 10,000 streams (`-76 KiB`, effectively flat at
  this sampling precision), compared with `+504 KiB` for LiteLLM.

These are local gateway-overhead results, not model-quality or real-provider
latency claims. Read the limitations before generalizing them.

## Exact artifacts

- Tested source: [`5cc27acd017e7c0712218d05c38ac7f36de79166`](https://github.com/jakubkrzysztofsikora/nexgate/commit/5cc27acd017e7c0712218d05c38ac7f36de79166)
- NexGate release binary SHA-256: `b43cc67781d40327f6bf066f536b90f19fe5afdbc2768f8b5491c70af3881a34`
- Benchmark harness SHA-256: `d12b3aa86c75d10755dbbf185078dcd2b42554ce33372374dae3fb4318123267`
- Raw result SHA-256: `e45d38efd4932c8f4eaf30c3aeaa053dac56f1196cebbd3fb176003153912eec`
- Raw data: [BENCHMARK-LOCAL-2026-12-07.json](BENCHMARK-LOCAL-2026-12-07.json)
- Harness: [local_gateway_benchmark.py](../scripts/benchmark/local_gateway_benchmark.py)

The release binary was rebuilt after the run and had the same SHA-256. The
remote Git blob hashes of both changed source files were checked against the
local files before the final run.

## Environment

| Item | Value |
| --- | --- |
| CPU | AMD EPYC, 2 logical CPUs available to the harness |
| OS | Linux 6.18.62, x86_64, glibc 2.36 |
| Rust | rustc 1.88.0 (6b00bc388 2025-06-23) |
| Python harness/runtime | Python 3.12.12 |
| LiteLLM | 1.100.1 |
| FastAPI | 0.139.0 |
| Uvicorn | 0.55.0 |
| Pydantic | 2.14.4 |
| CPU governor/cgroup quota | Not exposed in this environment |
| Run interval | 2026-12-06 20:38:22Z to 20:41:29Z |

Both gateway processes, the Python threaded mock and the Python load generator
shared the same host. LiteLLM used one worker, no PostgreSQL, no Redis, local
model cost map and disabled cache/telemetry. This deliberately isolates the
proxy process; it does not measure the legacy production Compose stack.

## Method

- Fixed synthetic prompt `benchmark-fixed-input`; no real prompts, credentials,
  public inference APIs or provider responses.
- Fixed 262-byte JSON completion with `benchmark-fixed-output`.
- Non-streaming: 300 requests at c1, 1,600 at c16 and 6,400 at c64.
- Streaming: 512 requests at c16; 12 content chunks, 2 ms upstream delay per
  chunk, followed by a finish event and `[DONE]`.
- Memory: 10,000 complete streams at c32, four chunks and no artificial delay;
  RSS sampled every 250 ms and again after a three-second stabilization.
- Cancellation: 500 client disconnects at c32 immediately after the first data
  event; upstream schedule was 100 chunks with a 5 ms delay.
- Cache: separate NexGate-only process with a 1 MiB byte cap; 1,000 warm hits
  and 4,096 unique misses/fills at c1. LiteLLM cache stayed disabled.
- Direct-mock measurements provide the baseline. Added latency below is the
  difference between independently measured p50 values, not a paired trace.
- RSS is Linux `/proc` `VmRSS`, summed across the gateway process and children.

## Non-streaming results

| Concurrency | Direct RPS | NexGate RPS | LiteLLM RPS | NexGate / LiteLLM |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 7,179.1 | 4,267.4 | 228.5 | **18.67x** |
| 16 | 5,225.7 | 4,012.8 | 254.0 | **15.80x** |
| 64 | 3,592.0 | 3,211.9 | 240.3 | **13.36x** |

| Concurrency | Direct p50 | NexGate p50 | LiteLLM p50 | NexGate added p50 | LiteLLM added p50 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 0.121 ms | 0.227 ms | 4.194 ms | **0.106 ms** | 4.073 ms |
| 16 | 2.702 ms | 3.579 ms | 60.139 ms | **0.876 ms** | 57.436 ms |
| 64 | 14.093 ms | 16.660 ms | 228.249 ms | **2.567 ms** | 214.156 ms |

| Concurrency | NexGate p95 / p99 | LiteLLM p95 / p99 |
| ---: | ---: | ---: |
| 1 | 0.262 / 0.306 ms | 5.440 / 6.647 ms |
| 16 | 7.154 / 9.344 ms | 67.950 / 129.365 ms |
| 64 | 35.891 / 53.098 ms | 492.010 / 513.242 ms |

## Streaming results

| Metric | Direct mock | NexGate | LiteLLM |
| --- | ---: | ---: | ---: |
| Throughput | 550.9 RPS | **567.1 RPS** | 92.6 RPS |
| Total p50 | 27.993 ms | **27.124 ms** | 161.603 ms |
| Total p95 | 31.275 ms | 31.818 ms | 177.439 ms |
| Total p99 | 33.295 ms | 36.587 ms | 449.561 ms |
| TTFB p50 | 3.155 ms | **2.960 ms** | 157.377 ms |
| TTFB p95 | 5.430 ms | 5.626 ms | 173.262 ms |
| Inter-chunk p50 | 2.055 ms | 1.995 ms | 0.354 ms |

NexGate's small p50 differences from direct are run noise, not evidence that a
proxy makes upstream faster. LiteLLM's shorter inter-chunk interval is not a
2 ms upstream scheduling win: chunks can be drained from an already buffered
response after its delayed TTFB. The end-to-end and TTFB figures retain that
cost.

## Startup, idle RSS and repeated streams

| Metric | NexGate | LiteLLM |
| --- | ---: | ---: |
| Health-ready startup | 25.5 ms | 5,023.0 ms |
| Idle RSS | 6,112 KiB | 304,832 KiB |
| RSS before 10,000 streams | 10,744 KiB | 349,348 KiB |
| RSS after stabilization | 10,668 KiB | 349,852 KiB |
| Delta after 10,000 streams | **-76 KiB** | **+504 KiB** |
| Sampled peak during stream run | 10,676 KiB | 350,612 KiB |
| Memory-run throughput | 1,358.2 RPS | 125.8 RPS |
| Upstream in-flight after stabilization | 0 | 0 |

RSS movement can reflect allocator high-water marks and normal runtime state.
One run cannot prove the presence or absence of a leak; it does bound the
observed behavior for this fixture.

## Cache hit/miss and resident bytes

| Metric | Value |
| --- | ---: |
| Warm hit p50 / p95 | 0.085 / 0.103 ms |
| Unique miss p50 / p95 | 0.267 / 0.358 ms |
| Warm hit throughput | 10,684.4 RPS |
| Unique miss/fill throughput | 3,564.3 RPS |
| Configured cache byte ceiling | 1,048,576 bytes |
| Fixture accounting size per cached response | 278 bytes |
| Process idle RSS | 6,216 KiB |
| Process peak / after-fill RSS | 9,368 KiB |

The 4,096 unique responses exceed the configured payload budget, exercising
eviction. Process RSS includes runtime and allocator overhead; it is not a
second cache-accounting value. The cache hit path had about **3.1x lower p50
latency** than unique misses in this microbenchmark.

## Cancelled streams

| Metric | NexGate | LiteLLM |
| --- | ---: | ---: |
| Client cancellations | 500 | 500 |
| First-chunk p50 | 21.818 ms | 1,226.128 ms |
| RSS before / after | 10,668 / 10,680 KiB | 349,852 / 363,152 KiB |
| RSS delta | **+12 KiB** | **+13,300 KiB** |
| Upstream cancellations observed | 500 | 2 |
| Upstream in-flight after stabilization | 0 | 0 |

For LiteLLM, most upstream schedules had already completed by the time the
client observed and cancelled the downstream stream. Therefore the result must
not be described as 500 upstream cancellations. Both gateways drained to zero
upstream requests in flight, but their downstream delivery and RSS behavior
were materially different in this fixture.

## Regression found and fixed

The smoke run exposed a startup allocation bug: the default 64 MiB cache byte
budget was passed to `LruCache::new` as an entry capacity. This allocated hash
slots for 67,108,864 entries even with cache disabled and produced roughly
134 MiB initial RSS. `ResponseCache` now uses `LruCache::unbounded`; `put()`
still enforces the existing hard byte ceiling and LRU eviction.

Fix commit: [`e90ba72d0ac41b237637f8db3312c4f0060dd79d`](https://github.com/jakubkrzysztofsikora/nexgate/commit/e90ba72d0ac41b237637f8db3312c4f0060dd79d).
All 16 unit tests, four integration tests, formatting and Clippy with warnings
denied passed. Both final gateway logs had zero error/panic/exception/traceback
matches.

## Reproduce

Install the pinned legacy baseline in an isolated environment, build the exact
source, then run only against the harness's loopback mock:

```bash
python3 -m venv /tmp/nexgate-bench-venv
/tmp/nexgate-bench-venv/bin/pip install \
  'litellm[proxy]==1.100.1' 'fastapi==0.139.0'

cargo build --release --locked
python3 scripts/benchmark/local_gateway_benchmark.py \
  --rust-binary target/release/nexgate \
  --litellm /tmp/nexgate-bench-venv/bin/litellm \
  --output /tmp/nexgate-benchmark.json \
  --work-dir /tmp/nexgate-benchmark-work \
  --source-commit 5cc27acd017e7c0712218d05c38ac7f36de79166 \
  --scale 1 \
  --memory-streams 10000 \
  --cancelled-streams 500
```

The raw JSON records the command arguments and measured run metadata. To avoid
publishing runner-specific filesystem details, its absolute paths are normalized:
`<python3>` denotes the interpreter, `<checkout>` the repository root, `<venv>`
the benchmark virtual environment, `<work>` the build/scratch directory, and
`<results>` the output directory. The normalization changes no benchmark inputs,
measurements, timestamps, or reported numbers. No provider environment
variables are needed.

## Limitations

- One sequential run per case on one shared two-CPU host; no confidence intervals
  or independent hardware replication.
- Tiny fixed responses emphasize gateway overhead. Large responses, TLS, network
  RTT, provider rate limits and actual model token latency will change ratios.
- Direct, NexGate and LiteLLM runs are sequential rather than paired, so small
  baseline differences are noise.
- The threaded Python mock and load generator can themselves saturate at high
  concurrency. Direct baselines make that ceiling visible.
- One LiteLLM worker without PostgreSQL/Redis is conservative for gateway-only
  overhead; production infrastructure cost is outside this measurement.
- RSS is sampled, not a complete allocation profile. Allocation counts requested
  by the broader M3 plan remain uninstrumented.
- Cancellation covers this client-disconnect fixture only, not every provider,
  proxy, timeout or network failure mode.

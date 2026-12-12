#!/usr/bin/env python3
"""Local-only NexGate vs LiteLLM benchmark using fixed synthetic fixtures.

No provider account, network inference API, real prompt, or third-party Python
package is used by this harness. The LiteLLM executable must already exist.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PAYLOAD = {
    "model": "local",
    "messages": [{"role": "user", "content": "benchmark-fixed-input"}],
    "max_tokens": 16,
    "temperature": 0,
}
CONCURRENCY_CASES = ((1, 300), (16, 1600), (64, 6400))


def free_port() -> int:
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def response_body() -> bytes:
    return json.dumps(
        {
            "id": "chatcmpl-benchmark",
            "object": "chat.completion",
            "created": 0,
            "model": "qwen3",
            "choices": [
                {
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "benchmark-fixed-output",
                    },
                    "finish_reason": "stop",
                }
            ],
            "usage": {
                "prompt_tokens": 4,
                "completion_tokens": 4,
                "total_tokens": 8,
            },
        },
        separators=(",", ":"),
    ).encode()


def chunk(content: str | None = None, finish: bool = False) -> bytes:
    delta = {} if finish else {"content": content or ""}
    value = {
        "id": "chatcmpl-benchmark",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "qwen3",
        "choices": [
            {
                "index": 0,
                "delta": delta,
                "finish_reason": "stop" if finish else None,
            }
        ],
    }
    return b"data: " + json.dumps(value, separators=(",", ":")).encode() + b"\n\n"


class BenchmarkHTTPServer(ThreadingHTTPServer):
    request_queue_size = 256
    daemon_threads = True

    def __init__(self, address, handler):
        super().__init__(address, handler)
        self.stream_chunks = 12
        self.stream_delay = 0.002
        self._counter_lock = threading.Lock()
        self.in_flight = 0
        self.max_in_flight = 0
        self.completed_streams = 0
        self.cancelled_streams = 0

    def request_started(self):
        with self._counter_lock:
            self.in_flight += 1
            self.max_in_flight = max(self.max_in_flight, self.in_flight)

    def request_finished(self, completed_stream: bool | None):
        with self._counter_lock:
            self.in_flight -= 1
            if completed_stream is True:
                self.completed_streams += 1
            elif completed_stream is False:
                self.cancelled_streams += 1

    def counters(self):
        with self._counter_lock:
            return {
                "in_flight": self.in_flight,
                "max_in_flight": self.max_in_flight,
                "completed_streams": self.completed_streams,
                "cancelled_streams": self.cancelled_streams,
            }


class MockHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def log_message(self, *_args):
        return

    def handle_one_request(self):
        try:
            super().handle_one_request()
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def do_GET(self):
        if self.path == "/healthz":
            self.send_response(200)
            self.send_header("Content-Length", "2")
            self.end_headers()
            self.wfile.write(b"ok")
        else:
            self.send_error(404)

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        self.server.request_started()
        completed_stream = None
        request = {}
        try:
            length = int(self.headers.get("Content-Length", "0"))
            request = json.loads(self.rfile.read(length))
            if not request.get("stream"):
                body = response_body()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for _index in range(self.server.stream_chunks):
                if self.server.stream_delay:
                    time.sleep(self.server.stream_delay)
                data = chunk("x" * 16)
                self.wfile.write(f"{len(data):X}\r\n".encode() + data + b"\r\n")
                self.wfile.flush()
            data = chunk(finish=True) + b"data: [DONE]\n\n"
            self.wfile.write(f"{len(data):X}\r\n".encode() + data + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
            completed_stream = True
        except (BrokenPipeError, ConnectionResetError):
            if request.get("stream"):
                completed_stream = False
        finally:
            self.server.request_finished(completed_stream)


def start_mock(chunks=12, delay=0.002):
    server = BenchmarkHTTPServer(("127.0.0.1", 0), MockHandler)
    server.stream_chunks = chunks
    server.stream_delay = delay
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


def stop_mock(server, thread):
    server.shutdown()
    server.server_close()
    thread.join(timeout=10)


def wait_health(port, path, process, timeout=120):
    start = time.perf_counter()
    while time.perf_counter() - start < timeout:
        if process.poll() is not None:
            raise RuntimeError(f"gateway exited with {process.returncode}")
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            conn.request("GET", path)
            response = conn.getresponse()
            response.read()
            conn.close()
            if response.status == 200:
                return (time.perf_counter() - start) * 1000
        except OSError:
            pass
        time.sleep(0.025)
    raise TimeoutError("gateway startup timed out")


def percentile(values, quantile):
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, math.ceil(quantile * len(ordered)) - 1))
    return ordered[index]


def summarize(latencies, elapsed, count, extra=None):
    result = {
        "requests": count,
        "wall_ms": elapsed * 1000,
        "rps": count / elapsed,
        "mean_ms": statistics.fmean(latencies),
        "p50_ms": percentile(latencies, 0.5),
        "p95_ms": percentile(latencies, 0.95),
        "p99_ms": percentile(latencies, 0.99),
    }
    if extra:
        result.update(extra)
    return result


def request_counts(total, concurrency):
    return [
        total // concurrency + (index < total % concurrency)
        for index in range(concurrency)
    ]


def nonstream(port, total, concurrency, vary_payload=False):
    fixed_body = json.dumps(PAYLOAD, separators=(",", ":")).encode()

    def worker(count, offset):
        latencies = []
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
        try:
            for index in range(count):
                body = fixed_body
                if vary_payload:
                    payload = dict(PAYLOAD)
                    payload["messages"] = [
                        {
                            "role": "user",
                            "content": f"benchmark-cache-miss-{offset + index}",
                        }
                    ]
                    body = json.dumps(payload, separators=(",", ":")).encode()
                started = time.perf_counter()
                conn.request(
                    "POST",
                    "/v1/chat/completions",
                    body=body,
                    headers={"Content-Type": "application/json"},
                )
                response = conn.getresponse()
                data = response.read()
                elapsed = time.perf_counter() - started
                if response.status != 200:
                    raise RuntimeError(f"HTTP {response.status}: {data[:200]!r}")
                json.loads(data)
                latencies.append(elapsed * 1000)
        finally:
            conn.close()
        return latencies

    counts = request_counts(total, concurrency)
    offsets = [sum(counts[:index]) for index in range(concurrency)]
    started = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
        nested = list(pool.map(lambda args: worker(*args), zip(counts, offsets)))
    elapsed = time.perf_counter() - started
    return summarize([item for group in nested for item in group], elapsed, total)


def stream(port, total, concurrency):
    request = dict(PAYLOAD, stream=True)
    body = json.dumps(request, separators=(",", ":")).encode()

    def worker(count):
        rows = []
        for _ in range(count):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
            try:
                started = time.perf_counter()
                conn.request(
                    "POST",
                    "/v1/chat/completions",
                    body=body,
                    headers={"Content-Type": "application/json"},
                )
                response = conn.getresponse()
                headers_ms = (time.perf_counter() - started) * 1000
                if response.status != 200:
                    raise RuntimeError(
                        f"stream HTTP {response.status}: {response.read()[:200]!r}"
                    )
                first = None
                last = None
                chunks = 0
                while True:
                    line = response.readline()
                    if not line:
                        raise RuntimeError("stream ended before [DONE]")
                    if line.startswith(b"data:"):
                        now = time.perf_counter()
                        if first is None:
                            first = now
                        last = now
                        if line.strip() != b"data: [DONE]":
                            chunks += 1
                        if line.strip() == b"data: [DONE]":
                            break
                total_ms = (time.perf_counter() - started) * 1000
                rows.append(
                    {
                        "headers_ms": headers_ms,
                        "ttfb_ms": (first - started) * 1000,
                        "total_ms": total_ms,
                        "chunks": chunks,
                        "inter_chunk_ms": (
                            (last - first) * 1000 / max(1, chunks - 1)
                        ),
                    }
                )
            finally:
                conn.close()
        return rows

    counts = request_counts(total, concurrency)
    started = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
        nested = list(pool.map(worker, counts))
    elapsed = time.perf_counter() - started
    rows = [item for group in nested for item in group]
    return summarize(
        [row["total_ms"] for row in rows],
        elapsed,
        total,
        {
            "headers_p50_ms": percentile(
                [row["headers_ms"] for row in rows], 0.5
            ),
            "ttfb_p50_ms": percentile([row["ttfb_ms"] for row in rows], 0.5),
            "ttfb_p95_ms": percentile([row["ttfb_ms"] for row in rows], 0.95),
            "inter_chunk_p50_ms": percentile(
                [row["inter_chunk_ms"] for row in rows], 0.5
            ),
        },
    )


def cancelled_streams(port, total, concurrency):
    request = dict(PAYLOAD, stream=True)
    body = json.dumps(request, separators=(",", ":")).encode()

    def worker(count):
        latencies = []
        for _ in range(count):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
            try:
                started = time.perf_counter()
                conn.request(
                    "POST",
                    "/v1/chat/completions",
                    body=body,
                    headers={"Content-Type": "application/json"},
                )
                response = conn.getresponse()
                if response.status != 200:
                    raise RuntimeError(f"cancel HTTP {response.status}")
                while True:
                    line = response.readline()
                    if not line:
                        raise RuntimeError("cancelled stream ended before first data")
                    if line.startswith(b"data:") and line.strip() != b"data: [DONE]":
                        latencies.append((time.perf_counter() - started) * 1000)
                        break
            finally:
                conn.close()
        return latencies

    counts = request_counts(total, concurrency)
    started = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
        nested = list(pool.map(worker, counts))
    elapsed = time.perf_counter() - started
    return summarize(
        [item for group in nested for item in group], elapsed, total
    )


def process_rss(pid):
    ppids = {}
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            raw = Path(f"/proc/{name}/stat").read_text()
            ppids[int(name)] = int(raw[raw.rfind(")") + 2 :].split()[1])
        except (OSError, ValueError, IndexError):
            pass
    descendants = {pid}
    changed = True
    while changed:
        changed = False
        for child, parent in ppids.items():
            if parent in descendants and child not in descendants:
                descendants.add(child)
                changed = True
    rss = 0
    live_processes = 0
    for item in descendants:
        try:
            for line in Path(f"/proc/{item}/status").read_text().splitlines():
                if line.startswith("VmRSS:"):
                    rss += int(line.split()[1])
                    live_processes += 1
                    break
        except OSError:
            pass
    return {"rss_kib": rss, "processes": live_processes}


class RssSampler:
    def __init__(self, pid, interval=0.25):
        self.pid = pid
        self.interval = interval
        self.samples = []
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def __enter__(self):
        self._thread.start()
        return self

    def _run(self):
        while not self._stop.is_set():
            self.samples.append(process_rss(self.pid))
            self._stop.wait(self.interval)

    def __exit__(self, *_args):
        self._stop.set()
        self._thread.join(timeout=10)
        self.samples.append(process_rss(self.pid))

    def summary(self):
        if not self.samples:
            return {"samples": 0}
        return {
            "samples": len(self.samples),
            "peak_rss_kib": max(sample["rss_kib"] for sample in self.samples),
            "last_rss_kib": self.samples[-1]["rss_kib"],
        }


def stabilized_rss(pid, seconds=3.0):
    deadline = time.perf_counter() + seconds
    while True:
        remaining = deadline - time.perf_counter()
        if remaining <= 0:
            break
        time.sleep(min(0.25, remaining))
    return process_rss(pid)


class Gateway:
    def __init__(self, name, process, port, log):
        self.name = name
        self.process = process
        self.port = port
        self.log = log
        self.stopped = False

    def stop(self):
        if self.stopped:
            return
        self.stopped = True
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=15)
        self.log.close()


def stop_failed_start(process, log):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=15)
    log.close()


def start_rust(binary, mock_port, work, cache_enabled=False):
    port = free_port()
    config = work / ("nexgate-cache.toml" if cache_enabled else "nexgate.toml")
    cache_max = 1048576 if cache_enabled else 67108864
    config.write_text(
        f'''[server]
host = "127.0.0.1"
port = {port}
token_env = "NEXGATE_TOKEN"
max_body_bytes = 2097152
max_response_bytes = 8388608
request_timeout_secs = 120
connect_timeout_secs = 10
max_concurrent_requests = 64

[cache]
enabled = {str(cache_enabled).lower()}
max_bytes = {cache_max}
max_entry_bytes = 1048576
ttl_secs = 300

[providers.mock]
enabled = true
protocol = "openai"
base_url = "http://127.0.0.1:{mock_port}/v1"
api_key_env = "BENCHMARK_API_KEY"

[models.local]
enabled = true
protocol = "openai"
strategy = "priority"
cache = {str(cache_enabled).lower()}
targets = ["mock/qwen3"]
'''
    )
    log = config.with_suffix(".log").open("w")
    env = dict(os.environ, BENCHMARK_API_KEY="local")
    env.pop("NEXGATE_TOKEN", None)
    process = subprocess.Popen(
        [binary, "--config", str(config), "serve"],
        env=env,
        stdout=log,
        stderr=subprocess.STDOUT,
    )
    try:
        startup = wait_health(port, "/healthz", process)
    except Exception:
        stop_failed_start(process, log)
        raise
    return Gateway("nexgate-rust", process, port, log), startup


def start_litellm(executable, mock_port, work):
    port = free_port()
    config = work / "litellm.yaml"
    config.write_text(
        f'''model_list:
  - model_name: local
    litellm_params:
      model: openai/qwen3
      api_base: http://127.0.0.1:{mock_port}/v1
      api_key: local
litellm_settings:
  drop_params: true
  request_timeout: 120
  telemetry: false
'''
    )
    log = (work / "litellm.log").open("w")
    env = dict(
        os.environ,
        LITELLM_LOCAL_MODEL_COST_MAP="True",
        DO_NOT_TRACK="True",
        LITELLM_LOG="ERROR",
        PYTHONDONTWRITEBYTECODE="1",
    )
    process = subprocess.Popen(
        [
            executable,
            "--config",
            str(config),
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--num_workers",
            "1",
            "--telemetry",
            "False",
        ],
        env=env,
        stdout=log,
        stderr=subprocess.STDOUT,
    )
    try:
        startup = wait_health(port, "/health/liveliness", process)
    except Exception:
        stop_failed_start(process, log)
        raise
    return Gateway("litellm", process, port, log), startup


def run_load(gateway, scale):
    nonstream_cases = {}
    for concurrency, base in CONCURRENCY_CASES:
        count = max(concurrency, int(base * scale))
        nonstream(
            port=gateway.port,
            total=min(8, concurrency),
            concurrency=concurrency,
        )
        nonstream_cases[str(concurrency)] = nonstream(
            gateway.port, count, concurrency
        )
    streaming = stream(gateway.port, max(16, int(512 * scale)), 16)
    return {"nonstream": nonstream_cases, "streaming": streaming}


def run_direct(mock_port, scale):
    direct_nonstream = {}
    for concurrency, base in CONCURRENCY_CASES:
        count = max(concurrency, int(base * scale))
        nonstream(mock_port, min(8, concurrency), concurrency)
        direct_nonstream[str(concurrency)] = nonstream(
            mock_port, count, concurrency
        )
    return {
        "nonstream": direct_nonstream,
        "streaming": stream(mock_port, max(16, int(512 * scale)), 16),
    }


def run_memory_test(gateway, mock, total):
    mock.stream_chunks = 4
    mock.stream_delay = 0
    before = stabilized_rss(gateway.process.pid)
    with RssSampler(gateway.process.pid) as sampler:
        result = stream(gateway.port, total, 32)
    after = stabilized_rss(gateway.process.pid)
    return {
        "requests": total,
        "before": before,
        "after": after,
        "rss_delta_kib": after["rss_kib"] - before["rss_kib"],
        "peak": sampler.summary(),
        "throughput_rps": result["rps"],
        "upstream": mock.counters(),
    }


def run_cancellation_test(gateway, mock, total):
    mock.stream_chunks = 100
    mock.stream_delay = 0.005
    before = stabilized_rss(gateway.process.pid)
    counters_before = mock.counters()
    with RssSampler(gateway.process.pid) as sampler:
        result = cancelled_streams(gateway.port, total, 32)
    after = stabilized_rss(gateway.process.pid)
    counters_after = mock.counters()
    return {
        "client_cancellations": total,
        "first_chunk_latency": result,
        "before": before,
        "after": after,
        "rss_delta_kib": after["rss_kib"] - before["rss_kib"],
        "peak": sampler.summary(),
        "upstream_in_flight_after_stabilization": counters_after["in_flight"],
        "upstream_cancelled_delta": (
            counters_after["cancelled_streams"]
            - counters_before["cancelled_streams"]
        ),
        "upstream_max_in_flight": counters_after["max_in_flight"],
    }


def run_cache_test(binary, mock_port, work, scale):
    gateway = None
    try:
        gateway, startup = start_rust(
            binary, mock_port, work, cache_enabled=True
        )
        idle = process_rss(gateway.process.pid)
        nonstream(gateway.port, 1, 1)  # Warm the fixed cache key; not measured.
        hits = nonstream(gateway.port, max(100, int(1000 * scale)), 1)
        with RssSampler(gateway.process.pid) as sampler:
            misses = nonstream(
                gateway.port,
                max(256, int(4096 * scale)),
                1,
                vary_payload=True,
            )
        resident = stabilized_rss(gateway.process.pid)
        return {
            "startup_ms": startup,
            "idle": idle,
            "hit": hits,
            "unique_miss_and_fill": misses,
            "configured_max_resident_bytes": 1048576,
            "cached_response_accounting_bytes": len(response_body())
            + len("application/json"),
            "resident_after_fill": resident,
            "process_rss_during_fill": sampler.summary(),
            "note": (
                "Cache hit/miss is a NexGate-only feature microbenchmark; "
                "LiteLLM cache remains disabled in the gateway comparison."
            ),
        }
    finally:
        if gateway is not None:
            gateway.stop()


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def litellm_version(executable):
    python = Path(executable).with_name("python")
    result = subprocess.run(
        [
            str(python),
            "-c",
            "import importlib.metadata; print(importlib.metadata.version('litellm'))",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout.strip()


def read_first(paths):
    for path in paths:
        try:
            value = Path(path).read_text().strip()
            if value:
                return value
        except OSError:
            pass
    return "unavailable"


def host_metadata():
    cpu_model = "unavailable"
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu_model = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    return {
        "platform": platform.platform(),
        "python": platform.python_version(),
        "cpu": cpu_model,
        "logical_cpus": os.cpu_count(),
        "cgroup_cpu_max": read_first(["/sys/fs/cgroup/cpu.max"]),
        "cpu_governor": read_first(
            ["/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"]
        ),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-binary", required=True)
    parser.add_argument("--litellm", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--work-dir", default="/tmp/nexgate-benchmark-work")
    parser.add_argument("--source-commit", required=True)
    parser.add_argument("--scale", type=float, default=1.0)
    parser.add_argument("--memory-streams", type=int, default=10000)
    parser.add_argument("--cancelled-streams", type=int, default=500)
    parser.add_argument("--skip-cache", action="store_true")
    args = parser.parse_args()
    if args.scale <= 0:
        parser.error("--scale must be positive")
    if args.memory_streams < 0 or args.cancelled_streams < 0:
        parser.error("stream counts must not be negative")

    work = Path(args.work_dir)
    work.mkdir(parents=True, exist_ok=True)
    output = Path(args.output)
    output.parent.mkdir(parents=True, exist_ok=True)
    mock = None
    mock_thread = None
    gateway = None
    report = {
        "schema_version": 1,
        "source_commit": args.source_commit,
        "command": [sys.executable, *sys.argv],
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "fixture": {
            "mock": "local-threaded-openai",
            "payload": PAYLOAD,
            "response_body_bytes": len(response_body()),
            "stream_chunks": 12,
            "stream_delay_ms": 2,
            "memory_stream_chunks": 4,
            "memory_stream_delay_ms": 0,
            "cancellation_stream_chunks": 100,
            "cancellation_stream_delay_ms": 5,
        },
        "host": host_metadata(),
        "versions": {
            "nexgate_sha256": sha256(args.rust_binary),
            "litellm": litellm_version(args.litellm),
        },
        "scale": args.scale,
        "gateways": {},
        "limitations": [
            "Single local host; no real provider network or model inference.",
            "Python threaded mock and Python load generator share the host CPUs.",
            "RSS is Linux /proc VmRSS for the gateway process and descendants.",
            "No allocator-count instrumentation; allocation counts are not measured.",
            "One sequential run per case, not a multi-host statistical study.",
        ],
    }
    try:
        mock, mock_thread = start_mock()
        mock_port = mock.server_address[1]
        print("RUN direct-mock", flush=True)
        report["direct"] = run_direct(mock_port, args.scale)
        if not args.skip_cache:
            print("RUN nexgate-cache", flush=True)
            report["nexgate_cache"] = run_cache_test(
                args.rust_binary, mock_port, work, args.scale
            )
        for name, starter in (
            ("nexgate-rust", start_rust),
            ("litellm", start_litellm),
        ):
            print(f"START {name}", flush=True)
            gateway, startup = starter(
                args.rust_binary if name == "nexgate-rust" else args.litellm,
                mock_port,
                work,
            )
            data = {
                "startup_ms": startup,
                "idle": process_rss(gateway.process.pid),
            }
            print(
                f"RUN {name} startup={startup:.1f}ms idle={data['idle']}",
                flush=True,
            )
            data.update(run_load(gateway, args.scale))
            if args.memory_streams:
                print(f"RUN {name} memory-streams", flush=True)
                data["memory_stream_test"] = run_memory_test(
                    gateway, mock, args.memory_streams
                )
            if args.cancelled_streams:
                print(f"RUN {name} cancelled-streams", flush=True)
                data["cancelled_stream_test"] = run_cancellation_test(
                    gateway, mock, args.cancelled_streams
                )
            mock.stream_chunks = 12
            mock.stream_delay = 0.002
            report["gateways"][name] = data
            gateway.stop()
            gateway = None
            print(f"DONE {name}", flush=True)
        report["status"] = "completed"
    except Exception as error:
        report["status"] = "failed"
        report["error"] = f"{type(error).__name__}: {error}"
        raise
    finally:
        if gateway is not None:
            gateway.stop()
        if mock is not None:
            stop_mock(mock, mock_thread)
        report["finished_utc"] = time.strftime(
            "%Y-%m-%dT%H:%M:%SZ", time.gmtime()
        )
        output.write_text(json.dumps(report, indent=2) + "\n")
        print(f"REPORT {output}", flush=True)


if __name__ == "__main__":
    main()

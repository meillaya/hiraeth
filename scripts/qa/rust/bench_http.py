#!/usr/bin/env python3
"""Repeatable HTTP latency/RSS benchmark for Hiraeth.

Each endpoint is measured against a fresh server process so allocator retention
from an earlier endpoint cannot contaminate the next measurement. The script
records p50/p95/p99 latency, response bytes, and the server's peak RSS sampled
from /proc while the requests run.

Usage:
    python3 scripts/qa/rust/bench_http.py \
        --binary rust/target/release/hiraeth \
        --db tmp/prod-migrated.db \
        --site artifacts/qa/rust/export-prod-live \
        --mode static \
        --output artifacts/perf/before-static.json

The output is JSON so before/after runs can be compared mechanically by
``check_perf.py``.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

DEFAULT_PATHS = [
    "/",
    "/browse",
    "/search",
    "/publishers",
    "/publishers/new-directions",
    "/books/new-directions-crossings",
    "/catalog.json",
    "/api/v1/books?page_size=100",
    "/api/v1/publishers/new-directions",
    "/api/v1/series?page_size=24",
]


@dataclass
class Sample:
    path: str
    requests: int = 0
    errors: int = 0
    latency_ms: list[float] = field(default_factory=list)
    bytes_last: int = 0
    statuses: list[int] = field(default_factory=list)
    peak_rss_kib: int = 0
    warm_rss_kib: int = 0


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def read_rss_kib(pid: int) -> int:
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1])
    except (FileNotFoundError, ProcessLookupError, ValueError):
        return 0
    return 0


def wait_for_health(port: int, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            connection.request("GET", "/health")
            response = connection.getresponse()
            response.read()
            connection.close()
            if response.status == 200:
                return
        except OSError:
            pass
        time.sleep(0.03)
    raise RuntimeError(f"server on port {port} did not become healthy")


class RssPoller:
    def __init__(self, pid: int, interval: float = 0.005) -> None:
        self.pid = pid
        self.interval = interval
        self.peak = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self) -> None:
        while not self._stop.is_set():
            self.peak = max(self.peak, read_rss_kib(self.pid))
            time.sleep(self.interval)

    def baseline(self) -> int:
        return read_rss_kib(self.pid)

    def stop(self) -> int:
        self._stop.set()
        self._thread.join(timeout=1)
        return max(self.peak, read_rss_kib(self.pid))


def request_once(port: int, path: str, timeout: float) -> tuple[int, int]:
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        connection.request(
            "GET",
            path,
            headers={"Accept-Encoding": "gzip", "Connection": "keep-alive"},
        )
        response = connection.getresponse()
        body = response.read()
        return response.status, len(body)
    finally:
        connection.close()


def run_one(
    binary: Path,
    db: Path,
    site: Path,
    mode: str,
    path: str,
    requests: int,
    warmup: int,
    timeout: float,
    extra_env: dict[str, str],
) -> Sample:
    port = free_port()
    env = dict(os.environ)
    env["HIRAETH_STATIC_FIRST"] = "true" if mode == "static" else "false"
    env.setdefault("HIRAETH_COVER_CACHE_ROOT", "priv/static/covers/cache")
    env.update(extra_env)
    process = subprocess.Popen(
        [
            str(binary),
            "serve",
            "--db",
            str(db),
            "--site",
            str(site),
            "--port",
            str(port),
        ],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        cwd=Path.cwd(),
    )
    sample = Sample(path=path)
    try:
        wait_for_health(port, 10)
        for _ in range(warmup):
            try:
                request_once(port, path, timeout)
            except OSError:
                break
        poller = RssPoller(process.pid)
        sample.warm_rss_kib = poller.baseline()
        for _ in range(requests):
            started = time.perf_counter()
            try:
                status, size = request_once(port, path, timeout)
            except OSError:
                sample.errors += 1
                continue
            elapsed_ms = (time.perf_counter() - started) * 1000
            sample.requests += 1
            sample.statuses.append(status)
            sample.bytes_last = size
            sample.latency_ms.append(elapsed_ms)
        sample.peak_rss_kib = poller.stop()
    finally:
        process.send_signal(signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        stderr = process.stderr.read().decode("utf-8", "replace") if process.stderr else ""
        if stderr.strip():
            print(stderr.strip(), file=sys.stderr)
    sample.latency_ms.sort()
    return sample


def summarize(sample: Sample) -> dict:
    if sample.latency_ms:
        values = sample.latency_ms
        p50 = statistics.median(values)
        p95 = values[min(len(values) - 1, int(len(values) * 0.95))]
        p99 = values[min(len(values) - 1, int(len(values) * 0.99))]
        maximum = values[-1]
    else:
        p50 = p95 = p99 = maximum = 0.0
    return {
        "path": sample.path,
        "requests": sample.requests,
        "errors": sample.errors,
        "status_codes": sorted(set(sample.statuses)),
        "bytes_last": sample.bytes_last,
        "p50_ms": round(p50, 4),
        "p95_ms": round(p95, 4),
        "p99_ms": round(p99, 4),
        "max_ms": round(maximum, 4),
        "warm_rss_kib": sample.warm_rss_kib,
        "peak_rss_kib": sample.peak_rss_kib,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("rust/target/release/hiraeth"))
    parser.add_argument("--db", type=Path, required=True)
    parser.add_argument("--site", type=Path, required=True)
    parser.add_argument("--mode", choices=["static", "dynamic"], required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--requests", type=int, default=50)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--path", action="append", default=[], help="override paths")
    parser.add_argument(
        "--env",
        action="append",
        default=[],
        metavar="KEY=VALUE",
        help="extra server environment entries",
    )
    args = parser.parse_args(argv)

    if not args.binary.is_file():
        parser.error(f"binary not found: {args.binary}")
    if not args.db.is_file():
        parser.error(f"database not found: {args.db}")
    if not args.site.is_dir():
        parser.error(f"site directory not found: {args.site}")

    extra_env: dict[str, str] = {}
    for item in args.env:
        key, _, value = item.partition("=")
        extra_env[key] = value

    paths = args.path or DEFAULT_PATHS
    results = []
    for path in paths:
        print(f"[{args.mode}] {path}", file=sys.stderr)
        sample = run_one(
            args.binary,
            args.db,
            args.site,
            args.mode,
            path,
            args.requests,
            args.warmup,
            args.timeout,
            extra_env,
        )
        results.append(summarize(sample))

    payload = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "mode": args.mode,
        "db": str(args.db),
        "site": str(args.site),
        "requests_per_path": args.requests,
        "paths": results,
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(payload, indent=2, sort_keys=True))
    failures = sum(1 for item in results if item["errors"] or item["requests"] == 0)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Local latency profile of ish's per-run overhead (a local tool, not a CI gate).

It starts a stub OpenAI-compatible chat-completions server on 127.0.0.1 that answers instantly with a fixed final
answer, then runs one agent per ish build against it. For every run the overhead is

    overhead = wall time of one agent run - the stub's own handling time of that run's request(s)

Each build runs WARMUP warm-up runs (not reported) and then RUNS measured runs; the report gives the median and the p95
(nearest rank) of the overhead in milliseconds, for both builds and their difference (candidate - baseline).

Build specs (--baseline, --candidate):
    pypi:ish-harness==0.2.0   a published release, installed into a temporary venv (the default baseline)
    local                     the Python SDK of this tree, built by build_wheel.py (cargo build -p ish-core --release,
                              then uv build --wheel) and installed into a temporary venv (the default candidate)
    wheel:PATH                a prebuilt wheel, installed into a temporary venv
    path:DIR[:LIBRARY]        no install: DIR holds the `ish` package (for example sdks/python/src) and LIBRARY is the
                              libish_core file to load (ISH_NATIVE_LIBRARY) when DIR does not bundle one
`--sdk-path DIR` is shorthand for `--candidate path:DIR`; `--baseline-sdk-path DIR` for the baseline.
The standard library is all this script needs; the venvs it makes hold only the ish build.

Examples:
    python3 scripts/latency_profile.py --out latency.json
    python3 scripts/latency_profile.py --quick --candidate path:sdks/python/src:target/release/libish_core.dylib --out /tmp/l.json
    python3 scripts/latency_profile.py --connect-timeout 5 --out latency-connect.json

Set CARGO_TARGET_DIR / CARGO_BUILD_JOBS in the environment to steer the `local` build.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPORT_VERSION = 1
DEFAULT_WARMUP = 20
DEFAULT_RUNS = 200
QUICK_WARMUP = 3
QUICK_RUNS = 10
DEFAULT_BASELINE = "pypi:ish-harness==0.2.0"
DEFAULT_CANDIDATE = "local"
ANSWER = "done"
MODEL = "stub-model"
USAGE = {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
ROOT = Path(__file__).resolve().parent.parent

# --------------------------------------------------------------------------------------------------------- statistics


def percentile(values: list[float], fraction: float) -> float:
    """Nearest-rank percentile: the smallest value with at least `fraction` of the sample at or below it."""
    if not values:
        raise ValueError("no values")
    if not 0 < fraction <= 1:
        raise ValueError("fraction must be in (0, 1]")
    ordered = sorted(values)
    return ordered[max(math.ceil(fraction * len(ordered)), 1) - 1]


def summarize(values: list[float]) -> dict:
    """Median, p95, mean, min and max of the samples, in the samples' unit."""
    if not values:
        raise ValueError("no values")
    return {
        "count": len(values),
        "median_ms": statistics.median(values),
        "p95_ms": percentile(values, 0.95),
        "mean_ms": statistics.fmean(values),
        "min_ms": min(values),
        "max_ms": max(values),
    }


def overheads(wall_ms: list[float], stub_ms: list[float]) -> list[float]:
    if len(wall_ms) != len(stub_ms):
        raise ValueError("wall and stub samples differ in length")
    return [wall - stub for wall, stub in zip(wall_ms, stub_ms)]


def difference(baseline: dict, candidate: dict) -> dict:
    """candidate - baseline for the reported statistics (negative: the candidate is faster)."""
    return {key: candidate[key] - baseline[key] for key in ("median_ms", "p95_ms", "mean_ms")}


# ------------------------------------------------------------------------------------------------------- stub server


class Stub:
    """An OpenAI-compatible chat-completions endpoint that answers instantly with a fixed final answer.

    Besides POST .../chat/completions it serves two control routes used by the profiler between runs:
    POST /_stub/reset clears the handling-time counter, GET /_stub/stats returns {"requests", "handling_ms"}.
    """

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.requests = 0
        self.handling_ns = 0
        stub = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            # Headers and body are two small writes: with Nagle on, the second waits for the client's delayed ACK (about 40 ms),
            # which would be counted as overhead and hide the difference between the builds.
            disable_nagle_algorithm = True

            def log_message(self, *args) -> None:  # silence the access log
                pass

            def _send(self, status: int, body: bytes, content_type: str = "application/json") -> None:
                self.send_response(status)
                self.send_header("content-type", content_type)
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()

            def do_GET(self) -> None:
                if self.path == "/_stub/stats":
                    self._send(200, json.dumps(stub.stats()).encode())
                else:
                    self._send(404, b'{"error":"not found"}')

            def do_POST(self) -> None:
                length = int(self.headers.get("content-length") or 0)
                raw = self.rfile.read(length) if length else b""
                if self.path == "/_stub/reset":
                    stub.reset()
                    self._send(200, b"{}")
                    return
                if not self.path.rstrip("/").endswith("/chat/completions"):
                    self._send(404, b'{"error":"not found"}')
                    return
                started = time.perf_counter_ns()
                try:
                    request = json.loads(raw or b"{}")
                except ValueError:
                    self._send(400, b'{"error":"bad json"}')
                    return
                if request.get("stream"):
                    body, content_type = stub.stream_body(), "text/event-stream"
                else:
                    body, content_type = stub.completion_body(), "application/json"
                self._send(200, body, content_type)
                stub.record(time.perf_counter_ns() - started)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def port(self) -> int:
        return self.server.server_address[1]

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}/v1"

    @property
    def control_url(self) -> str:
        return f"http://127.0.0.1:{self.port}/_stub"

    def start(self) -> "Stub":
        self.thread.start()
        return self

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

    def __enter__(self) -> "Stub":
        return self.start()

    def __exit__(self, *exc) -> None:
        self.stop()

    def reset(self) -> None:
        with self.lock:
            self.requests = 0
            self.handling_ns = 0

    def record(self, nanoseconds: int) -> None:
        with self.lock:
            self.requests += 1
            self.handling_ns += nanoseconds

    def stats(self) -> dict:
        with self.lock:
            return {"requests": self.requests, "handling_ms": self.handling_ns / 1e6}

    @staticmethod
    def completion_body() -> bytes:
        return json.dumps(
            {
                "id": "stub-1",
                "object": "chat.completion",
                "created": 0,
                "model": MODEL,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": ANSWER}, "finish_reason": "stop"}],
                "usage": USAGE,
            }
        ).encode()

    @staticmethod
    def stream_body() -> bytes:
        def chunk(delta: dict, finish: str | None, usage: dict | None = None) -> bytes:
            payload = {
                "id": "stub-1",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": MODEL,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}] if usage is None else [],
            }
            if usage is not None:
                payload["usage"] = usage
            return b"data: " + json.dumps(payload).encode() + b"\n\n"

        return (
            chunk({"role": "assistant", "content": ANSWER}, None)
            + chunk({}, "stop")
            + chunk({}, None, USAGE)
            + b"data: [DONE]\n\n"
        )


def stub_call(url: str, method: str = "GET") -> dict:
    request = urllib.request.Request(url, method=method, data=b"" if method == "POST" else None)
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.loads(response.read() or b"{}")


# ------------------------------------------------------------------------------------------------------------ worker


def model_config(base_url: str, connect_timeout: float | None) -> dict:
    config = {"provider": "openai_chat", "model": MODEL, "base_url": base_url, "api_key": "stub-key"}
    if connect_timeout is not None:
        config["connect_timeout"] = connect_timeout
    return config


def run_worker(args: argparse.Namespace) -> int:
    """Runs inside the interpreter that has the ish build: warm up, measure, print one JSON object on stdout."""
    import ish  # noqa: PLC0415 - imported here so the parent never needs it

    agent = ish.Agent(model_config=model_config(args.base_url, args.connect_timeout))
    reset_url, stats_url = args.control_url + "/reset", args.control_url + "/stats"
    wall_ms: list[float] = []
    stub_ms: list[float] = []
    for index in range(args.warmup + args.runs):
        stub_call(reset_url, "POST")
        started = time.perf_counter_ns()
        response = agent.run("hello")
        elapsed = (time.perf_counter_ns() - started) / 1e6
        if getattr(response, "content", None) != ANSWER:
            raise SystemExit(f"unexpected agent answer: {getattr(response, 'content', response)!r}")
        stats = stub_call(stats_url)
        if index >= args.warmup:
            wall_ms.append(elapsed)
            stub_ms.append(stats["handling_ms"])
    try:
        from importlib.metadata import version  # noqa: PLC0415

        build_version = version("ish-harness")
    except Exception:  # a source tree on PYTHONPATH has no installed metadata
        build_version = getattr(ish, "__version__", None)
    print(json.dumps({"version": build_version, "wall_ms": wall_ms, "stub_ms": stub_ms}))
    return 0


# ------------------------------------------------------------------------------------------------------ build setup


class Build:
    """One ish build: the interpreter that runs the worker and the environment it needs."""

    def __init__(self, label: str, spec: str, python: str, env: dict, description: str) -> None:
        self.label, self.spec, self.python, self.env, self.description = label, spec, python, env, description


def make_venv(directory: Path, python: str) -> str:
    subprocess.run([python, "-m", "venv", str(directory)], check=True)
    return str(directory / ("Scripts" if os.name == "nt" else "bin") / ("python.exe" if os.name == "nt" else "python"))


def pip_install(venv_python: str, *arguments: str) -> None:
    subprocess.run([venv_python, "-m", "pip", "install", "--quiet", "--disable-pip-version-check", *arguments], check=True)


def build_local_wheel(out_dir: Path) -> Path:
    """The tree's normal wheel build (build_wheel.py: cargo build -p ish-core --release, then uv build --wheel)."""
    subprocess.run([sys.executable, str(ROOT / "build_wheel.py"), "--out-dir", str(out_dir)], check=True, cwd=ROOT)
    wheels = sorted(out_dir.glob("ish_harness-*.whl"))
    if not wheels:
        raise SystemExit(f"build_wheel.py produced no wheel in {out_dir}")
    return wheels[-1]


def prepare(label: str, spec: str, work: Path, python: str) -> Build:
    kind, _, rest = spec.partition(":")
    env = dict(os.environ)
    env.pop("PYTHONPATH", None)
    env.pop("ISH_NATIVE_LIBRARY", None)
    if spec == "local":
        wheel = build_local_wheel(work / f"{label}-wheel")
        venv_python = make_venv(work / f"{label}-venv", python)
        pip_install(venv_python, str(wheel))
        return Build(label, spec, venv_python, env, f"local build {wheel.name}")
    if kind == "pypi" and rest:
        venv_python = make_venv(work / f"{label}-venv", python)
        pip_install(venv_python, rest)
        return Build(label, spec, venv_python, env, f"PyPI {rest}")
    if kind == "wheel" and rest:
        venv_python = make_venv(work / f"{label}-venv", python)
        pip_install(venv_python, str(Path(rest).resolve()))
        return Build(label, spec, venv_python, env, f"wheel {Path(rest).name}")
    if kind == "path" and rest:
        directory, library = split_path_spec(rest)
        env["PYTHONPATH"] = str(Path(directory).resolve())
        if library:
            env["ISH_NATIVE_LIBRARY"] = str(Path(library).resolve())
        return Build(label, spec, sys.executable, env, f"source tree {directory}")
    raise SystemExit(f"unknown build spec {spec!r} (pypi:REQ, local, wheel:PATH, path:DIR[:LIBRARY])")


def split_path_spec(rest: str, windows: bool = os.name == "nt") -> tuple[str, str]:
    """DIR and LIBRARY of `path:DIR[:LIBRARY]`; on Windows the colon of a drive letter is part of its path."""
    drive = r"(?:[A-Za-z]:(?=[\\/]))?" if windows else ""
    directory, library = re.fullmatch(rf"({drive}[^:]*):?(.*)", rest, re.DOTALL).groups()
    return directory, library


def measure(build: Build, stub: Stub, warmup: int, runs: int, connect_timeout: float | None) -> dict:
    command = [
        build.python, str(Path(__file__).resolve()), "worker",
        "--base-url", stub.base_url, "--control-url", stub.control_url,
        "--warmup", str(warmup), "--runs", str(runs),
    ]  # fmt: skip
    if connect_timeout is not None:
        command += ["--connect-timeout", str(connect_timeout)]
    done = subprocess.run(command, env=build.env, capture_output=True, text=True)
    if done.returncode != 0:
        raise SystemExit(f"the {build.label} worker failed ({build.description}):\n{done.stdout}\n{done.stderr}")
    data = json.loads(done.stdout.strip().splitlines()[-1])
    per_run = overheads(data["wall_ms"], data["stub_ms"])
    return {
        "label": build.label,
        "spec": build.spec,
        "description": build.description,
        "ish_version": data.get("version"),
        "warmup_runs": warmup,
        "measured_runs": runs,
        "overhead": summarize(per_run),
        "wall": summarize(data["wall_ms"]),
        "stub": summarize(data["stub_ms"]),
    }


def build_report(baseline: dict, candidate: dict, args: argparse.Namespace) -> dict:
    return {
        "report_version": REPORT_VERSION,
        "metric": "per-run overhead in ms: wall time of one agent run minus the stub's handling time",
        "percentile_method": "nearest rank",
        "created_unix": int(time.time()),
        "machine": {"system": platform.system(), "machine": platform.machine(), "python": platform.python_version()},
        "settings": {
            "warmup_runs": args.warmup,
            "measured_runs": args.runs,
            "connect_timeout": args.connect_timeout,
            "quick": args.quick,
        },
        "baseline": baseline,
        "candidate": candidate,
        "difference": difference(baseline["overhead"], candidate["overhead"]),
    }


def format_report(report: dict) -> str:
    lines = [
        f"per-run overhead (ms), {report['settings']['measured_runs']} runs after "
        f"{report['settings']['warmup_runs']} warm-up, connect_timeout={report['settings']['connect_timeout']}"
    ]
    for side in ("baseline", "candidate"):
        entry = report[side]
        o = entry["overhead"]
        lines.append(f"  {side:<9} {entry['description']:<40} median {o['median_ms']:8.3f}  p95 {o['p95_ms']:8.3f}")
    d = report["difference"]
    lines.append(f"  {'difference':<9} {'(candidate - baseline)':<40} median {d['median_ms']:+8.3f}  p95 {d['p95_ms']:+8.3f}")
    return "\n".join(lines)


# ----------------------------------------------------------------------------------------------------------- driver


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command")
    worker = sub.add_parser("worker", help=argparse.SUPPRESS)
    worker.add_argument("--base-url", required=True)
    worker.add_argument("--control-url", required=True)
    worker.add_argument("--warmup", type=int, required=True)
    worker.add_argument("--runs", type=int, required=True)
    worker.add_argument("--connect-timeout", type=float)
    parser.add_argument("--out", type=Path, help="write the JSON report here")
    parser.add_argument("--warmup", type=int, help=f"warm-up runs per build (default {DEFAULT_WARMUP}, quick {QUICK_WARMUP})")
    parser.add_argument("--runs", type=int, help=f"measured runs per build (default {DEFAULT_RUNS}, quick {QUICK_RUNS})")
    parser.add_argument("--quick", action="store_true", help=f"{QUICK_WARMUP} warm-up and {QUICK_RUNS} measured runs")
    parser.add_argument("--baseline", default=DEFAULT_BASELINE, help="build spec of the baseline (default %(default)s)")
    parser.add_argument("--candidate", default=DEFAULT_CANDIDATE, help="build spec of the candidate (default %(default)s)")
    parser.add_argument("--sdk-path", help="shorthand for --candidate path:DIR[:LIBRARY]")
    parser.add_argument("--baseline-sdk-path", help="shorthand for --baseline path:DIR[:LIBRARY]")
    parser.add_argument("--connect-timeout", type=float, help="set the caller connect timeout (seconds) on the model configuration")
    parser.add_argument("--python", default=sys.executable, help="interpreter that makes the temporary venvs")
    args = parser.parse_args(argv)
    if args.command == "worker":
        return args
    if args.sdk_path:
        args.candidate = f"path:{args.sdk_path}"
    if args.baseline_sdk_path:
        args.baseline = f"path:{args.baseline_sdk_path}"
    if args.warmup is None:
        args.warmup = QUICK_WARMUP if args.quick else DEFAULT_WARMUP
    if args.runs is None:
        args.runs = QUICK_RUNS if args.quick else DEFAULT_RUNS
    if args.warmup < 0 or args.runs < 1:
        parser.error("--warmup must be >= 0 and --runs >= 1")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.command == "worker":
        return run_worker(args)
    work = Path(tempfile.mkdtemp(prefix="ish-latency-"))
    try:
        # Both builds are prepared first, then measured one after the other in the same session on the same machine.
        baseline_build = prepare("baseline", args.baseline, work, args.python)
        candidate_build = prepare("candidate", args.candidate, work, args.python)
        with Stub() as stub:
            baseline = measure(baseline_build, stub, args.warmup, args.runs, args.connect_timeout)
            candidate = measure(candidate_build, stub, args.warmup, args.runs, args.connect_timeout)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    report = build_report(baseline, candidate, args)
    print(format_report(report))
    if args.out:
        args.out.write_text(json.dumps(report, indent=2) + "\n")
        print(f"report written to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

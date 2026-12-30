"""Tests of scripts/latency_profile.py: the stub server, the statistics and the report (127.0.0.1 only, no real model)."""

import importlib.util
import json
import sys
import textwrap
import urllib.request
from pathlib import Path

import pytest

SCRIPT = Path(__file__).with_name("latency_profile.py")
spec = importlib.util.spec_from_file_location("latency_profile", SCRIPT)
lp = importlib.util.module_from_spec(spec)
sys.modules["latency_profile"] = lp
spec.loader.exec_module(lp)


def post(url, body):
    request = urllib.request.Request(url, data=json.dumps(body).encode(), headers={"content-type": "application/json"})
    with urllib.request.urlopen(request, timeout=10) as response:
        return response.status, response.headers.get("content-type"), response.read()


# ---- the stub server


def test_the_stub_answers_a_completion_with_a_final_answer_and_usage():
    with lp.Stub() as stub:
        status, content_type, raw = post(stub.base_url + "/chat/completions", {"model": "m", "messages": []})
    body = json.loads(raw)
    assert status == 200 and content_type == "application/json"
    assert body["choices"][0]["message"] == {"role": "assistant", "content": "done"}
    assert body["choices"][0]["finish_reason"] == "stop"
    assert body["usage"] == {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}


def test_the_stub_streams_the_same_answer_as_server_sent_events():
    with lp.Stub() as stub:
        status, content_type, raw = post(stub.base_url + "/chat/completions", {"stream": True})
    assert status == 200 and content_type == "text/event-stream"
    events = [line[6:] for line in raw.decode().splitlines() if line.startswith("data: ")]
    assert events[-1] == "[DONE]"
    chunks = [json.loads(event) for event in events[:-1]]
    assert chunks[0]["choices"][0]["delta"]["content"] == "done"
    assert chunks[1]["choices"][0]["finish_reason"] == "stop"
    assert chunks[-1]["usage"]["total_tokens"] == 7


def test_the_stub_counts_its_handling_time_and_resets():
    with lp.Stub() as stub:
        assert lp.stub_call(stub.control_url + "/stats") == {"requests": 0, "handling_ms": 0.0}
        post(stub.base_url + "/chat/completions", {})
        post(stub.base_url + "/chat/completions", {})
        stats = lp.stub_call(stub.control_url + "/stats")
        assert stats["requests"] == 2 and stats["handling_ms"] > 0
        lp.stub_call(stub.control_url + "/reset", "POST")
        assert lp.stub_call(stub.control_url + "/stats") == {"requests": 0, "handling_ms": 0.0}


def test_the_stub_refuses_other_paths():
    with lp.Stub() as stub:
        with pytest.raises(urllib.error.HTTPError) as caught:
            post(stub.base_url + "/other", {})
    assert caught.value.code == 404


# ---- the statistics


def test_the_median_and_p95_of_fixed_inputs():
    values = [float(n) for n in range(1, 101)]  # 1..100
    summary = lp.summarize(values)
    assert summary["median_ms"] == 50.5
    assert summary["p95_ms"] == 95.0
    assert summary["mean_ms"] == 50.5 and summary["min_ms"] == 1.0 and summary["max_ms"] == 100.0
    assert summary["count"] == 100


def test_the_percentile_is_nearest_rank_and_ignores_input_order():
    assert lp.percentile([5.0, 1.0, 3.0], 0.5) == 3.0
    assert lp.percentile([10.0], 0.95) == 10.0
    assert lp.percentile([1.0, 2.0, 3.0, 4.0], 0.95) == 4.0
    assert lp.percentile([1.0, 2.0, 3.0, 4.0], 0.25) == 1.0


def test_an_empty_sample_or_bad_fraction_is_refused():
    with pytest.raises(ValueError):
        lp.summarize([])
    with pytest.raises(ValueError):
        lp.percentile([1.0], 0)


def test_the_overhead_is_wall_time_minus_stub_time():
    assert lp.overheads([10.0, 12.5], [1.0, 2.5]) == [9.0, 10.0]
    with pytest.raises(ValueError):
        lp.overheads([1.0], [])


def test_the_difference_is_candidate_minus_baseline():
    baseline = {"median_ms": 5.0, "p95_ms": 8.0, "mean_ms": 6.0}
    candidate = {"median_ms": 4.0, "p95_ms": 9.5, "mean_ms": 6.0}
    assert lp.difference(baseline, candidate) == {"median_ms": -1.0, "p95_ms": 1.5, "mean_ms": 0.0}


# ---- the quick mode and the report, end to end against a tiny fake `ish` package (no native library)

FAKE_ISH = textwrap.dedent(
    """
    import json, urllib.request

    class _Response:
        def __init__(self, content):
            self.content = content

    class Agent:
        def __init__(self, model_config):
            self.config = model_config

        def run(self, prompt):
            body = json.dumps({"model": self.config["model"], "messages": [{"role": "user", "content": prompt}]}).encode()
            request = urllib.request.Request(self.config["base_url"] + "/chat/completions", data=body, headers={"content-type": "application/json"})
            with urllib.request.urlopen(request, timeout=10) as response:
                return _Response(json.loads(response.read())["choices"][0]["message"]["content"])
    """
)


@pytest.fixture
def fake_sdk(tmp_path):
    package = tmp_path / "sdk" / "ish"
    package.mkdir(parents=True)
    (package / "__init__.py").write_text(FAKE_ISH)
    return str(tmp_path / "sdk")


def run_main(fake_sdk, out, *extra):
    return lp.main(["--quick", "--baseline-sdk-path", fake_sdk, "--sdk-path", fake_sdk, "--out", str(out), *extra])


def test_quick_mode_writes_a_report_with_the_documented_fields(fake_sdk, tmp_path, capsys):
    out = tmp_path / "report.json"
    assert run_main(fake_sdk, out) == 0
    report = json.loads(out.read_text())
    assert report["report_version"] == 1
    assert report["percentile_method"] == "nearest rank"
    assert report["settings"] == {"warmup_runs": 3, "measured_runs": 10, "connect_timeout": None, "quick": True}
    assert set(report["machine"]) == {"system", "machine", "python"}
    for side in ("baseline", "candidate"):
        entry = report[side]
        assert {"label", "spec", "description", "ish_version", "warmup_runs", "measured_runs", "overhead", "wall", "stub"} <= set(entry)
        assert entry["measured_runs"] == 10 and entry["overhead"]["count"] == 10
        assert set(entry["overhead"]) == {"count", "median_ms", "p95_ms", "mean_ms", "min_ms", "max_ms"}
        assert entry["overhead"]["median_ms"] > 0 and entry["overhead"]["p95_ms"] >= entry["overhead"]["median_ms"]
        assert entry["stub"]["median_ms"] >= 0
    expected = report["candidate"]["overhead"]["median_ms"] - report["baseline"]["overhead"]["median_ms"]
    assert report["difference"]["median_ms"] == pytest.approx(expected)
    printed = capsys.readouterr().out
    assert "baseline" in printed and "candidate" in printed and "difference" in printed


def test_warmup_and_run_counts_are_configurable(fake_sdk, tmp_path):
    out = tmp_path / "report.json"
    assert run_main(fake_sdk, out, "--warmup", "1", "--runs", "4") == 0
    report = json.loads(out.read_text())
    assert report["settings"]["warmup_runs"] == 1 and report["settings"]["measured_runs"] == 4
    assert report["candidate"]["overhead"]["count"] == 4


def test_connect_timeout_reaches_the_model_configuration(fake_sdk, tmp_path):
    assert lp.model_config("http://x/v1", None).get("connect_timeout") is None
    assert lp.model_config("http://x/v1", 5.0)["connect_timeout"] == 5.0
    out = tmp_path / "report.json"
    assert run_main(fake_sdk, out, "--connect-timeout", "5") == 0
    assert json.loads(out.read_text())["settings"]["connect_timeout"] == 5.0


def test_defaults_are_the_published_baseline_and_a_local_candidate():
    args = lp.parse_args([])
    assert (args.baseline, args.candidate) == ("pypi:ish-harness==0.2.0", "local")
    assert (args.warmup, args.runs) == (20, 200)
    quick = lp.parse_args(["--quick"])
    assert (quick.warmup, quick.runs) == (3, 10)


def test_an_unknown_build_spec_is_refused(tmp_path):
    with pytest.raises(SystemExit):
        lp.prepare("baseline", "bogus", tmp_path, sys.executable)


@pytest.mark.parametrize(
    ("rest", "windows", "expected"),
    [
        ("sdks/python/src", False, ("sdks/python/src", "")),
        ("src:target/libish_core.so", False, ("src", "target/libish_core.so")),
        ("a:/lib/libish_core.so", False, ("a", "/lib/libish_core.so")),
        (r"C:\ish\src", True, (r"C:\ish\src", "")),
        (r"C:\ish\src:D:\lib\ish_core.dll", True, (r"C:\ish\src", r"D:\lib\ish_core.dll")),
        ("c:/ish/src:ish_core.dll", True, ("c:/ish/src", "ish_core.dll")),
        (r"src:D:\lib\ish_core.dll", True, ("src", r"D:\lib\ish_core.dll")),
    ],
)
def test_a_path_spec_keeps_a_drive_letter_with_its_path(rest, windows, expected):
    assert lp.split_path_spec(rest, windows) == expected

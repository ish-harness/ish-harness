"""The tour runner's extraction, substitution and comparison, which need no SDK: the program files are the document's
blocks, every external name is rewritten to a local stand-in, and the output comparison masks only what is volatile."""

import os
import subprocess
import sys
from pathlib import Path

import pytest

TOUR = Path(__file__).resolve().parents[1] / "tour"
sys.path.insert(0, str(TOUR))

import run_tour as rt  # noqa: E402

BLOCKS = rt.extract_blocks(rt.DOC.read_text(encoding="utf-8"))
URLS = {"example": "http://127.0.0.1:1/example", "a2a": "http://127.0.0.1:1/a2a"}


def test_the_document_has_one_program_per_language():
    assert sorted(BLOCKS) == sorted(rt.LANGS)
    assert "class Tour" in BLOCKS["java"] and "async fn main" in BLOCKS["rust"] and "package main" in BLOCKS["go"]


def test_program_files_are_the_documents_blocks():
    assert rt.check_sources(BLOCKS, extract=False) == []


@pytest.mark.parametrize("language", rt.LANGS)
def test_every_external_name_is_rewritten(language):
    source = rt.substitute(language, BLOCKS[language], URLS)
    assert "https://example.com" not in source and "https://agents.example.com" not in source and "8787" not in source
    assert URLS["a2a"] in source and URLS["example"] in source
    assert source != BLOCKS[language]


def test_a_changed_document_is_not_silently_accepted():
    with pytest.raises(SystemExit):
        rt.substitute("python", BLOCKS["python"].replace("8787", "9"), URLS)


def test_the_npx_shim_starts_the_mcp_fixture(tmp_path):
    rt.write_npx_shim(tmp_path)
    assert (tmp_path / "npx.cmd").read_text().startswith("@echo off")
    if sys.platform == "win32":
        pytest.skip("POSIX shim")
    request = '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}\n'
    done = subprocess.run([str(tmp_path / "npx"), "-y", "mcp-server-time"], input=request, text=True, capture_output=True, timeout=30,
                          env={**os.environ, "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"]})
    assert "ish-conformance" in done.stdout


def test_fixtures_hold_what_the_tour_reads(tmp_path):
    rt.write_fixtures(tmp_path)
    for relative in ("skills/data-analyst/SKILL.md", "docs/guide.md", "AGENTS.md"):
        assert (tmp_path / relative).is_file()
    assert "./skills" in BLOCKS["python"] and "data-analyst" in BLOCKS["python"]


def test_go_native_modules_are_added_to_go_mod(tmp_path, monkeypatch):
    sdk = tmp_path / "sdks/go"
    sdk.mkdir(parents=True)
    (sdk / "go.mod").write_text("module m\n\nreplace (\n\texample.com/native/linux => ./native/linux\n)\n")
    work = tmp_path / "work"
    work.mkdir()
    (work / "go.mod").write_text("module tour\n\n// @NATIVE@ note\n")
    monkeypatch.setattr(rt, "ROOT", tmp_path)
    rt.go_mod_with_natives(work)
    text = (work / "go.mod").read_text()
    assert "replace example.com/native/linux =>" in text and "require example.com/native/linux v0.0.0" in text


def test_mask_hides_only_what_is_volatile(tmp_path):
    text = f"saved {tmp_path}/ish.db at 127.0.0.1:4521 id 123e4567-e89b-12d3-a456-426614174000 t 2026-12-18T10:00:00Z ok 42"
    masked = rt.mask(text, [tmp_path])
    assert masked == "saved <tmp> at <addr> id <uuid> t <time> ok 42"


def test_compare_is_byte_identical_after_masking(tmp_path):
    same = {"python": '{"a":1,"b":"x"}\nhello\n', "go": '{"a":1,"b":"x"}\nhello\n'}
    assert rt.compare(same, []) == []
    masked = {"python": f"{tmp_path}/a 127.0.0.1:1\n", "go": f"{tmp_path}/a 127.0.0.1:2\n"}
    assert rt.compare(masked, [tmp_path]) == []


def test_compare_has_no_loose_mode():
    assert rt.compare({"python": "{'a': 1}\n", "go": '{"a":1}\n'}, [])
    assert rt.compare({"python": '{"a":1,"b":2}\n', "go": '{"b":2,"a":1}\n'}, [])
    assert rt.compare({"python": "a 1\n", "go": "a 2\n"}, [])
    assert rt.compare({"python": "a\nb\n", "go": "a\n"}, [])
    assert rt.compare({"python": "null\n", "go": "None\n"}, [])
    assert not hasattr(rt, "words")
    assert "--exact" not in rt.__doc__


def test_the_tripwire_records_a_connection_to_a_non_loopback_address_and_lets_loopback_pass():
    import time

    trap = rt.Tripwire()
    code = (
        "import os, urllib.request\n"
        "urllib.request.urlopen('http://127.0.0.1:%d/ok', timeout=2)\n"  # loopback: not proxied, must not reach the trap
        "try:\n    urllib.request.urlopen('http://example.invalid/x', timeout=2)\nexcept Exception:\n    pass\n"
    )
    import http.server
    import threading

    class Ok(http.server.BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Ok)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        subprocess.run([sys.executable, "-c", code % server.server_address[1]], env={**os.environ, **trap.environment()}, check=True, timeout=30)
        time.sleep(0.3)
    finally:
        server.shutdown()
    assert len(trap.hits) == 1 and "example.invalid" in trap.hits[0], trap.hits


def test_the_mask_is_narrow(tmp_path):
    masked = rt.mask('{"latency_ms":0.41,"port":6371,"handle":"plan_' + "b" * 32 + '","job_id":"job_0dbcab96","h":"cp_' + "a" * 32 + '","t":"[SECRET:d1ce50]"}', [tmp_path])
    assert masked == '{"latency_ms":<n>,"port":<n>,"handle":"plan_<id>","job_id":"job_<id>","h":"cp_<id>","t":"[SECRET:<id>]"}'
    # what must stay visible: other numbers and keys, ids of another length or prefix, a secret token of another shape, a port as text
    for kept in ('{"count":6371}', '{"port":"6371"}', '"plan_b92afeb8"', '"plan_' + "b" * 31 + '"', '"plan_' + "b" * 33 + '"', '"job_0dbcab9"', '"job_0dbcab961"', '"agent_b92afeb8"', '"cp_' + "a" * 31 + '"',
                 "[SECRET:d1ce5]", "[SECRET:D1CE50]", "[OTHER:d1ce50]", '{"latency":0.41}', '{"latency_ms_total":3}'):
        assert rt.mask(kept, [tmp_path]) == kept, kept


def test_a_measured_duration_is_masked_but_a_constant_zero_is_not(tmp_path):
    assert rt.mask('{"duration_ms":0.58}', [tmp_path]) == '{"duration_ms":<n>}'
    assert rt.mask('{"duration_ms":0}', [tmp_path]) == '{"duration_ms":0}'
    assert rt.mask('{"avg_duration_ms":0.5}', [tmp_path]) == '{"avg_duration_ms":0.5}'


def test_no_language_is_refused_before_anything_runs():
    for langs in ("", ",", " , "):
        try:
            rt.main(["--langs", langs])
        except SystemExit as stop:
            assert stop.code == 2  # the argument error, before a library is looked for or a program built
        else:
            raise AssertionError(f"--langs {langs!r} was accepted")
    with pytest.raises(ValueError):
        rt.compare({}, [])


def test_a_program_that_reads_its_input_gets_none(tmp_path):
    """The tour serves MCP over stdio: it must not wait for the input of whoever runs the runner."""
    runner = ("import os, sys\nsys.path.insert(0, sys.argv[1])\nimport run_tour\n"
              "done = run_tour.sh([sys.executable, '-c', 'import sys; sys.stdin.read()'], sys.argv[2], dict(os.environ), 5)\n"
              "sys.exit(done.returncode)")
    held = subprocess.Popen([sys.executable, "-c", runner, str(TOUR), str(tmp_path)], stdin=subprocess.PIPE)  # never closed
    try:
        assert held.wait(timeout=60) == 0
    finally:
        held.kill()
        held.stdin.close()

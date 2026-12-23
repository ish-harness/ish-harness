"""What the request comparison counts and masks, how a value that differs by system is compared across systems, and the
environment the conformance runner gives the SDK runners."""

import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import operation_exercise as ox  # noqa: E402
import run  # noqa: E402


def traces(**per_sdk):
    return {("case", sdk): rows for sdk, rows in per_sdk.items()}


# ---- which calls are an SDK's ------------------------------------------------------------------------------------------------


def test_calls_the_core_makes_itself_are_not_an_sdks_calls():
    rows = ox.parse_trace(
        "context.create\t{}\n~core:skills.list\t{\"handle\":\"skills_0a1b2c3d\"}\n~core:~nochange:skills.list\t{}\n~nochange:context.create\t{}\n"
    )
    assert rows == [("context.create", "{}"), ("~nochange:context.create", "{}")]


# ---- an operation one SDK drops or adds --------------------------------------------------------------------------------------


def test_an_operation_one_sdk_never_sends_is_a_difference():
    sent = [("context.create", "{}"), ("context.set", "{\"key\":\"k\",\"value\":1}")]
    differences = ox.request_differences(traces(rust=sent, python=sent, go=sent[:1]))
    assert differences["counts"] == ["case/context.set: calls per SDK {'go': 0, 'python': 1, 'rust': 1}"]


def test_an_operation_only_one_sdk_sends_is_a_difference():
    sent = [("context.create", "{}")]
    differences = ox.request_differences(traces(rust=sent, python=sent + [("context.list", "{}")]))
    assert differences["counts"] == ["case/context.list: calls per SDK {'python': 1, 'rust': 0}"]


def test_a_release_from_a_collector_and_a_no_change_row_are_not_compared():
    sent = [("context.create", "{}")]
    differences = ox.request_differences(
        traces(rust=sent, python=sent + [("handle.release", "{\"handle\":\"context_0a1b2c3d\"}"), ("~nochange:context.create", "{}")])
    )
    assert differences == {"keys": [], "values": [], "counts": []}


# ---- what is masked ----------------------------------------------------------------------------------------------------------


def test_only_the_run_directory_of_a_temporary_path_is_masked():
    assert ox.shape('{"path":"/tmp/ish-run-1/a/sessions.db"}') == ox.shape('{"path":"/tmp/ish-run-2/a/sessions.db"}')
    assert ox.shape('{"path":"/tmp/ish-run-1/a/sessions.db"}') != ox.shape('{"path":"/tmp/ish-run-1/b/sessions.db"}')
    windows = '{"path":"C:\\\\Users\\\\R\\\\AppData\\\\Local\\\\Temp\\\\ish-run-%d\\\\%s"}'
    assert ox.shape(windows % (1, "a.db")) == ox.shape(windows % (2, "a.db"))
    assert ox.shape(windows % (1, "a.db")) != ox.shape(windows % (1, "b.db"))
    assert ox.shape('{"path":"/home/me/a"}') != ox.shape('{"path":"/home/me/b"}')


def test_numbers_and_digests_are_data_but_ids_and_tokens_are_masked():
    assert ox.shape('{"n":9223372036854775808}') != ox.shape('{"n":9223372036854775807}')
    assert ox.shape('{"sha":"%s"}' % ("ab" * 32)) != ox.shape('{"sha":"%s"}' % ("cd" * 32))
    assert ox.shape('{"h":"context_0a1b2c3d"}') == ox.shape('{"h":"context_9f8e7d6c"}')
    assert ox.shape('{"t":"%s"}' % ("0a" * 16)) == ox.shape('{"t":"%s"}' % ("9f" * 16))
    # an identifier ending in six hex letters is a name, not an id
    assert ox.shape('{"name":"step_abcdef"}') != ox.shape('{"name":"step_fedcba"}')


def test_a_duration_a_caller_gives_as_data_is_compared_but_a_measured_one_is_not():
    assert ox.shape('{"duration_ms":2}', "eval.case") != ox.shape('{"duration_ms":3}', "eval.case")
    finished = '{"handle":"wf_0a1b2c3d","duration_ms":%s}'
    assert ox.shape(finished % "0.25", "workflow.callback_step.finish") == ox.shape(finished % "0.5", "workflow.callback_step.finish")


def test_a_request_naming_a_handle_of_the_sdks_process_is_compared_as_sent(monkeypatch):
    monkeypatch.setattr(ox, "rust_call", lambda operation, value: {"ok": False, "error": "Invalid context handle", "code": "unclassified_error"})
    first = ox.rust_normalized("agent.request.compose", {"request": {"user_prompt": "a"}, "context_handle": "context_0a1b2c3d"})
    second = ox.rust_normalized("agent.request.compose", {"request": {"user_prompt": "b"}, "context_handle": "context_0a1b2c3d"})
    assert first != second
    monkeypatch.setattr(ox, "rust_call", lambda operation, value: {"ok": False, "error": "layers must be objects", "code": "invalid_argument"})
    assert ox.rust_normalized("agent.request.layer", {"layers": [1]}) == {ox.INVALID: "layers must be objects", "code": "invalid_argument"}


# ---- a value that differs by system by design --------------------------------------------------------------------------------

def test_a_step_gets_the_payload_of_its_system_and_the_other_steps_keep_theirs(monkeypatch):
    plain = {"key": "a", "operation": "sandbox.create", "payload": {"root_dir": "."}}
    step = {"key": "b", "payload": {"handle": "h", "command": "sh"}, "payload_on": {"windows": {"command": "cmd"}}}
    for system, command in (("windows", "cmd"), ("linux", "sh")):
        monkeypatch.setattr(run, "this_system", lambda: system)
        case = run.for_this_system({"id": "x", "operation_sequence": [plain, step]})
        assert case == {"id": "x", "operation_sequence": [plain, {"key": "b", "payload": {"handle": "h", "command": command}}]}


CASE = {
    "expected": {"operation_sequence_results": {"ended": {"signal": "SIGKILL"}}},
    "expected_on": {"windows": {"operation_sequence_results/ended/signal": "TERMINATE"}},
}


def observed(signal):
    return {"content": "ok", "operation_sequence_results": {"ended": {"signal": signal}}}


def test_each_system_compares_equal_when_it_gives_its_own_expected_value(monkeypatch):
    monkeypatch.setattr(run, "this_system", lambda: "linux")
    on_linux = run.platform_independent(observed("SIGKILL"), CASE)
    monkeypatch.setattr(run, "this_system", lambda: "windows")
    on_windows = run.platform_independent(observed("TERMINATE"), CASE)
    assert on_linux == on_windows
    assert on_linux["operation_sequence_results"]["ended"]["signal"] == run.EXPECTED_ON_THIS_SYSTEM


def test_a_value_that_is_not_this_systems_expected_value_stays_a_difference(monkeypatch):
    monkeypatch.setattr(run, "this_system", lambda: "windows")
    wrong = run.platform_independent(observed("SIGKILL"), CASE)
    monkeypatch.setattr(run, "this_system", lambda: "linux")
    right = run.platform_independent(observed("SIGKILL"), CASE)
    assert wrong != right
    assert wrong["operation_sequence_results"]["ended"]["signal"] == "SIGKILL"


# ---- the runner's environment ------------------------------------------------------------------------------------------------


def test_every_credential_and_endpoint_variable_the_core_reads_is_scrubbed():
    names = set(run.credential_variables())
    assert {"OPENAI_API_KEY", "AZURE_AI_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "OPENAI_BASE_URL", "AZURE_AI_ENDPOINT",
            "ANTHROPIC_BASE_URL", "GEMINI_BASE_URL", "LANGFUSE_SECRET_KEY"} <= names
    environment = {name: "real-value" for name in names} | {"PATH": "/bin", "HOME": "/home/me"}
    removed = run.scrub_credentials(environment)
    assert set(removed) == names
    assert environment == {"PATH": "/bin", "HOME": "/home/me"}


# ---- the messages a model was sent -------------------------------------------------------------------------------------------


def test_a_user_message_is_found_only_whole_and_only_as_the_end_of_a_request():
    text, image = {"type": "text", "text": "a"}, {"type": "image_url", "image_url": {"url": "data:,"}}
    requests = [[{"role": "system", "content": "s"}, {"role": "user", "content": [text, image]}]]
    run.check_user_messages_sent([[text, image]], requests)
    for content, sent in (([image], requests), ([image, text], requests), ([text, image], []),
                          ([text, image], [requests[0] + [{"role": "assistant", "content": "x"}]])):
        try:
            run.check_user_messages_sent([content], sent)
        except AssertionError:
            continue
        raise SystemExit(f"{content} was accepted")


# ---- a case whose first process is killed ------------------------------------------------------------------------------------

FAKE_RUNNER = """
import json, os, sqlite3, urllib.request
folder = os.environ["ISH_CONFORMANCE_STORAGE_DIR"]
os.makedirs(folder, exist_ok=True)
store = sqlite3.connect(os.path.join(folder, "sessions.db"))
store.execute("CREATE TABLE ui_sessions(id TEXT)")
store.execute("INSERT INTO ui_sessions VALUES ('session_1')")
store.commit()
for _ in range(%d):
    request = urllib.request.Request(os.environ["ISH_CONFORMANCE_MOCK_URL"] + "/chat/completions",
                                     json.dumps({"messages": []}).encode(), {"Content-Type": "application/json"})
    urllib.request.urlopen(request).read()
open(os.path.join(folder, "finished"), "w").close()
"""


def killed(monkeypatch, tmp_path, calls):
    answer = {"body": {"choices": [{"message": {"role": "assistant", "content": "ok"}}]}}
    case = {"id": "c", "kind": "basic", "storage_path": str(tmp_path / "store"),
            "killed_process": {"killed_at_model_call": 2, "mock_script": [answer, {**answer, "wait_for_signal": "killed"}]}}
    monkeypatch.setattr(run, "command_for", lambda sdk, first: [sys.executable, "-c", FAKE_RUNNER % calls])
    return run.run_killed_process("python", case, {**run.os.environ, "ISH_CONFORMANCE_STORAGE_DIR": case["storage_path"]})


def test_the_first_process_is_killed_while_its_model_call_is_open(monkeypatch, tmp_path):
    assert killed(monkeypatch, tmp_path, calls=2) == "session_1"
    assert not (tmp_path / "store" / "finished").exists()


def test_a_first_process_that_ends_before_the_model_call_fails_the_case(monkeypatch, tmp_path):
    try:
        killed(monkeypatch, tmp_path, calls=1)
    except AssertionError as error:
        assert "made 1 model calls and did not reach 2" in str(error)
    else:
        raise SystemExit("a process that was never killed was accepted")


def test_a_long_socket_request_is_written_out_for_the_runner_only():
    case = {"id": "c", "socket": {"options": {"port": 0}, "requests": {"long": "GET / HTTP/1.1\r\nX: {a*5}", "plain": "GET / HTTP/1.1\r\n\r\n"}}}
    expanded = run.expand_requests(case)
    assert expanded["socket"] == {"options": {"port": 0}, "requests": {"long": "GET / HTTP/1.1\r\nX: aaaaa", "plain": "GET / HTTP/1.1\r\n\r\n"}}
    assert case["socket"]["requests"]["long"].endswith("{a*5}")
    assert run.expand_requests({"id": "no socket"}) == {"id": "no socket"}
    body = {"id": "c", "socket": {"requests": {"json": '{"prompt":"hi"}'}}}
    assert run.expand_requests(body) == body


def test_linked_stores_are_links_to_files_of_their_own(tmp_path):
    folder = tmp_path / "store"
    run.link_stores({"storage_path": str(folder), "linked_stores": ["a.db"]})
    assert folder.is_dir()
    if run.os.name != "nt":
        assert (folder / "a.db").is_symlink()
        assert (folder / "a.db").resolve() == (folder / "a.db.target").resolve()
    run.link_stores({"id": "no storage"})

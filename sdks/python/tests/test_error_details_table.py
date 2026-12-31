"""The one table of typed and raw error details (sdks/generator/details_cases.json), read by every SDK."""

import json
import math
import os
import subprocess
import sys
from pathlib import Path

from ish import Agent, Tool, errors, types
from ish import _kernel, _loader

LANGUAGE = "python"
CASES = json.loads((Path(__file__).parents[2] / "generator" / "details_cases.json").read_text(encoding="utf-8"))
SPECIAL = {"nan": float("nan"), "surrogate": "\ud800"}


def _rows(section):
    """The rows this language can write, with its accepted differences in place of the row's values."""
    for row in CASES[section]:
        if LANGUAGE in row.get("only", [LANGUAGE]):
            yield {**row, **row.get("differs", {}).get(LANGUAGE, {})}


def _record(members):
    return errors.BudgetExceededDetails(**{name: SPECIAL[value["$"]] if isinstance(value, dict) else value for name, value in members.items()})


def _marked(value):
    if isinstance(value, float) and math.isnan(value):
        return {"$": "nan"}
    return {"$": "surrogate"} if value == "\ud800" else value


def _raw(error):
    try:
        raw = error.raw_details
    except errors.IshError as refused:
        return {"refused": refused.code}
    return {name: _marked(value) for name, value in raw.items() if name != "message" and not name.startswith("callback_")}


def _typed(error):
    record = error.details
    if record is None:
        return None
    return {name: _marked(value) for name, value in vars(record).items() if value is not None and not name.startswith("_")}


def _expected_raw(row, member="raw"):
    return {"refused": row["refused"]} if member == "raw" and row.get("refused") else row[member]


def _compare(found, name, expected, actual):
    # 7 and 7.0 compare equal, so the type of the typed record's integer member is compared too (a float member may be 0 or 0.0)
    def tokens(record):
        return type((record or {}).get("total_tokens")) if name.startswith("typed") else None

    if actual != expected or tokens(actual) is not tokens(expected):
        found.append(f"{name}: expected {expected}, got {actual}")


def _raised_in_a_tool(raised, kind):
    def fail(_arguments, _cancellation):
        raise raised

    def model(request, chunks):
        return types.ModelResponse(content="", tool_calls=[types.ToolCall(id="c", name="echo", arguments={})])

    try:
        Agent(model_handler=model, tools=[Tool("echo", "Echo", "", fail)], tool_errors="raise").run("x")
    except kind as arrived:
        return arrived
    raise AssertionError("the tool's error did not arrive")


def test_the_details_of_an_error_from_rust_follow_the_table():
    found = []
    for row in _rows("rust"):
        envelope = '{"ok":false,"error":"x","code":"budget_exceeded","details":' + row["sent"] + "}"
        try:
            _kernel.open_envelope(envelope)
        except errors.BudgetExceededError as error:
            _compare(found, f"raw, {row['name']}", row.get("raw"), _raw(error))
            _compare(found, f"typed, {row['name']}", row.get("typed"), _typed(error))
        except errors.IshError as other:
            _compare(found, f"error, {row['name']}", row.get("error"), other.code)
        else:
            found.append(f"{row['name']}: no error")
    assert not found, "\n".join(found)


def test_the_details_of_an_error_the_caller_made_follow_the_table():
    found = []
    for row in _rows("caller"):
        record = _record(row["record"])
        made = errors.BudgetExceededError("spent", record)
        _compare(found, f"raw, {row['name']}", _expected_raw(row), _raw(made))
        _compare(found, f"typed, {row['name']}", row["typed"], _typed(made))
        arrived = _raised_in_a_tool(errors.BudgetExceededError("spent", record), errors.BudgetExceededError)
        _compare(found, f"raised raw, {row['name']}", row["raised_raw"], _raw(arrived))
        _compare(found, f"typed raised, {row['name']}", row["raised_typed"], _typed(arrived))
    assert not found, "\n".join(found)


def test_a_record_a_tool_reports_follows_the_table():
    found = []
    for row in _rows("report"):
        raised = errors.IshError("spent", row["code"], json.loads(row["sent"]))
        arrived = _raised_in_a_tool(raised, errors.ApprovalRequiredError)
        # as text: an integer and a whole float are not one text
        sent, expected = (json.dumps(value, sort_keys=True) for value in (arrived.raw_details.get("spent"), row["spent"]))
        if sent != expected:
            found.append(f"{row['name']}: expected {expected}, got {sent}")
    assert not found, "\n".join(found)


def _without_a_library():
    found = []
    for row in _rows("caller"):
        made = errors.BudgetExceededError("spent", _record(row["record"]))
        _compare(found, f"raw, {row['name']}", {"refused": CASES["no_library"]["raw_error"]}, _raw(made))
        _compare(found, f"typed, {row['name']}", row["typed"], _typed(made))
    for row in _rows("loader"):
        error = _loader._host_error(row["code"], row["members"])
        _compare(found, f"loader raw, {row['name']}", row["raw"], _raw(error))
        _compare(found, f"typed loader, {row['name']}", row["typed"], _typed(error))
    return found


def test_the_details_with_no_library_follow_the_table():
    program = "import test_error_details_table as table; print(chr(10).join(table._without_a_library()))"
    env = {**os.environ, "ISH_NATIVE_LIBRARY": "/nonexistent/ish", "PYTHONPATH": os.pathsep.join([str(Path(__file__).parent), *sys.path])}
    done = subprocess.run([sys.executable, "-c", program], env=env, capture_output=True, text=True, timeout=120)
    assert done.returncode == 0 and not done.stdout.strip(), done.stdout + done.stderr

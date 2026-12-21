#!/usr/bin/env python3
"""Check the outputs of one headless `ish code run` against the scripted stub model (standard library only).

    python3 scripts/check_headless_run.py --stdout out/stdout.json --log-dir out/logs --trajectory out/logs/trajectory.json \
        --answer "stub answer" --tool bash --tool-output hi --exit-code 0

Requires, each reported as a FAIL line:
  * the exit code is the expected one (default 0),
  * the one-line JSON result on standard output (json mode) and <log dir>/result.json are the same object, with the
    expected answer, stop_reason "end_turn", a positive turn count, the usage fields (integers) and exit_status 0,
  * the trajectory is valid ATIF as ish writes it (schema_version ATIF-v1.6: numbered steps, a user step first,
    agent steps with well-formed tool calls whose observation results reference them, metrics, final_metrics),
  * the trajectory holds the named tool call and its output, and ends with the answer.
Exit status 0 only when nothing failed.
"""

import argparse
import json
import pathlib
import sys

SCHEMA_VERSION = "ATIF-v1.6"
SOURCES = ("user", "agent", "system")
USAGE_INTS = ("prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens")


def _is_int(value):
    return isinstance(value, int) and not isinstance(value, bool)


def _is_num(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def load_json(path, problems, what):
    try:
        return json.loads(pathlib.Path(path).read_text())
    except (OSError, ValueError) as error:
        problems.append("%s: cannot read %s as JSON (%s)" % (what, path, error))
        return None


def check_result(result, answer, label):
    """Problems with one JSON result object."""
    problems = []
    if not isinstance(result, dict):
        return ["%s: not a JSON object" % label]
    if result.get("answer") != answer:
        problems.append("%s: answer is %r, expected %r" % (label, result.get("answer"), answer))
    if result.get("stop_reason") != "end_turn":
        problems.append("%s: stop_reason is %r, expected 'end_turn'" % (label, result.get("stop_reason")))
    if not _is_int(result.get("turns")) or result["turns"] < 1:
        problems.append("%s: turns must be a positive integer, got %r" % (label, result.get("turns")))
    if result.get("exit_status") != 0:
        problems.append("%s: exit_status is %r, expected 0" % (label, result.get("exit_status")))
    if not isinstance(result.get("version"), str) or not result.get("version"):
        problems.append("%s: version missing" % label)
    usage = result.get("usage")
    if not isinstance(usage, dict):
        problems.append("%s: usage missing" % label)
    else:
        for key in USAGE_INTS:
            if not _is_int(usage.get(key)) or usage[key] < 0:
                problems.append("%s: usage.%s must be a non-negative integer, got %r" % (label, key, usage.get(key)))
        if _is_int(usage.get("prompt_tokens")) and usage["prompt_tokens"] < 1:
            problems.append("%s: usage.prompt_tokens is 0 (the stub reports a count)" % label)
        if not _is_num(usage.get("cost_usd")):
            problems.append("%s: usage.cost_usd must be a number" % label)
    if not _is_int(result.get("tool_calls")) or result["tool_calls"] < 1:
        problems.append("%s: tool_calls must be a positive integer, got %r" % (label, result.get("tool_calls")))
    return problems


def check_atif(doc):
    """Structural problems with an ATIF-v1.6 document as ish writes it."""
    problems = []
    if not isinstance(doc, dict):
        return ["trajectory: not a JSON object"]
    if doc.get("schema_version") != SCHEMA_VERSION:
        problems.append("trajectory: schema_version is %r, expected %r" % (doc.get("schema_version"), SCHEMA_VERSION))
    if not isinstance(doc.get("session_id"), str) or not doc.get("session_id"):
        problems.append("trajectory: session_id must be a non-empty string")
    agent = doc.get("agent")
    if not isinstance(agent, dict) or not all(isinstance(agent.get(k), str) and agent.get(k) for k in ("name", "version")):
        problems.append("trajectory: agent needs name and version strings")
    steps = doc.get("steps")
    if not isinstance(steps, list) or not steps:
        return problems + ["trajectory: steps must be a non-empty list"]
    for index, step in enumerate(steps, start=1):
        where = "trajectory: step %d" % index
        if not isinstance(step, dict):
            problems.append("%s: not an object" % where)
            continue
        if step.get("step_id") != index:
            problems.append("%s: step_id is %r, expected %d" % (where, step.get("step_id"), index))
        if step.get("source") not in SOURCES:
            problems.append("%s: source %r not one of %s" % (where, step.get("source"), ", ".join(SOURCES)))
        if not isinstance(step.get("timestamp"), str) or "T" not in step["timestamp"]:
            problems.append("%s: timestamp must be an ISO 8601 string" % where)
        if not isinstance(step.get("message"), str):
            problems.append("%s: message must be a string" % where)
        if index == 1 and step.get("source") != "user":
            problems.append("%s: the first step must be the user's task" % where)
        calls = step.get("tool_calls")
        observation = step.get("observation")
        if calls is not None:
            if step.get("source") != "agent":
                problems.append("%s: only agent steps carry tool_calls" % where)
            if not isinstance(calls, list) or not calls:
                problems.append("%s: tool_calls must be a non-empty list" % where)
                calls = []
            ids = []
            for call in calls:
                if not isinstance(call, dict) or not isinstance(call.get("tool_call_id"), str) \
                        or not isinstance(call.get("function_name"), str) or not isinstance(call.get("arguments"), dict):
                    problems.append("%s: a tool call needs tool_call_id, function_name and an arguments object" % where)
                else:
                    ids.append(call["tool_call_id"])
            results = observation.get("results") if isinstance(observation, dict) else None
            if not isinstance(results, list):
                problems.append("%s: tool_calls need an observation with results" % where)
            else:
                seen = []
                for result in results:
                    if not isinstance(result, dict) or not isinstance(result.get("content"), str):
                        problems.append("%s: an observation result needs string content" % where)
                    elif result.get("source_call_id") not in ids:
                        problems.append("%s: result source_call_id %r matches no tool call" % (where, result.get("source_call_id")))
                    else:
                        seen.append(result["source_call_id"])
                if sorted(seen) != sorted(ids):
                    problems.append("%s: every tool call needs exactly one result" % where)
        elif observation is not None:
            problems.append("%s: observation without tool_calls" % where)
        metrics = step.get("metrics")
        if metrics is not None:
            if not isinstance(metrics, dict) or not all(_is_num(v) for v in metrics.values()):
                problems.append("%s: metrics must be an object of numbers" % where)
    final = doc.get("final_metrics")
    if not isinstance(final, dict):
        problems.append("trajectory: final_metrics missing (the run did not finish writing)")
    else:
        for key in ("total_prompt_tokens", "total_completion_tokens", "total_steps"):
            if not _is_int(final.get(key)) or final[key] < 0:
                problems.append("trajectory: final_metrics.%s must be a non-negative integer" % key)
        if final.get("total_steps") != len(steps):
            problems.append("trajectory: final_metrics.total_steps %r != %d steps" % (final.get("total_steps"), len(steps)))
        if not _is_num(final.get("total_cost_usd")):
            problems.append("trajectory: final_metrics.total_cost_usd must be a number")
        extra = final.get("extra")
        if not isinstance(extra, dict) or extra.get("stop_reason") != "end_turn":
            problems.append("trajectory: final_metrics.extra.stop_reason must be 'end_turn'")
    return problems


def check_trajectory_content(doc, answer, tool, tool_output):
    """The run's story: a user step, the tool call with its output, then the answer."""
    problems = []
    steps = doc.get("steps") if isinstance(doc, dict) else None
    if not isinstance(steps, list):
        return problems
    found_call = found_output = False
    for step in steps:
        if not isinstance(step, dict):
            continue
        calls = [c for c in step.get("tool_calls") or [] if isinstance(c, dict) and c.get("function_name") == tool]
        if calls:
            found_call = True
            ids = {c.get("tool_call_id") for c in calls}
            for result in (step.get("observation") or {}).get("results") or []:
                if result.get("source_call_id") in ids and tool_output in str(result.get("content")):
                    found_output = True
    if not found_call:
        problems.append("trajectory: no %r tool call" % tool)
    elif not found_output:
        problems.append("trajectory: the %r call has no output containing %r" % (tool, tool_output))
    last = steps[-1] if steps and isinstance(steps[-1], dict) else {}
    if last.get("source") != "agent" or last.get("message") != answer:
        problems.append("trajectory: the last step must be the agent's answer %r" % answer)
    if "tool_calls" in last:
        problems.append("trajectory: the last step must not be a tool call")
    return problems


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--stdout", required=True, help="file holding standard output of `ish code run --output-format json`")
    parser.add_argument("--log-dir", required=True, help="the run's --log-dir (result.json is read from it)")
    parser.add_argument("--trajectory", required=True)
    parser.add_argument("--answer", required=True)
    parser.add_argument("--tool", required=True, help="function name the trajectory must hold a call to")
    parser.add_argument("--tool-output", required=True, help="text the tool call's output must contain")
    parser.add_argument("--exit-code", type=int, default=None, help="the run's exit code (checked against 0)")
    args = parser.parse_args(argv)

    problems = []
    if args.exit_code is not None and args.exit_code != 0:
        problems.append("exit code is %d, expected 0" % args.exit_code)
    raw = pathlib.Path(args.stdout).read_text() if pathlib.Path(args.stdout).is_file() else ""
    lines = raw.splitlines()
    if len(lines) != 1:
        problems.append("stdout: expected exactly one JSON line, found %d lines" % len(lines))
    try:
        from_stdout = json.loads(lines[0]) if lines else None
    except ValueError as error:
        from_stdout = None
        problems.append("stdout: not JSON (%s)" % error)
    from_file = load_json(pathlib.Path(args.log_dir) / "result.json", problems, "result.json")
    for label, result in (("stdout result", from_stdout), ("result.json", from_file)):
        if result is not None:
            problems += check_result(result, args.answer, label)
    if from_stdout is not None and from_file is not None:
        for volatile in ("duration_ms",):
            from_stdout.pop(volatile, None)
            from_file.pop(volatile, None)
        if from_stdout != from_file:
            problems.append("stdout result and result.json differ")
    doc = load_json(args.trajectory, problems, "trajectory")
    if doc is not None:
        problems += check_atif(doc)
        problems += check_trajectory_content(doc, args.answer, args.tool, args.tool_output)
    for problem in problems:
        print("FAIL: " + problem, file=sys.stderr)
    if problems:
        return 1
    print("OK: exit 0, JSON result, result.json and the ATIF trajectory (%s) check out" % args.trajectory)
    return 0


if __name__ == "__main__":
    sys.exit(main())

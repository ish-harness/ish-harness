#!/usr/bin/env python3
"""Check the outputs of one headless `ish code run` against the scripted stub model (standard library only).

    python3 scripts/check_headless_run.py --stdout out/stdout.json --log-dir out/logs --trajectory out/logs/trajectory.json \
        --answer "stub answer" --tool bash --tool-output ish-headless-7f3a9c-ran --exit-code 0

Requires, each reported as a FAIL line:
  * the exit code (--exit-code, else the file `exit-code` beside --stdout) is 0,
  * the one-line JSON result on standard output (json mode) and <log dir>/result.json are the same object, with the
    expected answer, stop_reason "end_turn", a positive turn count, the usage fields (integers) and exit_status 0,
  * the trajectory is valid ATIF-v1.7 (the public Agent Trajectory Interchange Format: only the fields that version
    defines, numbered steps, agent-only fields on agent steps, observation results that reference the step's tool
    calls, subagent references that name a trajectory embedded in `subagent_trajectories`), and is what ish writes
    for a finished run (a user step first, one result per tool call, final_metrics),
  * the trajectory holds the named tool call, its own result is exactly the expected output (surrounding white space
    aside), and it ends with the answer,
  * the API key (--secret, default the fake `stub-key` of scripts/headless_stub_run.sh) appears in no file the run wrote:
    standard output, the --stderr capture, the trajectory, every file under the log dir and under each --scan-dir.
Exit status 0 only when nothing failed.
"""

import argparse
import datetime
import json
import os
import pathlib
import sys

SCHEMA_VERSION = "ATIF-v1.7"
SOURCES = ("user", "agent", "system")
USAGE_INTS = ("prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens")
# The fake key scripts/headless_stub_run.sh exports for the run (STUB_KEY).
STUB_KEY = "stub-key"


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
    """Problems with one JSON result value."""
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


# The fields ATIF-v1.7 defines for each object; any other field is an error (the format forbids unknown fields; custom
# data goes in an object's `extra`).
TRAJECTORY_FIELDS = ("schema_version", "session_id", "trajectory_id", "agent", "steps", "notes", "final_metrics",
                     "continued_trajectory_ref", "extra", "subagent_trajectories")
AGENT_FIELDS = ("name", "version", "model_name", "tool_definitions", "extra")
STEP_FIELDS = ("step_id", "timestamp", "source", "model_name", "reasoning_effort", "message", "reasoning_content",
               "tool_calls", "observation", "metrics", "is_copied_context", "llm_call_count", "extra")
AGENT_ONLY_STEP_FIELDS = ("model_name", "reasoning_effort", "reasoning_content", "tool_calls", "metrics")
TOOL_CALL_FIELDS = ("tool_call_id", "function_name", "arguments", "extra")
OBSERVATION_FIELDS = ("results",)
RESULT_FIELDS = ("source_call_id", "content", "subagent_trajectory_ref", "extra")
SUBAGENT_REF_FIELDS = ("trajectory_id", "session_id", "trajectory_path", "extra")
METRICS_INTS = ("prompt_tokens", "completion_tokens", "cached_tokens")
METRICS_FIELDS = METRICS_INTS + ("cost_usd", "prompt_token_ids", "completion_token_ids", "logprobs", "extra")
FINAL_INTS = ("total_prompt_tokens", "total_completion_tokens", "total_cached_tokens", "total_steps")
FINAL_FIELDS = FINAL_INTS + ("total_cost_usd", "extra")


def _unknown(obj, allowed, where, problems):
    """Reports the fields of `obj` the format does not define, and an `extra` that is not an object."""
    for key in obj:
        if key not in allowed:
            problems.append("%s: field %r is not part of %s" % (where, key, SCHEMA_VERSION))
    if "extra" in allowed and obj.get("extra") is not None and not isinstance(obj["extra"], dict):
        problems.append("%s: extra must be an object" % where)


def _opt_str(obj, key, where, problems):
    if obj.get(key) is not None and not isinstance(obj[key], str):
        problems.append("%s: %s must be a string" % (where, key))


def _iso_8601(value):
    if not isinstance(value, str) or "T" not in value:
        return False
    try:
        datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return False
    return True


def _check_subagent_refs(refs, embedded_ids, where, problems):
    if not isinstance(refs, list) or not refs:
        problems.append("%s: subagent_trajectory_ref must be a non-empty list" % where)
        return
    for ref in refs:
        if not isinstance(ref, dict):
            problems.append("%s: a subagent reference must be an object" % where)
            continue
        _unknown(ref, SUBAGENT_REF_FIELDS, "%s: subagent reference" % where, problems)
        for key in ("trajectory_id", "session_id", "trajectory_path"):
            _opt_str(ref, key, "%s: subagent reference" % where, problems)
        if ref.get("trajectory_id") is None and ref.get("trajectory_path") is None:
            problems.append("%s: a subagent reference needs trajectory_id or trajectory_path" % where)
        elif ref.get("trajectory_path") is None and ref.get("trajectory_id") not in embedded_ids:
            problems.append("%s: subagent reference %r names no trajectory embedded in subagent_trajectories"
                            % (where, ref.get("trajectory_id")))


def _check_step(step, index, embedded_ids, where, problems):
    if not isinstance(step, dict):
        problems.append("%s: not an object" % where)
        return
    _unknown(step, STEP_FIELDS, where, problems)
    if step.get("step_id") != index:
        problems.append("%s: step_id is %r, expected %d" % (where, step.get("step_id"), index))
    source = step.get("source")
    if source not in SOURCES:
        problems.append("%s: source %r not one of %s" % (where, source, ", ".join(SOURCES)))
    if "timestamp" in step and not _iso_8601(step["timestamp"]):
        problems.append("%s: timestamp must be an ISO 8601 string" % where)
    if not isinstance(step.get("message"), str):
        problems.append("%s: message must be a string" % where)
    if source != "agent":
        for key in AGENT_ONLY_STEP_FIELDS:
            if step.get(key) is not None:
                problems.append("%s: only agent steps carry %s" % (where, key))
    _opt_str(step, "model_name", where, problems)
    _opt_str(step, "reasoning_content", where, problems)
    ids = []
    calls = step.get("tool_calls")
    if calls is not None:
        if not isinstance(calls, list) or not calls:
            problems.append("%s: tool_calls must be a non-empty list" % where)
            calls = []
        for call in calls:
            if not isinstance(call, dict) or not isinstance(call.get("tool_call_id"), str) \
                    or not isinstance(call.get("function_name"), str) or not isinstance(call.get("arguments"), dict):
                problems.append("%s: a tool call needs tool_call_id, function_name and an arguments object" % where)
            else:
                _unknown(call, TOOL_CALL_FIELDS, "%s: tool call %s" % (where, call["tool_call_id"]), problems)
                ids.append(call["tool_call_id"])
    observation = step.get("observation")
    if observation is not None:
        if not isinstance(observation, dict) or not isinstance(observation.get("results"), list):
            problems.append("%s: an observation needs a results list" % where)
        else:
            _unknown(observation, OBSERVATION_FIELDS, "%s: observation" % where, problems)
            for result in observation["results"]:
                if not isinstance(result, dict):
                    problems.append("%s: an observation result must be an object" % where)
                    continue
                _unknown(result, RESULT_FIELDS, "%s: observation result" % where, problems)
                if result.get("content") is not None and not isinstance(result["content"], str):
                    problems.append("%s: an observation result's content must be a string" % where)
                if result.get("source_call_id") is not None and result["source_call_id"] not in ids:
                    problems.append("%s: result source_call_id %r matches no tool call of the step"
                                    % (where, result["source_call_id"]))
                if "subagent_trajectory_ref" in result:
                    _check_subagent_refs(result["subagent_trajectory_ref"], embedded_ids, where, problems)
    metrics = step.get("metrics")
    if metrics is not None:
        if not isinstance(metrics, dict):
            problems.append("%s: metrics must be an object" % where)
        else:
            _unknown(metrics, METRICS_FIELDS, "%s: metrics" % where, problems)
            for key in METRICS_INTS:
                if metrics.get(key) is not None and not _is_int(metrics[key]):
                    problems.append("%s: metrics.%s must be an integer" % (where, key))
            if metrics.get("cost_usd") is not None and not _is_num(metrics["cost_usd"]):
                problems.append("%s: metrics.cost_usd must be a number" % where)


def check_atif_schema(doc, where="trajectory", embedded=False):
    """Problems with `doc` as an ATIF-v1.7 trajectory object: the fields the format defines and no other, step ids from
    1, agent-only fields on agent steps, results that reference the step's tool calls, and subagent references that
    resolve (a `trajectory_id` to an entry of this object's `subagent_trajectories`, each with a unique
    `trajectory_id`). Embedded trajectories are checked the same way."""
    problems = []
    if not isinstance(doc, dict):
        return ["%s: not a JSON object" % where]
    _unknown(doc, TRAJECTORY_FIELDS, where, problems)
    if doc.get("schema_version") != SCHEMA_VERSION:
        problems.append("%s: schema_version is %r, expected %r" % (where, doc.get("schema_version"), SCHEMA_VERSION))
    for key in ("session_id", "trajectory_id", "notes", "continued_trajectory_ref"):
        _opt_str(doc, key, where, problems)
    if embedded and not doc.get("trajectory_id"):
        problems.append("%s: an embedded trajectory needs a trajectory_id" % where)
    agent = doc.get("agent")
    if not isinstance(agent, dict) or not all(isinstance(agent.get(k), str) and agent.get(k) for k in ("name", "version")):
        problems.append("%s: agent needs name and version strings" % where)
    else:
        _unknown(agent, AGENT_FIELDS, "%s: agent" % where, problems)
        _opt_str(agent, "model_name", "%s: agent" % where, problems)
    children = doc.get("subagent_trajectories")
    embedded_ids = []
    if children is not None:
        if not isinstance(children, list):
            problems.append("%s: subagent_trajectories must be a list" % where)
            children = []
        for position, child in enumerate(children):
            child_where = "%s: subagent_trajectories[%d]" % (where, position)
            problems += check_atif_schema(child, child_where, embedded=True)
            child_id = child.get("trajectory_id") if isinstance(child, dict) else None
            if child_id in embedded_ids:
                problems.append("%s: trajectory_id %r is not unique" % (child_where, child_id))
            embedded_ids.append(child_id)
    steps = doc.get("steps")
    if not isinstance(steps, list) or not steps:
        return problems + ["%s: steps must be a non-empty list" % where]
    for index, step in enumerate(steps, start=1):
        _check_step(step, index, embedded_ids, "%s: step %d" % (where, index), problems)
    final = doc.get("final_metrics")
    if final is not None:
        if not isinstance(final, dict):
            problems.append("%s: final_metrics must be an object" % where)
        else:
            _unknown(final, FINAL_FIELDS, "%s: final_metrics" % where, problems)
            for key in FINAL_INTS:
                if final.get(key) is not None and (not _is_int(final[key]) or final[key] < 0):
                    problems.append("%s: final_metrics.%s must be a non-negative integer" % (where, key))
            if final.get("total_cost_usd") is not None and not _is_num(final["total_cost_usd"]):
                problems.append("%s: final_metrics.total_cost_usd must be a number" % where)
            if final.get("total_steps") is not None and final["total_steps"] != len(steps):
                problems.append("%s: final_metrics.total_steps %r != %d steps"
                                % (where, final.get("total_steps"), len(steps)))
    return problems


def check_subagent_files(doc, folder):
    """Problems with the subagent references of a finished run's trajectory as ish writes them: every reference
    names its trajectory both ways. Its `trajectory_id` is the id of an embedded trajectory, and its
    `trajectory_path` (from the trajectory file's folder `folder`) is a file that holds that same trajectory."""
    problems = []
    children = doc.get("subagent_trajectories")
    embedded = {child.get("trajectory_id"): child for child in children if isinstance(child, dict)} \
        if isinstance(children, list) else {}
    for index, step in enumerate(doc.get("steps") if isinstance(doc.get("steps"), list) else [], start=1):
        observation = step.get("observation") if isinstance(step, dict) else None
        results = observation.get("results") if isinstance(observation, dict) else None
        for result in results if isinstance(results, list) else []:
            refs = result.get("subagent_trajectory_ref") if isinstance(result, dict) else None
            for ref in refs if isinstance(refs, list) else []:
                if not isinstance(ref, dict):
                    continue
                where = "trajectory: step %d: subagent reference %r" % (index, ref.get("trajectory_id"))
                if ref.get("trajectory_id") not in embedded:
                    problems.append("%s names no trajectory embedded in subagent_trajectories" % where)
                    continue
                path = ref.get("trajectory_path")
                if not isinstance(path, str) or os.path.isabs(path) or ".." in path.split("/"):
                    problems.append("%s: trajectory_path must be a path below the trajectory file's folder" % where)
                    continue
                try:
                    with open(os.path.join(folder, *path.split("/")), encoding="utf-8") as handle:
                        filed = json.load(handle)
                except (OSError, ValueError) as error:
                    problems.append("%s: trajectory_path %s is not a readable JSON file: %s" % (where, path, error))
                    continue
                problems += check_atif_schema(filed, "%s: %s" % (where, path))
                if filed != embedded[ref["trajectory_id"]]:
                    problems.append("%s: %s differs from the embedded trajectory" % (where, path))
    return problems


def check_atif(doc, folder=None):
    """Problems with the trajectory of a finished run: the ATIF-v1.7 schema (`check_atif_schema`), and what ish writes
    beyond what the format requires: a session id, the task as the first step, a timestamp on every step, exactly one
    result for every tool call, final metrics with the token totals, the cost and the stop reason, and, when the
    trajectory file's `folder` is given, subagent references that resolve both ways (`check_subagent_files`)."""
    problems = check_atif_schema(doc)
    if not isinstance(doc, dict):
        return problems
    if folder is not None:
        problems += check_subagent_files(doc, folder)
    if not isinstance(doc.get("session_id"), str) or not doc.get("session_id"):
        problems.append("trajectory: session_id must be a non-empty string")
    steps = doc.get("steps") if isinstance(doc.get("steps"), list) else []
    for index, step in enumerate(steps, start=1):
        if not isinstance(step, dict):
            continue
        where = "trajectory: step %d" % index
        if "timestamp" not in step:
            problems.append("%s: timestamp missing" % where)
        if index == 1 and step.get("source") != "user":
            problems.append("%s: the first step must be the user's task" % where)
        calls = step.get("tool_calls")
        if calls is None:
            if step.get("observation") is not None:
                problems.append("%s: observation without tool_calls" % where)
            continue
        ids = [c.get("tool_call_id") for c in calls if isinstance(c, dict)] if isinstance(calls, list) else []
        observation = step.get("observation")
        results = observation.get("results") if isinstance(observation, dict) else None
        if not isinstance(results, list):
            problems.append("%s: tool_calls need an observation with results" % where)
            continue
        seen = [r.get("source_call_id") for r in results if isinstance(r, dict)]
        if any(not isinstance(r, dict) or not isinstance(r.get("content"), str) for r in results):
            problems.append("%s: an observation result needs string content" % where)
        if sorted(map(str, seen)) != sorted(map(str, ids)):
            problems.append("%s: every tool call needs exactly one result" % where)
    final = doc.get("final_metrics")
    if not isinstance(final, dict):
        problems.append("trajectory: final_metrics missing (the run did not finish writing)")
    else:
        for key in ("total_prompt_tokens", "total_completion_tokens", "total_steps"):
            if not _is_int(final.get(key)):
                problems.append("trajectory: final_metrics.%s missing" % key)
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
        calls = step.get("tool_calls")
        ids = [c.get("tool_call_id") for c in calls if isinstance(c, dict) and c.get("function_name") == tool] \
            if isinstance(calls, list) else []
        if not ids:
            continue
        found_call = True
        observation = step.get("observation")
        results = observation.get("results") if isinstance(observation, dict) else None
        for result in results if isinstance(results, list) else []:
            if not isinstance(result, dict) or result.get("source_call_id") not in ids:
                continue
            # the whole result: a text that only mentions the output, such as an error that repeats the command, is not it
            content = result.get("content")
            if isinstance(content, str) and content.strip() == tool_output:
                found_output = True
    if not found_call:
        problems.append("trajectory: no %r tool call" % tool)
    elif not found_output:
        problems.append("trajectory: no result of a %r call is %r" % (tool, tool_output))
    last = steps[-1] if steps and isinstance(steps[-1], dict) else {}
    if last.get("source") != "agent" or last.get("message") != answer:
        problems.append("trajectory: the last step must be the agent's answer %r" % answer)
    if "tool_calls" in last:
        problems.append("trajectory: the last step must not be a tool call")
    return problems


def secret_leaks(files, dirs, secrets):
    """A problem for every file (given, or anywhere under one of the dirs) whose bytes contain one of the secrets."""
    paths = [pathlib.Path(f) for f in files if f]
    for directory in dirs:
        directory = pathlib.Path(directory)
        if directory.is_dir():
            paths += sorted(p for p in directory.rglob("*") if p.is_file() and not p.is_symlink())
    problems, seen = [], set()
    for path in paths:
        key = path.resolve()
        if key in seen or not path.is_file():
            continue
        seen.add(key)
        try:
            data = path.read_bytes()
        except OSError as error:
            problems.append("cannot read %s to look for the API key (%s)" % (path, error))
            continue
        for secret in secrets:
            if secret.encode() in data:
                problems.append("the API key appears in %s (an API key must never be written to output, logs or the trajectory)" % path)
                break
    return problems


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--stdout", required=True, help="file holding standard output of `ish code run --output-format json`")
    parser.add_argument("--log-dir", required=True, help="the run's --log-dir (result.json is read from it)")
    parser.add_argument("--trajectory", required=True)
    parser.add_argument("--answer", required=True)
    parser.add_argument("--tool", required=True, help="function name the trajectory must hold a call to")
    parser.add_argument("--tool-output", required=True, help="what the tool call's result must be")
    parser.add_argument("--exit-code", type=int, default=None,
                        help="the run's exit code (checked against 0; default: read from `exit-code` beside --stdout)")
    parser.add_argument("--stderr", help="file holding the run's standard error (searched for the API key)")
    parser.add_argument("--secret", action="append", help="API key that must appear in no output file (repeatable; default %s)" % STUB_KEY)
    parser.add_argument("--scan-dir", action="append", default=[], help="another folder whose files are searched for the API key (repeatable)")
    args = parser.parse_args(argv)

    problems = []
    exit_code = args.exit_code
    if exit_code is None:
        recorded = pathlib.Path(args.stdout).with_name("exit-code")
        try:
            exit_code = int(recorded.read_text().strip())
        except (OSError, ValueError) as error:
            problems.append("exit code unknown: give --exit-code, or record it in %s (%s)" % (recorded, error))
    if exit_code is not None and exit_code != 0:
        problems.append("exit code is %d, expected 0" % exit_code)
    raw = pathlib.Path(args.stdout).read_text() if pathlib.Path(args.stdout).is_file() else ""
    lines = raw.splitlines()
    if len(lines) != 1:
        problems.append("stdout: expected exactly one JSON line, found %d lines" % len(lines))
    results = {}
    if lines:
        try:
            results["stdout result"] = json.loads(lines[0])
        except ValueError as error:
            problems.append("stdout: not JSON (%s)" % error)
    before = len(problems)
    from_file = load_json(pathlib.Path(args.log_dir) / "result.json", problems, "result.json")
    if len(problems) == before:
        results["result.json"] = from_file
    # `null` and other values that are not objects are results too, and wrong ones
    for label, result in results.items():
        problems += check_result(result, args.answer, label)
    from_stdout, from_file = results.get("stdout result"), results.get("result.json")
    if isinstance(from_stdout, dict) and isinstance(from_file, dict):
        for volatile in ("duration_ms",):
            from_stdout.pop(volatile, None)
            from_file.pop(volatile, None)
        if from_stdout != from_file:
            problems.append("stdout result and result.json differ")
    doc = load_json(args.trajectory, problems, "trajectory")
    if doc is not None:
        problems += check_atif(doc, os.path.dirname(os.path.abspath(args.trajectory)))
        problems += check_trajectory_content(doc, args.answer, args.tool, args.tool_output)
    secrets = [s for s in (args.secret or [STUB_KEY]) if s]
    if not secrets:
        problems.append("--secret: no non-empty API key to look for")
    files = [args.stdout, args.stderr, args.trajectory]
    for missing in [f for f in (args.stderr,) if f and not pathlib.Path(f).is_file()]:
        problems.append("stderr: %s does not exist" % missing)
    problems += secret_leaks(files, [args.log_dir] + args.scan_dir, secrets)
    for problem in problems:
        print("FAIL: " + problem, file=sys.stderr)
    if problems:
        return 1
    print("OK: exit 0, JSON result, result.json and the ATIF trajectory (%s) check out; the API key appears in no output file" % args.trajectory)
    return 0


if __name__ == "__main__":
    sys.exit(main())

"""Prove, from what Rust actually received, that conformance exercised every operation.

``run.py`` points ``ISH_ABI_TRACE_FILE`` at a temp file for every SDK/case run. The
Rust dispatcher appends ``operation<TAB>request JSON`` there, so the trace comes from
the core and cannot be faked by an SDK. This module turns those traces into

* ``operation-conformance.json``: which host SDKs reached each operation (``operations``), and in which SDKs' runs the core
  itself called an operation no SDK calls (``core_operations``), and
* a gate: every ABI operation must be reached by every host SDK, be ``rust_internal``,
  or carry a reasoned ``untested`` exception in ``operation_exposure.json``. The
  exception list is a ratchet: an entry that is now exercised must be removed.
* a cross-SDK differential: for one case, every host SDK must send Rust the same
  multiset of requests for operations that are deterministic. A wrapper that adds,
  drops or rewrites input shows up here.
"""

from __future__ import annotations

import ctypes
import json
import os
import re
from collections import Counter, defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
MATRIX = HERE / "operation-conformance.json"
HOST_SDKS = ("python", "typescript", "go", "csharp", "java", "rust")  # Rust is the sixth SDK


CORE_CALL = "~core:"


def parse_trace(text: str) -> list[tuple[str, str]]:
    """The rows of an ABI trace that a host SDK sent: `(operation, request JSON)`, `~nochange:<op>` rows included. A call
    the core made itself (`~core:<op>`, while running a host's call or on its own) is no SDK's call: it is left out, so
    an operation counts as reached, compared and swept only where an SDK called it."""
    rows = []
    for line in text.splitlines():
        if not line.strip():
            continue
        op, _, payload = line.partition("\t")
        if op.startswith(CORE_CALL):
            continue
        rows.append((op, payload))
    return rows


def core_calls(text: str) -> set[str]:
    """The operations of an ABI trace that the core called itself."""
    return {line.partition("\t")[0].removeprefix(CORE_CALL) for line in text.splitlines() if line.startswith(CORE_CALL)}


def core_operations(internal: dict[str, str]) -> list[str]:
    """The operations no SDK calls because the core does (`internal:` in operation_exposure.json; an `abi_only:` one has no caller at all)."""
    return sorted(op for op, reason in internal.items() if reason.startswith("internal:"))


def matrix_problems(matrix: dict, operations: list[str], internal: dict[str, str]) -> list[str]:
    """The operations a complete run's matrix does not show in all six SDKs: called by the SDK, or, for one no SDK calls, by the core
    in that SDK's run. An operation that loses its SDKs is one of them, whatever its kind."""
    problems = []
    for op in operations:
        if internal.get(op, "").startswith("abi_only:"):
            continue
        kind, who = ("core_operations", "the core did not call it") if op in internal else ("operations", "no case called it")
        absent = [sdk for sdk in HOST_SDKS if sdk not in matrix.get(kind, {}).get(op, [])]
        if absent:
            problems.append(f"operation '{op}': {who} in the runs of {', '.join(absent)}")
    return problems


def evaluate(traces: dict[tuple[str, str], list[tuple[str, str]]], core: dict[tuple[str, str], set[str]] | None = None, write: bool = True) -> list[str]:
    operations = json.loads((ROOT / "sdks/c/abi/operations.json").read_text())["operations"]
    exposure = json.loads((HERE / "operation_exposure.json").read_text())
    internal = set(exposure.get("rust_internal", {}))
    untested = exposure.get("untested", {})
    errors_pre: list[str] = []
    # No per-SDK carve-out: a non-internal operation is reached by every host SDK's conformance run or the gate fails.
    for sdk, ops in exposure.get("exceptions", {}).items():
        for op in ops:
            errors_pre.append(f"exceptions.{sdk} lists '{op}'; per-SDK operation exceptions are not allowed")
    reached: dict[str, set[str]] = defaultdict(set)
    for (_case, sdk), rows in traces.items():
        for op, _payload in rows:
            reached[sdk].add(op)
    # Only the cross-SDK conformance traces count: an SDK's own unit tests do not prove cross-SDK behaviour.
    matrix = {op: sorted(sdk for sdk in HOST_SDKS if op in reached[sdk]) for op in operations}
    core_reached: dict[str, set[str]] = defaultdict(set)
    for (_case, sdk), called in (core or {}).items():
        core_reached[sdk] |= called
    core_matrix = {op: [sdk for sdk in sorted(HOST_SDKS) if op in core_reached[sdk]] for op in core_operations(exposure.get("rust_internal", {}))}
    errors: list[str] = list(errors_pre)
    errors += matrix_problems({"core_operations": core_matrix}, list(core_matrix), exposure.get("rust_internal", {}))
    for sdk in HOST_SDKS:
        entries = untested.get(sdk, {})
        for op in entries:
            errors.append(
                f"{sdk}: '{op}' is listed as untested; the ledger is closed. Every ABI operation must be "
                "reached dynamically, be rust_internal, or carry a not_applicable exception"
            )
        for op in operations:
            if op in internal:
                continue
            exercised = op in reached[sdk]
            excepted = op in entries
            if not exercised and not excepted:
                errors.append(f"{sdk}: operation '{op}' was never reached by any conformance case; add a case "
                              f"or list it under untested.{sdk} with a reason")
            if exercised and excepted:
                errors.append(f"{sdk}: '{op}' is now exercised; remove it from untested.{sdk} (ratchet)")
        for op, reason in entries.items():
            if op not in operations:
                errors.append(f"untested.{sdk} lists unknown operation '{op}'")
            elif not str(reason).strip() or str(reason).strip() == "baseline":
                errors.append(f"untested.{sdk}['{op}'] needs a real reason")
    errors.extend(differential_errors(traces))
    errors.extend(null_member_errors(traces))
    if write:
        MATRIX.write_text(json.dumps({"schema_version": 2, "operations": matrix, "core_operations": core_matrix}, indent=2) + "\n", encoding="utf-8")
    return errors


# Values that differ from one run (or one SDK's runner) to the next and are masked before requests are compared, each as
# narrow as it can be: the per-run directory under the system's temporary root (what follows it is compared), handle and
# scope ids (`<kind>_<8 or 32 hex>`), UUIDs, a session's job ids, random 32-hex tokens, wall-clock dates, blob references,
# the port of each SDK's own mock server, secret ids, and a clock reading inside a JSON string.
VOLATILE = re.compile(
    r"((?:/private)?(?:/tmp|/var/folders/[^/\"]+/[^/\"]+/T)/[^/\"\\]+"
    r"|[A-Za-z]:(?:\\\\[^\\\"]+)*?\\\\Temp\\\\[^\\\"]+"
    r"|\b[a-z][a-z0-9_]*_(?:[0-9a-f]{32}|[0-9a-f]{8})\b|\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b"
    r"|(?<=\"job_id\":\")(?:[0-9a-f]{16}|[0-9a-f]{8})-\d+(?=\")|\b(?=[0-9]*[a-f])[0-9a-f]{32}\b|\d{4}-\d{2}-\d{2}T[0-9:.]+Z?|\$BLOB:[0-9a-f]+"
    r"|(?<=\"cursor\":\")(?:0\.)?\d{13}(?=[.:])"  # the time a list's or a search's cursor was made from
    r"|127\.0\.0\.1:\d+|\[SECRET:[0-9a-fA-F]+\]|\\\x22timestamp\\\x22:[0-9.eE+-]+)"
)


def _canonical(value, measured: frozenset = frozenset(), path: str = ""):
    """The JSON value with integral floats as integers (`2` and `2.0` are one number: languages print them differently).
    Nothing else is dropped: a null, an empty list or an empty object is a value (`SubagentDefinition.tools: []` is "no
    tools", absent is "inherit"; the content of an any-JSON member is data). Where the schema makes an absent member and
    its zero value one request, `typed_equivalent` has already removed it. A member at one of the `measured` paths
    (`MEASURED` of the operation) is only present."""
    if isinstance(value, float) and value.is_integer():
        return int(value)
    if isinstance(value, list):
        return [_canonical(item, measured, f"{path}[]") for item in value]
    if isinstance(value, dict):
        return {key: "<v>" if f"{path}/{key}" in measured else _canonical(item, measured, f"{path}/{key}")
                for key, item in value.items()}
    return value


# The members of a request that hold a clock reading or a duration the caller measured at that moment: each SDK samples its
# own, so only their presence is compared. Listed per operation and path, so a timestamp or a duration a caller gives as
# data (an eval artifact's durations, a context entry's timestamp) is still compared.
MEASURED: dict[str, frozenset] = {
    "a2a.message.append": frozenset({"/message/timestamp"}),
    "a2a.message.route": frozenset({"/message/timestamp"}),
    "a2a.message.send": frozenset({"/message/timestamp"}),
    "agui.event.validate": frozenset({"/timestamp"}),
    "otel.lifecycle_span": frozenset({"/now_ns"}),
    # the spans otel.lifecycle_span built from its clock reading
    "otel.export_payload": frozenset({"/spans[]/startTimeUnixNano", "/spans[]/endTimeUnixNano"}),
    "server.stream_record": frozenset({"/data/data/duration_ms", "/data/data/model_usages[]/latency_ms"}),
    # the result of a run, whose times are this run's own
    "trace.trajectory": frozenset({"/run/duration_ms", "/run/model_usages[]/latency_ms"}),
    "workflow.callback_step.finish": frozenset({"/duration_ms"}),
}


_DESCRIPTION_CACHE: dict = {}


def _description() -> dict:
    if not _DESCRIPTION_CACHE:
        _DESCRIPTION_CACHE.update(json.loads(DESCRIPTION.read_text(encoding="utf-8")))
    return _DESCRIPTION_CACHE


def _fields_of(shape_: dict, types: dict) -> dict:
    """The members (by wire key) a typed value may carry; those of every variant for a union."""
    if shape_["kind"] == "union":
        return {key: field for variant in shape_["variants"] for key, field in _fields_of(types[variant], types).items()}
    return {field["key"]: field for field in shape_.get("fields", [])}


# Members for which Rust reads null and "left out" as one thing (its `ReceivedMessage`), so the SDK whose encoding drops a null
# (Python) sends the request the others send. Each entry needs a Rust test of that.
NULL_IS_LEFT_OUT = frozenset({("ChatMessage", "content")})  # a_message_without_content_is_refused_like_one_with_null

INVALID = "<invalid request>"  # a request Rust refuses: the refusal and the request stay in the comparison


def _is_zero(value) -> bool:
    return value is None or value is False or value == "" or value == [] or value == {} or (
        isinstance(value, (int, float)) and not isinstance(value, bool) and value == 0)


def typed_equivalent(value, ref: dict, types: dict):
    """The value as the wire's meaning, so SDKs that spell one request differently compare equal:
    * a `plain` member (the schema's zero value stands for "absent": rule 21) holding its zero value is absent, so an SDK that
      sends `full: false` and one that omits it send Rust the same request. A member whose zero value replaces another one (a run's
      over the agent's, a command's over the sandbox's: Rust layers by presence) is not `plain` in the description, so it is kept;
    * the members of `extra` stand beside the object's own members (Rust writes each key of `extra` beside the known members
      before the request is checked), so `{x:1, extra:{y:2}}` is `{x:1, y:2}`; a key that collides with a declared or a
      supplied member is refused by Rust and is an invalid request here, never folded away.
    Anything else (a non-zero value, an optional member, an empty list or map that means something, a member another SDK lacks) still
    differs."""
    kind = ref["k"]
    if kind == "list" and isinstance(value, list):
        return [typed_equivalent(item, ref["of"], types) for item in value]
    if kind == "map" and isinstance(value, dict):
        return {key: typed_equivalent(item, ref["of"], types) for key, item in value.items()}
    typed = types.get(ref.get("name", "")) if kind == "type" else None
    if typed is None or not isinstance(value, dict):
        return value
    fields = _fields_of(typed, types)
    members = dict(value)
    extra = members.pop("extra", None) if "extra" not in fields else None
    if isinstance(extra, dict):
        # Rust refuses a key of `extra` that is a member the type declares (supplied or not) or that is supplied.
        for key in extra:
            if key in fields or key in members:
                return {INVALID: f"extra member '{key}' collides with the member '{key}'", "request": value}
        members.update(extra)
    elif extra is not None:
        return {INVALID: "extra must be an object", "request": value}
    out = {}
    for key, item in members.items():
        field = fields.get(key)
        if field is None:
            out[key] = item
        elif item is None and (ref["name"], key) in NULL_IS_LEFT_OUT:
            continue
        elif field.get("plain") and _is_zero(item) and not (field.get("empty_is_a_value") and item in ([], {})):
            continue
        else:
            host = field.get("host") or {}
            ref_ = {"k": "list", "of": {"k": "type", "name": host["descriptor"]}} if host.get("descriptor") else field["type"]
            out[key] = typed_equivalent(item, ref_, types)
    return out


NATIVE_OPERATIONS = ("agent.request.layer", "agent.request.compose")
_NATIVE: list = []
_NATIVE_CALLS: dict = {}


def native_library() -> Path | None:
    """The Rust library this comparison asks (ISH_NATIVE_LIBRARY, else the release build of this tree), or None."""
    candidates = [Path(os.environ["ISH_NATIVE_LIBRARY"]) if os.environ.get("ISH_NATIVE_LIBRARY") else None,
                  ROOT / "target" / "release" / "libish_core.dylib", ROOT / "target" / "release" / "libish_core.so",
                  ROOT / "target" / "release" / "ish_core.dll"]
    return next((path for path in candidates if path is not None and path.is_file()), None)


def rust_call(operation: str, payload) -> dict:
    """Rust's own answer (the envelope) for `operation`: the one place that decides what a layered or composed request is."""
    key = (operation, json.dumps(payload, sort_keys=True))
    if key not in _NATIVE_CALLS:
        _NATIVE_CALLS[key] = _rust_answer(operation, payload)
    return _NATIVE_CALLS[key]


def _rust_answer(operation: str, payload) -> dict:
    if not _NATIVE:
        path = native_library()
        if path is None:
            raise RuntimeError(f"{operation} is compared by Rust's own answer; build ish-core or set ISH_NATIVE_LIBRARY")
        lib = ctypes.CDLL(str(path))
        lib.ish_ffi_call.restype = ctypes.c_void_p
        lib.ish_ffi_call.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
        lib.ish_ffi_free.argtypes = [ctypes.c_void_p]
        _NATIVE.append(lib)
    lib = _NATIVE[0]
    raw = lib.ish_ffi_call(operation.encode(), json.dumps(payload).encode())
    try:
        return json.loads(ctypes.string_at(raw).decode())
    finally:
        lib.ish_ffi_free(raw)


NOT_PLANNED_HERE = "<names a handle of the SDK's process: compared as sent>"


# The kinds of handle a layered or composed request names that Rust looks up, with the operation that opens an empty one.
STAND_IN_CREATORS = {"context": "context.create", "skills": "skills.create"}
_STAND_INS: dict[tuple[str, int], str] = {}


def with_stand_in_handles(value):
    """`value` with each handle of the SDK's process (a per-process id) replaced by one open in this process, so Rust can
    answer the request: the n-th distinct handle of a kind, in key order, is the same stand-in for every SDK."""
    stands: dict[str, str] = {}
    counts: Counter = Counter()

    def stand_in(match):
        handle, kind = match.group(0), match.group(1)
        if handle not in stands:
            key = (kind, counts[kind])
            counts[kind] += 1
            if key not in _STAND_INS:
                _STAND_INS[key] = _rust_answer(STAND_IN_CREATORS[kind], {})["data"]["handle"]
            stands[handle] = _STAND_INS[key]
        return stands[handle]

    pattern = r"\b(" + "|".join(STAND_IN_CREATORS) + r")_(?:[0-9a-f]{32}|[0-9a-f]{8})\b"
    return json.loads(re.sub(pattern, stand_in, json.dumps(value, sort_keys=True)))


def names_a_live_handle(answer: dict) -> bool:
    """Whether Rust refused a request because a handle it names is not open in this process."""
    error = str(answer.get("error") or "")
    return bool(re.search(r"\b(?:[Ii]nvalid|[Uu]nknown) [a-z_ ]*handle\b|handle '[^']+' (?:is )?(?:not|closed)", error))


def rust_normalized(operation: str, value):
    """`agent.request.layer` and `agent.request.compose` are compared by what Rust answers, not by a copy of its rules: the layers'
    merge (a present member, null included, replaces the lower one; a layer that is neither an object nor null is refused) and
    the request composed from the host's primitives (names, order, descriptors, executors) are Rust's. Which layer a host SDK puts
    a member on, or whether a tool is listed in `request.tools` or as a primitive, is its own business: Rust answers the one
    request. A refusal is the answer too, and stays in the comparison."""
    answer = rust_call(operation, with_stand_in_handles(value))
    if not answer.get("ok"):
        if names_a_live_handle(answer):
            # The request names a handle of the SDK's own process, which this process cannot plan: every SDK would collapse
            # to the same refusal, so the request is compared as the SDK sent it (its handle ids are masked like all ids).
            return {NOT_PLANNED_HERE: value}
        return {INVALID: answer.get("error"), "code": answer.get("code")}
    data = dict(answer["data"])
    data["request"] = typed_equivalent(data["request"], {"k": "type", "name": "AgentRunRequest"}, _description()["types"])
    return data


def _typed_payload(value, op: str | None):
    if op in NATIVE_OPERATIONS:
        return rust_normalized(op, value)
    request = _description()["operations"].get(op, {}).get("request") if op else None
    return typed_equivalent(value, {"k": "type", "name": request}, _description()["types"]) if request else value


def shape(payload: str, op: str | None = None) -> str:
    """Request JSON with machine-specific values masked (ids, paths, timestamps, the port of each SDK's own mock server) and
    numbers and key order canonical, so SDKs can be compared."""
    try:
        payload = json.dumps(_canonical(_typed_payload(json.loads(payload), op), MEASURED.get(op, frozenset())),
                             sort_keys=True, separators=(",", ":"))
    except ValueError:
        pass
    return VOLATILE.sub("<v>", payload)


def top_keys(payload: str, op: str | None = None) -> tuple[str, ...]:
    try:
        value = _typed_payload(json.loads(payload), op)
    except ValueError:
        return ("<non-json>",)
    return tuple(sorted(_canonical(value))) if isinstance(value, dict) else ("<non-object>",)


def differential(traces: dict[tuple[str, str], list[tuple[str, str]]]) -> dict[str, dict[str, dict[str, list[str]]]]:
    """Per case and operation, request-key sets that differ between host SDKs.

    Every host SDK that reaches an operation in a case should hand Rust requests
    with the same top-level fields. A wrapper that injects a default, drops a
    field or renames one shows up as a key-set difference. Counts and values are
    not compared: SDKs legitimately batch or retry differently.
    """
    by_case: dict[str, dict[str, dict[str, set]]] = defaultdict(dict)
    for (case, sdk), rows in traces.items():
        if sdk not in HOST_SDKS:
            continue
        for op, payload in rows:
            by_case[case].setdefault(op, {}).setdefault(sdk, set()).add(top_keys(payload, op))
    diffs: dict[str, dict[str, dict[str, list[str]]]] = {}
    for case, ops in by_case.items():
        for op, per_sdk in ops.items():
            if len(per_sdk) < 2:
                continue
            union = set().union(*per_sdk.values())
            if all(keys == union for keys in per_sdk.values()):
                continue
            diffs.setdefault(case, {})[op] = {sdk: sorted({k for keys in sets for k in keys}) for sdk, sets in sorted(per_sdk.items())}
    return diffs


# `handle.release` is what a finalizer, Cleaner or destructor sends for an object left unclosed; when it runs depends on the
# language's collector, so its count is not compared, and a release never stands in for a close the others sent. Every
# other operation, `handle.close` included, is compared over every SDK that ran the case: an SDK that never sent an
# operation the others sent (or sent one none of the others did) is a count of 0 against theirs.
COUNTS_NOT_COMPARED = frozenset({"handle.release"})


def _cases() -> list:
    return json.loads((HERE / "cases.json").read_text(encoding="utf-8"))["cases"]


def polls_as_one_call(rows: list[tuple[str, str]], declared: list[str]) -> tuple[list[tuple[str, str]], list[str]]:
    """`rows` with the tries of each poll as one call, and what is wrong with the polls.

    A step with `poll_seconds` asks again until its answer comes, so how often it asks depends on the machine's speed. The runner
    writes `~poll` before the first try and `~polled` after the last. Between them stands the same call, once or more, with the same
    request to the letter, and the last one had the answer the step expects. The marks stand around exactly the steps that say
    `poll_seconds` (`declared`, in the case's order), so no other call can be left uncounted."""
    out: list[tuple[str, str]] = []
    problems: list[str] = []
    marked: list[str] = []
    step, tries = None, []
    for op, payload in rows:
        if op == "~poll":
            if step is not None:
                problems.append(f"the poll '{step}' has no end")
            step, tries = json.loads(payload)["step"], []
            marked.append(step)
        elif op == "~polled":
            note = json.loads(payload)
            if step != note["step"]:
                problems.append(f"the end of the poll '{note['step']}' has no start")
                continue
            if not tries:
                problems.append(f"the poll '{step}' made no call")
            elif len(set(tries)) > 1:
                problems.append(f"the tries of the poll '{step}' differ: {sorted({name for name, _ in tries})}")
                out.extend(tries)
            else:
                out.append(tries[0])
            if note["answered"] is not True:
                problems.append(f"the last try of the poll '{step}' did not have the expected answer")
            step, tries = None, []
        elif step is None or op.startswith("~") or op in COUNTS_NOT_COMPARED:
            out.append((op, payload))
        else:
            tries.append((op, payload))
    if step is not None:
        problems.append(f"the poll '{step}' has no end")
        out.extend(tries)
    if marked != declared:
        problems.append(f"polls {marked}, but the case's steps with poll_seconds are {declared}")
    return out, problems


def request_differences(traces: dict[tuple[str, str], list[tuple[str, str]]], cases: list | None = None) -> dict[str, list[str]]:
    """Per kind (keys | values | counts | polls): the `case/operation` pairs for which host SDKs sent Rust different requests.

    Every host SDK that reaches an operation in a case must hand Rust the same requests: the same top-level fields
    (keys), the same values once machine-specific ones are masked (values) and the same number of calls (counts). A
    wrapper that adds, drops or rewrites input, or retries or batches, shows up here. Every operation is compared over every
    SDK that ran the case: one an SDK never sent is a count of 0, so a dropped or an added call is a difference. The count
    of `handle.release` is not compared; the `~nochange` rows of a mutation run are not requests. The tries of a step with
    `poll_seconds` count as one call (`polls_as_one_call`; `cases` defaults to cases.json) where values and counts are
    compared. The keys are those `differential` records, of every request, so a run fails on exactly what it writes.
    """
    declared = {case["id"]: [step["key"] for step in case.get("operation_sequence") or [] if step.get("poll_seconds")]
                for case in (_cases() if cases is None else cases)}
    polls: list[str] = []
    by: dict[str, dict[str, dict[str, Counter]]] = defaultdict(lambda: defaultdict(lambda: defaultdict(Counter)))
    ran: dict[str, set[str]] = defaultdict(set)
    for (case, sdk), rows in traces.items():
        if sdk not in HOST_SDKS:
            continue
        ran[case].add(sdk)
        rows, problems = polls_as_one_call(rows, declared.get(case, []))
        polls.extend(f"{case}/{sdk}: {problem}" for problem in problems)
        for op, payload in rows:
            if op.startswith("~"):
                continue
            by[case][op][sdk][shape(payload, op)] += 1
    recorded = differential(traces)
    out: dict[str, list[str]] = {"keys": [], "values": [], "counts": [], "polls": sorted(polls)}
    for case, ops in sorted(recorded.items()):
        for op, per_sdk in sorted(ops.items()):
            out["keys"].append(f"{case}/{op}: " + "; ".join(f"{sdk}={keys}" for sdk, keys in per_sdk.items()))
    for case, ops in sorted(by.items()):
        if len(ran[case]) < 2:
            continue
        for op, per_sdk in ops.items():
            for sdk in ran[case]:
                per_sdk.setdefault(sdk, Counter())
        for op, per_sdk in sorted(ops.items()):
            label = f"{case}/{op}"
            reached = {sdk: c for sdk, c in per_sdk.items() if c}
            sets = {sdk: set(c) for sdk, c in reached.items()}
            if op not in recorded.get(case, {}) and len(sets) > 1 and any(sets[sdk] != set().union(*sets.values()) for sdk in sets):
                out["values"].append(f"{label}: SDKs {sorted(reached)} sent different request values")
            totals = {sdk: sum(c.values()) for sdk, c in per_sdk.items()}
            if op not in COUNTS_NOT_COMPARED and len(set(totals.values())) > 1:
                out["counts"].append(f"{label}: calls per SDK {dict(sorted(totals.items()))}")
    return out


def differential_errors(traces: dict[tuple[str, str], list[tuple[str, str]]]) -> list[str]:
    return [f"request {kind} are wrong: {row}" if kind == "polls" else f"request {kind} differ between SDKs: {row}" for kind, rows in request_differences(traces).items() for row in rows]


DESCRIPTION = ROOT / "sdks/generator/describe/api.json"


def member_types(shape: dict, types: dict) -> dict:
    """The members a typed value may carry: a struct's fields; a union's are those of its variants (one variant applies,
    and a null member of any of them is a null member)."""
    if shape["kind"] == "union":
        return {key: ref for variant in shape["variants"] for key, ref in member_types(types[variant], types).items()}
    return {field["key"]: field["type"] for field in shape.get("fields", [])}


def null_members(value, ref, types: dict, path: str = "") -> list[str]:
    """The paths of every null member of a typed value (`ref` is a type reference of the description). The content of an
    untyped (any JSON) member is data, not a member of a generated type, and is not read."""
    kind = ref["k"]
    if kind == "list" and isinstance(value, list):
        return [found for index, item in enumerate(value) for found in null_members(item, ref["of"], types, f"{path}/{index}")]
    if kind == "map" and isinstance(value, dict):
        return [found for key, item in value.items() for found in null_members(item, ref["of"], types, f"{path}/{key}")]
    shape = types.get(ref.get("name", "")) if kind == "type" else None
    if shape is None or not isinstance(value, dict):
        return []
    fields = member_types(shape, types)
    out: list[str] = []
    for key, item in value.items():
        if item is None and key in fields and fields[key]["k"] == "json":
            continue  # null is a JSON value: the content of an any-JSON member (a payload under validation, a recorded datum) is data
        if item is None and key in fields:
            out.append(f"{path}/{key}")
        elif key in fields:
            out.extend(null_members(item, fields[key], types, f"{path}/{key}"))
    return out


def stated_nulls(cases: list) -> dict[tuple[str, str], set[str]]:
    """The null members a case writes into a request itself, per case and operation: those are the caller's data, which an
    SDK hands to Rust as given (Rust refuses a user message with null content, so it must receive it)."""
    def paths(value, path=""):
        if value is None:
            yield path
        elif isinstance(value, dict):
            for key, item in value.items():
                yield from paths(item, f"{path}/{key}")
        elif isinstance(value, list):
            for index, item in enumerate(value):
                yield from paths(item, f"{path}/{index}")

    out: dict[tuple[str, str], set[str]] = defaultdict(set)
    for case in cases:
        for step in case.get("operation_sequence") or []:
            if "operation" in step:
                out[(case["id"], step["operation"])].update(paths(step.get("payload")))
    return out


def null_member_errors(traces: dict[tuple[str, str], list[tuple[str, str]]], cases: list | None = None) -> list[str]:
    """No host SDK sends a null member of a generated request type to Rust: an unset member is absent, and null and unset
    are the same thing in every SDK (a typed value cannot tell them apart), so a null member on the wire is an SDK deciding
    something Rust must, unless the case itself states that null (`stated_nulls`; `cases` defaults to cases.json). Read from
    the request type of each operation in the SDK description."""
    description = json.loads(DESCRIPTION.read_text(encoding="utf-8"))
    if cases is None:
        cases = _cases()
    stated = stated_nulls(cases)
    errors: list[str] = []
    for (case, sdk), rows in sorted(traces.items()):
        if sdk not in HOST_SDKS:
            continue
        for op, payload in rows:
            request = description["operations"].get(op, {}).get("request")
            try:
                found = null_members(json.loads(payload), {"k": "type", "name": request}, description["types"]) if request else []
            except ValueError:
                continue
            found = [path for path in found if path not in stated.get((case, op), ())]
            if found:
                errors.append(f"{sdk} sent a null member in {case}/{op}: {sorted(set(found))[:5]}")
    return errors

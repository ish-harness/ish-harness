#!/usr/bin/env python3
"""Audit: every successful response Rust really returned must validate against its closed response schema.

The recorded responses come from the Rust dispatcher itself. Set ``ISH_ABI_RESPONSE_TRACE_FILE=<file>`` while
running anything that calls ``ish_invoke_json`` (a conformance run, an SDK unit-test run, the generated Go SDK);
every call appends ``operation<TAB>response envelope``. Then:

    python3 sdks/conformance/check_response_schemas.py <file> [--require-all]

A response with a member the closed schema does not list (or a missing required member, a wrong type, ...) is
drift between Rust and the published spec. Error envelopes (``ok`` false) are skipped; they have no data schema. A line
that is not an ``operation<TAB>envelope`` row fails the check (Rust writes each line whole).
``--require-all`` additionally fails when some operation produced no successful response in the trace.

An operation whose contract is that it never succeeds names the codes it fails with (``always_fails``) and has the response
schema ``{"not": {}}`` (beside its ``$schema``), which accepts nothing. For it any success fails the check, and ``--require-all`` requires that the codes
of its failures are exactly the declared ones: a code never seen and a code not declared both fail.
The validator is a small stdlib implementation of the JSON Schema subset the catalog uses.
"""

from __future__ import annotations

import argparse
import base64
import binascii
import json
import re
import sys
from collections.abc import Iterable, Iterator
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCHEMAS = ROOT / "crates" / "ish-core" / "schemas" / "operation-schemas.json"
ERROR_CODES = SCHEMAS.with_name("error-codes.json")
UNSATISFIABLE = {"not": {}}


def _type_ok(name: str, value) -> bool:
    if name == "object":
        return isinstance(value, dict)
    if name == "array":
        return isinstance(value, list)
    if name == "string":
        return isinstance(value, str)
    if name == "boolean":
        return isinstance(value, bool)
    if name == "null":
        return value is None
    if name == "number":
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    if name == "integer":
        return (isinstance(value, int) and not isinstance(value, bool)) or (isinstance(value, float) and value.is_integer())
    raise ValueError(f"unsupported schema type {name!r}")


SUPPORTED = {
    "$schema", "$id", "$comment", "title", "description", "default", "examples", "type", "properties", "required",
    "additionalProperties", "items", "enum", "const", "oneOf", "anyOf", "allOf", "not", "minimum", "maximum", "minLength",
    "maxLength", "pattern", "maxItems", "minItems", "format", "$defs", "$ref", "contentEncoding", "exclusiveMinimum",
    "exclusiveMaximum",
    # ISH annotations for the SDK generators; they do not constrain a value.
    "x-ish-string-shorthand", "x-ish-name", "x-ish-type", "x-ish-secret", "x-ish-secret-extra",
    "x-ish-judged-by-reader",
    # Why the names of this object are not fixed (the caller's own, or a message sent on as it is): the check of names stops here.
    "x-ish-free-form",
}

# The ``contentEncoding`` values the catalog uses, with the check that a string really is so encoded.
CONTENT_ENCODINGS = {"base64": lambda text: _is_base64(text)}


def _is_base64(text: str) -> bool:
    """Whether ``text`` is standard (RFC 4648, padded) base64."""
    try:
        base64.b64decode(text, validate=True)
    except (binascii.Error, ValueError):
        return False
    return True


def validate(schema, value, path="$", root=None) -> list[str]:
    """Return the list of violations of ``schema`` by ``value`` (empty when valid)."""
    root = schema if root is None else root
    if schema is True or schema == {}:
        return []
    if schema is False:
        return [f"{path}: nothing is allowed here"]
    unknown = set(schema) - SUPPORTED
    if unknown:
        raise ValueError(f"{path}: unsupported schema keywords {sorted(unknown)}")
    errors: list[str] = []
    if "$ref" in schema:
        name = schema["$ref"].removeprefix("#/$defs/")
        if name not in root.get("$defs", {}):
            raise ValueError(f"{path}: unresolved $ref {schema['$ref']!r}")
        errors += validate(root["$defs"][name], value, path, root)
    if "type" in schema:
        names = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
        if not any(_type_ok(name, value) for name in names):
            return [f"{path}: expected {'|'.join(names)}, got {json.dumps(value)[:60]}"]
    if "const" in schema and value != schema["const"]:
        errors.append(f"{path}: expected const {schema['const']!r}")
    if "enum" in schema and value not in schema["enum"]:
        errors.append(f"{path}: {value!r} not in enum")
    for key, branch in (("oneOf", "exactly one"), ("anyOf", "at least one")):
        if key in schema:
            passing = sum(1 for option in schema[key] if not validate(option, value, path, root))
            if passing == 0 or (key == "oneOf" and passing != 1):
                errors.append(f"{path}: matches {passing} {key} branches, needs {branch}")
    if "not" in schema and not validate(schema["not"], value, path, root):
        errors.append(f"{path}: matches the schema of 'not'")
    for option in schema.get("allOf", []):
        errors += validate(option, value, path, root)
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if "minimum" in schema and value < schema["minimum"]:
            errors.append(f"{path}: {value} < minimum {schema['minimum']}")
        if "maximum" in schema and value > schema["maximum"]:
            errors.append(f"{path}: {value} > maximum {schema['maximum']}")
        if "exclusiveMinimum" in schema and value <= schema["exclusiveMinimum"]:
            errors.append(f"{path}: {value} <= exclusiveMinimum {schema['exclusiveMinimum']}")
        if "exclusiveMaximum" in schema and value >= schema["exclusiveMaximum"]:
            errors.append(f"{path}: {value} >= exclusiveMaximum {schema['exclusiveMaximum']}")
    if isinstance(value, str):
        if "minLength" in schema and len(value) < schema["minLength"]:
            errors.append(f"{path}: shorter than minLength {schema['minLength']}")
        if "maxLength" in schema and len(value) > schema["maxLength"]:
            errors.append(f"{path}: longer than maxLength {schema['maxLength']}")
        if "pattern" in schema and not re.search(schema["pattern"], value):
            errors.append(f"{path}: does not match pattern {schema['pattern']!r}")
        if "contentEncoding" in schema:
            encoding = schema["contentEncoding"]
            if encoding not in CONTENT_ENCODINGS:
                raise ValueError(f"{path}: unsupported contentEncoding {encoding!r}")
            if not CONTENT_ENCODINGS[encoding](value):
                errors.append(f"{path}: not valid {encoding} (contentEncoding)")
    if isinstance(value, list):
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            errors.append(f"{path}: more than maxItems")
        if "minItems" in schema and len(value) < schema["minItems"]:
            errors.append(f"{path}: fewer than minItems")
        if "items" in schema:
            for index, item in enumerate(value):
                errors += validate(schema["items"], item, f"{path}[{index}]", root)
    if isinstance(value, dict):
        properties = schema.get("properties", {})
        for name in schema.get("required", []):
            if name not in value:
                errors.append(f"{path}: missing required member {name!r}")
        extra = schema.get("additionalProperties", True)
        for name, member in value.items():
            if name in properties:
                errors += validate(properties[name], member, f"{path}.{name}", root)
            elif extra is False:
                errors.append(f"{path}: member {name!r} is not in the closed schema")
            elif isinstance(extra, dict):
                errors += validate(extra, member, f"{path}.{name}", root)
    return errors


def load_catalog(path: Path = SCHEMAS) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))["operations"]


def marker_problems(catalog: dict, known_codes: Iterable[str]) -> list[str]:
    """What is wrong with the ``always_fails`` markers: each names known codes, and stands exactly where nothing satisfies the response schema."""
    known = set(known_codes)
    problems = []
    for op, entry in sorted(catalog.items()):
        marked = "always_fails" in entry
        unsatisfiable = {key: value for key, value in entry["response_schema"].items() if key != "$schema"} == UNSATISFIABLE
        if marked != unsatisfiable:
            problems.append(f"{op}: always_fails and the response schema {json.dumps(UNSATISFIABLE)} belong together")
        codes = entry.get("always_fails", [])
        if marked and (not codes or len(set(codes)) != len(codes)):
            problems.append(f"{op}: always_fails must list its codes, each once")
        problems.extend(f"{op}: always_fails names {code!r}, which is not in error-codes.json" for code in codes if code not in known)
    return problems


def failure_problems(catalog: dict, failures: dict[str, set]) -> list[str]:
    """How the codes an ``always_fails`` operation failed with (``failures``) differ from the codes it declares."""
    problems = []
    for op, entry in sorted(catalog.items()):
        if "always_fails" in entry:
            declared, seen = set(entry["always_fails"]), failures.get(op, set())
            problems.extend(f"{op}: never failed with its declared code {code!r}" for code in sorted(declared - seen))
            problems.extend(f"{op}: failed with {code!r}, which always_fails does not declare" for code in sorted(seen - declared, key=str))
    return problems


def read_rows(lines: Iterable[str], malformed: list[str] | None = None) -> Iterator[tuple[str, dict]]:
    """The `operation<TAB>envelope` rows of a trace. Rust writes each line whole under a lock, so a line that is not such a row (no
    operation, no envelope, or an envelope that is not JSON) is a broken trace: it is appended to `malformed`, never dropped quietly."""
    for number, line in enumerate(lines, 1):
        if not line.strip():
            continue
        op, tab, body = line.partition("\t")
        if op.startswith("~"):
            continue
        try:
            if not op or not tab or not body:
                raise ValueError("not an operation<TAB>envelope row")
            row = op, json.loads(body)
        except ValueError as error:
            if malformed is not None:
                malformed.append(f"line {number}: {error}: {line.rstrip()[:120]!r}")
            continue
        yield row


def parse_rows(text: str, malformed: list[str] | None = None) -> list[tuple[str, dict]]:
    return list(read_rows(text.splitlines(), malformed))


def audit(rows, catalog, failures: dict[str, set] | None = None) -> tuple[dict[str, list[str]], dict[str, int]]:
    """Return ({operation: distinct violations}, {operation: successful responses checked}); the codes the ``always_fails`` operations
    failed with are added to ``failures``."""
    violations: dict[str, list[str]] = {}
    checked: dict[str, int] = {}
    for op, envelope in rows:
        if op not in catalog:
            continue
        if envelope.get("ok") is not True:
            if failures is not None and "always_fails" in catalog[op]:
                failures.setdefault(op, set()).add(envelope.get("code"))
            continue
        checked[op] = checked.get(op, 0) + 1
        for message in validate(catalog[op]["response_schema"], envelope.get("data")):
            bucket = violations.setdefault(op, [])
            if message not in bucket:
                bucket.append(message)
    return violations, checked


def response_types() -> tuple[dict, dict]:
    """({operation: its response type}, {type: description}) of sdks/generator/describe/api.json."""
    api = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
    return {method["op"]: method["response"] for method in api["operation_methods"] if method["response"] in api["types"]}, api["types"]


def undeclared(types: dict, ref: dict, value, path: str, schema=None, root=None) -> Iterator[str]:
    """The names in `value` that the response type `ref` does not declare: a member Rust sends that no SDK can show by a name.

    `schema` is the response schema at this place. It says where the names are not fixed: `x-ish-free-form` (with its reason),
    or an `additionalProperties` that is itself a schema (a map keyed by the caller)."""
    schema, root = schema if isinstance(schema, dict) else {}, root or schema or {}
    if "$ref" in schema:
        schema = root["$defs"][schema["$ref"].removeprefix("#/$defs/")]
    if "x-ish-free-form" in schema:
        return
    branches = [schema, *schema.get("oneOf", []), *schema.get("anyOf", [])]
    if ref["k"] == "list" and isinstance(value, list):
        for item in value:
            yield from undeclared(types, ref["of"], item, f"{path}[]", schema.get("items"), root)
    elif ref["k"] == "map" and isinstance(value, dict):
        for item in value.values():
            yield from undeclared(types, ref["of"], item, f"{path}.*", schema.get("additionalProperties"), root)
    elif ref["k"] == "type" and isinstance(value, dict):
        described = types[ref["name"]]
        variants = [types[name] for name in described.get("variants", [])] or [described]
        fields = {field["key"]: field for variant in variants for field in variant.get("fields", []) if field.get("key")}
        properties = {name: spec for branch in branches for name, spec in branch.get("properties", {}).items()}
        for name, member in value.items():
            if name in fields:
                yield from undeclared(types, fields[name]["type"], member, f"{path}.{name}", properties.get(name), root)
            elif not isinstance(schema.get("additionalProperties"), dict):
                yield f"{path}.{name}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("trace", type=Path, nargs="+", help="file(s) written via ISH_ABI_RESPONSE_TRACE_FILE")
    parser.add_argument("--require-all", action="store_true", help="fail when an operation has no successful response (one that always fails: when its codes are not the declared ones)")
    args = parser.parse_args()
    catalog = load_catalog()
    malformed: list[str] = []
    count = 0

    def rows() -> Iterator[tuple[str, dict]]:
        # One line at a time: the trace of a full run over six SDKs is about a gigabyte.
        nonlocal count
        for path in args.trace:
            bad: list[str] = []
            with path.open(encoding="utf-8", errors="replace", newline="\n") as lines:
                for row in read_rows(lines, bad):
                    count += 1
                    yield row
            malformed.extend(f"{path}: {line}" for line in bad)

    failures: dict[str, set] = {}
    answered, types = response_types()
    names: set[str] = set()

    def noted() -> Iterator[tuple[str, dict]]:
        for op, envelope in rows():
            if op in answered and envelope.get("ok") is True:
                names.update(undeclared(types, {"k": "type", "name": answered[op]}, envelope.get("data"), op, catalog[op]["response_schema"]))
            yield op, envelope

    violations, checked = audit(noted(), catalog, failures)
    if not count or not catalog:
        raise ValueError("response schema check requires nonempty traces and catalog")
    for line in malformed:
        print(f"MALFORMED {line}", file=sys.stderr)
    for op in sorted(violations):
        for message in violations[op]:
            print(f"DRIFT {op}: {message}", file=sys.stderr)
    always_fail = {op for op, entry in catalog.items() if "always_fails" in entry}
    unchecked = sorted(set(catalog) - set(checked) - always_fail)
    contract = marker_problems(catalog, json.loads(ERROR_CODES.read_text(encoding="utf-8"))["codes"])
    if args.require_all:
        contract += failure_problems(catalog, failures)
    for problem in contract:
        print(f"ALWAYS FAILS {problem}", file=sys.stderr)
    print(f"{count} responses, {len(checked)}/{len(catalog)} operations with a successful response, "
          f"{len(violations)} operations drifting, {len(always_fail)} that always fail")
    # an open object of a schema lets Rust send a name the generated type does not declare: that fails, unless the schema says why
    for name in sorted(names):
        print(f"UNDECLARED {name}")
    print(f"{len(names)} names in answers that the response type does not declare")
    if unchecked:
        print(f"no successful response recorded for {len(unchecked)} operations: {', '.join(unchecked)}")
    if malformed:
        print(f"{len(malformed)} trace lines are not an operation<TAB>envelope row")
    if malformed or violations or contract or names or (args.require_all and unchecked):
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

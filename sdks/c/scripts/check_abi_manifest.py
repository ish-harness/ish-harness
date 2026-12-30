#!/usr/bin/env python3
"""Check the operation schemas and the README against the Rust dispatcher.

sdks/c/abi/operations.json and sdks/c/include/ish.h are generated from Rust by sdks/generator/targets/c_abi.py
(`python3 sdks/generator/generate.py`; git ignores them); this script checks what is still authored: the operation schema
catalog, the README operation reference, facades.json and host-callbacks.json.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "generator"))
from targets import c_abi  # noqa: E402


ROOT = Path(__file__).resolve().parents[3]
RUST_SOURCE = ROOT / "crates/ish-core/src/ffi.rs"
C_API_SOURCE = ROOT / "crates/ish-core/src/ffi/c_api.rs"
README = ROOT / "sdks/c/README.md"
SCHEMAS = ROOT / "crates/ish-core/schemas/operation-schemas.json"
RUST_SCHEMA_KEYWORDS = {
    "$schema",
    "title",
    "description",
    "type",
    "enum",
    "const",
    "properties",
    "required",
    "items",
    "maxItems",
    "additionalProperties",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "pattern",
    "default",
    # Catalog dialect extensions (ish_data_plane::abi::validate_catalog_*): local definitions and
    # alternatives. Host-supplied schemas (MCP, evaluation) do not get these.
    "$defs",
    "$ref",
    "oneOf",
    "anyOf",
    "minItems",
    # Annotation: a string holding standard-alphabet base64 bytes (SDK generators derive byte overloads).
    "contentEncoding",
    # Annotation: a value type's string shorthand (a bare string names only that member; SDK generators derive the
    # string-taking forms and a from_<member> constructor).
    "x-ish-string-shorthand",
    # Annotation: the name SDK generators give an operation payload type (validation ignores it).
    "x-ish-name",
    # Annotation: the member's SDK type is the untyped JSON value although validation still requires its schema type.
    "x-ish-type",
    "x-ish-handle",
    "x-ish-host",
    "x-ish-per-run",
    "x-ish-empty-is-a-value",
    # Annotation: Rust refuses the empty value and leaving the member out permits nothing more, so it stays plain.
    "x-ish-empty-is-refused",
    # Annotation: the member holds a credential, so no SDK's debug text shows its value.
    "x-ish-secret",
    "x-ish-secret-extra",
    # Annotation: a fact of the call the SDK writes into the request, a member of no SDK type.
    "x-ish-sent-by-sdk",
    # Annotation: the walk of a request leaves this required string to its reader.
    "x-ish-judged-by-reader",
    # Annotation: why the names of this object are not fixed.
    "x-ish-free-form",
}


def dispatcher_operations(_source: str = "") -> list[str]:
    """The operation names the Rust dispatcher matches (the generator's reading, sdks/generator/targets/c_abi.py)."""
    return c_abi.dispatcher_operations()


def abi_version(_source: str = "") -> tuple[int, int, int]:
    encoded = c_abi.parse_rust()["abi_version"]
    return encoded >> 16, encoded & 0xFFFF, encoded


def documented_operations(readme: str) -> list[str]:
    marker = "## Complete operation name reference"
    if marker not in readme:
        raise ValueError("README operation reference section was not found")
    section = readme.split(marker, 1)[1]
    return sorted(set(re.findall(r"\b[a-z][a-z0-9_]*(?:\.[a-z0-9_]+)+\b", section)))


def documented_operation_count(readme: str) -> int | None:
    match = re.search(
        r"This list contains all (\d+) operation names currently accepted by the Rust C ABI dispatcher\.",
        readme,
    )
    return int(match.group(1)) if match else None


def expected_manifest(_source: str = "") -> dict[str, object]:
    """operations.json as the generator renders it from Rust (`generate.py` writes it; git ignores it)."""
    return c_abi.manifest(c_abi.parse_rust())


def check_schema_keywords(schema: object, path: str, defs: dict | None = None) -> None:
    """Every keyword must be one the Rust validator supports; `$ref` must name a local `$defs` entry."""
    if isinstance(schema, bool):
        return
    if not isinstance(schema, dict):
        raise ValueError(f"{path} must be an object or boolean schema")
    if defs is None:
        defs = schema.get("$defs", {})
    unknown = sorted(set(schema) - RUST_SCHEMA_KEYWORDS)
    if unknown:
        raise ValueError(f"{path} uses keywords unsupported by Rust validator: {unknown}")
    reference = schema.get("$ref")
    if reference is not None and reference.removeprefix("#/$defs/") not in defs:
        raise ValueError(f"{path} $ref {reference!r} names no local $defs entry")
    for name, property_schema in schema.get("properties", {}).items():
        check_schema_keywords(property_schema, f"{path}.properties.{name}", defs)
    if "items" in schema:
        check_schema_keywords(schema["items"], f"{path}.items", defs)
    additional = schema.get("additionalProperties")
    if isinstance(additional, (dict, bool)):
        check_schema_keywords(additional, f"{path}.additionalProperties", defs)
    for name, definition in schema.get("$defs", {}).items():
        check_schema_keywords(definition, f"{path}.$defs.{name}", defs)
    for keyword in ("oneOf", "anyOf"):
        for index, branch in enumerate(schema.get(keyword, [])):
            check_schema_keywords(branch, f"{path}.{keyword}[{index}]", defs)


DOCUMENTED_NUMBERS = (
    # (file, pattern with groups: ABI version, operation count)
    ("README.md", r"C ABI is at version (\d+\.\d+), with (\d+) registered operations and (\d+) published"),
    ("sdks/README.md", r"C ABI:\*\* version (\d+\.\d+), with (\d+) operation names and (\d+) published"),
    ("ARCHITECTURE.md", r"C ABI is version (\d+\.\d+) with (\d+) registered operations and (\d+)\s+published"),
    ("sdks/c/README.md", r"The ABI is at version (\d+\.\d+) and accepts (\d+) operations()"),
)
DOCUMENTED_COUNTS = (
    ("sdks/conformance/README.md", r"sweep over all (\d+)\s+operations"),
    ("sdks/conformance/README.md", r"in the (\d+) published request schemas"),
)


def check_documented_numbers(version: dict, count: int, catalog: dict) -> None:
    """Every README that states the ABI version or the operation count states the real ones; the C README's table of
    control_plane operations lists the members of the published schemas."""
    want = f"{version['major']}.{version['minor']}"
    for name, pattern in DOCUMENTED_NUMBERS:
        found = re.search(pattern, (ROOT / name).read_text(encoding="utf-8"))
        if not found:
            raise ValueError(f"{name} must state the ABI version and operation count (pattern {pattern!r})")
        counts = [int(group) for group in found.groups()[1:] if group]
        if found.group(1) != want or any(value != count for value in counts):
            raise ValueError(f"{name} states ABI {found.group(1)} with {counts}; Rust has ABI {want} with {count} operations")
    for name, pattern in DOCUMENTED_COUNTS:
        found = re.search(pattern, (ROOT / name).read_text(encoding="utf-8"))
        if not found or int(found.group(1)) != count:
            raise ValueError(f"{name} must state {count} operations (pattern {pattern!r})")
    operations = catalog["operations"]
    rows = re.finditer(r"^\| `(control_plane\.\w+)` \| `\{(.*?)\}` \| `\{(.*?)\}` \|$", README.read_text(encoding="utf-8"), re.M)
    for row in rows:
        for side, text in (("request_schema", row.group(2)), ("response_schema", row.group(3))):
            listed = {member.strip().rstrip("?") for member in text.split(",") if member.strip()}
            declared = set(operations[row.group(1)][side].get("properties", {}))
            if listed != declared:
                raise ValueError(
                    f"{README.relative_to(ROOT)} lists {row.group(1)} {side} members {sorted(listed)}; "
                    f"the schema declares {sorted(declared)}"
                )


def never_succeeds_schema(dialect: str) -> dict:
    """The response schema of an operation marked `always_fails`: nothing satisfies it. No other schema may use `not`."""
    return {"$schema": dialect, "not": {}}


def check_payload_schemas(source: str, manifest: dict[str, object]) -> None:
    try:
        catalog = json.loads(SCHEMAS.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ValueError(f"Could not read operation schemas: {error}") from error

    def integral_floats(node: object, path: str) -> list[str]:
        # JavaScript prints 2.0 as 2, so the catalog digest would differ between SDKs.
        if isinstance(node, float) and node.is_integer():
            return [path]
        if isinstance(node, dict):
            return [hit for key, value in node.items() for hit in integral_floats(value, f"{path}/{key}")]
        if isinstance(node, list):
            return [hit for index, value in enumerate(node) for hit in integral_floats(value, f"{path}[{index}]")]
        return []

    if floats := integral_floats(catalog, ""):
        raise ValueError(f"Operation schemas must write whole numbers as integers (2, not 2.0): {floats[:5]}")

    version = manifest["abi_version"]
    expected_version = f"{version['major']}.{version['minor']}"
    if catalog.get("abi_version") != expected_version:
        raise ValueError(
            f"Operation schemas target ABI {catalog.get('abi_version')!r}, "
            f"but Rust reports {expected_version}"
        )
    schemas = catalog.get("operations")
    if not isinstance(schemas, dict) or not schemas:
        raise ValueError("Operation schema catalog must contain an operations object")
    if catalog.get("covered_operation_count") != len(schemas):
        raise ValueError("Operation schema coverage count does not match its operations map")
    uncovered = sorted(set(manifest["operations"]) - set(schemas))
    if uncovered:
        raise ValueError(
            f"{len(uncovered)} ABI operations have no published request/response schema in "
            f"{SCHEMAS}; every operation needs one before it can land: {uncovered}"
        )
    readme_text = README.read_text(encoding="utf-8")
    stated = re.search(r"covers all (\d+)\s+operations", readme_text)
    if not stated or int(stated.group(1)) != len(schemas):
        raise ValueError(
            f"{README.relative_to(ROOT)} must state that the schema catalog covers all "
            f"{len(schemas)} operations"
        )
    check_documented_numbers(version, len(schemas), catalog)
    if catalog.get("coverage") != "complete":
        raise ValueError("Operation schema coverage must be marked complete")
    if not isinstance(catalog.get("enforcement"), str):
        raise ValueError("Operation schema catalog must state its runtime enforcement status")
    if catalog.get("schema_dialect") != "https://json-schema.org/draft/2020-12/schema":
        raise ValueError("Operation schema catalog uses an unsupported JSON Schema dialect")
    unknown = sorted(set(schemas) - set(manifest["operations"]))
    if unknown:
        raise ValueError(f"Schemas reference unknown Rust operations: {unknown}")

    for operation, entry in schemas.items():
        if not isinstance(entry, dict):
            raise ValueError(f"Schema entry for {operation} must be an object")
        for direction in ("request_schema", "response_schema"):
            schema = entry.get(direction)
            if not isinstance(schema, dict) or schema.get("$schema") != catalog["schema_dialect"]:
                raise ValueError(f"{operation}.{direction} must be a JSON Schema object")
            if direction == "response_schema" and "always_fails" in entry:
                if schema != never_succeeds_schema(catalog["schema_dialect"]):
                    raise ValueError(f"{operation} is marked always_fails, so its response_schema must accept nothing: "
                                     f"{json.dumps(never_succeeds_schema(catalog['schema_dialect']))}")
                continue
            root_type = schema.get("type")
            root_types = [root_type] if isinstance(root_type, str) else root_type
            if direction == "request_schema":
                # Requests are JSON objects; a few callers may also send null for "no options".
                if not root_types or "object" not in root_types:
                    raise ValueError(f"{operation}.{direction} must accept a JSON object")
            elif root_type is not None and not (
                isinstance(root_types, list) and all(isinstance(t, str) for t in root_types)
            ):
                # Some responses are arrays or any JSON value; an omitted root type means "any".
                raise ValueError(f"{operation}.{direction} has an invalid root type")
            check_schema_keywords(schema, f"{operation}.{direction}")
            properties = schema.get("properties", {})
            if not isinstance(properties, dict):
                raise ValueError(f"{operation}.{direction}.properties must be an object")
            required = schema.get("required", [])
            if not isinstance(required, list) or not set(required) <= set(properties):
                raise ValueError(f"{operation}.{direction}.required references missing properties")

    ffi_files = [ROOT / "crates/ish-core/src/ffi.rs"] + sorted(ROOT.glob("crates/ish-core/src/ffi/*.rs"))
    bodies: dict[str, str] = {}
    for rf in ffi_files:
        text = rf.read_text(encoding="utf-8")
        branches = list(re.finditer(r'^\s*"([a-z0-9_]+\.[a-z0-9_.]+)"\s*=>', text, re.MULTILINE))
        for index, branch in enumerate(branches):
            end = branches[index + 1].start() if index + 1 < len(branches) else len(text)
            body = text[branch.end():end]
            # The last arm of a match also spans whatever follows the match; stop at its wildcard arm.
            wildcard = re.search(r"^\s*_\s*=>", body, re.MULTILINE)
            bodies[branch.group(1)] = body[: wildcard.start()] if wildcard else body

    def read_fields(code: str, variable: str) -> set[str]:
        # Test-only hooks (for example model.decide's mock_response) are not part of the ABI.
        code = re.sub(r"#\[cfg\(test\)\]\s*\n[^\n]*", "", code)
        return set(re.findall(r"\b" + re.escape(variable) + r'\s*\.get\("([^"]+)"\)', code))

    for operation, entry in schemas.items():
        request = entry["request_schema"]
        properties = request.get("properties", {})
        fields = read_fields(bodies.get(operation, ""), "args")
        if operation == "agent.run":
            ffi_code = (ROOT / "crates/ish-core/src/ffi.rs").read_text(encoding="utf-8")
            function_start = ffi_code.index("fn run_agent(")
            function_end = ffi_code.index("pub fn ish_invoke_json(", function_start)
            helper = ffi_code[function_start:function_end]
            fields |= read_fields(helper, "args")
            config = (ROOT / "crates/ish-engine/src/config.rs").read_text(encoding="utf-8")
            config_start = config.index("pub fn from_json(")
            fields |= read_fields(config[config_start:config_start + 4000], "val")
            model_fields = read_fields(helper, "model_cfg")
            tool_fields = read_fields(helper, "tool")
            model_properties = properties.get("model", {}).get("properties", {})
            tool_items = properties.get("tools", {}).get("items", {})
            if "$ref" in tool_items:  # the one ToolDescriptor definition
                tool_items = request["$defs"][tool_items["$ref"].rsplit("/", 1)[-1]]
            tool_properties = tool_items.get("properties", {})
            action_properties = (
                properties.get("approved_actions", {}).get("items", {}).get("properties", {})
            )
            if missing := sorted(model_fields - set(model_properties)):
                raise ValueError(f"agent.run model schema misses Rust fields: {missing}")
            if missing := sorted(tool_fields - set(tool_properties)):
                raise ValueError(f"agent.run tool schema misses Rust fields: {missing}")
            action_fields = read_fields(helper, "action")
            if missing := sorted(action_fields - set(action_properties)):
                raise ValueError(f"agent.run approved-action schema misses Rust fields: {missing}")
            structured_schema = properties.get("structured_output_schema", {})
            if structured_schema.get("type") != ["object", "null"]:
                raise ValueError(
                    "agent.run structured_output_schema must accept a JSON Schema object or null"
                )
            retries_schema = properties.get("structured_output_retries", {})
            if (
                retries_schema.get("type") != "integer"
                or retries_schema.get("minimum") != 0
                or retries_schema.get("maximum") != 5
                or retries_schema.get("default") != 1
            ):
                raise ValueError(
                    "agent.run structured_output_retries must document the Rust 0..5 bound and default 1"
                )

        if missing := sorted(fields - set(properties)):
            raise ValueError(f"{operation} request schema misses Rust fields: {missing}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--write",
        action="store_true",
        help="regenerate operations.json and ish.h (same as sdks/generator/generate.py --target c)",
    )
    args = parser.parse_args()
    if args.write:
        import subprocess

        return subprocess.call([sys.executable, str(ROOT / "sdks/generator/generate.py"), "--target", "c"])

    try:
        source = RUST_SOURCE.read_text(encoding="utf-8")
        if C_API_SOURCE.exists():
            source = source + "\n" + C_API_SOURCE.read_text(encoding="utf-8")
        readme = README.read_text(encoding="utf-8")
        expected = expected_manifest(source)
        documented = documented_operations(readme)
        listed_count = documented_operation_count(readme)
        check_payload_schemas(source, expected)
    except (OSError, ValueError) as error:
        print(f"ABI manifest check failed: {error}", file=sys.stderr)
        return 1

    actual_names = expected["operations"]
    if documented != actual_names:
        print(
            "README ABI operation reference differs from Rust dispatcher. "
            f"Missing: {sorted(set(actual_names) - set(documented))}; "
            f"extra: {sorted(set(documented) - set(actual_names))}",
            file=sys.stderr,
        )
        return 1
    if listed_count != len(actual_names):
        print(
            "README ABI operation count differs from Rust dispatcher "
            f"({listed_count!r} documented, {len(actual_names)} implemented)",
            file=sys.stderr,
        )
        return 1

    import check_facades

    facade_errors = check_facades.check_facades(*check_facades.load())
    if facade_errors:
        print("sdks/c/abi/facades.json is stale or invalid:", *facade_errors, sep="\n  ", file=sys.stderr)
        return 1

    import check_host_callbacks

    callback_errors = check_host_callbacks.check(*check_host_callbacks.load())
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import sync_data_plane_schemas

    drift = sync_data_plane_schemas.check()
    if drift:
        print(*drift, sep="\n", file=sys.stderr)
        return 1
    if callback_errors:
        print(
            "crates/ish-core/schemas/host-callbacks.json is stale or invalid:",
            *callback_errors,
            sep="\n  ",
            file=sys.stderr,
        )
        return 1

    print(
        f"ABI manifest matches Rust and README "
        f"({expected['abi_version']['major']}.{expected['abi_version']['minor']}, "
        f"{expected['operation_count']} operations, "
        f"{json.loads(SCHEMAS.read_text(encoding='utf-8'))['covered_operation_count']} schemas)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

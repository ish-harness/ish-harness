#!/usr/bin/env python3
"""Check that the language-neutral operation inventory matches Rust and docs."""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
RUST_SOURCE = ROOT / "crates/ish-core/src/ffi.rs"
C_API_SOURCE = ROOT / "crates/ish-core/src/ffi/c_api.rs"
README = ROOT / "sdks/c/README.md"
MANIFEST = ROOT / "sdks/c/abi/operations.json"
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
}


def dispatcher_operations(_source: str = "") -> list[str]:
    ffi_files = [ROOT / "crates/ish-core/src/ffi.rs"] + sorted(ROOT.glob("crates/ish-core/src/ffi/*.rs"))
    operations: set[str] = set()
    for rf in ffi_files:
        text = rf.read_text(encoding="utf-8")
        arms = re.findall(
            r'^\s*((?:"[a-z0-9_]+\.[a-z0-9_.]+"'
            r'(?:\s*\|\s*"[a-z0-9_]+\.[a-z0-9_.]+")*))\s*=>',
            text,
            re.MULTILINE,
        )
        for arm in arms:
            operations.update(re.findall(r'"([a-z0-9_]+\.[a-z0-9_.]+)"', arm))
    return sorted(operations)


def abi_version(source: str) -> tuple[int, int, int]:
    match = re.search(
        r'pub extern "C" fn ish_ffi_abi_version\(\) -> u32\s*\{\s*(0x[0-9a-fA-F_]+)\s*\}',
        source,
    )
    if not match:
        raise ValueError("Could not read ish_ffi_abi_version() from Rust source")
    encoded = int(match.group(1).replace("_", ""), 16)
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


def expected_manifest(source: str) -> dict[str, object]:
    major, minor, encoded = abi_version(source)
    operations = dispatcher_operations(source)
    return {
        "abi_version": {"major": major, "minor": minor, "encoded": encoded},
        "operation_count": len(operations),
        "operations": operations,
    }


def check_schema_keywords(schema: object, path: str) -> None:
    if isinstance(schema, bool):
        return
    if not isinstance(schema, dict):
        raise ValueError(f"{path} must be an object or boolean schema")
    unknown = sorted(set(schema) - RUST_SCHEMA_KEYWORDS)
    if unknown:
        raise ValueError(f"{path} uses keywords unsupported by Rust validator: {unknown}")
    for name, property_schema in schema.get("properties", {}).items():
        check_schema_keywords(property_schema, f"{path}.properties.{name}")
    if "items" in schema:
        check_schema_keywords(schema["items"], f"{path}.items")
    additional = schema.get("additionalProperties")
    if isinstance(additional, (dict, bool)):
        check_schema_keywords(additional, f"{path}.additionalProperties")


def check_payload_schemas(source: str, manifest: dict[str, object]) -> None:
    try:
        catalog = json.loads(SCHEMAS.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ValueError(f"Could not read operation schemas: {error}") from error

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
    if catalog.get("coverage") != "partial":
        raise ValueError("Operation schema coverage must be explicitly marked partial")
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
            if (
                not isinstance(schema, dict)
                or schema.get("$schema") != catalog["schema_dialect"]
                or schema.get("type") != "object"
            ):
                raise ValueError(f"{operation}.{direction} must be a JSON Schema object")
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
            bodies[branch.group(1)] = text[branch.end():end]

    def read_fields(code: str, variable: str) -> set[str]:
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
            tool_properties = properties.get("tools", {}).get("items", {}).get("properties", {})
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
        "--write", action="store_true", help="write the generated operation manifest"
    )
    args = parser.parse_args()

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

    rendered = json.dumps(expected, indent=2, ensure_ascii=False) + "\n"
    if args.write:
        MANIFEST.parent.mkdir(parents=True, exist_ok=True)
        MANIFEST.write_text(rendered, encoding="utf-8")
        print(f"Wrote {MANIFEST.relative_to(ROOT)} ({expected['operation_count']} operations)")
        return 0

    try:
        existing = MANIFEST.read_text(encoding="utf-8")
    except OSError:
        existing = ""
    if existing != rendered:
        print(
            f"{MANIFEST.relative_to(ROOT)} is stale; run "
            "python sdks/c/scripts/check_abi_manifest.py --write",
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

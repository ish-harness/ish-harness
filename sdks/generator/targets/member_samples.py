"""The full value of every operation's request and response type, as api.json declares them, for the SDKs' member tests: every
declared member is set, so a type that cannot show one is found (sdks/conformance/README.md, "The typed send"). A request leaves
out the members the SDK fills itself."""

from __future__ import annotations

import json

from spec import ROOT

NAME = "member-samples"
OUT = ROOT / "sdks/conformance/member_samples"
OWNED_DIRS = (".",)
COMMITTED = ()

SCALARS = {"string": "x", "integer": 3, "number": 1.5, "boolean": True, "bytes": "YWI=", "json": {"k": 1}, "json_object": {"k": 1}}


def value(types: dict, ref: dict, request: bool, depth: int):
    """A JSON value of the type `ref`; None for one no JSON holds (a callback, a class)."""
    kind = ref["k"]
    if kind in SCALARS:
        return SCALARS[kind]
    if kind in ("list", "map"):
        if depth > 4 and ref["of"]["k"] == "type":  # a type holding itself ends in an empty one
            return [] if kind == "list" else {}
        item = value(types, ref["of"], request, depth)
        return None if item is None else [item] if kind == "list" else {"k": item}
    if kind != "type":
        return None
    described = types[ref["name"]]
    if described["kind"] == "enum":
        return described["values"][0]["value"]
    if described["kind"] == "union":
        return value(types, {"k": "type", "name": described["variants"][0]}, request, depth)
    out = {}
    # Below three levels only the required members, so that a type holding itself ends.
    for field in described["fields"]:
        if not field.get("key") or field.get("host") or (request and field["render"] == "filled"):
            continue
        if depth > 2 and not field["required"]:
            continue
        member = field["const"] if field.get("const") is not None else value(types, field["type"], request, depth + 1)
        if member is not None:
            out[field["key"]] = member
    return out


def render(spec) -> dict[str, str]:
    api = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
    files = {}
    for side in ("request", "response"):
        samples = [{"op": method["op"], "type": method[side], "value": value(api["types"], {"k": "type", "name": method[side]}, side == "request", 0)}
                   for method in api["operation_methods"] if method[side] in api["types"]]
        files[f"{side}s.json"] = json.dumps(samples, separators=(",", ":"), sort_keys=True) + "\n"
    return files

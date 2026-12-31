"""Render the Rust wire codec's type catalogue from the shared SDK description."""
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DESCRIPTION = ROOT / "sdks/generator/describe/api.json"
CATALOGUE = ROOT / "crates/ish-core/schemas/wire-types.json"
REQUESTS = ROOT / "crates/ish-core/schemas/request-types.json"


def _detail_type(spec: dict) -> dict:
    """The catalogue reference of one member of an error's details."""
    if spec.get("x-ish-type"):
        named = {"k": "type", "name": spec["x-ish-type"]}
        return {"k": "list", "of": named} if spec.get("x-ish-list") else named
    kinds = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
    kinds = [kind for kind in kinds if kind != "null"]
    if len(kinds) != 1:
        return {"k": "json"}
    if kinds[0] == "array":
        return {"k": "list", "of": {"k": "json"}}
    return {"k": {"object": "json_object"}.get(kinds[0], kinds[0])}


def _details(description: dict) -> dict:
    """The record of each error class that documents its details, so the core can read one like any answer."""
    return {
        f"{name}Details": {"kind": "struct", "open": False, "keep": False, "fields": {
            member: {"type": _detail_type(spec), "sent": False, "unset": False, "hidden": False}
            for member, spec in item["details"].items()}}
        for name, item in description["errors"]["classes"].items() if item["details"]
    }


def render() -> str:
    description = json.loads(DESCRIPTION.read_text())
    types = {}
    walked = description["walked_only"]["types"]
    if shared := sorted(set(walked) & set(description["types"])):
        raise SystemExit(f"walked_only types share a name with a public type: {shared}")
    for name, item in (description["types"] | walked).items():
        kind = item["kind"]
        if kind == "struct":
            # A request whose public options differ from the wire (`wire_fields`) is read with the public
            # types, and with the members only the wire has: the SDK's host callbacks and the stream.
            public = {field["key"] for field in item["fields"]}
            wire_only = [field for field in item.get("wire_fields", []) if field["key"] not in public]
            fields = {
                field["key"]: {
                    "type": field["type"],
                    "sent": bool(field.get("null_sent")),
                    "unset": bool(field.get("empty_unset")),
                    "hidden": field.get("shown") is False,
                } | ({"filled": True} if field.get("must_fill") else {})
                for field in item["fields"] + wire_only
                if field["key"] is not None
            }
            types[name] = {"kind": kind, "fields": fields, "open": bool(item.get("open")),
                           "keep": item.get("extra") == "keep"}
        elif kind == "union":
            types[name] = {"kind": kind, "variants": item["variants"]}
        elif kind == "enum":
            types[name] = {"kind": kind}
    types.update(_details(description))
    return json.dumps(types, separators=(",", ":"), ensure_ascii=False) + "\n"


def render_requests() -> str:
    """The request type of each operation and entry point: Rust walks a host's request by it (`ffi/request_walk.rs`)."""
    description = json.loads(DESCRIPTION.read_text())
    requests = {op: item["request"] for op, item in description["operations"].items() if item.get("request")}
    requests |= description["walked_only"]["requests"]
    for entry in description["entries"].values():
        for name in (entry["c_function"], entry.get("completion_entry")):
            if name and entry.get("request"):
                requests[name] = entry["request"]
    return json.dumps(requests, sort_keys=True, separators=(",", ":")) + "\n"


def sync(check: bool) -> int:
    for path, text in ((CATALOGUE, render()), (REQUESTS, render_requests())):
        if path.exists() and path.read_text() == text:
            continue
        if check:
            print(f"Rust wire catalogue {path.name} is stale; run sdks/generator/generate.py")
            return 1
        path.write_text(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(sync(False))

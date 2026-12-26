"""Render the Rust wire codec's type catalogue from the shared SDK description."""
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DESCRIPTION = ROOT / "sdks/generator/describe/api.json"
CATALOGUE = ROOT / "crates/ish-core/schemas/wire-types.json"


def render() -> str:
    description = json.loads(DESCRIPTION.read_text())
    types = {}
    for name, item in description["types"].items():
        kind = item["kind"]
        if kind == "struct":
            fields = {
                field["key"]: {
                    "type": field["type"],
                    "sent": bool(field.get("null_sent")),
                    "unset": bool(field.get("empty_unset")),
                    "hidden": field.get("shown") is False,
                }
                for field in item["fields"]
            }
            types[name] = {"kind": kind, "fields": fields, "open": bool(item.get("open")),
                           "keep": item.get("extra") == "keep"}
        elif kind == "union":
            types[name] = {"kind": kind, "variants": item["variants"]}
        elif kind == "enum":
            types[name] = {"kind": kind}
    return json.dumps(types, separators=(",", ":"), ensure_ascii=False) + "\n"


def sync(check: bool) -> int:
    text = render()
    if check:
        if not CATALOGUE.exists() or CATALOGUE.read_text() != text:
            print("Rust wire catalogue is stale; run sdks/generator/generate.py")
            return 1
    else:
        if not CATALOGUE.exists() or CATALOGUE.read_text() != text:
            CATALOGUE.write_text(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(sync(False))

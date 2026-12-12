#!/usr/bin/env python3
"""Compare the existing Go SDK's public surface (public-api-surface.json) with the generated one."""

import glob
import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
d = json.loads((ROOT / "sdks/conformance/public-api-surface.json").read_text())
go = [i for i in d["api_items"] if i["sdk"] == "go"]
old_types = {i["name"] for i in go if i["kind"] == "type"}
old_funcs = {i["name"] for i in go if i["kind"] == "function"}
new_types, new_funcs = set(), set()
for f in glob.glob(str(ROOT / "sdks/go/ish/*.go")):
    t = Path(f).read_text()
    new_types |= set(re.findall(r"^type ([A-Z]\w*)", t, flags=re.M))
    new_funcs |= set(re.findall(r"^func ([A-Z]\w*)\(", t, flags=re.M))
print("existing go: public types", len(old_types), "functions", len(old_funcs), "methods", sum(i["kind"] == "method" for i in go))
print("generated: public types", len(new_types), "functions", len(new_funcs))
print("type names in both (shape may differ):", sorted(old_types & new_types))
print("function names in both:", sorted(old_funcs & new_funcs))
print("existing types with no generated counterpart:", len(old_types - new_types))
print(sorted(old_types - new_types))
print("existing functions with no generated counterpart:", len(old_funcs - new_funcs))
client = [i["name"] for i in go if i["kind"] == "method" and i.get("type_identity") == "IshClient"]
print("IshClient methods:", client)

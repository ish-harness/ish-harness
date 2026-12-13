#!/usr/bin/env python3
"""Count non-blank, non-comment lines (the unit of sdks/conformance/sdk_size_budget.json).

  measure.py                    Go SDK line counts
  measure.py --typescript-plan  per-symbol table of how the generated TypeScript index.ts produces each public symbol
"""

from __future__ import annotations

import importlib.util
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def count(paths, comments):
    total = 0
    for path in paths:
        for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
            s = line.strip()
            if s and not s.startswith(comments):
                total += 1
    return total


def files(base, *suffixes):
    return sorted(p for p in (ROOT / base).rglob("*") if p.is_file() and p.suffix in suffixes and "_test" not in p.name)


def main():
    spec = importlib.util.spec_from_file_location("budget", ROOT / "sdks/conformance/check_sdk_size_budget.py")
    budget = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(budget)
    go = ROOT / "sdks/go"
    rows = {
        "kernel (hand-written Go, shipping)": count(files("sdks/go/internal/kernel", ".go"), ("//",)),
        "generator templates + logic (hand-written Python)": count([ROOT / "sdks/generator/generate.py"], ("#",)),
        "generated native/ Go": count(files("sdks/go/native", ".go"), ("//",)),
        "generated native/ C (bridge.c + bridge.h)": count([go / "native/bridge.c", go / "native/bridge.h"], ("/*", "*", "//")),
        "generated ish/ Go: types_gen.go": count([go / "ish/types_gen.go"], ("//",)),
        "generated ish/ Go: ops_gen.go + ops_const_gen.go": count([go / "ish/ops_gen.go", go / "ish/ops_const_gen.go"], ("//",)),
        "generated ish/ Go: handles + callbacks + client + runtime + registry": count(
            [go / f"ish/{n}_gen.go" for n in ("handles", "callbacks", "client", "runtime", "registry")], ("//",)),
        "existing sdks/go hand-written (budget counting rules, .go only)": budget.count("go"),
        "existing sdks/go bridge.c + bridge.h (not in budget)": count([ROOT / "sdks/go/bridge.c", ROOT / "sdks/go/bridge.h"], ("/*", "*", "//")),
        "existing sdks/go budget": json.loads((ROOT / "sdks/conformance/sdk_size_budget.json").read_text())["budget"]["go"],
    }
    for k, v in rows.items():
        print(f"{v:>7}  {k}")


def typescript_plan():
    """One row per exported top-level symbol (and per internal helper that uses glue or a Rust-moved operation) of the TypeScript spec: kind, generated operation wrappers (a),
    spec bodies/declarations (b), members that delegate to a glue module (c) and members that call an
    operation added to move portable logic to Rust (d)."""
    base = ROOT / "sdks/generator/targets/typescript_spec"
    header = json.loads((base / "_module.json").read_text())["header"]
    header = header if isinstance(header, str) else "\n".join(header)
    glue = set()
    for block in re.findall(r"import \{([^}]*)\} from \"\./glue/", header):
        glue.update(n.replace("type ", "").strip() for n in block.split(",") if n.strip())
    glue_re = re.compile(r"\b(" + "|".join(sorted(glue)) + r")\b")
    moved = re.compile(r"Op\.(ToolOperationRequest|ToolOperationResult)\b")

    def text(node):
        value = node.get("text", "")
        return "\n".join(value) if isinstance(value, list) else value

    rows = []
    for path in sorted(base.glob("[0-9]*.json")):
        for item in json.loads(path.read_text())["items"]:
            if "class" in item:
                name, kind, members = item["class"], "class", item.get("members", [])
            elif "function" in item:
                name, kind, members = item["function"], "function", [item]
            else:
                name, kind, members = item.get("decl"), "declaration", [item]
            a = sum(1 for m in members if "op" in m)
            bodies = [text(m) for m in members if "op" not in m]
            c = sum(1 for t in bodies if glue_re.search(t))
            d = sum(1 for t in bodies if moved.search(t))
            if not item.get("exported", True):
                if not (c or d):
                    continue
                name = f"{name} (internal)"
            rows.append((path.stem, name, kind, a, len(bodies) - c, c, d))
    print("| Spec file | Symbol | Kind | (a) wrappers | (b) spec | (c) glue | (d) Rust-moved |")
    print("|---|---|---|---|---|---|---|")
    for row in rows:
        print("| " + " | ".join(str(v) for v in row) + " |")
    totals = [sum(r[i] for r in rows) for i in (3, 4, 5, 6)]
    print(f"| total | {len(rows)} rows | | " + " | ".join(str(t) for t in totals) + " |")


if __name__ == "__main__":
    if "--typescript-plan" in sys.argv[1:]:
        typescript_plan()
    else:
        main()

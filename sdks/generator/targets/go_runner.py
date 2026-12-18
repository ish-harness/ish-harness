"""Go conformance runner support: the typed dispatch table (sdks/go/cmd/conformance/dispatch_gen.go)."""

from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))

import build  # noqa: E402
import go as emitter  # noqa: E402
from spec import ROOT  # noqa: E402
from targets.go import gofmt  # noqa: E402

NAME = "go-conformance"
OUT = ROOT / "sdks/go/cmd/conformance"
OWNED_DIRS: list[str] = []
HAND_WRITTEN: tuple[str, ...] = ()


def filled_registry(description: dict) -> str:
    """The Go types of the conformance case kind `filled_members` (sdks/conformance/filled_members.json): a type name to a new value of it, so the
    runner can decode a sample as the type through `encoding/json` without naming any type itself."""
    answered = {case["type"] for case in json.loads((ROOT / "sdks/conformance/filled_members.json").read_text(encoding="utf-8"))["cases"]}
    names = sorted(name for name, t in description["types"].items()
                   if name in answered and any(f.get("render") == "filled" for f in t.get("fields", [])))
    em = emitter.Emitter(description, "")
    arms = "".join(f'\t{json.dumps(name)}: func() any {{ return new({em.ref_in("types", name)}) }},\n' for name in names)
    return (emitter.BANNER + f"""
package main

import "{emitter.MODULE}/ish/types"

var _ *types.AgentRunResponse

// filledTypes maps the name of every type Rust answers with that has a member the SDK fills to a new value of it.
var filledTypes = map[string]func() any{{
{arms}}}
""")


def render(spec):
    description = build.build()
    return {"dispatch_gen.go": gofmt(emitter.dispatch_go(description), "dispatch_gen.go"),
            "filled_gen.go": gofmt(filled_registry(description), "filled_gen.go")}

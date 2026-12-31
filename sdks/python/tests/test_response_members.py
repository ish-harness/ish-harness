"""Every declared member of every operation's response type, filled, is read back by its public name: a type that cannot show a
member Rust sends is found here. The values are written by sdks/generator/targets/member_samples.py."""

import base64
import json
from pathlib import Path

from ish import types
from ish._kernel import decode

SDKS = Path(__file__).resolve().parents[2]
DESCRIBED = json.loads((SDKS / "generator/describe/api.json").read_text(encoding="utf-8"))["types"]


def read(got, want, ref, at, problems):
    """Compare what a caller reads from `got` with the sample `want` of the type `ref`."""
    kind = ref["k"]
    if kind == "list":
        if len(got or []) != len(want):
            problems.append(f"{at}: {got!r}")
            return
        for item, sample in zip(got, want):
            read(item, sample, ref["of"], at, problems)
    elif kind == "map":
        for key, sample in want.items():
            read(got[key], sample, ref["of"], f"{at}.{key}", problems)
    elif kind == "bytes":
        if got != base64.b64decode(want):
            problems.append(f"{at}: {got!r}")
    elif kind == "type" and DESCRIBED[ref["name"]]["kind"] != "enum":
        described = DESCRIBED[ref["name"]]
        if described["kind"] == "union":
            described = DESCRIBED[described["variants"][0]]
        fields = {field["key"]: field for field in described["fields"]}
        for key, sample in want.items():
            if fields[key].get("shown") is False:  # the SDK's class holds it; no caller reads it
                continue
            public = (fields[key]["name"], key, key + "_")
            names = [name for name in public if not isinstance(got, dict) and hasattr(got, name)]
            if names:
                member = getattr(got, names[0])
            elif isinstance(got, dict) and key in got:
                member = got[key]
            else:
                problems.append(f"{at}.{key} cannot be read from {type(got).__name__}")
                continue
            read(member, sample, fields[key]["type"], f"{at}.{key}", problems)
    elif got != want:
        problems.append(f"{at}: {got!r} for {want!r}")


def test_every_response_type_shows_every_declared_member():
    samples = json.loads((SDKS / "conformance/member_samples/responses.json").read_text(encoding="utf-8"))
    assert len(samples) > 400
    problems = []
    for sample in samples:
        hint = getattr(types, sample["type"], None)
        if hint is None:
            problems.append(f"{sample['op']}: the SDK has no type {sample['type']}")
            continue
        try:
            got = decode(hint, sample["value"])
        except Exception as error:  # the report names every type that cannot read its own sample
            problems.append(f"{sample['op']}: {error}")
            continue
        read(got, sample["value"], {"k": "type", "name": sample["type"]}, sample["type"], problems)
    assert not problems, "\n".join(problems[:60])

"""The payload of every kind of session event has a schema, and through it a public type in all six SDKs."""

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
EVENTS = ROOT / "crates/ish-data-plane/src/events.rs"
CATALOG = json.loads((ROOT / "crates/ish-core/schemas/operation-schemas.json").read_text(encoding="utf-8"))
API = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))


def rust_kinds() -> list[str]:
    text = EVENTS.read_text(encoding="utf-8")
    values = dict(re.findall(r'pub const (\w+): &str = "(\w+)";', text))
    listed = re.search(r"pub const ALL: &\[&str\] = &\[(.*?)\];", text, re.S)
    return [values[name] for name in re.findall(r"\w+", listed[1])]


def test_every_kind_has_a_payload_schema_and_no_other():
    kinds = rust_kinds()
    assert len(kinds) > 30
    assert sorted(CATALOG["events"]) == sorted(kinds)


def test_every_payload_is_a_public_type():
    assert list(API["event_payloads"]) == list(CATALOG["events"])
    for name in API["event_payloads"].values():
        assert API["types"][name]["kind"] == "struct" and name in API["namespaces"]["types"], name


def test_the_open_requests_of_info_have_the_payload_types_of_their_events():
    fields = {field["name"]: field["type"] for field in API["types"]["PendingRequests"]["fields"]}
    payloads = API["event_payloads"]
    assert fields["permissions"] == {"k": "list", "of": {"k": "type", "name": payloads["permission_requested"]}}
    assert fields["questions"] == {"k": "list", "of": {"k": "type", "name": payloads["question_requested"]}}
    assert fields["plan"] == {"k": "type", "name": payloads["plan_presented"]}


def test_the_documentation_of_an_event_names_every_member_of_each_payload():
    events = CATALOG["operations"]["session.history"]["response_schema"]["properties"]["events"]["items"]
    advance = CATALOG["operations"]["session.events.advance"]["response_schema"]["properties"]["event"]
    prose = events["properties"]["payload"]["description"]
    assert advance["properties"]["payload"]["description"] == prose
    starts = [(prose.index(f"{kind} {{"), kind) for kind in CATALOG["events"]]
    ends = [start for start, _ in sorted(starts)[1:]] + [len(prose)]
    for (start, kind), end in zip(sorted(starts), ends, strict=True):
        words = set(re.findall(r"\w+", prose[start:end]))
        assert not set(CATALOG["events"][kind]["properties"]) - words, kind

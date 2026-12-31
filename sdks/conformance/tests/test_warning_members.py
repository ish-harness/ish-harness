"""The read-only warning members come from the schema alone: `warnings` on every class whose creator answers it, and a member named in
facades.json `close_properties` only when the answer of `handle.close` has its field."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "generator" / "describe"))

import classes

WARNINGS = {"key": "warnings", "name": "warnings", "type": {"k": "list", "of": {"k": "type", "name": "Warning"}}}


def builder(fields: dict) -> classes.ClassBuilder:
    made = object.__new__(classes.ClassBuilder)
    made.fields = lambda struct: fields.get(struct, [])
    made.op_types = {"handle.close": {"response": "Closed"}}
    return made


def test_a_creator_that_answers_warnings_gives_its_class_the_member():
    made = builder({"Opened": [WARNINGS], "Bare": []})
    for kind in ("operation", "entry"):
        assert [p["name"] for p in made.answer_warnings({"kind": kind, "response": "Opened"}, set())] == ["warnings"]
    assert made.answer_warnings({"kind": "operation", "response": "Bare"}, set()) == []
    assert made.answer_warnings({"kind": "operation", "response": "Opened"}, {"warnings"}) == []


def test_a_close_member_exists_only_when_the_close_answer_has_its_field():
    assert builder({}).close_properties({"close_warnings": "warnings"}) == []
    [member] = builder({"Closed": [WARNINGS]}).close_properties({"close_warnings": "warnings"})
    assert (member["name"], member["field"], member["response"]) == ("close_warnings", "warnings", "Closed")

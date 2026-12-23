"""The description refuses a public member that reaches a credential and is neither marked secret nor a reviewed exception (debug_text)."""

import copy
import json
import sys
from pathlib import Path

import pytest

GENERATOR = Path(__file__).resolve().parents[2] / "generator"
for entry in ("emit", "describe", ""):
    sys.path.insert(0, str(GENERATOR / entry))

import build  # noqa: E402

API = json.loads((GENERATOR / "describe/api.json").read_text(encoding="utf-8"))
RUNTIME = json.loads((GENERATOR / "describe/runtime.json").read_text(encoding="utf-8"))
SECRET = {"key": "api_key", "type": {"k": "string"}, "secret": True}
KEY = {"kind": "struct", "fields": [SECRET]}
WRAPPED = {"kind": "struct", "fields": [{"key": "inner", "type": {"k": "type", "name": "Key"}, "secret": True}]}


def check(member, reviewed=(), owner="type", public=True):
    types, classes = {"Key": KEY, "Wrapped": WRAPPED}, {}
    if owner == "type":
        types["Holder"] = {"kind": "struct", "fields": [member], "public": public}
    else:
        classes["Holder"] = {"members": [member], "public": public}
    build.check_secret_reach(types, classes, {"reviewed_members": {"a reason": list(reviewed)}})


REACHING = [
    {"key": "held", "type": {"k": "type", "name": "Key"}},
    {"key": "held", "type": {"k": "type", "name": "Wrapped"}},
    {"key": "held", "type": {"k": "list", "of": {"k": "type", "name": "Key"}}},
    {"key": "held", "type": {"k": "map", "of": {"k": "type", "name": "Key"}}},
    {"key": "settings", "type": {"k": "json"}},
    {"key": "settings", "type": {"k": "json_object"}},
    {"key": "settings", "type": {"k": "list", "of": {"k": "json"}}},
    {"key": "settings", "type": {"k": "map", "of": {"k": "list", "of": {"k": "json"}}}},
]


@pytest.mark.parametrize("owner", ["type", "class"])
@pytest.mark.parametrize("member", REACHING, ids=lambda member: json.dumps(member["key"]) + member["type"]["k"])
def test_a_member_that_reaches_a_credential_is_marked_or_reviewed(member, owner):
    with pytest.raises(SystemExit, match="Holder." + member["key"]):
        check(member, owner=owner)
    check({**member, "secret": True}, owner=owner)
    check(member, reviewed=["Holder." + member["key"]], owner=owner)
    check(member, owner=owner, public=False)


def test_a_member_that_reaches_none_needs_nothing_and_a_review_of_it_is_stale():
    plain = {"key": "value", "type": {"k": "string"}}
    check(plain)
    with pytest.raises(SystemExit, match="not needed.*Holder.value"):
        check(plain, reviewed=["Holder.value"])
    with pytest.raises(SystemExit, match="reviewed twice.*Holder.settings"):
        check({"key": "settings", "type": {"k": "json"}}, reviewed=["Holder.settings", "Holder.settings"])


def test_any_json_of_an_answer_is_rusts_own_value():
    answer = {"kind": "struct", "direction": "response", "fields": [{"key": "settings", "type": {"k": "json"}}]}
    build.check_secret_reach({"Foo": answer}, {}, {"reviewed_members": {}})
    with pytest.raises(SystemExit, match="Foo.settings"):
        build.check_secret_reach({"Foo": {**answer, "direction": "request"}}, {}, {"reviewed_members": {}})


def test_the_marks_are_read_from_the_cores_schemas():
    """The description names every member a schema marks, and keeps no list of its own."""
    assert "secret_members" not in RUNTIME["debug_text"] and "secret_keys" not in RUNTIME["debug_text"]
    marked = API["runtime"]["debug_text"]["secret_members"]
    assert marked == build.secret_members(API["types"], API["classes"])
    for member in ("Agent.model_config", "ServerNotifyWebhookRequest.url", "AgentOptionsValidateRequest.options",
                   "AgentHostRunnerPrepareRequest.host_model_options", "McpServerSpec.env"):
        assert member in marked


def test_the_description_passes_and_an_unmarked_agent_member_of_it_does_not():
    """The real description, and the same with SessionStartRequest.agent unmarked."""
    build.check_secret_reach(API["types"], API["classes"], RUNTIME["debug_text"])
    types = copy.deepcopy(API["types"])
    next(field for field in types["SessionStartRequest"]["fields"] if field["key"] == "agent")["secret"] = False
    with pytest.raises(SystemExit, match="SessionStartRequest.agent"):
        build.check_secret_reach(types, API["classes"], RUNTIME["debug_text"])

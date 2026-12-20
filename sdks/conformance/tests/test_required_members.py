"""What Rust always sends or requires is required in the API every SDK is generated from, so no SDK makes a caller unwrap it,
and the untyped values the audit named are named types. The description is the one source of the six SDKs; the schemas are
the Rust-owned source of the description (``ISH_SCHEMA_DIR`` and ``ISH_API_JSON`` point the test at another copy of both)."""

import json
import os
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SCHEMAS = Path(os.environ.get("ISH_SCHEMA_DIR", ROOT / "crates/ish-core/schemas"))
DESCRIPTION = json.loads(Path(os.environ.get("ISH_API_JSON", ROOT / "sdks/generator/describe/api.json")).read_text(encoding="utf-8"))
TYPES = DESCRIPTION["types"]


def _walk(value):
    if isinstance(value, dict):
        yield value
        for member in value.values():
            yield from _walk(member)
    elif isinstance(value, list):
        for member in value:
            yield from _walk(member)


def _schemas_named(document, name):
    """Every schema of `document` that is the definition of `name`: a `$defs` entry or an inline schema titled so."""
    found = []
    for node in _walk(document):
        if isinstance(node.get("$defs"), dict) and name in node["$defs"]:
            found.append(node["$defs"][name])
        if node.get("title") == name and "properties" in node:
            found.append(node)
    return found


OPERATIONS = json.loads((SCHEMAS / "operation-schemas.json").read_text(encoding="utf-8"))["operations"]
CALLBACKS = json.loads((SCHEMAS / "host-callbacks.json").read_text(encoding="utf-8"))
ERRORS = json.loads((SCHEMAS / "error-codes.json").read_text(encoding="utf-8"))


def test_mailbox_message_members_are_required_and_not_nullable():
    claimed = OPERATIONS["events.durable_mailbox.claim"]["response_schema"]
    messages = _schemas_named(claimed, "MailboxMessage")
    assert messages
    for message in messages:
        for member in ("seq", "class", "topic", "payload", "timestamp"):
            assert member in message["required"], member
            assert "null" not in (message["properties"][member].get("type") if isinstance(message["properties"][member].get("type"), list) else [message["properties"][member].get("type")]), member


def test_tool_descriptor_name_description_and_parameters_are_required_everywhere():
    definitions = [d for operation in OPERATIONS.values() for d in _schemas_named(operation, "ToolDescriptor")]
    assert definitions
    for definition in definitions:
        assert {"name", "description", "parameters"} <= set(definition["required"])
    descriptor = TYPES["ToolDescriptor"]
    required = {f["key"] for f in descriptor["fields"] if f["required"]}
    assert {"name", "description", "parameters"} <= required
    # Rust no longer sends a ToolDescriptor (an answer names the tool in OperationToolDescriptor): the caller builds it, so the
    # type is `all_optional` (a flag of the direction), while the members above stay required
    assert descriptor["direction"] == "request"


def test_storage_callback_requests_carry_their_required_members():
    for name in ("StorageGet", "StoragePut", "StoragePutIf", "StorageQuery", "StorageScan", "StorageDelete", "StorageWorkflowAdapter"):
        assert not TYPES[name].get("all_optional"), name
        required = {f["key"] for f in TYPES[name]["fields"] if f["required"]}
        assert {"op"} <= required or name == "StorageWorkflowAdapter" or "collection" in required, name
    assert {"collection", "key"} <= {f["key"] for f in TYPES["StorageGet"]["fields"] if f["required"]}


def test_approval_action_is_the_tool_invocation_a_run_takes_back():
    action = ERRORS["codes"]["approval_required"]["details"]["action"]
    assert action["x-ish-type"] == "ToolInvocation"
    assert TYPES["ToolInvocation"]["kind"] == "struct"
    for operation in ("approval.actions.index", "approval.actions.validate"):
        items = OPERATIONS[operation]["request_schema"]["properties"]["approved_actions"]["items"]
        assert items["title"] == "ToolInvocation"


def test_a2a_send_takes_the_input_create_returns_in_full():
    """`a2a.message.create` returns the whole A2aMessage; send, route and append take the caller's A2aMessageInput (sender, recipient and
    payload; Rust makes the action, id and timestamp), so every member of the input is a member of the message."""
    created = OPERATIONS["a2a.message.create"]["response_schema"]["properties"]["message"]
    assert created["title"] == "A2aMessage"
    assert {"sender", "recipient", "action", "message_id", "timestamp", "payload"} <= set(created["required"])
    for operation in ("a2a.message.send", "a2a.message.route", "a2a.message.append"):
        message = OPERATIONS[operation]["request_schema"]["properties"]["message"]
        assert message["title"] == "A2aMessageInput", operation
        assert set(message["required"]) == {"sender", "recipient", "payload"}, operation
        assert set(message["properties"]) <= set(created["properties"]), operation


def test_stream_events_and_storage_records_are_named_types():
    assert TYPES["StreamEvent"]["kind"] == "struct"
    assert {f["key"] for f in TYPES["StreamEvent"]["fields"] if f["required"]} == {"event_type", "data"}
    assert TYPES["StorageRecord"]["kind"] == "struct" and TYPES["StorageRecord"]["open"]
    for name in ("StoragePut", "StoragePutIf"):
        record = next(f for f in TYPES[name]["fields"] if f["key"] == "record")
        assert record["type"] == {"k": "type", "name": "StorageRecord"}
    for operation in ("agent.stream.advance", "agent.stream.event"):
        event = next(f for f in TYPES[{"agent.stream.advance": "AgentStreamAdvanceResponse", "agent.stream.event": "AgentStreamEventResponse"}[operation]]["fields"] if f["key"] == "event")
        assert event["type"] == {"k": "type", "name": "StreamEvent"}


def _json_maps(type_ref):
    """The `map<json>` parts of a member type: an object of arbitrary JSON is spelled `x-ish-type: json` in the Rust schema."""
    if type_ref["k"] == "map" and type_ref["of"]["k"] == "json":
        yield type_ref
    if type_ref["k"] in ("list", "map"):
        yield from _json_maps(type_ref["of"])


def test_arbitrary_json_members_are_one_plain_json_value_in_every_sdk():
    """`parameters`, `output_schema`, `base_payload` and every other member holding arbitrary JSON are the json type (C# JsonElement, Java
    JsonNode, Go any, Python Any, TypeScript unknown, Rust Json), never a typed map the caller must round-trip through JSON."""
    typed = [f"{name}.{field['key']}" for name, t in TYPES.items() if t["kind"] == "struct" for field in t["fields"] if list(_json_maps(field["type"]))]
    assert typed == [], typed
    descriptor = {f["key"]: f["type"] for f in TYPES["ToolDescriptor"]["fields"]}
    for member in ("base_payload", "output_schema", "inputSchema", "schema"):
        assert descriptor[member] == {"k": "json"}, member
    # `parameters` is the short form text ("city: string"); the full JSON Schema is the json member `schema`
    assert descriptor["parameters"] == {"k": "string"}

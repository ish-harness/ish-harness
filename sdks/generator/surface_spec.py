"""Typed loader, shared naming rules, and cross-file validation for the canonical SDK surface.

The JSON Schema checks document shape.  The checks in this module cover the
relations JSON Schema cannot express conveniently: uniqueness, object/feature
membership, ABI identity, operation references, and error-catalog identity.
All five language targets (Go, C#, Java, Python, TypeScript) import this module
as the single canonical authority for surface records, mechanical naming, error
catalog records, and the agent_request contract.
Only the Python standard library is used so generation remains hermetic.
"""

from __future__ import annotations

from dataclasses import dataclass
import json
import re
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parents[2]
SURFACE_JSON = ROOT / "sdks/generator/surface/surface.json"
SCHEMA_JSON = ROOT / "sdks/generator/surface/schema.json"
OPS_JSON = ROOT / "sdks/c/abi/operations.json"
ERROR_CODES_JSON = ROOT / "crates/ish-core/schemas/error-codes.json"
SNAKE = re.compile(r"^[a-z][a-z0-9]*(?:_[a-z0-9]+)*$")
SDKS = ("python", "typescript", "go", "csharp", "java")


class SurfaceSpecError(ValueError):
    """The canonical surface is malformed or inconsistent with Rust inputs."""


def _fail(path: str, message: str) -> None:
    raise SurfaceSpecError(f"{path}: {message}")


# --------------------------------------------------------------------------------------
# Shared mechanical word tokenizer and language casing (one rule per language, zero exceptions)
# --------------------------------------------------------------------------------------


def tokens(name: str) -> tuple[str, ...]:
    """Split a canonical snake_case (or dotted/dashed) identifier into lowercase word tokens."""
    parts = [part.lower() for part in re.split(r"[._\-\s]+", name) if part]
    if not parts:
        raise SurfaceSpecError(f"empty identifier {name!r}")
    return tuple(parts)


def to_snake(name: str) -> str:
    return "_".join(tokens(name))


def to_pascal(name: str) -> str:
    out = "".join(part[:1].upper() + part[1:] for part in tokens(name))
    return "X" + out if out[0].isdigit() else out


def to_camel(name: str) -> str:
    p = to_pascal(name)
    return p[:1].lower() + p[1:]


def type_name(sdk: str, canonical: str, *, interface: bool = False) -> str:
    """Mechanical type spelling for canonical snake_case name in sdk."""
    base = to_pascal(canonical)
    if sdk == "csharp" and interface:
        return "I" + base
    if sdk == "go" and canonical == "ish_client":
        return "Client"
    if sdk == "go" and canonical == "ish_error":
        return "Error"
    return base


def member_name(sdk: str, canonical: str, *, is_async: bool = False) -> str:
    """Mechanical member/method/field spelling for canonical snake_case name in sdk."""
    if sdk == "python":
        return f"{to_snake(canonical)}_async" if is_async else to_snake(canonical)
    if sdk in ("typescript", "java"):
        base = to_camel(canonical)
        return f"{base}Async" if is_async else base
    if sdk in ("go", "csharp"):
        base = to_pascal(canonical)
        return f"{base}Async" if is_async else base
    raise SurfaceSpecError(f"unknown sdk {sdk!r}")


def error_type_name(sdk: str, stem: str) -> str:
    """Mechanical error class/struct name from the error catalog's PascalCase stem."""
    if sdk in ("csharp", "java"):
        return f"{stem}Exception"
    return f"{stem}Error"


def ctor_name(sdk: str, canonical_type: str) -> str:
    """Mechanical constructor name."""
    if sdk == "python":
        return "__init__"
    if sdk == "typescript":
        return "constructor"
    if sdk == "go":
        return "New" + type_name("go", canonical_type)
    return type_name(sdk, canonical_type)


def go_constructor_function(canonical_function: str, type_canonicals: set[str]) -> str:
    """Go collision rule: a package function cannot share a name with a package type, so a function whose canonical
    name equals a canonical type name (`tool` next to type `Tool`) is spelled `New<Type>`, Go's constructor idiom.
    Every colliding function follows this one rule; no per-name exceptions."""
    pascal = to_pascal(canonical_function)
    if canonical_function in type_canonicals:
        return "New" + pascal
    return pascal


# Handler records: one per host-callback signature a call can take.  Python/TypeScript spell a handler with a
# callable, C# and Java with a delegate/interface.  Go has no overloads and no union types, so every handler parameter
# is a Go interface implemented by two named func types, the net/http HandlerFunc pattern: `<Name>Func` (blocking) and
# `Async<Name>Func` (returns a Future).  go_handler_names is the one naming rule:
#   interface  <Name>Handler  with the one method  Handle<Name>
#   blocking   <Name>Func
#   async      Async<Name>Func
# The interface method always returns the handler's *Future (a blocking func returns an already resolved one), so a
# call settles every handler form the same way.  A parameter whose type is such an interface accepts both forms.
# params is the Go parameter list, result the Go result of the handler (None: an error only).
HANDLER_RECORDS: tuple[dict[str, Any], ...] = (
    {"name": "tool", "params": "ctx context.Context, arguments map[string]any", "result": "any",
     "doc": "serves a tool or host-subagent callback. A string result is returned to the model as is; any other value is JSON-encoded. A returned error is reported to the model as a tool failure."},
    {"name": "host_subagent", "params": "ctx context.Context, task string, context *string", "result": "any",
     "doc": "serves one host subagent call: the task and its optional context. A string result is returned to the model as is; any other value is JSON-encoded. A returned error is reported to the model as a tool failure."},
    {"name": "host", "params": "ctx context.Context, args map[string]any", "result": "any",
     "doc": "serves one named host handler of an operation that dispatches to the host (see crates/ish-core/schemas/host-callbacks.json). args is the JSON object Rust passes; any JSON value may be returned. A returned error is the handler's failure: Rust decides how it is reported."},
    {"name": "step", "params": "ctx context.Context, name string, input any", "result": "any",
     "doc": "runs one workflow step: its name and input, its result."},
    {"name": "executor", "params": "ctx context.Context, input any", "result": "any",
     "doc": "executes one durable host step or side effect (RunHostStep, WorkflowCallbackStepRunHandler, TransactionalSideEffect.Execute's execute and statusLookup)."},
    {"name": "policy_decision", "params": "request map[string]any", "result": "any",
     "doc": "evaluates, and may sanitize, a data-plane payload. The result is JSON-encoded: a bool allows or denies, an object {\"allowed\", \"reason\", \"sanitized_payload\"} also sanitizes."},
    {"name": "host_model", "params": "ctx context.Context, request HostModelRequest", "result": "ModelResponse",
     "doc": "serves one model request of a run: Rust's complete request (messages, tools, output schema, options) in, the model's response out."},
    {"name": "event", "params": "event StreamEvent", "result": None,
     "doc": "handles one streamed agent event."},
    {"name": "frame", "params": "frame string", "result": None,
     "doc": "handles one streamed SSE frame."},
)


def go_handler_names(canonical: str) -> dict[str, str]:
    """The Go names of one handler record (the single rule documented above)."""
    n = to_pascal(canonical)
    return {"interface": f"{n}Handler", "method": f"Handle{n}", "blocking": f"{n}Func", "async": f"Async{n}Func"}


# --------------------------------------------------------------------------------------
# Canonical defaults for the agent_request contract and client completion entry points
# --------------------------------------------------------------------------------------


DEFAULT_HOST_FIELDS: tuple[str, ...] = (
    "model_provider",
    "draft_model_provider",
    "host_persistence",
    "lifecycle",
    "policy_engine",
)

DEFAULT_REGISTRATIONS: tuple[tuple[str, str, str], ...] = (
    ("tool", "tools", "tools"),
    ("workflow", "workflows", "workflows"),
    ("subagent", "subagents", "subagents"),
)

DEFAULT_AGENT_CALL_FORMS: tuple[dict[str, Any], ...] = (
    {"name": "run", "mode": "run", "policy": False,
     "doc": "Runs the agent through Rust's agent.request.compose and agent.run."},
    {"name": "stream", "mode": "stream_pull", "policy": False,
     "doc": "Returns a lazy pull stream of agent events from Rust's agent.stream.*."},
    {"name": "stream_to", "mode": "stream_callback", "policy": False, "callback_param": "on_event",
     "doc": "Delivers each streamed event to on_event in order and returns the run result."},
    {"name": "stream_sse", "mode": "sse_pull", "policy": False,
     "doc": "Returns a lazy pull stream of Server-Sent Events frames (Rust's server.stream_record)."},
    {"name": "stream_sse_to", "mode": "sse_callback", "policy": False, "callback_param": "on_frame",
     "doc": "Delivers each Server-Sent Events frame to on_frame in order and returns the run result."},
    {"name": "run_with_policy", "mode": "run", "policy": True,
     "doc": "Runs the agent with a host policy callback answering Rust's policy decisions."},
    {"name": "stream_with_policy", "mode": "stream_callback", "policy": True, "callback_param": "on_event",
     "doc": "Streams events to on_event with a host policy callback answering Rust's policy decisions."},
)

CLIENT_COMPLETION_ENTRIES: tuple[tuple[str, str, str], ...] = (
    ("transactional_side_effect_run", "ish_ffi_transactional_side_effect_run_completion", "one transactional side effect"),
    ("workflow_callback_step_run", "ish_ffi_workflow_callback_step_run_completion", "one durable callback step"),
    ("workflow_graph_run", "ish_ffi_workflow_graph_run_completion", "one durable workflow graph"),
    ("workflow_sequence_run", "ish_ffi_workflow_sequence_run_completion", "one durable workflow sequence"),
)


def _validate_schema(value: Any, schema: dict[str, Any], path: str = "$") -> None:
    """Validate the JSON-Schema subset used by surface/schema.json."""
    if "const" in schema and value != schema["const"]:
        _fail(path, f"expected constant {schema['const']!r}, got {value!r}")
    if "enum" in schema and value not in schema["enum"]:
        _fail(path, f"expected one of {schema['enum']!r}, got {value!r}")

    kind = schema.get("type")
    valid = {
        "object": lambda item: isinstance(item, dict),
        "array": lambda item: isinstance(item, list),
        "string": lambda item: isinstance(item, str),
        "integer": lambda item: isinstance(item, int) and not isinstance(item, bool),
        "boolean": lambda item: isinstance(item, bool),
    }
    if kind and (kind not in valid or not valid[kind](value)):
        _fail(path, f"expected {kind}, got {type(value).__name__}")

    if isinstance(value, dict):
        required = schema.get("required", [])
        missing = [name for name in required if name not in value]
        if missing:
            _fail(path, f"missing required properties {missing!r}")
        properties = schema.get("properties", {})
        if schema.get("additionalProperties") is False:
            extras = sorted(set(value) - set(properties))
            if extras:
                _fail(path, f"unknown properties {extras!r}")
        for name, child in properties.items():
            if name in value:
                _validate_schema(value[name], child, f"{path}.{name}")
        child_schema = schema.get("additionalProperties")
        if isinstance(child_schema, dict):
            for name in set(value) - set(properties):
                _validate_schema(value[name], child_schema, f"{path}.{name}")

    if isinstance(value, list) and "items" in schema:
        for index, item in enumerate(value):
            _validate_schema(item, schema["items"], f"{path}[{index}]")
    if isinstance(value, int) and "minimum" in schema and value < schema["minimum"]:
        _fail(path, f"must be at least {schema['minimum']}")
    if isinstance(value, str) and "pattern" in schema and re.fullmatch(schema["pattern"], value) is None:
        _fail(path, f"does not match {schema['pattern']!r}")


@dataclass(frozen=True)
class SurfaceForm:
    name: str
    options: tuple[str, ...]
    cancellation: str
    rust_defaults: tuple[dict[str, Any], ...]


@dataclass(frozen=True)
class SurfaceFeature:
    id: str
    parity_id: str
    name: str
    object: str
    kind: str
    forms: tuple[SurfaceForm, ...]
    handler_kinds: tuple[str, ...]
    rust_operations: tuple[str, ...]
    errors: dict[str, Any]

    def form_map(self) -> dict[str, SurfaceForm]:
        return {form.name: form for form in self.forms}


@dataclass(frozen=True)
class SurfaceObject:
    name: str
    feature_ids: tuple[str, ...]


@dataclass(frozen=True)
class AgentRegistration:
    singular: str
    plural: str
    field: str

    def add_one(self, sdk: str) -> str:
        return member_name(sdk, f"add_{self.singular}")

    def add_many(self, sdk: str) -> str:
        return member_name(sdk, f"add_{self.plural}")


@dataclass(frozen=True)
class AgentCallForm:
    name: str
    mode: str  # run | stream_pull | stream_callback | sse_pull | sse_callback
    policy: bool
    callback_param: str | None
    doc: str

    def blocking_name(self, sdk: str) -> str:
        return member_name(sdk, self.name, is_async=False)

    def async_name(self, sdk: str) -> str:
        return member_name(sdk, self.name, is_async=True)


@dataclass(frozen=True)
class AgentRequestContract:
    type: str
    rust_compose_operation: str
    rust_planner_operation: str
    host_fields: tuple[str, ...]
    registrations: tuple[AgentRegistration, ...]
    call_forms: tuple[AgentCallForm, ...]


@dataclass(frozen=True)
class ClientEntryPoint:
    name: str
    entry_point: str
    description: str


@dataclass(frozen=True)
class ErrorTypeRecord:
    stem: str
    codes: tuple[str, ...]
    details: dict[str, Any]
    python_builtin: str | None
    description: str

    def native_name(self, sdk: str) -> str:
        return error_type_name(sdk, self.stem)


@dataclass(frozen=True)
class SurfaceSpec:
    schema_version: int
    objects: tuple[SurfaceObject, ...]
    features: tuple[SurfaceFeature, ...]
    agent_request_contract: dict[str, Any]
    error_catalog: dict[str, Any]
    agent_contract: AgentRequestContract
    error_records: tuple[ErrorTypeRecord, ...]
    callback_details: dict[str, Any]
    client_entries: tuple[ClientEntryPoint, ...]

    @classmethod
    def load(
        cls,
        surface_path: Path = SURFACE_JSON,
        schema_path: Path = SCHEMA_JSON,
        operations_doc: dict[str, Any] | None = None,
        error_codes_doc: dict[str, Any] | None = None,
    ) -> "SurfaceSpec":
        doc = json.loads(surface_path.read_text(encoding="utf-8"))
        schema = json.loads(schema_path.read_text(encoding="utf-8"))
        _validate_schema(doc, schema)
        operations_doc = operations_doc or json.loads(OPS_JSON.read_text(encoding="utf-8"))
        error_codes_doc = error_codes_doc or json.loads(ERROR_CODES_JSON.read_text(encoding="utf-8"))
        cls._validate_relations(doc, operations_doc, error_codes_doc)

        features = tuple(
            SurfaceFeature(
                id=item["id"],
                parity_id=item["parity_id"],
                name=item["name"],
                object=item["object"],
                kind=item["kind"],
                forms=tuple(
                    SurfaceForm(
                        name=name,
                        options=tuple(form["options"]),
                        cancellation=form["cancellation"],
                        rust_defaults=tuple(form["rust_defaults"]),
                    )
                    for name, form in item["forms"].items()
                ),
                handler_kinds=tuple(item["handler_kinds"]),
                rust_operations=tuple(item["rust_operations"]),
                errors=item["errors"],
            )
            for item in doc["features"]
        )
        objects = tuple(SurfaceObject(item["name"], tuple(item["features"])) for item in doc["objects"])

        raw_contract = doc["agent_request_contract"]
        host_fields = tuple(raw_contract.get("host_fields") or DEFAULT_HOST_FIELDS)
        regs = tuple(
            AgentRegistration(r["singular"], r["plural"], r["field"])
            for r in raw_contract.get("registrations", [])
        ) or tuple(AgentRegistration(*row) for row in DEFAULT_REGISTRATIONS)
        raw_forms = raw_contract.get("call_forms") or DEFAULT_AGENT_CALL_FORMS
        call_forms = tuple(
            AgentCallForm(
                name=f["name"],
                mode=f["mode"],
                policy=bool(f["policy"]),
                callback_param=f.get("callback_param"),
                doc=f.get("doc", ""),
            )
            for f in raw_forms
        )
        agent_contract = AgentRequestContract(
            type=raw_contract["type"],
            rust_compose_operation=raw_contract["rust_compose_operation"],
            rust_planner_operation=raw_contract["rust_planner_operation"],
            host_fields=host_fields,
            registrations=regs,
            call_forms=call_forms,
        )

        error_records = cls._build_error_records(error_codes_doc)
        entries = tuple(ClientEntryPoint(*row) for row in CLIENT_COMPLETION_ENTRIES)
        return cls(
            schema_version=doc["schema_version"],
            objects=objects,
            features=features,
            agent_request_contract=raw_contract,
            error_catalog=doc["error_catalog"],
            agent_contract=agent_contract,
            error_records=error_records,
            callback_details=dict(error_codes_doc.get("callback_details") or {}),
            client_entries=entries,
        )

    @staticmethod
    def _build_error_records(error_doc: dict[str, Any]) -> tuple[ErrorTypeRecord, ...]:
        grouped: dict[str, dict[str, Any]] = {}
        for code, entry in error_doc["codes"].items():
            info = grouped.setdefault(
                entry["type"],
                {
                    "codes": [],
                    "details": {},
                    "python_builtin": entry.get("python_builtin"),
                    "descriptions": [],
                },
            )
            if info["python_builtin"] != entry.get("python_builtin"):
                _fail(
                    f"$.error_catalog.{entry['type']}",
                    "codes of the same error type name different python_builtin values",
                )
            info["codes"].append(code)
            if entry.get("description"):
                info["descriptions"].append(entry["description"])
            for name, detail_schema in entry.get("details", {}).items():
                if info["details"].setdefault(name, detail_schema) != detail_schema:
                    info["details"][name] = {}
        return tuple(
            ErrorTypeRecord(
                stem=stem,
                codes=tuple(info["codes"]),
                details=info["details"],
                python_builtin=info["python_builtin"],
                description=" ".join(info["descriptions"]),
            )
            for stem, info in grouped.items()
        )

    @staticmethod
    def _validate_relations(doc: dict[str, Any], operations_doc: dict[str, Any], error_doc: dict[str, Any]) -> None:
        if doc["object_count"] != len(doc["objects"]):
            _fail("$.object_count", f"declares {doc['object_count']}, found {len(doc['objects'])}")
        if doc["feature_count"] != len(doc["features"]):
            _fail("$.feature_count", f"declares {doc['feature_count']}, found {len(doc['features'])}")
        if doc["abi"]["version"] != operations_doc["abi_version"]:
            _fail("$.abi.version", "does not match sdks/c/abi/operations.json")
        if doc["abi"]["operation_count"] != operations_doc["operation_count"]:
            _fail("$.abi.operation_count", "does not match sdks/c/abi/operations.json")

        object_names = [item["name"] for item in doc["objects"]]
        feature_ids = [item["id"] for item in doc["features"]]
        for label, values in (("object", object_names), ("feature", feature_ids)):
            duplicate = next((value for value in values if values.count(value) > 1), None)
            if duplicate is not None:
                _fail("$", f"duplicate {label} {duplicate!r}")
        for name in object_names:
            if SNAKE.fullmatch(name) is None:
                _fail("$.objects", f"object name {name!r} is not snake_case")

        feature_map = {item["id"]: item for item in doc["features"]}
        memberships: list[str] = []
        for obj in doc["objects"]:
            if len(obj["features"]) != len(set(obj["features"])):
                _fail(f"$.objects.{obj['name']}.features", "contains duplicates")
            for feature_id in obj["features"]:
                feature = feature_map.get(feature_id)
                if feature is None:
                    _fail(f"$.objects.{obj['name']}.features", f"unknown feature {feature_id!r}")
                if feature["object"] != obj["name"]:
                    _fail(f"$.features.{feature_id}.object", f"expected {obj['name']!r}")
                memberships.append(feature_id)
        if sorted(memberships) != sorted(feature_ids):
            _fail("$.objects", "every feature must occur in exactly one owning object's feature list")

        operations = set(operations_doc["operations"])
        for feature in doc["features"]:
            if SNAKE.fullmatch(feature["name"]) is None or SNAKE.fullmatch(feature["object"]) is None:
                _fail(f"$.features.{feature['id']}", "name and object must be snake_case")
            expected_id = feature["name"] if feature["kind"] == "type" else f"{feature['object']}.{feature['name']}"
            if feature["id"] != expected_id:
                _fail(f"$.features.{feature['id']}.id", f"expected {expected_id!r}")
            unknown = sorted(set(feature["rust_operations"]) - operations)
            if unknown:
                _fail(f"$.features.{feature['id']}.rust_operations", f"unknown operations {unknown!r}")
            for form_name, form in feature["forms"].items():
                if len(form["options"]) != len(set(form["options"])):
                    _fail(f"$.features.{feature['id']}.forms.{form_name}.options", "contains duplicates")
                for option in form["options"]:
                    option_name, separator, handler_kind = option.partition(":")
                    if SNAKE.fullmatch(option_name) is None or (separator and handler_kind not in {"async-handler", "blocking-handler"}):
                        _fail(f"$.features.{feature['id']}.forms.{form_name}.options", f"{option!r} is not snake_case")

        expected_codes = sorted(error_doc["codes"])
        if doc["error_catalog"]["codes"] != expected_codes:
            _fail("$.error_catalog.codes", "does not exactly match the Rust error catalog")
        contract = doc["agent_request_contract"]
        for key in ("rust_compose_operation", "rust_planner_operation"):
            if contract[key] not in operations:
                _fail(f"$.agent_request_contract.{key}", f"unknown operation {contract[key]!r}")

    @property
    def features_by_id(self) -> dict[str, SurfaceFeature]:
        return {feature.id: feature for feature in self.features}

    @property
    def objects_by_name(self) -> dict[str, SurfaceObject]:
        return {obj.name: obj for obj in self.objects}

    def error_types_dict(self) -> dict[str, dict[str, Any]]:
        """Compatibility dict keyed by error type stem, derived solely from SurfaceSpec.error_records."""
        return {
            rec.stem: {
                "codes": list(rec.codes),
                "details": rec.details,
                "python_builtin": rec.python_builtin,
            }
            for rec in self.error_records
        }

    def parity_features(self) -> dict[str, dict[str, Any]]:
        """Render the canonical feature contract in the normalized form checked against all five SDK API locks."""
        out: dict[str, dict[str, Any]] = {}
        for feature in self.features:
            forms = {}
            for form in feature.forms:
                opts = []
                for opt in form.options:
                    name, sep, handler = opt.partition(":")
                    norm_name = re.sub(r"[^0-9a-z]", "", name.lower())
                    opts.append(f"{norm_name}:{handler}" if sep else norm_name)
                forms[form.name] = {"options": sorted(set(opts))}
            out[feature.parity_id] = {
                "id": feature.parity_id,
                "canonical_id": feature.id,
                "object": feature.parity_id.split(".", 1)[0] if "." in feature.parity_id else feature.parity_id,
                "kind": feature.kind,
                "forms": forms,
            }
        return out

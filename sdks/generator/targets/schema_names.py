"""The schema type namer python/TS targets and schema_model share (formerly part of the Go target; the Go SDK is now
emitted from the SDK description by emit/go.py)."""

from __future__ import annotations

import re
import json

import surface_spec  # noqa: E402
from spec import (RequestFields, surface_value_types, surface_constants, surface_functions, canonical_enum_names, canonical_struct_names, RUST_INTERNAL, BANNER, ROOT, camel, fn_short, pascal, singular)  # noqa: E402

GO_WORDS = {"break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for", "func", "go", "goto",
            "if", "import", "interface", "map", "package", "range", "return", "select", "struct", "switch", "type", "var"}

class Types:
    def __init__(self):
        self.out = []  # list of text blocks
        self.names = set()
        self.uses_raw_json = False
        self.fields = {}  # struct name -> {json property: (go field, go type)}
        self.enum_consts = {}  # enum type name -> {value: const name}
        self.defs = {}  # $defs of the schema root being generated, for local $ref
        self.def_types = {}  # (definition name, canonical definition) -> (go type, category)
        self.unions = {}  # go type -> (definition name, definition): oneOf definitions, emitted by hostcb
        self.struct_defs = {}  # go struct name -> its object schema
        self.direction = "request"  # of the operation payload root being generated (a request refuses unknown members)
        self.canonical = canonical_struct_names()

    def unique(self, name):
        base, n = name, 2
        while name in self.names:
            name = f"{base}{n}"
            n += 1
        self.names.add(name)
        return name

    def raw_alias(self, name, why):
        """Type for a payload that is not a JSON object (array, scalar or any value): the raw JSON, with no named type
        (no SDK names a non-object response; C# returns JsonElement, Java JsonNode, Python and TypeScript the JSON value)."""
        return "json.RawMessage"

    def ref_type(self, reference):
        """Go type of a local `#/$defs/<name>` reference. The same definition (by name and content) maps to one Go type
        even when several operation schemas repeat it, so the workflow graph types exist once."""
        name = reference.removeprefix("#/$defs/")
        definition = self.defs.get(name)
        if definition is None:
            raise SystemExit(f"unresolved schema reference {reference!r}")
        key = (name, json.dumps(definition, sort_keys=True))
        if key in self.def_types:
            return self.def_types[key]
        if "oneOf" in definition:
            gname = self.unique(pascal(name))
            self.def_types[key] = (gname, "struct")
            self.unions[gname] = (name, definition, self.defs)
            return self.def_types[key]
        t = definition.get("type")
        if t == "object" and definition.get("properties"):
            gname = self.unique(pascal(name))
            self.def_types[key] = (gname, "struct")
            self.struct(gname, definition, reserved=True)
            return self.def_types[key]
        self.def_types[key] = self.go_type(definition, pascal(name))
        return self.def_types[key]

    def strict(self, reserved):
        """Only a request type refuses unknown members. Everything Rust returns, and a shared `$defs` type (it may appear in a
        response), ignores members a newer Rust minor adds: the ABI check accepts newer minors."""
        return self.direction == "request" and not reserved

    def root_struct(self, name, schema, direction):
        """Struct for an operation payload root; non-object responses stay raw JSON."""
        self.defs = schema.get("$defs", {})
        self.direction = direction
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        if direction == "response" and ts != ["object"]:
            return self.raw_alias(name, "the Rust schema does not restrict it to a JSON object")
        return self.struct(name, schema)

    def go_type(self, schema, hint):
        """Return (go type, category) category in scalar|struct|slice|map|any."""
        if schema is True or schema == {} or schema is None:
            return "any", "any"
        if "x-ish-type" in schema:  # an already generated type (value_types.json)
            return schema["x-ish-type"], "struct"
        if "$ref" in schema:
            return self.ref_type(schema["$ref"])
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        nonnull = [x for x in ts if x != "null"]
        if len(nonnull) != 1:
            return "any", "any"
        k = nonnull[0]
        if k == "string":
            vals = schema.get("enum", [])
            enum = [v for v in vals if isinstance(v, str)]
            if enum and all(isinstance(v, str) or v is None for v in vals):
                return self.enum(hint, enum), "scalar"
            return "string", "scalar"
        if k == "integer":
            return "int64", "scalar"
        if k == "number":
            return "float64", "scalar"
        if k == "boolean":
            return "bool", "scalar"
        if k == "array":
            inner, cat = self.go_type(schema.get("items"), hint + "Item")
            if cat in ("struct",):
                return "[]" + inner, "slice"
            return "[]" + inner, "slice"
        if k == "object":
            props = schema.get("properties")
            if props:
                return self.struct(hint, schema), "struct"
            ap = schema.get("additionalProperties", True)
            if isinstance(ap, dict):
                inner, _ = self.go_type(ap, hint + "Value")
                return "map[string]" + inner, "map"
            return "map[string]any", "map"
        return "any", "any"

    def enum(self, name, values):
        name = self.unique(name)
        derived = name
        name = canonical_enum_names().get(derived, derived)
        if name != derived:
            if name in self.names:
                raise SystemExit(f"canonical surface enum {name} (of {derived}) collides with another generated type")
            self.names.add(name)
        L = [f"type {name} string", "", "const ("]
        seen = set()
        rows = []
        for v in values:
            cn = name + pascal(re.sub(r"[^0-9A-Za-z_]+", "_", v) or "Empty")
            while cn in seen or cn in self.names:
                cn += "_"
            seen.add(cn)
            rows.append((cn, v))
        cw = max(len(r[0]) for r in rows)
        self.enum_consts[name] = {v: cn for cn, v in rows}
        L += [f'\t{cn.ljust(cw)} {name} = {json.dumps(v)}' for cn, v in rows]
        L += [")", ""]
        self.out.append("\n".join(L))
        return name

    def struct(self, name, schema, force_open=None, reserved=False):
        if not reserved:
            name = self.unique(name)
        derived = name  # nested type names derive from the schema-derived name, the struct itself takes its canonical surface name
        name = self.canonical.get(derived, derived)
        if name != derived:
            if name in self.names:
                raise SystemExit(f"canonical surface type {name} (of {derived}) collides with another generated type")
            self.names.add(name)
        self.struct_defs[name] = schema
        props = schema.get("properties", {})
        required = set(schema.get("required", []))
        open_ = schema.get("additionalProperties", True) is not False
        fields, used = [], {"Extra"}
        keys = []
        self.fields[name] = RequestFields(name, lambda prop: (pascal(prop), "any"))
        for pname in sorted(props):
            ps = props[pname]
            gname = pascal(pname)
            while gname in used:
                gname += "_"
            used.add(gname)
            gt, cat = self.go_type(ps, derived + pascal(pname))
            t = ps.get("type") if isinstance(ps, dict) else None
            nullable = isinstance(t, list) and "null" in t
            is_req = pname in required
            if cat in ("scalar", "struct") and (not is_req or nullable):
                gt = "*" + gt
            # omitzero (Go 1.24+) drops only nil pointers/slices/maps, so an explicit [] or {} is sent as given
            tag = pname + ("" if is_req else ",omitzero")
            fields.append((gname, gt, f'`json:"{tag}"`'))
            self.fields[name][pname] = (gname, gt)
            keys.append(pname)
        if open_:
            fields.append(("Extra", "map[string]any", '`json:"-"`'))
        L = [f"// {name} is generated from the Rust JSON Schema.", f"type {name} struct {{"]
        if fields:
            w1 = max(len(f[0]) for f in fields)
            w2 = max(len(f[1]) for f in fields)
            for f in fields:
                L.append(f"\t{f[0].ljust(w1)} {f[1].ljust(w2)} {f[2]}")
        L += ["}", ""]
        shorthand = schema.get("x-ish-string-shorthand")
        if shorthand:  # a bare string is the value naming only that member (Rust resolves the rest)
            member, arg = self.fields[name][shorthand][0], camel(shorthand)
            L += [f"// {name}From{pascal(shorthand)} is the value naming only its {shorthand} (the schema's string shorthand): Rust resolves the rest.",
                  f"func {name}From{pascal(shorthand)}({arg} string) *{name} {{", f"\treturn &{name}{{{member}: &{arg}}}", "}", ""]
        if open_:
            L += [f"var {camel(name)}Keys = []string{{{', '.join(json.dumps(k) for k in keys)}}}", "",
                  f"func (v {name}) MarshalJSON() ([]byte, error) {{", f"\ttype plain {name}", "\treturn marshalWithExtra(plain(v), v.Extra)", "}", "",
                  f"func (v *{name}) UnmarshalJSON(data []byte) error {{", f"\ttype plain {name}", "\tvar p plain",
                  f"\textra, err := unmarshalWithExtra(data, &p, {camel(name)}Keys)", "\tif err != nil {", "\t\treturn err", "\t}",
                  f"\t*v = {name}(p)", "\tv.Extra = extra", "\treturn nil", "}", ""]
        else:
            L += [f"func (v *{name}) UnmarshalJSON(data []byte) error {{", f"\ttype plain {name}", f"\treturn {'decodeStrict' if self.strict(reserved) else 'decodeJSON'}(data, (*plain)(v))", "}", ""]
        self.out.append("\n".join(L))
        return name



def host_subagent_name(host_spec):
    """The reserved tool-callback name for host subagents, from host-callbacks.json."""
    names = host_spec["entry_point_families"]["agent_run"]["dispatch"]["reserved_names"]
    (name,) = [n for n, r in names.items() if r.get("selected_by") == "subagent_name"]
    return name


def host_persistence(T, host_spec):
    """(reserved tool-callback name, hook names) of the host persistence object, from host-callbacks.json; also emits the
    typed HostPersistenceRequest the hooks receive (lenient: a newer Rust minor may add fields)."""
    names = host_spec["entry_point_families"]["agent_run"]["dispatch"]["reserved_names"]
    (name,) = [n for n, r in names.items() if r.get("selected_by") == "hook"]
    schema = host_spec["callbacks"][names[name]["arguments"]]["request_schema"]
    hooks = schema["properties"]["hook"]["enum"]
    if set(hooks) != set(GO_PERSISTENCE_HOOKS):
        raise SystemExit(f"host persistence hooks {hooks} differ from agent.go.tmpl's {GO_PERSISTENCE_HOOKS}")
    T.root_struct("HostPersistenceRequest", schema, "response")
    for vname, vschema in surface_value_types().items():
        T.root_struct(vname, vschema, "response")
    return name, hooks


# The hook interfaces agent.go.tmpl declares (one per hook of host-callbacks.json callbacks.host_persistence).
GO_PERSISTENCE_HOOKS = ["start_trace", "get_session_history", "log_span", "end_trace", "save_session_message"]


# --------------------------------------------------------------------------------------
# Typed errors from the Rust error-code catalogue (crates/ish-core/schemas/error-codes.json, Spec.error_types)
# --------------------------------------------------------------------------------------





def go_ident(name: str) -> str:
    name = camel(name)
    return name + "_" if name in GO_WORDS else name

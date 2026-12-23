"""Language-neutral type model of the Rust JSON Schemas: the one place the public data types of every SDK are named.

Walks the operation schemas, the event payloads of the same catalog, the host entry points and callbacks (host-callbacks.json) and the host value types
(crates/ish-core/schemas/value-types.json) and produces named types: structs, open string-backed enums and unions. Every
type name is chosen in the Rust schemas and only read here: a `$defs` type by its definition name, an inline object or string
enum by its `title`, an operation payload root by `x-ish-name` (default `<Operation>Request` / `<Operation>Response`). Two
schemas with the same title are one type (they must describe the same shape; a difference fails the build). A name the
generator would have to derive from a position (`<Parent><Property>`, an `Item` or number suffix) is an error: `positional`
lists them and build.py refuses to run until the Rust schema names the type.

A TypeRef is one of
  {"k": "string"|"integer"|"number"|"boolean"|"json"}      json = any JSON value
  {"k": "json_object"}                                         a JSON object (x-ish-type: json_object)
  {"k": "bytes"}                                               binary data, base64 on the wire (x-ish-type: bytes)
  {"k": "list", "of": TypeRef} / {"k": "map", "of": TypeRef} (string keys)
  {"k": "type", "name": N}                                    a named struct, enum or union (also x-ish-type: N)
No language appears here; emitters map TypeRefs to their own types (sdks/generator/describe/CONTRACT.md).
"""

from __future__ import annotations

import json
import re

TITLE = re.compile(r"[A-Z][A-Za-z0-9]*(?<!Item)(?<!Variant)(?<!Element)(?<!Inner)(?<![0-9])")
SCALARS = {"string": {"k": "string"}, "integer": {"k": "integer"}, "number": {"k": "number"}, "boolean": {"k": "boolean"}}
JSON = {"k": "json"}


def pascal(name: str) -> str:
    out = "".join(p[:1].upper() + p[1:] for p in re.split(r"[._\-\s]+", name) if p)
    return out if out and not out[0].isdigit() else "T" + out


def snake(name: str) -> str:
    """Canonical member name of a JSON property: lower snake_case ('uriTemplate' -> 'uri_template')."""
    s = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", name)
    s = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", s)
    s = re.sub(r"[^0-9A-Za-z]+", "_", s).strip("_").lower()
    return s if s and not s[0].isdigit() else "f_" + s


def type_of(name: str) -> dict:
    return {"k": "type", "name": name}


class TypeModel:
    def __init__(self):
        self.types: dict[str, dict] = {}
        self.named: set[str] = set()  # the types an `x-ish-type` names
        self.names: set[str] = set()
        self.positional: list[str] = []
        self.def_names: set[str] = set()
        self.defs: dict = {}
        self.def_types: dict = {}
        self.direction = "request"
        self.handle_kinds: dict = {}      # handle kind -> {"class", "member", "members"} (facades.json), for x-ish-handle members
        self.member_renames: dict = {}    # wire key -> public member name (facades.json member_renames)
        self.host_members: dict = {}      # public member name -> host member description (facades.json host_members)

    # ---- names ----
    def unique(self, name: str) -> str:
        base, n = name, 2
        while name in self.names:
            name = f"{base}{n}"
            n += 1
        self.names.add(name)
        return name

    def chosen(self, schema: dict, hint: str, key: str = "title") -> str:
        """The name the Rust schema chose for an inline type; without one the type is positional (recorded, refused by build.py)."""
        name = schema.get(key)
        if isinstance(name, str) and TITLE.fullmatch(name):
            self.names.add(name)
            return name
        if name is not None:
            self.positional.append(f"{hint}: {key} {name!r} is not a PascalCase type name")
        else:
            self.positional.append(hint)
        return self.unique(hint)

    # ---- roots ----
    def root(self, name: str, schema: dict, direction: str) -> dict | None:
        """The type of an operation payload root: a named struct for an object, None for anything else (the payload is json)."""
        self.defs = schema.get("$defs", {})
        self.direction = direction
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        if "properties" in schema or ts == ["object"]:
            if ts == ["object"] or "properties" in schema:
                return type_of(self.struct(schema.get("x-ish-name") or name, schema, root=direction))
        return None

    def payload(self, name: str, schema: dict) -> dict:
        """The type of a payload Rust sends that belongs to no operation: named by its `title`, one type with an equal one of an operation."""
        self.defs = schema.get("$defs", {})
        self.direction = "response"
        return self.ref(schema, name)

    # ---- schema -> TypeRef ----
    def ref(self, schema, hint: str) -> dict:
        if schema is True or schema in ({}, None):
            return JSON
        if "x-ish-type" in schema:
            named = schema["x-ish-type"]
            if named == "json":
                return JSON
            if named in ("json_object", "bytes"):
                return {"k": named}
            self.named.add(named)
            return type_of(named)
        if "$ref" in schema:
            return self.def_ref(schema["$ref"])
        if "const" in schema and "type" not in schema:
            return {"k": "string"} if isinstance(schema["const"], str) else JSON
        if "anyOf" in schema and "type" not in schema:
            alts = schema["anyOf"]
            refs = [a for a in alts if "$ref" in a]
            if len(refs) == 1 and any(a.get("type") == "string" for a in alts):
                return self.def_ref(refs[0]["$ref"], shorthand=True)
            return JSON
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        nonnull = [x for x in ts if x != "null"]
        if len(nonnull) != 1:
            return JSON
        k = nonnull[0]
        if k == "string":
            enum = [v for v in schema.get("enum", []) if isinstance(v, str)]
            if enum and all(isinstance(v, str) or v is None for v in schema["enum"]):
                return type_of(self.enum(self.chosen(schema, hint), enum, schema.get("description", "")))
            return SCALARS["string"]
        if k in SCALARS:
            return SCALARS[k]
        if k == "array":
            return {"k": "list", "of": self.ref(schema.get("items"), hint + "Item")}
        if k == "object":
            if schema.get("properties"):
                return type_of(self.struct(self.chosen(schema, hint), schema, hint=hint))
            ap = schema.get("additionalProperties", True)
            return {"k": "map", "of": self.ref(ap, hint + "Value") if isinstance(ap, dict) else JSON}
        return JSON

    def def_ref(self, reference: str, shorthand: bool = False) -> dict:
        name = reference.removeprefix("#/$defs/")
        definition = self.defs.get(name)
        if definition is None:
            raise SystemExit(f"unresolved schema reference {reference!r}")
        key = (name, json.dumps(definition, sort_keys=True))
        if key not in self.def_types:
            if "oneOf" in definition:
                tname = self.def_name(name)
                self.def_types[key] = type_of(tname)
                variants = [self.def_ref(v["$ref"]) for v in definition["oneOf"]]
                self.types[tname] = {"kind": "union", "name": tname, "doc": definition.get("description", ""),
                                     "variants": [v["name"] for v in variants]}
            elif definition.get("type") == "object" and definition.get("properties"):
                tname = self.def_name(name)
                self.def_types[key] = type_of(tname)
                self.struct(tname, definition, reserved=True)
            else:
                self.def_types[key] = self.ref({"title": pascal(name), **definition}, pascal(name))
        return self.def_types[key]

    def def_name(self, name: str) -> str:
        """A `$defs` type is named by its definition; two different definitions of one name are a positional (numbered) name."""
        wanted = pascal(name)
        if wanted in self.def_names:
            self.positional.append(f"$defs {name}: two different definitions share the name")
            return self.unique(wanted)
        self.def_names.add(wanted)
        self.names.add(wanted)
        return wanted

    def enum(self, name: str, values: list, doc: str) -> str:
        rows, seen = [], set()
        for v in values:
            member = snake(v) or "empty"
            while member in seen:
                member += "_"
            seen.add(member)
            rows.append({"name": member, "value": v})
        if name in self.types:
            same = {r["value"] for r in self.types[name]["values"]} == {r["value"] for r in rows}
            if not same:
                raise SystemExit(f"type {name} is named by two string enums with different values")
            return name
        self.types[name] = {"kind": "enum", "name": name, "doc": doc, "values": rows}
        return name

    def struct(self, name: str, schema: dict, root: str | None = None, reserved: bool = False, hint: str | None = None) -> str:
        if root is not None and name in self.types:
            raise SystemExit(f"duplicate type {name}")
        existing = self.types.get(name) if root is None else None
        if root is not None:
            self.names.add(name)
        props = schema.get("properties", {})
        required = set(schema.get("required", []))
        direction = root or self.direction
        fields, used = [], set()
        entry = {"kind": "struct", "name": name, "doc": schema.get("description", ""), "fields": fields,
                 "open": schema.get("additionalProperties", True) is not False, "root": root,
                 "string_shorthand": schema.get("x-ish-string-shorthand"),
                 "required_order": [k for k in schema.get("x-ish-required-order", schema.get("required", [])) if k in props]}
        if existing is None:
            self.types[name] = entry  # reserve before the members so recursive references resolve
        for key, ps in props.items():
            member = snake(key)
            while member in used:
                member += "_"
            used.add(member)
            ps = ps if isinstance(ps, dict) else {}
            t = ps.get("type")
            nullable = isinstance(t, list) and "null" in t
            ftype = self.ref(ps, (hint or name) + pascal(key))
            field = {"key": key, "name": member, "type": ftype, "required": key in required, "nullable": nullable,
                     "doc": ps.get("description", "")}
            if "const" in ps:
                field["const"] = ps["const"]
            if "default" in ps:
                field["default"] = ps["default"]
            self.annotate(field, ps, used, direction)
            fields.append(field)
        entry["direction"] = direction
        if existing is not None:
            if shape(existing) != shape(entry):
                raise SystemExit(f"type {name} is named by two different shapes:\n  {shape(existing)}\n  {shape(entry)}")
            if existing.get("direction") != direction and "response" in (existing.get("direction"), direction):
                # one type that Rust both receives and sends: its members that Rust may omit when sending are optional for everyone
                existing["direction"] = "both"
                for f in existing["fields"]:
                    f["plain"] = False
        return name

    @staticmethod
    def empty_is_a_value(ps: dict) -> bool:
        """The schema gives "" a meaning other than "absent": minLength >= 1, a pattern that does not match it, or an enum/const without it."""
        branches = [ps] + [b for k in ("anyOf", "oneOf") for b in ps.get(k, []) if isinstance(b, dict)]
        for b in branches:
            if isinstance(b.get("default"), str) and b["default"] != "":  # absent means that default, so an explicit "" is a real value
                return True
            if b.get("minLength", 0) >= 1:
                return True
            if "pattern" in b and re.search(b["pattern"], "") is None:
                return True
            if "enum" in b and "" not in b["enum"]:
                return True
            if "const" in b and b["const"] != "":
                return True
        return False

    def annotate(self, field: dict, ps: dict, used: set, direction: str = "request") -> None:
        """x-ish-handle (the member carries the handle of an object), x-ish-host (never sent) and `plain` (rules 13, 21)."""
        key = field["key"]
        items = ps.get("items") if isinstance(ps.get("items"), dict) else {}
        kind = ps.get("x-ish-handle") or items.get("x-ish-handle")
        if kind and key == "handle":
            if kind not in self.handle_kinds:
                raise SystemExit(f"{key}: x-ish-handle {kind!r} is not a handle kind of facades.json")
            hk = self.handle_kinds[kind]
            field["handle"] = {"kind": kind, "class": hk["class"], "list": False}  # the key stays `handle`: the class that owns the kind fills it
        elif kind:
            if kind not in self.handle_kinds:
                raise SystemExit(f"{key}: x-ish-handle {kind!r} is not a handle kind of facades.json")
            as_list = "x-ish-handle" not in ps
            hk = self.handle_kinds[kind]
            field["handle"] = {"kind": kind, "class": hk["class"], "list": as_list}
            field["type"] = {"k": "list", "of": {"k": "string"}} if as_list else {"k": "string"}
            public = self.member_renames.get(key)
            if not public:
                stem = re.sub(r"_handles?$", "", field["name"])
                public = stem + "s" if as_list and field["name"].endswith("_handles") else stem
            used.discard(field["name"])
            field["name"] = public
            used.add(public)
        elif key in self.member_renames and key != "handle":
            used.discard(field["name"])
            field["name"] = self.member_renames[key]
            used.add(field["name"])
        if ps.get("x-ish-per-run") is True:
            field["per_run"] = True
        if ps.get("x-ish-secret") is True:
            field["secret"] = True
        if ps.get("x-ish-type") in self.named:
            field["answer"] = True  # the caller hands back a value Rust answered: its type stays the type of an answer
        if ps.get("x-ish-host") is True:
            host = self.host_members.get(field["name"])
            if host is None:
                raise SystemExit(f"{key}: x-ish-host member has no entry in facades.json host_members")
            field["host"] = dict(host)
        base = field["type"]
        # A member is plain when its zero value can stand for "absent": text, lists, maps, objects (struct types), enums, any-JSON, bytes, and
        # a number or bool whose schema default is the zero value. Only a number or bool whose zero is a meaningful value (no schema default,
        # or a non-zero one) is optional (a pointer / an Option).
        plain = base["k"] in ("string", "list", "map", "bytes", "json_object", "json", "type") or (
            base["k"] in ("boolean", "integer", "number") and field.get("default") is not None and field["default"] in (0, 0.0, False))
        # Rule 21 is about what a caller writes: only a REQUEST member can be a plain scalar (zero = not set). A response member Rust may omit
        # (not required, or nullable) is always optional in every SDK, so `plain` is never set on a response member.
        # ... and only when "" means exactly "absent": a string whose schema gives "" a meaning of its own (minLength >= 1, a pattern or an
        # enum that excludes it) renders optional so a caller can still send "" and Rust can refuse it (checkpoint_run_id).
        if plain and base["k"] == "string" and self.empty_is_a_value(ps):
            plain = False
        if plain and base["k"] == "type" and self.types.get(base["name"], {}).get("kind") == "enum" \
                and "" not in {v["value"] for v in self.types[base["name"]]["values"]}:
            plain = False
        # Any member whose schema default is not its zero value: absent means the default, so the zero value is a real value that must be sendable.
        # (any-JSON excepted: its unset value is nil, which is no JSON value, so the zero of the language never stands for a default.)
        if plain and base["k"] != "json" and "default" in ps and ps["default"] not in (0, 0.0, False, "", [], {}, None):
            plain = False
        field["plain"] = bool(plain) and direction != "response"
        if ps.get("x-ish-empty-is-a-value") is True:
            # An empty list or map means something other than absent (the schema says so): a language whose unset value of such a member is the
            # empty one renders it optional, so [] stays sendable.
            field["empty_is_a_value"] = True


def shape(entry: dict):
    return (entry["open"], sorted((f["key"], json.dumps(f["type"], sort_keys=True), f["required"], f["nullable"]) for f in entry["fields"]))

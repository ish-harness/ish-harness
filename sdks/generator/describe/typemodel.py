"""Language-neutral type model of the Rust JSON Schemas: the one place the public data types of every SDK are named.

Walks the operation schemas, the host entry points and callbacks (host-callbacks.json) and the host value types
(surface/value_types.json) and produces named types: structs, open string-backed enums and unions. Naming is mechanical:
`<Parent><Property>`, `<Parent><Property>Item`, `<Parent><Property>Value`, a `$defs` type by its definition name, a repeated
name gets a number suffix; sdks/generator/surface/abi_structs.json renames a derived name to its canonical one.

A TypeRef is one of
  {"k": "string"|"integer"|"number"|"boolean"|"json"}      json = any JSON value
  {"k": "list", "of": TypeRef} / {"k": "map", "of": TypeRef} (string keys)
  {"k": "type", "name": N}                                    a named struct, enum or union
No language appears here; emitters map TypeRefs to their own types (sdks/generator/describe/CONTRACT.md).
"""

from __future__ import annotations

import json
import re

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
    def __init__(self, canonical_structs: dict, canonical_enums: dict):
        self.types: dict[str, dict] = {}
        self.names: set[str] = set()
        self.canonical_structs = canonical_structs
        self.canonical_enums = canonical_enums
        self.defs: dict = {}
        self.def_types: dict = {}
        self.direction = "request"

    # ---- names ----
    def unique(self, name: str) -> str:
        base, n = name, 2
        while name in self.names:
            name = f"{base}{n}"
            n += 1
        self.names.add(name)
        return name

    def canonical(self, derived: str, table: dict) -> str:
        name = table.get(derived, derived)
        if name != derived:
            if name in self.names:
                raise SystemExit(f"canonical type {name} (of {derived}) collides with another generated type")
            self.names.add(name)
        return name

    # ---- roots ----
    def root(self, name: str, schema: dict, direction: str) -> dict | None:
        """The type of an operation payload root: a named struct for an object, None for anything else (the payload is json)."""
        self.defs = schema.get("$defs", {})
        self.direction = direction
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        if "properties" in schema or ts == ["object"]:
            if ts == ["object"] or "properties" in schema:
                return type_of(self.struct(name, schema, root=direction))
        return None

    # ---- schema -> TypeRef ----
    def ref(self, schema, hint: str) -> dict:
        if schema is True or schema in ({}, None):
            return JSON
        if "x-ish-type" in schema:
            return type_of(schema["x-ish-type"])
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
                return type_of(self.enum(hint, enum, schema.get("description", "")))
            return SCALARS["string"]
        if k in SCALARS:
            return SCALARS[k]
        if k == "array":
            return {"k": "list", "of": self.ref(schema.get("items"), hint + "Item")}
        if k == "object":
            if schema.get("properties"):
                return type_of(self.struct(hint, schema))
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
                tname = self.unique(pascal(name))
                self.def_types[key] = type_of(tname)
                variants = [self.def_ref(v["$ref"]) for v in definition["oneOf"]]
                self.types[tname] = {"kind": "union", "name": tname, "doc": definition.get("description", ""),
                                     "variants": [v["name"] for v in variants]}
            elif definition.get("type") == "object" and definition.get("properties"):
                tname = self.unique(pascal(name))
                self.def_types[key] = type_of(tname)
                self.struct(tname, definition, reserved=True)
            else:
                self.def_types[key] = self.ref(definition, pascal(name))
        return self.def_types[key]

    def enum(self, name: str, values: list, doc: str) -> str:
        name = self.canonical(self.unique(name), self.canonical_enums)
        rows, seen = [], set()
        for v in values:
            member = snake(v) or "empty"
            while member in seen:
                member += "_"
            seen.add(member)
            rows.append({"name": member, "value": v})
        self.types[name] = {"kind": "enum", "name": name, "doc": doc, "values": rows}
        return name

    def struct(self, name: str, schema: dict, root: str | None = None, reserved: bool = False) -> str:
        if not reserved:
            name = self.unique(name)
        derived = name
        name = self.canonical(derived, self.canonical_structs) if derived in self.canonical_structs else derived
        if name in self.types and self.types[name]["kind"] == "struct":
            raise SystemExit(f"duplicate type {name}")
        props = schema.get("properties", {})
        required = set(schema.get("required", []))
        direction = root or self.direction
        fields, used = [], set()
        entry = {"kind": "struct", "name": name, "doc": schema.get("description", ""), "fields": fields,
                 "open": schema.get("additionalProperties", True) is not False, "root": root,
                 "string_shorthand": schema.get("x-ish-string-shorthand")}
        self.types[name] = entry  # reserve before the members so recursive references resolve
        for key, ps in props.items():
            member = snake(key)
            while member in used:
                member += "_"
            used.add(member)
            ps = ps if isinstance(ps, dict) else {}
            t = ps.get("type")
            nullable = isinstance(t, list) and "null" in t
            ftype = self.ref(ps, derived + pascal(key))
            field = {"key": key, "name": member, "type": ftype, "required": key in required, "nullable": nullable,
                     "doc": ps.get("description", "")}
            if "const" in ps:
                field["const"] = ps["const"]
            if "default" in ps:
                field["default"] = ps["default"]
            fields.append(field)
        entry["direction"] = direction
        return name

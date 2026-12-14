"""The named value types of the Rust schemas: one model every SDK target declares the same types from.

Walks the operation schemas (crates/ish-core/schemas/operation-schemas.json, every operation, rust_internal ones too),
the host entry points (host-callbacks.json `entry_points`) and the host persistence request, in that order, with the Go
target's type namer (targets/go.py `Types`), so every SDK names a nested object, array item, map value and string enum
the same way: `<Parent><Property>`, `<Parent><Property>Item`, `<Parent><Property>Value`, a `$defs` type by its
definition name, a repeated name with a number suffix. A response that is not a JSON object has no named type.

`Model.structs`  name -> {"schema", "open" (keeps unknown members as `extra`), "fields": {property: TypeRef}, "root"}
`Model.enums`    name -> [(member stem, value)]   (the Go constant `<Enum><Stem>`)
`Model.ops`      operation -> (request type, response type or None)
A TypeRef is the Go type text of the field (e.g. `*int64`, `[]FooItem`, `map[string]any`, `FooStatus`), which
`Model.parse` splits into ("scalar", str|int|float|bool|any) / ("struct"|"enum", name) / ("list"|"map", TypeRef).
"""

from __future__ import annotations

import functools

from spec import fn_short, pascal

_SCALARS = {"string": "str", "int64": "int", "float64": "float", "bool": "bool", "any": "any", "json.RawMessage": "any"}


class Model:
    def __init__(self, spec):
        from targets import schema_names as go  # noqa: PLC0415  (the namer every target shares)

        T = go.Types()
        self.ops: dict[str, tuple[str, str | None]] = {}
        self.entries: dict[str, tuple[str, str | None]] = {}
        for op in spec.ops:
            if op in spec.schemas:
                sch = spec.schemas[op]
                self.ops[op] = (T.root_struct(pascal(op) + "Request", sch["request_schema"], "request"),
                                T.root_struct(pascal(op) + "Response", sch["response_schema"], "response"))
        for fn, entry in sorted(spec.host["entry_points"].items()):
            base = pascal(fn_short(fn))
            self.entries[fn] = (T.root_struct(base + "Request", entry["request_schema"], "request"),
                                T.root_struct(base + "Response", entry["response_schema"], "response"))
        go.host_persistence(T, spec.host)  # also the value types of surface/value_types.json
        self.ops = {op: (rq, None if rs == "json.RawMessage" else rs) for op, (rq, rs) in self.ops.items()}
        self.entries = {fn: (rq, None if rs == "json.RawMessage" else rs) for fn, (rq, rs) in self.entries.items()}
        self.root_docs = {n: f"The {side} of Rust operation {op}." for op, pair in self.ops.items()
                          for side, n in zip(("request", "response"), pair) if n}
        self.root_docs.update({n: f"The {side} of host entry point {fn}." for fn, pair in self.entries.items()
                               for side, n in zip(("request", "response"), pair) if n})
        roots = {n for pair in [*self.ops.values(), *self.entries.values()] for n in pair if n} | {"HostPersistenceRequest"}
        self.structs = {name: {"schema": schema, "open": schema.get("additionalProperties", True) is not False,
                               "fields": {p: gt for p, (_, gt) in T.fields[name].items()}, "root": name in roots}
                        for name, schema in T.struct_defs.items()}
        self.enums = {name: [(cn[len(name):], v) for v, cn in consts.items()] for name, consts in T.enum_consts.items()}
        self.unions = set(T.unions)

    @functools.lru_cache(maxsize=None)
    def parse(self, gt: str) -> tuple:
        gt = gt.lstrip("*")
        if gt.startswith("[]"):
            return ("list", gt[2:])
        if gt.startswith("map[string]"):
            return ("map", gt[len("map[string]"):])
        if gt in _SCALARS:
            return ("scalar", _SCALARS[gt])
        if gt in self.structs:
            return ("struct", gt)
        if gt in self.enums:
            return ("enum", gt)
        return ("scalar", "any")  # a oneOf union (workflow Condition): plain JSON here

    def doc(self, name: str) -> str:
        return (self.root_docs.get(name) or self.structs[name]["schema"].get("description")
                or f"The {name} object of the Rust schemas.")


@functools.lru_cache(maxsize=None)
def _cached(spec_id: int, spec) -> Model:
    return Model(spec)


def model(spec) -> Model:
    """The model of one Spec (built once per generator run)."""
    return _cached(id(spec), spec)

"""Go emitter: the whole Go SDK, generated from the one SDK description (sdks/generator/describe/api.json).

Follows the Rust emitter (emit/rust.py, the specification by example): a typed public API over the ISH C ABI. Everything,
the native-library loader and the raw FFI binding included (emit/go_native.py), is derived from the description; the runtime
text in emit/go/core.go.txt and emit/go/wire.go.txt is the Go form of the description's runtime section (codec, completion session,
cancellation bridge). Python stdlib only.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

from go_classes import ClassesMixin
from go_agent import AgentMixin
from go_errors import errors_go, host_errors_go
from go_native import native_files
from go_tests import TestsMixin

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library  # noqa: E402
from go_util import BANNER, MODULE, SCALARS, camel_words, doc, pascal_words, redacting_format, snake_words, with_fmt
from client_name import client_type, resolve, resolve_text

HERE = Path(__file__).resolve().parent
RESERVED_NAMES = {"ClientOptions", "Error", "Cancellation", "ModelChunks", "AgentStream", "AgentHandlers", "HostTool", "HostWorkflow", "HostSubagent",
                  "AsyncDelegationFleet"}
INTERNAL = {"route", "work", "session", "envelope", "handleCell", "handleState", "tokenState", "awaitable", "ptr", "spawn", "widen", "encode", "decode"}


def lower_first_name(name: str) -> str:
    return name[:1].lower() + name[1:]


class Emitter(ClassesMixin, AgentMixin, TestsMixin):
    def __init__(self, d: dict, header_text: str):
        self.d = d
        self.header_text = header_text
        self.T = d["types"]
        self.ops = d["operations"]
        self.recursive = self._recursive()
        self.union_of = {v: n for n, t in self.T.items() if t["kind"] == "union" for v in t["variants"]}
        self._check_names()
        self.skipped: list[str] = []
        self.extra_host = self._extra_host()
        self.home = self._homes()
        self.pkg_now = "types"

    # ---- names ----
    def _check_names(self) -> None:
        names: dict[str, str] = {}

        def claim(name: str, what: str) -> None:
            if name in names:
                raise SystemExit(f"Go name {name} is claimed by {names[name]} and {what}")
            names[name] = what

        for n in self.T:
            claim(n, f"type {n}")
        for n in RESERVED_NAMES:
            if n in self.T:
                raise SystemExit(f"type {n} collides with a runtime name")
        for n, t in self.T.items():
            if t["kind"] == "enum":
                for const in self.enum_consts(t).values():
                    if const in self.T:
                        raise SystemExit(f"enum constant {const} collides with a type")
        for f in self.d["classes"]:
            if f in self.T:
                raise SystemExit(f"facade {f} collides with a type")
        for c in self.d["errors"]["classes"]:
            if f"{c}Error" in self.T or f"{c}Details" in self.T:
                raise SystemExit(f"error class {c} collides with a type")

    def go_field(self, name: str) -> str:
        return pascal_words(name)

    # ---- types ----
    def _recursive(self) -> set[tuple[str, str]]:
        direct: dict[str, set[str]] = {}
        for n, t in self.T.items():
            if t["kind"] == "struct":
                direct[n] = {f["type"]["name"] for f in t["fields"] if f["type"]["k"] == "type"}
            elif t["kind"] == "union":
                direct[n] = set(t["variants"])

        def walk(n: str, seen: set[str]) -> set[str]:
            for m in direct.get(n, ()):
                if m not in seen:
                    seen.add(m)
                    walk(m, seen)
            return seen

        reach = {n: walk(n, set()) for n in direct}
        out = set()
        for n, t in self.T.items():
            if t["kind"] == "struct":
                for f in t["fields"]:
                    if f["type"]["k"] == "type" and (n in reach.get(f["type"]["name"], ()) or f["type"]["name"] == n):
                        out.add((n, f["key"]))
        return out

    def _extra_host(self) -> dict[str, dict[str, str]]:
        """Host options (cancellation, optional functions) of a method whose request type does not declare them (no `x-ish-host` yet): the With form's
        request literal carries them as members that are never sent."""
        out: dict[str, dict[str, str]] = {}
        for c in self.d["classes"].values():
            for m in c.get("methods", []) + c.get("internal_methods", []):
                req = m.get("request")
                if not req or req not in self.T:
                    continue
                have = {f["name"] for f in self.T[req]["fields"]}
                for p in m["options"]["host"]:
                    if p["name"] in have:
                        continue
                    ty = "*core.Cancellation" if p["kind"] == "cancellation" else self.function_ty(p["signature"], "")
                    out.setdefault(req, {})[p["name"]] = ty
        return out

    def _homes(self) -> dict[str, str]:
        """The package of every type: `types` for the public types and everything they reach, `inner` for the rest (only the internal layer names them)."""
        def refs(t: dict, out: set) -> None:
            def walk(r: dict) -> None:
                if r["k"] == "type":
                    out.add(r["name"])
                elif r["k"] in ("list", "map"):
                    walk(r["of"])
            for f in t.get("fields", []):
                walk(f["type"])
            out.update(t.get("variants", []))

        home, todo = {}, [n for n, t in self.T.items() if t.get("public", True)]
        while todo:
            n = todo.pop()
            if n in home:
                continue
            home[n] = "types"
            found: set = set()
            refs(self.T[n], found)
            todo.extend(x for x in found if x in self.T)
        for n in self.T:
            home.setdefault(n, "inner")
        return home

    def ref_in(self, package: str, name: str) -> str:
        """A type's name as the dispatch file (package main) spells it."""
        return ("types." if self.home[name] == "types" else "inner.") + name

    def ref(self, name: str) -> str:
        """A type's name as the package being written spells it."""
        if self.home.get(name) == "types" and self.pkg_now == "inner":
            return "types." + name
        return name

    def rty(self, t: dict) -> str:
        k = t["k"]
        if k == "bytes":
            return "[]byte"
        if k == "json_object":
            return "map[string]any"
        if k in SCALARS:
            return SCALARS[k]
        if k == "list":
            return "[]" + self.rty(t["of"])
        if k == "map":
            return "map[string]" + self.rty(t["of"])
        if k == "class":
            return "*" + t["name"]
        return self.ref(t["name"])

    def kind_of(self, t: dict) -> str:
        """`string|integer|number|boolean|json|json_object|bytes|list|map|enum|struct|union|class` of a TypeRef."""
        if t["k"] == "type":
            return self.T[t["name"]]["kind"]
        return t["k"]

    def nilable(self, t: dict) -> bool:
        return self.kind_of(t) in ("list", "map", "json", "json_object", "bytes", "union")

    def plain_member(self, f: dict) -> bool:
        """Whether a member is a plain value (zero is not set) rather than a pointer: the description's `plain` flag (rules 13, 21), an enum
        (Go writes its strings as untyped constants), or a member every answer carries (required and not nullable)."""
        t = f["type"]
        if f.get("render"):
            # The description decides (member optionality): `optional` is the only pointer.
            return f["render"] != "optional"
        if self.nilable(t) or self.kind_of(t) == "enum":
            return True
        if "plain" in f:
            if f["plain"] or (f.get("required") and not f.get("nullable")):
                return True
            # An optional member that cannot be null and declares no default has its type's zero value as the default (rule 21).
            return (not f.get("required") and not f.get("nullable") and "default" not in f
                    and self.kind_of(t) in ("string", "integer", "number", "boolean"))
        default = f.get("default")
        zero_default = default is None or default in (0, False, "")
        return (self.kind_of(t) in ("string", "integer", "number", "boolean") and zero_default) or bool(f.get("required") and not f.get("nullable"))

    def handle_ty(self, f: dict) -> str:
        """The type of a member that holds an object: an interface of the types package (the classes live in ish, which imports types)."""
        h = f["handle"]
        return ("[]" if h.get("list") else "") + "core." + h["class"]

    def host_ty(self, f: dict, prefix: str = "") -> str:
        host = f["host"]
        kind = host["kind"]
        if kind == "cancellation":
            return "*core.Cancellation"
        if kind == "tools":
            return "[]Tool"
        if kind == "subagents":
            return "[]Subagent"
        if kind == "functions_by_name":
            return "map[string]" + self.function_ty(host["signature"], prefix)
        return self.function_ty(host["signature"], prefix)

    def function_ty(self, signature: str, prefix: str = "") -> str:
        """The Go type of a public function: its parameters (the cancellation among them when the signature lists it) and a result and an error."""
        fn = self.d["runtime"]["functions"]["kinds"][signature]
        params = ", ".join(self.fn_param_ty(p, prefix) for p in fn["params"])
        ret = self.fn_param_ty(fn["returns"], prefix) if fn.get("returns") else ""
        return f"func({params}) ({ret}, error)" if ret else f"func({params}) error"

    def fn_param_ty(self, p, prefix: str = "") -> str:
        t = p["type"] if "type" in p else p
        if t.get("k") == "cancellation":
            return "*core.Cancellation"
        if t.get("k") == "chunk_sink":
            return "*ModelChunks" if self.pkg_now == "types" else "*types.ModelChunks"
        ty = self.rty(t)
        if t.get("k") == "list" and t["of"].get("k") == "type":
            return f"[]{prefix}{self.rty(t['of'])}"
        return prefix + ty if t.get("k") == "type" else ty

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(Go type of a struct member, optional)."""
        if f.get("host"):
            return self.host_ty(f), True
        if f.get("handle"):
            return self.handle_ty(f), True
        base = self.rty(f["type"])
        optional = not f.get("required")
        if self.plain_member(f):
            return base, optional
        return "*" + base, optional

    def tag(self, struct: dict, f: dict) -> str:
        if f.get("host") or f.get("handle"):
            return '`json:"-"`'
        required = f["render"] == "required" if f.get("render") else bool(f.get("required") and not f.get("nullable") and self.plain_member(f))
        return f'`json:"{f["key"]}{"" if required else ",omitzero"}"`'

    def enum_consts(self, t: dict) -> dict[str, str]:
        out: dict[str, str] = {}
        seen: set[str] = set()
        for v in t["values"]:
            words = re.sub(r"[^0-9A-Za-z]+", "_", v["name"]).strip("_")
            c = t["name"] + (pascal_words(words) or "Empty")
            while c in seen or (c in self.T and c != t["name"]):
                c += "Value"
            seen.add(c)
            out[v["value"]] = c
        return out

    def is_public(self, name: str) -> bool:
        return self.home[name] == "types"

    def types_go(self, public: bool = True) -> str:
        """The types package (`public`) or the internal package of the types only the internal layer names."""
        package = "types" if public else "inner"
        self.pkg_now = package
        summary = "Package types holds the request, response and data types of the ISH SDK." if public else "Package inner holds the types only the internal layer of the SDK names."
        extra = f'\t"{MODULE}/ish/types"\n' if not public else ""
        if any(f.get("secret") for n, t in self.T.items() if self.is_public(n) == public for f in t.get("fields", [])):
            extra += '\t"fmt"\n'
        sink = "var _ types.Tool\n" if not public else ""
        reflected = '\t"reflect"\n' if public else ""
        out = [BANNER, f"\n// {summary}\npackage {package}\n\nimport (\n\t\"encoding/json\"\n{reflected}\n\t\"{MODULE}/internal/core\"\n{extra})\n\nvar _ = json.Marshal\nvar _ = core.Ptr[int]\n{sink}\n"]
        for name in sorted(self.T):
            if self.is_public(name) != public:
                continue
            t = self.T[name]
            if t["kind"] == "enum":
                out.append(self.enum_go(t))
            elif t["kind"] == "struct":
                out.append(self.struct_go(t))
            else:
                out.append(self.union_go(t))
        if public:
            out.append("func init() { core.PairType = reflect.TypeFor[NameValue]() }\n\n")
            out.append("// ModelChunks is the sink a host model streams its partial answers to: Send one text, the function's result is the final response.\ntype ModelChunks = core.ModelChunks\n\n")
            out.append(self.tool_values_go())
        self.pkg_now = "types"
        return "".join(out)

    def tool_values_go(self) -> str:
        """Tool and Subagent are values the per-run request names, so they live in types (the top level aliases them)."""
        out = []
        for name in ("Tool", "Subagent"):
            c = self.classes().get(name)
            if c:
                out.append(self.types_value_struct(c))
        return "".join(out)

    def types_value_struct(self, c: dict) -> str:
        text = self.class_struct_go(c)
        return text.replace("*core.Cancellation", "*core.Cancellation").replace("types.", "")

    def handle_classes(self) -> list[str]:
        """The classes some member of a struct holds: types names each by an interface, since the classes themselves are in ish."""
        found = set()
        for t in self.T.values():
            for f in t.get("fields", []):
                if f.get("handle"):
                    found.add(f["handle"]["class"])
        return sorted(found)

    def handle_interfaces_go(self) -> str:
        out = []
        for cls in self.handle_classes():
            out.append(f"// {cls} is the handle interface of ish.{cls}, accepted by members of that type.\n"
                       f"type {cls} interface {{\n\t// {cls}Handle is the handle id of the object.\n\t{cls}Handle() (string, error)\n}}\n\n")
        return "".join(out)

    def enum_go(self, t: dict) -> str:
        n = t["name"]
        consts = self.enum_consts(t)
        rows = "".join(f"\t{c} {n} = {json.dumps(v)}\n" for v, c in consts.items())
        body = f"const (\n{rows})\n\n" if rows else ""
        return doc(t["doc"] or f"{n} is an open string-backed value: any string is carried to Rust, which validates it.") + f"type {n} string\n\n{body}"

    def union_fields(self, t: dict) -> list[tuple[dict, str]]:
        """Members of a struct that hold a union directly, in a list or in a map: (member, shape)."""
        out = []
        for f in t["fields"]:
            ft = f["type"]
            shape = "direct"
            while ft["k"] in ("list", "map"):
                shape = ft["k"] if shape == "direct" else shape + "_" + ft["k"]
                ft = ft["of"]
            if ft["k"] == "type" and self.T[ft["name"]]["kind"] == "union":
                out.append((f, shape))
        return out

    def member_name(self, struct: str, f: dict) -> str:
        """The Go field of a request member: a member that holds an object is named as the option that takes it (`persistence`), as the description's
        `options.members` name it; every other member by its own name."""
        if not hasattr(self, "_option_names"):
            self._option_names = {(m["request"], o["key"]): o["name"]
                                  for c in self.d["classes"].values() for m in c.get("methods", []) + c.get("internal_methods", []) if m.get("request")
                                  for o in m["options"]["members"] if o.get("handle")}
        return self.go_field(self._option_names.get((struct, f["key"]), f["name"]) if f.get("handle") else f["name"])

    def struct_go(self, t: dict) -> str:
        n = t["name"]
        lines = [doc(t["doc"]), f"type {n} struct {{\n"]
        for f in t["fields"]:
            if f.get("render") == "filled":  # the SDK fills it from the class that holds the handle: the type does not carry it
                continue
            ty, _ = self.field_ty(t, f)
            lines.append(doc(f["doc"], "\t") + f"\t{self.member_name(n, f)} {ty} {self.tag(t, f)}\n")
        for hname, hty in self.extra_host.get(n, {}).items():
            lines.append(f"\t// {pascal_words(hname)} is a host option of the call: it is never sent.\n\t{pascal_words(hname)} {hty} `json:\"-\"`\n")
        omittable = [f["key"] for f in t["fields"] if f.get("key") and f.get("render") != "filled" and "omitzero" in self.tag(t, f)]
        if omittable:
            lines.append("\t// nulls records the members Rust sent as an explicit null: they are written back as null while unset.\n\tnulls map[string]bool `json:\"-\"`\n")
        if t["open"] and not t.get("union_member"):
            if t.get("extra") == "send":
                lines.append("\t// Extra holds the members this SDK version does not know: the caller may send them beside the known ones.\n\tExtra map[string]any `json:\"-\"`\n")
            else:
                lines.append("\t// extra keeps the members this SDK version does not know, so the value round-trips; it is not a member of the type.\n\textra map[string]any `json:\"-\"`\n")
        lines.append("}\n\n")
        lines.append(redacting_format(n, [self.member_name(n, f) for f in t["fields"] if f.get("secret") and f.get("render") != "filled"]))
        unions = self.union_fields(t)
        # a bytes member is read from the base64 text of its bytes only (runtime.json json_codec): the type's decoder checks the text it was given
        # (a request type is only written)
        binary = [f for f in t["fields"] if t.get("direction") != "request" and f.get("key") and f["type"].get("k") == "bytes"]
        if binary and unions:
            raise SystemExit(f"{n} holds a bytes member and a union: its decoder does not check the base64 text")

        def canonical(f: dict) -> str:
            return f"core.CanonicalBytes(raw, {json.dumps(f['key'])}, {'' if self.field_ty(t, f)[0].startswith('*') else '&'}v.{self.member_name(n, f)})"
        if omittable:
            lines.append(f"var {self.lower_first(n)}Omittable = []string{{{', '.join(json.dumps(k) for k in omittable)}}}\n\n")
        keys = ", ".join(json.dumps(f["key"]) for f in t["fields"] if f.get("key"))
        if t["open"] and not t.get("union_member"):
            if unions:
                raise SystemExit(f"{n} is open and holds a union")
            extra_field = "Extra" if t.get("extra") == "send" else "extra"
            marshal = "MarshalOpen" if t.get("extra") == "send" else "MarshalKept"
            lines.append(f"var {self.lower_first(n)}Known = []string{{{keys}}}\n\n")
            lines.append(f"func (v {n}) MarshalJSON() ([]byte, error) {{\n\ttype plain {n}\n\treturn core.{marshal}(plain(v), v.{extra_field})\n}}\n\n"
                         f"func (v *{n}) UnmarshalJSON(raw []byte) error {{\n\ttype plain {n}\n\tvar decoded plain\n\textra, err := core.UnmarshalOpen(raw, &decoded, {self.lower_first(n)}Known)\n"
                         f"\t*v = {n}(decoded)\n\tv.{extra_field} = extra\n" + (f"\tv.nulls = core.NullMembers(raw, {self.lower_first(n)}Omittable)\n" if omittable else "")
                         + ("\tif err != nil {\n\t\treturn err\n\t}\n" if binary else "")
                         + "".join(f"\tif err := {canonical(f)}; err != nil {{\n\t\treturn err\n\t}}\n" for f in binary) + "\treturn err\n}\n\n")
        elif unions:
            lines.append(self.union_member_decode(t, unions, omittable))
        elif (omittable or binary) and not t["open"]:
            lines.append(f"func (v *{n}) UnmarshalJSON(raw []byte) error {{\n\ttype plain {n}\n\tif err := core.DecodeInto(raw, (*plain)(v)); err != nil {{\n\t\treturn err\n\t}}\n"
                         + "".join(f"\tif err := {canonical(f)}; err != nil {{\n\t\treturn err\n\t}}\n" for f in binary)
                         + (f"\tv.nulls = core.NullMembers(raw, {self.lower_first(n)}Omittable)\n" if omittable else "") + "\treturn nil\n}\n\n")
        if t.get("string_shorthand"):
            member = self.go_field(t["string_shorthand"])
            ty = next(self.field_ty(t, f)[0] for f in t["fields"] if f["name"] == t["string_shorthand"])
            value = "core.Ptr(value)" if ty.startswith("*") else "value"
            lines.append(f"// {n}FromName is the {n} that the string stands for (the string form of the member {member}).\nfunc {n}FromName(value string) {n} {{\n\treturn {n}{{{member}: {value}}}\n}}\n\n")
        if t.get("union_member"):
            lines.append(f"func ({n}) is{self.union_of[n]}() {{}}\n\n")
        return "".join(lines)

    @staticmethod
    def lower_first(name: str) -> str:
        return name[:1].lower() + name[1:]

    def union_member_decode(self, t: dict, unions: list, omittable: list | None = None) -> str:
        n = t["name"]
        nulls = f"\tv.nulls = core.NullMembers(raw, {self.lower_first(n)}Omittable)\n" if omittable else ""
        aux_fields, converts = [], []
        for f, shape in unions:
            fname = self.go_field(f["name"])
            union = f["type"]
            while union["k"] in ("list", "map"):
                union = union["of"]
            decoder = f"decode{union['name']}"
            if shape == "direct":
                aux_fields.append(f'\t\t{fname} json.RawMessage `json:"{f["key"]}"`\n')
                if self.plain_member(f):
                    converts.append(f"\tif v.{fname}, err = core.DecodeOptional(aux.{fname}, {decoder}); err != nil {{\n\t\treturn err\n\t}}\n")
                else:
                    converts.append(f"\tif core.Set(aux.{fname}) {{\n\t\tvalue, err := core.DecodeOptional(aux.{fname}, {decoder})\n\t\tif err != nil {{\n\t\t\treturn err\n\t\t}}\n\t\tv.{fname} = &value\n\t}}\n")
            elif shape == "list":
                aux_fields.append(f'\t\t{fname} []json.RawMessage `json:"{f["key"]}"`\n')
                if self.plain_member(f):
                    converts.append(f"\tif v.{fname}, err = core.DecodeEach(aux.{fname}, {decoder}); err != nil {{\n\t\treturn err\n\t}}\n")
                else:
                    converts.append(f"\tif core.Set(aux.{fname}) {{\n\t\tvalue, err := core.DecodeEach(aux.{fname}, {decoder})\n\t\tif err != nil {{\n\t\t\treturn err\n\t}}\n\t\tv.{fname} = &value\n\t}}\n")
            else:
                raise SystemExit(f"{n}.{f['key']}: unsupported union shape {shape}")
        return (f"func (v *{n}) UnmarshalJSON(raw []byte) error {{\n\ttype plain {n}\n\taux := struct {{\n\t\t*plain\n{''.join(aux_fields)}\t}}{{plain: (*plain)(v)}}\n\tvar err error\n"
                f"\tif err = core.DecodeInto(raw, &aux); err != nil {{\n\t\treturn err\n\t}}\n{''.join(converts)}{nulls}\treturn nil\n}}\n\n")

    def union_go(self, t: dict) -> str:
        n = t["name"]
        rows = "".join(f"\t{json.dumps(v)}: func(raw []byte) ({n}, error) {{ return core.DecodeAs[{v}](raw) }},\n" for v in t["variants"])
        return (doc(t["doc"]) + f"type {n} interface {{\n\tis{n}()\n}}\n\n"
                f"// {lower_first_name(n)}Variants decode the variants Rust names, by variant name.\n"
                f"var {lower_first_name(n)}Variants = map[string]func([]byte) ({n}, error){{\n{rows}}}\n\n"
                f"// decode{n} reads one {n} by the variant name Rust gives it.\nfunc decode{n}(raw []byte) ({n}, error) {{\n\treturn core.DecodeRustVariant({json.dumps(n)}, raw, {lower_first_name(n)}Variants)\n}}\n\n")

    # ---- the top level: aliases of the types exported beside the classes ----
    def top_go(self) -> str:
        """`ish/top.go`: the names of the top level that are data types (rule 15) as aliases of the types package, the library's primitives
        (Cancellation, Future) and the tool kinds."""
        top = self.d["namespaces"]["top"]
        classes = self.classes()
        out = [BANNER, f"""
package ish

import (
	"{MODULE}/internal/core"
	"{MODULE}/ish/types"
)

// Cancellation is the cancellation primitive passed to cancellable calls and to host functions: Cancel it to stop the call, read IsCancelled in a function.
type Cancellation = core.Cancellation

// NewCancellation returns a new, uncancelled Cancellation.
func NewCancellation() *Cancellation {{
	return core.NewCancellation()
}}

// ModelChunks is the sink a host model streams its partial answers to: Send one text, the function's result is the final response.
type ModelChunks = types.ModelChunks

// Future is the result of an asynchronous form (every `...Async` method returns one): it completes once, with a value or an error; Wait blocks until it has and returns both.
type Future[T any] = core.Future[T]

"""]
        for name in ["Tool", "Subagent"] + [n for n in top if n not in ("Tool", "Subagent")]:
            if name in ("Cancellation", "AsyncTool", "AsyncSubagent") or name in classes and name not in ("Tool", "Subagent"):
                continue
            t = self.T.get(name)
            if t is None and name not in ("Tool", "Subagent"):
                continue
            if t is None:
                out.append(f"// {name} is `types.{name}`: the value that carries a function, a blocking one or (IsAsync) an asynchronous one.\ntype {name} = types.{name}\n\n")
                continue
            out.append(f"// {name} is `types.{name}`, exported at the top level.\ntype {name} = types.{name}\n\n")
            if t["kind"] == "enum":
                rows = "".join(f"\t{c} = types.{c}\n" for c in self.enum_consts(t).values())
                out.append(f"const (\n{rows})\n\n")
        return "".join(out)

    def go_mod(self) -> str:
        """The module and its per-platform library modules: required at v0.0.0 and replaced by the directories beside it, so a tree that
        stages a library (or has only the placeholder) builds without a published version; the release replaces both (the release workflow)."""
        modules = sorted(native_library.go_modules(), key=lambda m: m["dir"])
        requires = "".join(f"\t{m['module']} v0.0.0\n" for m in modules)
        replaces = "".join(f"\t{m['module']} => ./{m['dir']}\n" for m in modules)
        return f"module {MODULE}\n\ngo 1.26\n\nrequire (\n{requires})\n\nreplace (\n{replaces})\n"


_NAMED_RESULT = re.compile(r"^(func .*\)) (?:\(result (.+), err error\)|\(err error\)) \{$")


def unnamed_results(source: str) -> str:
    """Rewrite functions that return named results as `(T, error)` / `error`: the body's bare returns become explicit."""
    out: list[str] = []
    body: list[str] | None = None
    head, result = "", ""
    for line in source.split("\n"):
        m = _NAMED_RESULT.match(line)
        if m:
            result = m.group(2) or ""
            head = f"{m.group(1)} ({result}, error) {{" if result else f"{m.group(1)} error {{"
            body = []
            continue
        if body is None:
            out.append(line)
        elif line == "}":
            bare = any(re.fullmatch(r"\t+return", b) for b in body)
            body = [b + (" result, err" if result else " err") if re.fullmatch(r"\t+return", b) else b for b in body]
            decls = (["\tvar result " + result] if result and bare else []) + (["\tvar err error"] if any(re.search(r"\berr\b", b) for b in body) else [])
            out += [head] + decls + body + [line]
            body = None
        else:
            body.append(line)
    return "\n".join(out)


def _render_files(description: dict, header_text: str) -> dict[str, str]:
    e = Emitter(description, header_text)
    mask = str(description["runtime"]["session"]["blocking_call_mask"])
    depth = str(description["runtime"]["json_codec"]["max_depth"])
    files = {
        "go.mod": e.go_mod(),
        "internal/wire/wire.go": BANNER + "\n" + (HERE / "go" / "wire.go.txt").read_text(encoding="utf-8").replace("%%MAX_DEPTH%%", depth),
        "internal/core/core.go": BANNER + "\n" + (HERE / "go" / "core.go.txt").read_text(encoding="utf-8").replace("%%BLOCKING_MASK%%", mask).replace("%%REDACTED%%", description["runtime"]["debug_text"]["placeholder"]),
        "internal/core/host_errors.go": host_errors_go(description),
        "ish/errors/errors.go": errors_go(description),
        "internal/core/ops.go": ops_go(description),
        "internal/core/handles.go": f"{BANNER}\npackage core\n\n" + e.handle_interfaces_go(),
        "ish/internal/ops/ops.go": typed_ops_go(description),
        "ish/types/types.go": e.types_go(),
        "internal/inner/inner.go": e.types_go(public=False),
        "ish/top.go": e.top_go(),
        "ish/classes.go": with_fmt(e.classes_go()),
        "ish/agent.go": with_fmt(e.agent_file_go()),
        "ish/generated_surface_test.go": e.surface_test_go(),
        "README.md": (HERE / "go" / "README.md.txt").read_text(encoding="utf-8")
        .replace("@LIBRARY_LOOKUP@", native_library.markdown("go").rstrip("\n"))
        .replace("@ABI_MAJOR@", str(description["abi"]["major"])).replace("@ABI_MINOR@", f'{description["abi"]["major"]}.{description["abi"]["minor"]}'),
    }
    files.update(native_files(description, header_text))
    return files


def ops_go(description: dict) -> str:
    """The name of every Rust operation as a constant: the templates and the generated code name an operation through these, never a string."""
    rows = "".join(f"\t// Op{pascal_words(name)} is the operation `{name}`.\n\tOp{pascal_words(name)} = {json.dumps(name)}\n" for name in sorted(description["operations"]))
    return f"{BANNER}\npackage core\n\nconst (\n{rows})\n"


def typed_ops_go(description: dict) -> str:
    """The internal typed operation layer: one function per operation of the Rust core, the request any JSON-encodable value, the answer typed.
    It is not public (an internal package of ish); the classes and the conformance runner sit on the same calls."""
    emitter = Emitter(description, "")
    funcs = []
    for m in description["operation_methods"]:
        if description["operations"][m["op"]].get("entry_only"):
            continue
        response = emitter.ref_in("types", m["response"]) if m["response"] else "any"
        name = pascal_words(m["name"])
        funcs.append(f"// {name} calls `{m['op']}`.\nfunc {name}(request any) ({response}, error) {{\n\treturn core.Call[{response}]({json.dumps(m['op'])}, request)\n}}\n\n")
    body = "".join(funcs)
    inner_import = f'\t"{MODULE}/internal/inner"\n' if "inner." in body else ""
    return (BANNER + f"""
// Package ops is the typed operation layer: not public.
package ops

import (
	"{MODULE}/internal/core"
{inner_import}	"{MODULE}/ish/types"
)

var _ *types.AgentRunResponse

""" + body)


def render_files(description: dict, header_text: str) -> dict[str, str]:
    result = _render_files(description, header_text)
    return result


def _dispatch_go(description: dict) -> str:
    """Conformance support: the typed call of an operation (the internal operation layer every class method sits on), called from an operation name and
    its JSON payload. Every request and response passes through the SDK's types."""
    emitter = Emitter(description, "")
    arms = []
    for m in description["operation_methods"]:
        op = description["operations"][m["op"]]
        if op.get("entry_only"):
            continue
        request = f"{emitter.ref_in('types', m['request'])}" if m["request"] else "any"
        response = f"{emitter.ref_in('types', m['response'])}" if m["response"] else "any"
        arms.append(f"\t\t{json.dumps(m['op'])}: func(payload []byte) (any, error) {{\n"
                    f"\t\t\tvar request {request}\n\t\t\tif err := decodeRequest(payload, &request); err != nil {{\n\t\t\t\treturn nil, err\n\t\t\t}}\n"
                    f"\t\t\treturn core.Call[{response}]({json.dumps(m['op'])}, request)\n\t\t}},\n")
    body = "".join(arms)
    inner_import = f'\t"{MODULE}/internal/inner"\n' if "inner." in body else ""
    return (BANNER + f"""
package main

import (
	"{MODULE}/internal/core"
{inner_import}	"{MODULE}/ish/types"
)

var _ *types.AgentRunResponse

// typedCalls maps an operation to the typed call that serves it: the payload becomes the SDK's request type and the typed response comes back.
var typedCalls = map[string]func([]byte) (any, error){{
""" + body + "}\n")


def dispatch_go(description: dict) -> str:
    return _dispatch_go(description)

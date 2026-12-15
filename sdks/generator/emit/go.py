"""Go emitter: the whole Go SDK, generated from the one SDK description (sdks/generator/describe/api.json).

Follows the Rust emitter (emit/rust.py, the specification by example): a typed public API over the ISH C ABI. Everything,
the native-library loader and the raw FFI binding included (emit/go_native.py), is derived from the description; the runtime
text in emit/go/runtime.go.txt is the Go form of the description's runtime section (codec, completion session,
cancellation bridge). Python stdlib only.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from go_classes import ClassesMixin
from go_native import native_files
from go_util import BANNER, MODULE, SCALARS, camel_words, doc, pascal_words, snake_words
from client_name import client_type, resolve, resolve_text

HERE = Path(__file__).resolve().parent
RESERVED_NAMES = {"ClientOptions", "Error", "Future", "ModelChunks", "AgentStream", "AgentHandlers", "HostTool", "HostWorkflow", "HostSubagent",
                  "AsyncDelegationFleet", "AgentHttpServer"}
INTERNAL = {"route", "work", "session", "envelope", "handleCell", "handleState", "nativeToken", "ptr", "spawn", "widen", "encode", "decode"}


class Emitter(ClassesMixin):
    def __init__(self, d: dict, header_text: str):
        self.d = d
        self.header_text = header_text
        self.T = d["types"]
        self.ops = d["operations"]
        self.recursive = self._recursive()
        self.union_of = {v: n for n, t in self.T.items() if t["kind"] == "union" for v in t["variants"]}
        self._check_names()

    # ---- names ----
    def _check_names(self) -> None:
        names: dict[str, str] = {}

        def claim(name: str, what: str) -> None:
            if name in names:
                raise SystemExit(f"Go name {name} is claimed by {names[name]} and {what}")
            names[name] = what

        for n in self.T:
            claim(n, f"type {n}")
        for n in RESERVED_NAMES | {client_type(self.d)}:
            if n in self.T:
                raise SystemExit(f"type {n} collides with a runtime name")
        for n, t in self.T.items():
            if t["kind"] == "enum":
                for const in self.enum_consts(t).values():
                    if const in self.T:
                        raise SystemExit(f"enum constant {const} collides with a type")
        for f in self.d["facades"]:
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

    def rty(self, t: dict) -> str:
        k = t["k"]
        if k in SCALARS:
            return SCALARS[k]
        if k == "list":
            return "[]" + self.rty(t["of"])
        if k == "map":
            return "map[string]" + self.rty(t["of"])
        return t["name"]

    def kind_of(self, t: dict) -> str:
        """`string|integer|number|boolean|json|list|map|enum|struct|union` of a TypeRef."""
        if t["k"] == "type":
            return self.T[t["name"]]["kind"]
        return t["k"]

    def nilable(self, t: dict) -> bool:
        return self.kind_of(t) in ("list", "map", "json", "union")

    def field_optional(self, struct: dict, f: dict) -> bool:
        return bool(struct.get("all_optional") or not f["required"] or f["nullable"])

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(Go type of a struct member, optional)."""
        base = self.rty(f["type"])
        optional = self.field_optional(struct, f)
        if self.nilable(f["type"]):
            if f["required"] and f["nullable"] and not struct.get("all_optional"):
                return "*" + base, optional  # a required nullable member: nil marshals as Rust's explicit null, and the member is optional as in every SDK
            return base, optional
        if optional or (struct["name"], f["key"]) in self.recursive:
            return "*" + base, optional
        return base, optional

    def opt_ty(self, t: dict) -> str:
        """Type a facade options struct keeps a value in: an enum is kept as its text."""
        if self.kind_of(t) == "enum":
            return "*string"
        base = self.rty(t)
        return base if self.nilable(t) else "*" + base

    def tag(self, struct: dict, f: dict) -> str:
        omit = self.field_optional(struct, f)
        if f["required"] and not struct.get("all_optional") and f["nullable"]:
            omit = False  # a required member is always sent: its null (a nullable value) is part of the request and of Rust's answer
        return f'`json:"{f["key"]}{",omitzero" if omit else ""}"`'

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

    def types_go(self) -> str:
        out = [BANNER, "\npackage ish\n\nimport (\n\t\"encoding/json\"\n)\n\nvar _ = json.Marshal\n\n"]
        for name in sorted(self.T):
            t = self.T[name]
            if t["kind"] == "enum":
                out.append(self.enum_go(t))
            elif t["kind"] == "struct":
                out.append(self.struct_go(t))
            else:
                out.append(self.union_go(t))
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

    def struct_go(self, t: dict) -> str:
        n = t["name"]
        lines = [doc(t["doc"]), f"type {n} struct {{\n"]
        for f in t["fields"]:
            ty, _ = self.field_ty(t, f)
            lines.append(doc(f["doc"], "\t") + f"\t{self.go_field(f['name'])} {ty} {self.tag(t, f)}\n")
        if t["open"] and not t.get("union_member"):
            lines.append("\t// Extra holds the members this SDK version does not know, as given.\n\tExtra map[string]any `json:\"-\"`\n")
        lines.append("}\n\n")
        unions = self.union_fields(t)
        keys = ", ".join(json.dumps(f["key"]) for f in t["fields"])
        if t["open"] and not t.get("union_member"):
            if unions:
                raise SystemExit(f"{n} is open and holds a union")
            lines.append(f"var {self.lower_first(n)}Known = []string{{{keys}}}\n\n")
            lines.append(f"func (v {n}) MarshalJSON() ([]byte, error) {{\n\ttype plain {n}\n\treturn marshalOpen(plain(v), v.Extra)\n}}\n\n"
                         f"func (v *{n}) UnmarshalJSON(raw []byte) error {{\n\ttype plain {n}\n\tvar decoded plain\n\textra, err := unmarshalOpen(raw, &decoded, {self.lower_first(n)}Known)\n"
                         f"\t*v = {n}(decoded)\n\tv.Extra = extra\n\treturn err\n}}\n\n")
        elif unions:
            lines.append(self.union_member_decode(t, unions))
        if t.get("union_member"):
            lines.append(f"func ({n}) is{self.union_of[n]}() {{}}\n\n")
        if t.get("string_shorthand"):
            key = t["string_shorthand"]
            f = next(x for x in t["fields"] if x["key"] == key)
            ty, _ = self.field_ty(t, f)
            arg = "value" if ty.startswith("*") is False else "value"
            expr = "ptr(value)" if ty.startswith("*") else "value"
            base = ty.lstrip("*")
            lines.append(f"// {n}From{self.go_field(f['name'])} is the value naming only its `{key}` (the schema's string shorthand): Rust resolves the rest.\n"
                         f"func {n}From{self.go_field(f['name'])}({arg} {base}) {n} {{\n\treturn {n}{{{self.go_field(f['name'])}: {expr}}}\n}}\n\n")
        return "".join(lines)

    @staticmethod
    def lower_first(name: str) -> str:
        return name[:1].lower() + name[1:]

    def union_member_decode(self, t: dict, unions: list) -> str:
        n = t["name"]
        aux_fields, converts = [], []
        for f, shape in unions:
            fname = self.go_field(f["name"])
            union = f["type"]
            while union["k"] in ("list", "map"):
                union = union["of"]
            decoder = f"decode{union['name']}"
            if shape == "direct":
                aux_fields.append(f'\t\t{fname} json.RawMessage `json:"{f["key"]}"`\n')
                converts.append(f"\tif v.{fname}, err = decodeOptional(aux.{fname}, {decoder}); err != nil {{\n\t\treturn err\n\t}}\n")
            elif shape == "list":
                aux_fields.append(f'\t\t{fname} []json.RawMessage `json:"{f["key"]}"`\n')
                converts.append(f"\tif v.{fname}, err = decodeEach(aux.{fname}, {decoder}); err != nil {{\n\t\treturn err\n\t}}\n")
            else:
                raise SystemExit(f"{n}.{f['key']}: unsupported union shape {shape}")
        return (f"func (v *{n}) UnmarshalJSON(raw []byte) error {{\n\ttype plain {n}\n\taux := struct {{\n\t\t*plain\n{''.join(aux_fields)}\t}}{{plain: (*plain)(v)}}\n\tvar err error\n"
                f"\tif err = decodeInto(raw, &aux); err != nil {{\n\t\treturn err\n\t}}\n{''.join(converts)}\treturn nil\n}}\n\n")

    def union_go(self, t: dict) -> str:
        n = t["name"]
        decoders = []
        for v in t["variants"]:
            vt = self.T[v]
            keys = ", ".join(json.dumps(f["key"]) for f in vt["fields"])
            consts = ", ".join(f"{json.dumps(f['key'])}: {json.dumps(f['const'])}" for f in vt["fields"] if "const" in f)
            decoders.append(f"\t\tdecodeVariant[{v}]([]string{{{keys}}}, map[string]string{{{consts}}}),\n")
        return (doc(t["doc"]) + f"type {n} interface {{\n\tis{n}()\n}}\n\n"
                f"func decode{n}(raw []byte) ({n}, error) {{\n\tvalue, err := decodeUnion(raw, []variantDecoder{{\n{''.join(decoders)}\t}})\n\tif err != nil {{\n\t\treturn nil, err\n\t}}\n\treturn value.({n}), nil\n}}\n\n")

    # ---- errors ----
    def errors_go(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        kinds = {"string": "*string", "integer": "*int64", "number": "*float64", "boolean": "*bool", "object": "map[string]any", "array": "[]any"}
        out = [BANNER, '''
package ish

import (
	"encoding/json"
)

var _ = json.Marshal

// Error is the one error of the SDK: Rust's message verbatim, its stable code, its details (a JSON object, never nil) and,
// when a host callback failed, the host error that caused it. Every class below embeds it.
type Error struct {
	code    string
	message string
	details map[string]any
	cause   error
}

// Error is Rust's message, verbatim.
func (e *Error) Error() string {
	return e.message
}

// Message is Rust's message, verbatim.
func (e *Error) Message() string {
	return e.message
}

// Code is the stable machine code, empty when Rust sent none.
func (e *Error) Code() string {
	return e.code
}

// Details is the details object ({} when Rust sent none).
func (e *Error) Details() map[string]any {
	return orEmpty(e.details)
}

// Cause is the host error that caused this one, when a host callback failed.
func (e *Error) Cause() error {
	return e.cause
}

// Unwrap is the host error that caused this one.
func (e *Error) Unwrap() error {
	return e.cause
}

// Type is the class name of the error's code (<Type>Error), or Error for a code the catalogue does not know.
func (e *Error) Type() string {
	return e.typeName()
}

func (e *Error) base() *Error {
	return e
}

func (e *Error) typeName() string {
	if name, ok := errorTypeNames[e.code]; ok {
		return name
	}
	return "Error"
}

func orEmpty(details map[string]any) map[string]any {
	if details == nil {
		return map[string]any{}
	}
	return details
}

// fromEnvelope is the typed error of an envelope Rust returned: the class of its code, or the base error.
func fromEnvelope(code, message string, details map[string]any) error {
	return classOf(message, code, details, nil)
}

// NewError builds the typed error of a code: what a host raises to report a failure of its own. details may be nil (an empty object) and cause the host error behind it.
func NewError(message, code string, details map[string]any, cause error) error {
	return classOf(message, code, details, cause)
}

func classOf(message, code string, details map[string]any, cause error) error {
	base := &Error{code: code, message: message, details: details, cause: cause}
	wrap, ok := errorClasses[code]
	if !ok {
		return base
	}
	return wrap(base)
}

func invalidArgument(err error) error {
	if err == nil {
		return nil
	}
	return fromEnvelope("invalid_argument", err.Error(), nil)
}

func detailsMap(value any) map[string]any {
	raw, _ := encodeMarked(value)
	var out map[string]any
	_ = decodeInto(raw, &out)
	return out
}

// detailsOf reads the details of an error into a typed struct; a member that is absent or mistyped stays absent.
func detailsOf[D any](e *Error) D {
	var out D
	raw, _ := encodeMarked(e.Details())
	_ = decodeInto(raw, &out)
	return out
}
''']
        classnames = []
        wraps = []
        for c, v in classes.items():
            cls = f"{c}Error"
            wraps.append(f'\t{{{json.dumps(v["codes"][0])}, func(b *Error) error {{ return &{cls}{{b}} }}}},\n')
            out.append(doc(f"{cls} ({', '.join(v['codes'])}): {v['doc']}") + f"type {cls} struct{{ root *Error }}\n\n"
                       + "".join(f"func (e *{cls}) {m} {{\n\treturn {body}\n}}\n" for m, body in (
                           ("Error() string", "e.root.message"), ("Message() string", "e.root.message"), ("Code() string", "e.root.code"),
                           ("Details() map[string]any", "e.root.Details()"), ("Cause() error", "e.root.cause"), ("Unwrap() error", "e.root.cause"),
                           ("Type() string", "e.root.typeName()"), ("base() *Error", "e.root"))) + "\n")
            if v["details"]:
                fields = []
                for member, spec in v["details"].items():
                    ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                    ts = [x for x in ts if x != "null"]
                    ty = kinds[ts[0]] if len(ts) == 1 else "any"
                    fields.append(doc(spec.get("description", ""), "\t") + f'\t{pascal_words(member)} {ty} `json:"{member},omitzero"`\n')
                out.append(f"// {c}Details are the details members of a {cls}.\ntype {c}Details struct {{\n{''.join(fields)}}}\n\n")
                out.append(f"// New{cls} builds a {cls} (code {v['codes'][0]}) with typed details.\n"
                           f"func New{cls}(message string, details *{c}Details) *{cls} {{\n\treturn &{cls}{{root: &Error{{code: {json.dumps(v['codes'][0])}, message: message, details: detailsMap(details)}}}}\n}}\n\n"
                           f"// TypedDetails reads the details of the error; an absent or mistyped member stays absent.\n"
                           f"func (e *{cls}) TypedDetails() {c}Details {{\n\treturn detailsOf[{c}Details](e.root)\n}}\n\n")
            else:
                out.append(f"// New{cls} builds a {cls} (code {v['codes'][0]}).\n"
                           f"func New{cls}(message string) *{cls} {{\n\treturn &{cls}{{root: &Error{{code: {json.dumps(v['codes'][0])}, message: message}}}}\n}}\n\n")
        names = "".join(f"\t{json.dumps(code)}: {json.dumps(cls + 'Error')},\n" for code, cls in e["codes"].items())
        out.append(f"var errorTypeNames = map[string]string{{\n{names}}}\n\n")
        wrap_rows = "".join(f"\t{json.dumps(code)}: classWrap{cls},\n" for code, cls in e["codes"].items())
        helpers = "".join(f"func classWrap{c}(b *Error) error {{ return &{c}Error{{root: b}} }}\n" for c in classes)
        out.append(f"var errorClasses = map[string]func(*Error) error{{\n{wrap_rows}}}\n\n{helpers}")
        return "".join(out)

    # ---- handlers ----
    def hty(self, t) -> str:
        if t is None:
            return ""
        if t["k"] == "chunk_sink":
            return "*ModelChunks"
        return self.rty(t)

    def handlers_go(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, '\npackage ish\n\nimport (\n\t"context"\n\t"slices"\n\t"sort"\n)\n\nvar _ = sort.Strings\n\n']
        for kind, h in kinds.items():
            n = pascal_words(kind) + "Handler"
            params = [(camel_words(p["name"]), self.hty(p["type"])) for p in h["params"]]
            plist = "".join(f", {p} {t}" for p, t in params)
            ret = self.hty(h["returns"])
            blocking = f"func(ctx context.Context{plist}) ({ret}, error)" if ret else f"func(ctx context.Context{plist}) error"
            asynchronous = f"func(ctx context.Context{plist}) *Future[{ret or 'struct{}'}]"
            args = "".join(f", {p}" for p, _ in params)
            out.append(doc(h["doc"]))
            out.append(f"type {n} struct {{\n\tblocking {blocking}\n\tasync    {asynchronous}\n}}\n\n")
            out.append(f"// Blocking{n} is a handler that runs to completion on the worker serving the request.\nfunc Blocking{n}(run {blocking}) {n} {{\n\treturn {n}{{blocking: run}}\n}}\n\n"
                       f"// Asynchronous{n} is a handler whose result is a future (usable with the async forms of the calls).\nfunc Asynchronous{n}(run {asynchronous}) {n} {{\n\treturn {n}{{async: run}}\n}}\n\n")
            label = "name" if kind == "tool" else json.dumps(kind)
            if ret:
                run = f"\tif h.blocking != nil {{\n\t\tvalue, err := h.blocking(ctx{args})\n\t\treturn work{{value: value, err: err}}\n\t}}\n"
            else:
                run = f"\tif h.blocking != nil {{\n\t\treturn work{{err: h.blocking(ctx{args})}}\n\t}}\n"
            out.append(f"func (h {n}) work(ctx context.Context{plist}) work {{\n\tif h.async != nil {{\n\t\treturn work{{pending: widen(h.async(ctx{args}))}}\n\t}}\n{run}"
                       f"\treturn work{{err: require(\"handler\", \"not_registered\", {label})}}\n}}\n\n")
            out.append(self.route_go(kind, n, h))
        out.append('''// toolTable is a route serving every callback name from a table of handlers (a name not in the table is not registered).
func toolTable(table map[string]ToolHandler) route {
	return func(ctx context.Context, name string, raw []byte, _ uint64) work {
		return decodeThen(raw, func(arguments any) work { return table[name].work(ctx, name, arguments) })
	}
}

// selectedRoute is a route for one reserved callback name whose requests pick the handler by the member `field` of their arguments.
func selectedRoute(table map[string]ToolHandler, field, subject string) route {
	return func(ctx context.Context, _ string, raw []byte, _ uint64) work {
		return decodeThen(raw, func(arguments any) work {
			key := memberString(arguments, field)
			handler, ok := table[key]
			if !ok {
				return work{err: require(subject, "not_registered", key)}
			}
			return handler.work(ctx, key, arguments)
		})
	}
}

func memberString(arguments any, field string) string {
	object, _ := arguments.(map[string]any)
	text, _ := object[field].(string)
	return text
}

// handlerNames are the names of a table of handlers, sorted, without the unlisted ones (served but not named in the request).
func handlerNames[T ~string](table map[string]ToolHandler, unlisted ...string) []T {
	names := make([]T, 0, len(table))
	for name := range table {
		if !slices.Contains(unlisted, name) {
			names = append(names, T(name))
		}
	}
	sort.Slice(names, func(i, j int) bool { return names[i] < names[j] })
	return names
}

type routable interface{ route() route }

// addRoute registers the route of an optional handler and returns the handler-mask bit it sets.
func addRoute[H routable](routes map[string]route, name string, bit uint32, handler *H) uint32 {
	if handler == nil {
		return 0
	}
	routes[name] = (*handler).route()
	return bit
}

''')
        out.append(self.agent_handlers_go())
        return "".join(out)

    def route_go(self, kind: str, n: str, h: dict) -> str:
        params = h["params"]
        head = f"func (h {n}) route() route {{\n\treturn func(ctx context.Context, name string, raw []byte, id uint64) work {{\n"
        tail = "\t}\n}\n\n"
        if kind == "tool":
            return head + "\t\treturn decodeThen(raw, func(arguments any) work { return h.work(ctx, name, arguments) })\n" + tail
        if not params:
            return head + "\t\treturn h.work(ctx)\n" + tail
        p = params[0]
        pname, pty = camel_words(p["name"]), self.hty(p["type"])
        extra = ", &ModelChunks{id: id}" if len(params) > 1 else ""
        call = f"h.work(ctx, {pname}{extra})"
        if p["type"]["k"] == "type" and self.T[p["type"]["name"]]["kind"] == "union":
            return head + f"\t\treturn decodeWith(raw, decode{p['type']['name']}, func({pname} {pty}) work {{ return {call} }})\n" + tail
        return head + f"\t\treturn decodeThen(raw, func({pname} {pty}) work {{ return {call} }})\n" + tail

    def agent_handlers_go(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        out = [doc(ah["description"])]
        out.append("// HostTool is a host tool: its descriptor and the handler that runs it.\ntype HostTool struct {\n\tDescriptor ToolDescriptor\n\tHandler    ToolHandler\n}\n\n")
        out.append("// HostWorkflow is an agent-callable workflow: its descriptor and the handler that runs it.\ntype HostWorkflow struct {\n\tDescriptor ToolDescriptor\n\tHandler    ToolHandler\n}\n\n")
        out.append("// HostSubagent is a host subagent: its descriptor and the handler that runs it.\ntype HostSubagent struct {\n\tDescriptor HostSubagentDescriptor\n\tHandler    ToolHandler\n}\n\n")
        fields = []
        for f in ah["fields"]:
            kn = pascal_words(f["kind"]) + "Handler"
            ty = f"[]{f['list']}" if f.get("list") else f"map[string]{kn}" if f.get("map") else f"*{kn}"
            fields.append(doc(f["doc"], "\t") + f"\t{pascal_words(f['name'])} {ty}\n")
        out.append("type AgentHandlers struct {\n" + "".join(fields) + "}\n\n")
        return "".join(out)

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "") -> str:
        go = pascal_words(name)
        rq, rs = req or "any", resp or "any"
        return (doc(docs or f"{go} runs `{op}`.") +
                f"func (c %%CLIENT%%) {go}(request {rq}) ({rs}, error) {{\n\treturn callOp[{rs}](c, {json.dumps(op)}, request)\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (c %%CLIENT%%) {go}Async(request {rq}) *Future[{rs}] {{\n\treturn spawn(func() ({rs}, error) {{ return c.{go}(request) }})\n}}\n\n")

    def client_go(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"]) for m in self.d["client_methods"])
        taken = {pascal_words(m["name"]) for m in self.d["client_methods"]}
        for reserved in ("Close", "IsClosed", "AbiVersion", "CloseAsync", "AbiVersionAsync"):
            if reserved in taken:
                raise SystemExit(f"client method {reserved} collides with the client's own")
        abi = self.T["AbiVersion"]
        major, minor = (self.go_field(f["name"]) for f in abi["fields"])
        for f in abi["fields"]:
            if self.field_ty(abi, f)[0] != "int64":
                raise SystemExit("AbiVersion members must be int64")
        return BANNER + f'''
package ish

import (
	"sync/atomic"

	"github.com/ish-harness/ish-harness/sdks/go/native"
)

// ClientOptions are the options of Open%%CLIENT%%.
type ClientOptions struct {{
	// NativeLibrary is the path of the native ISH library to load.
	NativeLibrary *string `json:"native_library,omitzero"`
}}

type clientCore struct {{
	closed atomic.Bool
}}

// %%CLIENT%% is the explicit client every class and call belongs to.
type %%CLIENT%% struct {{
	core *clientCore
}}

// Open%%CLIENT%% opens a client: it loads (once per process) and checks the native library.
func Open%%CLIENT%%(options ClientOptions) (%%CLIENT%%, error) {{
	if message := native.Load(deref(options.NativeLibrary)); message != "" {{
		return %%CLIENT%%{{}}, fromEnvelope("", message, nil)
	}}
	return %%CLIENT%%{{core: &clientCore{{}}}}, nil
}}

// Open%%CLIENT%%Async is the async form of Open%%CLIENT%%.
func Open%%CLIENT%%Async(options ClientOptions) *Future[%%CLIENT%%] {{
	return spawn(func() (%%CLIENT%%, error) {{ return Open%%CLIENT%%(options) }})
}}

func deref[T any](value *T) T {{
	var zero T
	if value == nil {{
		return zero
	}}
	return *value
}}

// Close closes the client; every later call fails with Rust's client_closed error. Idempotent.
func (c %%CLIENT%%) Close() error {{
	c.core.closed.Store(true)
	return nil
}}

// CloseAsync is the async form of Close.
func (c %%CLIENT%%) CloseAsync() *Future[struct{{}}] {{
	return spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, c.Close() }})
}}

// IsClosed reports whether Close was called.
func (c %%CLIENT%%) IsClosed() bool {{
	return c.core.closed.Load()
}}

// AbiVersion is the ABI version of the native core.
func (c %%CLIENT%%) AbiVersion() (AbiVersion, error) {{
	if err := c.requireOpen(); err != nil {{
		return AbiVersion{{}}, err
	}}
	encoded := native.Loaded().AbiVersion()
	return AbiVersion{{{major}: int64(encoded >> 16), {minor}: int64(encoded & 0xffff)}}, nil
}}

// AbiVersionAsync is the async form of AbiVersion.
func (c %%CLIENT%%) AbiVersionAsync() *Future[AbiVersion] {{
	return spawn(c.AbiVersion)
}}

func (c %%CLIENT%%) requireOpen() error {{
	if c.IsClosed() {{
		return require("client", "closed", "")
	}}
	return nil
}}

func (c %%CLIENT%%) callRaw(operation string, request any) ([]byte, error) {{
	if err := c.requireOpen(); err != nil {{
		return nil, err
	}}
	payload, err := encode(request)
	if err != nil {{
		return nil, err
	}}
	return nativeCall(operation, payload)
}}

func callOp[R any](c %%CLIENT%%, operation string, request any) (R, error) {{
	data, err := c.callRaw(operation, request)
	if err != nil {{
		var zero R
		return zero, err
	}}
	return decodeAs[R](data)
}}

{methods.rstrip()}
'''

    def go_mod(self) -> str:
        return f"module {MODULE}\n\ngo 1.26\n"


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
    runtime = (HERE / "go" / "runtime.go.txt").read_text(encoding="utf-8")
    files = {
        "go.mod": e.go_mod(),
        "ish/runtime.go": BANNER + "\n" + runtime,
        "ish/errors.go": e.errors_go(),
        "ish/types.go": e.types_go(),
        "ish/handlers.go": e.handlers_go(),
        "ish/client.go": e.client_go(),
        "ish/facades.go": unnamed_results(e.facades_go()),
        "ish/agent.go": unnamed_results(e.agent_go()),
        "README.md": (HERE / "go" / "README.md.txt").read_text(encoding="utf-8")
        .replace("@ABI_MAJOR@", str(description["abi"]["major"])).replace("@ABI_MINOR@", f'{description["abi"]["major"]}.{description["abi"]["minor"]}'),
    }
    files.update(native_files(description, header_text))
    return files


def render_files(description: dict, header_text: str) -> dict[str, str]:
    result = _render_files(description, header_text)
    return resolve(description, result)


def _dispatch_go(description: dict) -> str:
    """Conformance support: the typed client method of an operation, called from an operation name and its JSON payload."""
    arms = []
    for m in description["client_methods"]:
        request = "ish." + m["request"] if m["request"] else "any"
        arms.append(f"\t\t{json.dumps(m['op'])}: func(c ish.%%CLIENT%%, payload []byte) (any, error) {{\n"
                    f"\t\t\tvar request {request}\n\t\t\tif err := decodeRequest(payload, &request); err != nil {{\n\t\t\t\treturn nil, err\n\t\t\t}}\n"
                    f"\t\t\treturn c.{pascal_words(m['name'])}(request)\n\t\t}},\n")
    return (BANNER + """
package main

import "github.com/ish-harness/ish-harness/sdks/go/ish"

// typedCalls maps an operation to the typed client method that serves it: the payload becomes the SDK's request type and
// the typed response comes back. Every request and response passes through the SDK's types.
var typedCalls = map[string]func(ish.%%CLIENT%%, []byte) (any, error){
""" + "".join(arms) + "}\n")


def dispatch_go(description: dict) -> str:
    result = _dispatch_go(description)
    return resolve_text(description, result)

"""Go emitter: the whole Go SDK, generated from the one SDK description (sdks/generator/describe/api.json).

Follows the Rust emitter (emit/rust.py, the specification by example): a typed public API over the ISH C ABI. Everything,
the native-library loader and the raw FFI binding included (emit/go_native.py), is derived from the description; the runtime
text in emit/go/runtime.go.txt is the Go form of the description's runtime section (codec, completion session,
cancellation bridge). Python stdlib only.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

from go_classes import ClassesMixin
from go_native import native_files

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library  # noqa: E402
from go_util import BANNER, MODULE, SCALARS, camel_words, doc, pascal_words, snake_words
from client_name import client_type, resolve, resolve_text

HERE = Path(__file__).resolve().parent
RESERVED_NAMES = {"ClientOptions", "Error", "Cancellation", "ModelChunks", "AgentStream", "AgentHandlers", "HostTool", "HostWorkflow", "HostSubagent",
                  "AsyncDelegationFleet", "AgentHttpServer"}
INTERNAL = {"route", "work", "session", "envelope", "handleCell", "handleState", "tokenState", "awaitable", "ptr", "spawn", "widen", "encode", "decode"}


def lower_first_name(name: str) -> str:
    return name[:1].lower() + name[1:]


class Emitter(ClassesMixin):
    def __init__(self, d: dict, header_text: str):
        self.d = d
        self.header_text = header_text
        self.T = d["types"]
        self.ops = d["operations"]
        for method in d["client_methods"] + [m for f in d["facades"].values() for k in ("methods", "dynamic_handler_methods") for m in f[k]]:
            method["cancellable"] = bool(self.ops[method["op"]].get("cancellable"))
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
        return True  # no SDK enforces a required member: every member is optional to set and an unset one is absent (Rust refuses it)

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(Go type of a struct member, optional)."""
        base = self.rty(f["type"])
        optional = self.field_optional(struct, f)
        if self.nilable(f["type"]):
            return base, optional
        return "*" + base, optional

    def opt_ty(self, t: dict) -> str:
        """Type a facade options struct keeps a value in: an enum is kept as its text."""
        if self.kind_of(t) == "enum":
            return "*string"
        base = self.rty(t)
        return base if self.nilable(t) else "*" + base

    def tag(self, struct: dict, f: dict) -> str:
        return f'`json:"{f["key"]},omitzero"`'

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
            lines.append(f"// From{self.go_field(f['name'])} returns a {n} naming only its `{key}` (the schema's string shorthand): Rust resolves the rest.\n"
                         f"func ({n}) From{self.go_field(f['name'])}(value {base}) {n} {{\n\treturn {n}{{{self.go_field(f['name'])}: {expr}}}\n}}\n\n")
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
        rows = "".join(f"\t{json.dumps(v)}: func(raw []byte) ({n}, error) {{ return decodeAs[{v}](raw) }},\n" for v in t["variants"])
        return (doc(t["doc"]) + f"type {n} interface {{\n\tis{n}()\n}}\n\n"
                f"// {lower_first_name(n)}Variants decode the variants Rust names, by variant name.\n"
                f"var {lower_first_name(n)}Variants = map[string]func([]byte) ({n}, error){{\n{rows}}}\n\n"
                f"func decode{n}(raw []byte) ({n}, error) {{\n\treturn decodeRustVariant({json.dumps(n)}, raw, {lower_first_name(n)}Variants)\n}}\n\n")

    # ---- errors ----
    def errors_go(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        kinds = {"string": "*string", "integer": "*int64", "number": "*float64", "boolean": "*bool", "object": "map[string]any", "array": "[]any"}
        out = [BANNER, '''
package ish

import (
	"encoding/json"
	"fmt"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
)

var _ = json.Marshal

// Error is the one error of the SDK: Rust's message verbatim, its stable code (nil when Rust sent none), its details (a JSON object, never nil) and,
// when a host callback failed, the host error that caused it. Every class below embeds it.
type Error struct {
	code    *string
	message string
	details map[string]any
	cause   error
}

// Error is Rust's message, verbatim (empty for the zero value of an error class, which carries none).
func (e *Error) Error() string {
	return e.Message()
}

// Message is Rust's message, verbatim.
func (e *Error) Message() string {
	if e == nil {
		return ""
	}
	return e.message
}

// Code is the stable machine code, nil when Rust sent none.
func (e *Error) Code() *string {
	if e == nil {
		return nil
	}
	return e.code
}

// Details is the details object ({} when Rust sent none).
func (e *Error) Details() map[string]any {
	if e == nil {
		return orEmpty(nil)
	}
	return orEmpty(e.details)
}

// Cause is the host error that caused this one, when a host callback failed.
func (e *Error) Cause() error {
	if e == nil {
		return nil
	}
	return e.cause
}

// Unwrap is the host error that caused this one.
func (e *Error) Unwrap() error {
	return e.Cause()
}

// Type is the catalogue type of the error ("Ish" for the base error).
func (e *Error) Type() string {
	return "Ish"
}

func (e *Error) base() *Error {
	return e
}

// stringPointer is a pointer to a copy of the text: the code of an error that has one.
func stringPointer(text string) *string {
	return &text
}

func orEmpty(details map[string]any) map[string]any {
	if details == nil {
		return map[string]any{}
	}
	return details
}

// fromEnvelope is the typed error of an envelope Rust returned: the class of its code, or the base error.
func fromEnvelope(code, message string, details map[string]any) error {
	return classOf(message, &code, details, nil)
}

// NewError builds the typed error of a code: what a host raises to report a failure of its own. details may be nil (an empty object) and cause the host error behind it.
func NewError(message string, code *string, details map[string]any, cause error) error {
	return classOf(message, code, details, cause)
}

func classOf(message string, code *string, details map[string]any, cause error) error {
	base := &Error{code: code, message: message, details: details, cause: cause}
	if code == nil {
		return base
	}
	wrap, ok := errorClasses[*code]
	if !ok {
		return base
	}
	return wrap(base)
}

// hostError is the error of a failure the SDK raises itself (error-codes.json host_codes): the catalogue's message with its details filled in; the host library's own text is only the cause.
func hostError(code string, details map[string]any, cause error) error {
	message := hostMessages[code]
	for name, value := range details {
		message = strings.ReplaceAll(message, "{"+name+"}", fmt.Sprint(value))
	}
	return classOf(message, &code, orEmpty(details), cause)
}

func detailsMap(value any) map[string]any {
	raw, _ := encodeMarked(value)
	var out map[string]any
	_ = decodeInto(raw, &out)
	return out
}

// typedDetails reads the details of an error into its typed record through Rust's `ish_ffi_error_details` (which answers null when a
// required member is absent or mistyped); nil then. It never fails.
func typedDetails[D any](e *Error) *D {
	library := native.Loaded()
	if library == nil || e.Code() == nil {
		return nil
	}
	raw, _ := encodeMarked(e.Details())
	answer, answered := library.ErrorDetails(*e.Code(), string(raw))
	data, err := openEnvelope(answer, answered)
	if err != nil {
		return nil
	}
	var reply struct {
		Details *D `json:"details"`
	}
	_ = decodeInto(data, &reply)
	return reply.Details
}
''']
        classnames = []
        wraps = []
        for c, v in classes.items():
            cls = f"{c}Error"
            wraps.append(f'\t{{{json.dumps(v["codes"][0])}, func(b *Error) error {{ return &{cls}{{b}} }}}},\n')
            out.append(doc(f"{cls} ({', '.join(v['codes'])}): {v['doc']}") + f"type {cls} struct{{ root *Error }}\n\n"
                       + "".join(f"func (e *{cls}) {m} {{\n\treturn {body}\n}}\n" for m, body in (
                           ("Error() string", "e.root.Message()"), ("Message() string", "e.root.Message()"), ("Code() *string", "e.root.Code()"),
                           ("Details() map[string]any", "e.root.Details()"), ("Cause() error", "e.root.Cause()"), ("Unwrap() error", "e.root.Cause()"),
                           ("Type() string", json.dumps(c)), ("base() *Error", "e.root")))
                       + f"func (e *{cls}) As(target any) bool {{\n\tif out, ok := target.(**Error); ok {{\n\t\t*out = e.root\n\t\treturn true\n\t}}\n\treturn false\n}}\n\n")
            if v["details"]:
                fields = []
                for member, spec in v["details"].items():
                    ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                    ts = [x for x in ts if x != "null"]
                    ty = "*" + spec["x-ish-type"] if spec.get("x-ish-type") else (kinds[ts[0]] if len(ts) == 1 else "any")
                    needed = False  # every member is optional: unset is absent, Rust refuses what it needs
                    fields.append(doc(spec.get("description", ""), "\t") + f'\t{pascal_words(member)} {ty} `json:"{member}{"" if needed else ",omitzero"}"`\n')
                out.append(f"// {c}Details are the details members of a {cls}.\ntype {c}Details struct {{\n{''.join(fields)}}}\n\n")
                signature = f"details *{c}Details"
                out.append(f"// New{cls} builds a {cls} (code {v['codes'][0]}) with typed details.\n"
                           f"func New{cls}(message string, {signature}) *{cls} {{\n\treturn &{cls}{{root: &Error{{code: stringPointer({json.dumps(v['codes'][0])}), message: message, details: detailsMap(details)}}}}\n}}\n\n"
                           f"// TypedDetails reads the details of the error through Rust (`ish_ffi_error_details`); nil when Rust answers none. It never fails.\n"
                           f"func (e *{cls}) TypedDetails() *{c}Details {{\n\treturn typedDetails[{c}Details](e.root)\n}}\n\n")
            else:
                out.append(f"// New{cls} builds a {cls} (code {v['codes'][0]}).\n"
                           f"func New{cls}(message string) *{cls} {{\n\treturn &{cls}{{root: &Error{{code: stringPointer({json.dumps(v['codes'][0])}), message: message}}}}\n}}\n\n")
        messages = "".join(f"\t{json.dumps(code)}: {json.dumps(v['message'])},\n" for code, v in e["host"].items())
        out.append(f"var hostMessages = map[string]string{{\n{messages}}}\n\n")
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
        out = [BANNER, '\npackage ish\n\nimport (\n\t"encoding/json"\n\t"slices"\n)\n\n']
        for kind, h in kinds.items():
            n = pascal_words(kind) + "Handler"
            params = [(camel_words(p["name"]), self.hty(p["type"])) for p in h["params"]]
            sig_params = ", ".join([f"{p} {t}" for p, t in params] + ["cancellation *Cancellation"])
            ret = self.hty(h["returns"])
            blocking = f"func({sig_params}) ({ret}, error)" if ret else f"func({sig_params}) error"
            asynchronous = f"func({sig_params}) func() ({ret}, error)" if ret else f"func({sig_params}) func() error"
            args = ", ".join([p for p, _ in params] + ["cancellation"])
            out.append(doc(h["doc"]))
            out.append(f"type {n} struct {{\n\tblocking {blocking}\n\tasync    {asynchronous}\n}}\n\n")
            out.append(f"// Blocking returns a {n} that runs to completion on the worker serving the request.\nfunc ({n}) Blocking(run {blocking}) {n} {{\n\treturn {n}{{blocking: run}}\n}}\n\n"
                       f"// Asynchronous returns a {n} whose run starts the work and returns the function that awaits its result (usable with the async forms of the calls).\nfunc ({n}) Asynchronous(run {asynchronous}) {n} {{\n\treturn {n}{{async: run}}\n}}\n\n")
            label = "&name" if kind == "tool" else f"ptr({json.dumps(kind)})"
            if ret:
                run = f"\tif h.blocking != nil {{\n\t\tvalue, err := h.blocking({args})\n\t\treturn work{{value: value, err: err}}\n\t}}\n"
            else:
                run = f"\tif h.blocking != nil {{\n\t\treturn work{{err: h.blocking({args})}}\n\t}}\n"
            pending = f"func() (any, error) {{ return widen(h.async({args}))() }}" if ret else f"func() (any, error) {{ return nil, h.async({args})() }}"
            out.append(f"func (h {n}) work({sig_params}) work {{\n\tif h.async != nil {{\n\t\treturn work{{pending: {pending}}}\n\t}}\n{run}"
                       f"\treturn work{{err: require(\"handler\", \"not_registered\", {label})}}\n}}\n\n")
            out.append(self.route_go(kind, n, h))
        out.append('''// toolTable is a route serving every callback name from a table of handlers (a name not in the table is not registered).
func toolTable(table map[string]ToolHandler) route {
	return func(name string, raw []byte, _ uint64, cancellation *Cancellation) work {
		return decodeThen(raw, func(arguments any) work { return table[name].work(name, arguments, cancellation) })
	}
}

// selectedRoute is a route for one reserved callback name whose requests pick the handler by the member `field` of their arguments.
func selectedRoute(table map[string]*ToolHandler, field, subject string) route {
	return func(_ string, raw []byte, _ uint64, cancellation *Cancellation) work {
		return decodeThen(raw, func(arguments any) work {
			key := decodeMember(raw, field)
			var handler *ToolHandler
			if key != nil {
				handler = table[*key]
			}
			if handler == nil {
				return work{err: require(subject, "not_registered", key)}
			}
			return handler.work(*key, arguments, cancellation)
		})
	}
}

func decodeMember(raw []byte, field string) *string {
	var members map[string]json.RawMessage
	if err := decodeInto(raw, &members); err != nil {
		return nil
	}
	value, ok := members[field]
	if !ok {
		return nil
	}
	var text *string
	if err := decodeInto(value, &text); err != nil {
		return nil
	}
	return text
}

// handlerNames are the names of a table of handlers except those the request does not list (Rust orders them).
func handlerNames[T ~string](table map[string]ToolHandler, unlisted ...string) []T {
	var names []T
	for name := range table {
		if !slices.Contains(unlisted, name) {
			names = append(names, T(name))
		}
	}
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
        head = f"func (h {n}) route() route {{\n\treturn func(name string, raw []byte, id uint64, cancellation *Cancellation) work {{\n"
        tail = "\t}\n}\n\n"
        if kind == "tool":
            return head + "\t\treturn decodeThen(raw, func(arguments any) work { return h.work(name, arguments, cancellation) })\n" + tail
        if not params:
            return head + "\t\treturn h.work(cancellation)\n" + tail
        p = params[0]
        pname, pty = camel_words(p["name"]), self.hty(p["type"])
        extra = ", &ModelChunks{id: id}" if len(params) > 1 else ""
        call = f"h.work({pname}{extra}, cancellation)"
        if p["type"]["k"] == "type" and self.T[p["type"]["name"]]["kind"] == "union":
            return head + f"\t\treturn decodeWith(raw, decode{p['type']['name']}, func({pname} {pty}) work {{ return {call} }})\n" + tail
        return head + f"\t\treturn decodeThen(raw, func({pname} {pty}) work {{ return {call} }})\n" + tail

    def agent_handlers_go(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        out = [doc(ah["description"])]
        out.append("// HostTool is a host tool: its descriptor and the handler that runs it.\ntype HostTool struct {\n\tDescriptor *ToolDescriptor\n\tHandler    *ToolHandler\n}\n\n")
        out.append("// HostWorkflow is an agent-callable workflow: its descriptor and the handler that runs it.\ntype HostWorkflow struct {\n\tDescriptor *ToolDescriptor\n\tHandler    *ToolHandler\n}\n\n")
        out.append("// HostSubagent is a host subagent: its descriptor and the handler that runs it.\ntype HostSubagent struct {\n\tDescriptor *HostSubagentDescriptor\n\tHandler    *ToolHandler\n}\n\n")
        fields = []
        for f in ah["fields"]:
            kn = pascal_words(f["kind"]) + "Handler"
            ty = f"[]{f['list']}" if f.get("list") else f"map[string]{kn}" if f.get("map") else f"*{kn}"
            fields.append(doc(f["doc"], "\t") + f"\t{pascal_words(f['name'])} {ty}\n")
        out.append("type AgentHandlers struct {\n" + "".join(fields) + "}\n\n")
        empty = "".join(f"\t\t{pascal_words(f['name'])}: {f'[]{f['list']}{{}}' if f.get('list') else f'map[string]{pascal_words(f['kind'])}Handler{{}}'},\n"
                        for f in ah["fields"] if f.get("list") or f.get("map"))
        out.append("// NewAgentHandlers returns handlers whose lists and maps are empty, as the handlers of every other SDK start; a callback is set on a field.\n"
                   "func NewAgentHandlers() AgentHandlers {\n\treturn AgentHandlers{\n" + empty + "\t}\n}\n\n")
        return "".join(out)

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "", cancellable: bool = False) -> str:
        go = pascal_words(name)
        rq, rs = req or "any", resp or "any"
        if cancellable:
            return (f"func (c %%CLIENT%%) {name[:1].lower()}{go[1:]}Impl(request {rq}, cancellation *Cancellation, allowAsync bool) ({rs}, error) {{\n"
                    f"\treturn runOperationAs[{rs}](cancellation, c, {json.dumps(op)}, request, allowAsync)\n}}\n\n"
                    + doc(docs or f"{go} runs `{op}` with the cancellation primitive (nil for none).") +
                    f"func (c %%CLIENT%%) {go}(request {rq}, cancellation *Cancellation) ({rs}, error) {{\n\treturn c.{name[:1].lower()}{go[1:]}Impl(request, cancellation, false)\n}}\n\n"
                    f"// {go}Async is the async form of {go}.\nfunc (c %%CLIENT%%) {go}Async(request {rq}, cancellation *Cancellation) *Future[{rs}] {{\n"
                    f"\treturn spawn(func() ({rs}, error) {{ return c.{name[:1].lower()}{go[1:]}Impl(request, cancellation, true) }})\n}}\n\n")
        return (doc(docs or f"{go} runs `{op}`.") +
                f"func (c %%CLIENT%%) {go}(request {rq}) ({rs}, error) {{\n\treturn callOp[{rs}](c, {json.dumps(op)}, request)\n}}\n\n"
                f"// {go}Async is the async form of {go}.\nfunc (c %%CLIENT%%) {go}Async(request {rq}) *Future[{rs}] {{\n\treturn spawn(func() ({rs}, error) {{ return c.{go}(request) }})\n}}\n\n")

    def client_go(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"], bool(m.get("cancellable"))) for m in self.d["client_methods"])
        taken = {pascal_words(m["name"]) for m in self.d["client_methods"]}
        for reserved in ("Close", "IsClosed", "AbiVersion", "CloseAsync", "AbiVersionAsync"):
            if reserved in taken:
                raise SystemExit(f"client method {reserved} collides with the client's own")
        abi = self.T["AbiVersion"]
        major, minor = (self.go_field(f["name"]) for f in abi["fields"])
        for f in abi["fields"]:
            if self.field_ty(abi, f)[0] != "*int64":
                raise SystemExit("AbiVersion members must be int64")
        return BANNER + f'''
package ish

import (
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
)

// ClientOptions are the options of New%%CLIENT%%.
type ClientOptions struct {{
	// NativeLibrary is the path of the native ISH library to load.
	NativeLibrary *string `json:"native_library,omitzero"`
}}

type clientCore struct {{
	id uint64
}}

// %%CLIENT%% is the explicit client every class and call belongs to.
type %%CLIENT%% struct {{
	core *clientCore
}}

// New%%CLIENT%% opens a client: it loads (once per process) and checks the native library.
func New%%CLIENT%%(options ClientOptions) (%%CLIENT%%, error) {{
	if err := loadNative(deref(options.NativeLibrary)); err != nil {{
		return %%CLIENT%%{{}}, err
	}}
	return %%CLIENT%%{{core: &clientCore{{id: native.Loaded().ClientOpen()}}}}, nil
}}

// New%%CLIENT%%Async is the async form of New%%CLIENT%%.
func New%%CLIENT%%Async(options ClientOptions) *Future[%%CLIENT%%] {{
	return spawn(func() (%%CLIENT%%, error) {{ return New%%CLIENT%%(options) }})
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
	if c.core == nil {{
		return nil
	}}
	_, err := openEnvelope(native.Loaded().ClientClose(c.core.id))
	return err
}}

// CloseAsync is the async form of Close.
func (c %%CLIENT%%) CloseAsync() *Future[struct{{}}] {{
	return spawn(func() (struct{{}}, error) {{ return struct{{}}{{}}, c.Close() }})
}}

// IsClosed reports whether Close was called.
func (c %%CLIENT%%) IsClosed() bool {{
	if c.core == nil {{
		return true
	}}
	return native.Loaded().ClientIsClosed(c.core.id) != 0
}}

// AbiVersion is the ABI version of the native core.
func (c %%CLIENT%%) AbiVersion() (AbiVersion, error) {{
	if err := c.requireOpen(); err != nil {{
		return AbiVersion{{}}, err
	}}
	encoded := native.Loaded().AbiVersion()
	return AbiVersion{{{major}: ptr(int64(encoded >> 16)), {minor}: ptr(int64(encoded & 0xffff))}}, nil
}}

// AbiVersionAsync is the async form of AbiVersion.
func (c %%CLIENT%%) AbiVersionAsync() *Future[AbiVersion] {{
	return spawn(c.AbiVersion)
}}

func (c %%CLIENT%%) requireOpen() error {{
	lib, err := loadedLibrary()
	if err != nil {{
		return err
	}}
	var id uint64
	if c.core != nil {{
		id = c.core.id
	}}
	answer, answered := lib.ClientRequireOpen(id)
	_, err = openEnvelopeOn(lib, answer, answered)
	return err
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
    runtime = (HERE / "go" / "runtime.go.txt").read_text(encoding="utf-8")
    files = {
        "go.mod": e.go_mod(),
        "ish/runtime.go": BANNER + "\n" + runtime.replace("%%BLOCKING_MASK%%", str(description["runtime"]["session"]["blocking_call_mask"])),
        "ish/errors.go": e.errors_go(),
        "ish/types.go": e.types_go(),
        "ish/handlers.go": e.handlers_go(),
        "ish/client.go": e.client_go(),
        "ish/facades.go": unnamed_results(e.facades_go()),
        "ish/agent.go": unnamed_results(e.agent_go()),
        "README.md": (HERE / "go" / "README.md.txt").read_text(encoding="utf-8")
        .replace("@LIBRARY_LOOKUP@", native_library.markdown("go").rstrip("\n"))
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
                    f"\t\t\treturn c.{pascal_words(m['name'])}(request{', nil' if description['operations'][m['op']].get('cancellable') else ''})\n\t\t}},\n")
    covered = {m["op"] for m in description["client_methods"]}
    for name, facade in description["facades"].items():
        for m in facade["dynamic_handler_methods"]:
            if m["op"] in covered or not description["operations"][m["op"]].get("entry_only"):
                continue
            covered.add(m["op"])
            options = f", ish.{name}Options{{}}" if facade["constructor_fields"] + facade["request_defaults"] else ""
            arms.append(f"\t\t{json.dumps(m['op'])}: func(c ish.%%CLIENT%%, payload []byte) (any, error) {{\n"
                        f"\t\t\tvar request ish.{m['request']}\n\t\t\tif err := decodeRequest(withoutHandle(payload), &request); err != nil {{\n\t\t\t\treturn nil, err\n\t\t\t}}\n"
                        f"\t\t\tvar owner struct {{\n\t\t\t\tHandle string `json:\"handle\"`\n\t\t\t}}\n\t\t\tif err := decodeJSON(string(payload), &owner); err != nil {{\n\t\t\t\treturn nil, err\n\t\t\t}}\n"
                        f"\t\t\treturn ish.{name}{{}}.{"Attach" if facade["handle_kind"] else "Borrow"}(c, owner.Handle{options}).{pascal_words(m['name'])}(request, nil{', nil' if description['operations'][m['op']].get('cancellable') else ''})\n\t\t}},\n")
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

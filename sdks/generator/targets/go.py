"""Go target: emits sdks/go from the shared spec (see sdks/generator/spec.py).

Outputs (never edited by hand):
  sdks/go/native/    cgo layer: dlopen table, wrappers, completion trampoline (from ish.h)
  sdks/go/ish/       typed structs, one method per operation, handles, errors,
                          typed host-callback adapters                          (from the specs)
  sdks/go/NEEDS_SCHEMA.txt

Hand-written code lives only in sdks/go/internal/kernel/ (internal: not part of the public API).
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from targets import callbacks, go_host, module_items, native_library, runner, sandboxes  # noqa: E402
import surface_spec  # noqa: E402
from spec import (RequestFields, surface_value_types, surface_constants, surface_functions, canonical_enum_names, canonical_struct_names, RUST_INTERNAL, BANNER, facade_field_note, ENVELOPE_ERROR_FIELDS, HANDLE_CLOSE_OP, ROOT, camel, fn_short,
                  pascal, singular)

NAME = "go"
OUT = ROOT / "sdks/go"
OWNED_DIRS = ("native", "ish")  # every file here must be generated
MODULE = "github.com/ish-harness/ish-harness/sdks/go"

# --------------------------------------------------------------------------------------
# native/ (cgo) generation
# --------------------------------------------------------------------------------------

# The ish.h functions the Go SDK binds. Every host callback goes through the completion ABI: each entry point below
# takes one notify trampoline (goIshCompletion), and every one gets the same Go signature, so the kernel takes any of
# them as a *Lib method expression. render() checks each name is in ish.h.
GO_PLAIN = ["ish_ffi_abi_version", "ish_ffi_call", "ish_ffi_cancellation_token_new", "ish_ffi_cancellation_token_cancel",
            "ish_ffi_cancellation_token_free", "ish_ffi_callback_complete", "ish_ffi_callback_fail",
            "ish_ffi_callback_reject_async", "ish_ffi_callback_chunk",
            "ish_ffi_cancellation_token_create", "ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_release"]
GO_COMPLETIONS = ["ish_ffi_agent_run_completion_v2", "ish_ffi_workflow_graph_run_completion",
                  "ish_ffi_workflow_sequence_run_completion", "ish_ffi_workflow_callback_step_run_completion",
                  "ish_ffi_transactional_side_effect_run_completion", "ish_ffi_persistence_open_connector_completion",
                  "ish_ffi_async_jobs_open_fleet_completion", "ish_ffi_http_server_open_completion",
                  "ish_ffi_host_callback_open_completion",
                  "ish_ffi_call_with_completion_handlers"]
# The argument each completion parameter (by its ish.h name) receives from the uniform wrapper.
COMPLETION_ROLES = {"notify": "(ish_completion_callback)goIshCompletion", "user_data": "(void *)user", "token": "token",
                    "callback_timeout_ms": "callback_timeout_ms", "handlers": "handlers"}
COMPLETION_SIG = "IshLib *lib, const char *payload, uintptr_t user, const IshCancellationToken *token, uint32_t callback_timeout_ms, uint32_t handlers"
GO_TYPES = {"const char *": ("string", "*C.char"), "uint32_t": ("uint32", "C.uint32_t"), "uint64_t": ("uint64", "C.uint64_t"),
            "int32_t": ("int32", "C.int32_t"), "IshCancellationToken *": ("*Token", None),
            "const IshCancellationToken *": ("*Token", None), "char *": ("string", None), "void": ("", None)}


def header_functions(header_text, names):
    """{name: (return C type, [(C type, parameter name)])} of the named ish.h functions."""
    text = re.sub(r"/\*.*?\*/", "", header_text, flags=re.S)
    out = {}
    for m in re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", text, flags=re.S | re.M):
        if m.group(2) not in names:
            continue
        params = []
        for p in ([] if m.group(3).strip() in ("", "void") else m.group(3).split(",")):
            pm = re.match(r"^(.*?)(\w+)$", " ".join(p.split()))
            params.append((" ".join(pm.group(1).replace("*", " * ").split()).replace("* ", "*").replace(" *", " *"), pm.group(2)))
        out[m.group(2)] = (" ".join(m.group(1).split()), params)
    missing = sorted(set(names) - set(out))
    if missing:
        raise SystemExit(f"ish.h no longer declares {missing}")
    return out


# The role Rust's host.value.require names for a handler argument (the same words the other SDKs report).
HANDLER_ROLES = {"policyEngine": "policy engine", "onEvent": "event handler", "onFrame": "frame handler", "execute": "execute handler"}


def gen_native(header_text):
    plain = header_functions(header_text, GO_PLAIN + ["ish_ffi_free"])
    comp = header_functions(header_text, GO_COMPLETIONS)
    h = ["/* " + BANNER[3:] + " */", "#ifndef ISH_GO_BRIDGE_H", "#define ISH_GO_BRIDGE_H", "", '#include "ish.h"', "",
         "typedef struct IshLib IshLib;", "IshLib *ish_go_open(const char *path, char **error_out);",
         "void ish_go_close(IshLib *lib);", "void ish_go_free(IshLib *lib, char *response);",
         "extern void goIshCompletion(uint64_t id, char *name, char *args, void *user);", ""]
    c = ["/* " + BANNER[3:] + " */", '#include "bridge.h"', "#include <stdio.h>", "#include <stdlib.h>", "#include <string.h>", "",
         "#ifdef _WIN32", "#include <windows.h>", "typedef HMODULE ish_dl_handle;", "#else", "#include <dlfcn.h>",
         "typedef void *ish_dl_handle;", "#endif", "", "struct IshLib {", "    ish_dl_handle handle;"]
    all_fns = ["ish_ffi_free"] + GO_PLAIN + GO_COMPLETIONS
    c += [f"    __typeof__(&{n}) {n};" for n in all_fns]
    c += ["};", "",
          "static void *load_symbol(ish_dl_handle handle, const char *name, char **error_out) {", "#ifdef _WIN32",
          "    void *sym = (void *)GetProcAddress(handle, name);", "#else", "    void *sym = dlsym(handle, name);", "#endif",
          "    if (!sym && error_out && !*error_out) {", "        char buf[256];",
          '        snprintf(buf, sizeof(buf), "missing ISH native symbol \'%s\'", name);',
          "        *error_out = strdup(buf);", "    }", "    return sym;", "}", "",
          "IshLib *ish_go_open(const char *path, char **error_out) {", "    *error_out = NULL;", "#ifdef _WIN32",
          "    ish_dl_handle handle = LoadLibraryA(path);", "#else", "    ish_dl_handle handle = dlopen(path, RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE);",
          "#endif", "    if (!handle) {", "        char buf[1024];", "#ifdef _WIN32",
          '        snprintf(buf, sizeof(buf), "could not load ISH native library: LoadLibraryA(\'%s\') failed (error %lu)", path, GetLastError());',
          "#else", "        const char *reason = dlerror();",
          '        snprintf(buf, sizeof(buf), "could not load ISH native library: %s", reason ? reason : "dlopen failed");', "#endif",
          "        *error_out = strdup(buf);", "        return NULL;", "    }",
          "    /* Never unload: Rust leaves threads and exception handlers inside the library (WASI epoch ticker). */",
          "#ifdef _WIN32", "    HMODULE pinned;",
          "    GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, (LPCSTR)handle, &pinned);",
          "#endif",
          "    IshLib *lib = (IshLib *)calloc(1, sizeof(IshLib));", "    lib->handle = handle;"]
    c += [f"    lib->{n} = (__typeof__(&{n}))load_symbol(handle, \"{n}\", error_out);" for n in all_fns]
    c += ["    if (*error_out) {", "        ish_go_close(lib);", "        return NULL;", "    }", "    return lib;", "}", "",
          "void ish_go_close(IshLib *lib) {", "    if (!lib) {", "        return;", "    }", "#ifdef _WIN32",
          "    FreeLibrary(lib->handle);", "#else", "    dlclose(lib->handle);", "#endif", "    free(lib);", "}", "",
          "void ish_go_free(IshLib *lib, char *response) {", "    lib->ish_ffi_free(response);", "}", ""]
    for name in GO_PLAIN:
        ret, params = plain[name]
        sig = f"{ret} ish_go_{fn_short(name)}(" + ", ".join(["IshLib *lib"] + [f"{t} {n}" for t, n in params]) + ")"
        h.append(sig + ";")
        c += [sig + " {", f"    {'' if ret == 'void' else 'return '}lib->{name}({', '.join(n for _, n in params)});", "}", ""]
    for name in GO_COMPLETIONS:
        ret, params = comp[name]
        if ret != "char *" or not params or params[0][0] != "const char *":
            raise SystemExit(f"{name}: expected a JSON text parameter first and an envelope result")
        unknown = [n for _, n in params[1:] if n not in COMPLETION_ROLES]
        if unknown:
            raise SystemExit(f"{name}: no completion role for parameters {unknown}")
        sig = f"char *ish_go_{fn_short(name)}({COMPLETION_SIG})"
        h.append(sig + ";")
        args = ["payload"] + [COMPLETION_ROLES[n] for _, n in params[1:]]
        c += [sig + " {", f"    return lib->{name}({', '.join(args)});", "}", ""]
    h += ["", "#endif", ""]
    return "\n".join(h), "\n".join(c), plain


def gen_native_go(plain, abi_major, abi_minor):
    L = [BANNER, "", "// Package native is the cgo layer: dlopen, one wrapper per bound ish.h function and the notify trampoline of the",
         "// completion entry points. It contains no behaviour beyond marshalling C types.",
         "package native", "", "/*", "#cgo linux LDFLAGS: -ldl", "#include <stdlib.h>", '#include "bridge.h"', "*/",
         'import "C"', "", "import (", '\t"errors"', '\t"unsafe"', ")", "",
         "// ABIMajor is the ABI major version recorded in sdks/c/abi/operations.json.", f"const ABIMajor uint32 = {abi_major}", "",
         "// ABIMinor is the first ABI minor that has every operation and host-callback behaviour this SDK uses.", f"const ABIMinor uint32 = {abi_minor}", "",
         "// Lib is a loaded ISH native library.", "type Lib struct{ p *C.IshLib }", "",
         "// Token is a native cancellation token.", "type Token struct{ p *C.IshCancellationToken }", "",
         "func (t *Token) ptr() *C.IshCancellationToken {", "\tif t == nil {", "\t\treturn nil", "\t}", "\treturn t.p", "}", "",
         "// Open loads the library at path.", "func Open(path string) (*Lib, error) {", "\tcPath := C.CString(path)",
         "\tdefer C.free(unsafe.Pointer(cPath))", "\tvar cErr *C.char", "\tp := C.ish_go_open(cPath, &cErr)", "\tif p == nil {",
         "\t\tmsg := \"could not load ISH native library\"", "\t\tif cErr != nil {", "\t\t\tmsg = C.GoString(cErr)", "\t\t\tC.free(unsafe.Pointer(cErr))",
         "\t\t}", "\t\treturn nil, errors.New(msg)", "\t}", "\treturn &Lib{p: p}, nil", "}", "",
         "// Close frees the symbol table. The library stays mapped: it was opened RTLD_NODELETE (pinned on Windows).", "func (l *Lib) Close() { C.ish_go_close(l.p) }", "",
         "func (l *Lib) take(ptr *C.char) (string, error) {", "\tif ptr == nil {", "\t\treturn \"\", errors.New(\"ISH returned a null response pointer\")",
         "\t}", "\tdefer C.ish_go_free(l.p, ptr)", "\treturn C.GoString(ptr), nil", "}", "",
         "// CompletionDispatch receives every completion-mode request and notice (id, name, arguments). It is installed by the kernel.",
         "var CompletionDispatch func(user uintptr, id uint64, name, args string)", "",
         "//export goIshCompletion", "func goIshCompletion(id C.uint64_t, name *C.char, args *C.char, user unsafe.Pointer) {",
         "\tdefer func() { _ = recover() }() // a panic must never cross the cgo boundary",
         "\tCompletionDispatch(uintptr(user), uint64(id), C.GoString(name), C.GoString(args))", "}", ""]
    for name in GO_PLAIN:
        ret, params = plain[name]
        gret, _ = GO_TYPES[ret]
        gname = pascal(fn_short(name))
        ps, cargs, pre = [], ["l.p"], []
        for t, n in params:
            gt, ct = GO_TYPES[t]
            ps.append(f"{camel(n)} {gt}")
            if gt == "string":
                pre += [f"\tc{pascal(n)} := C.CString({camel(n)})", f"\tdefer C.free(unsafe.Pointer(c{pascal(n)}))"]
                cargs.append(f"c{pascal(n)}")
            elif gt == "*Token":
                cargs.append(f"{camel(n)}.ptr()")
            else:
                cargs.append(f"{ct}({camel(n)})")
        rets = {"string": "(string, error)", "*Token": "*Token"}.get(gret, gret)
        call = f"C.ish_go_{fn_short(name)}({', '.join(cargs)})"
        L += [f"// {gname} wraps {name}.", f"func (l *Lib) {gname}({', '.join(ps)}) {rets + ' ' if rets else ''}{{"] + pre
        if gret == "string":
            L.append(f"\treturn l.take({call})")
        elif gret == "*Token":
            L += [f"\tif p := {call}; p != nil {{", "\t\treturn &Token{p: p}", "\t}", "\treturn nil"]
        elif gret:
            L.append(f"\treturn {gret}({call})")
        else:
            L.append(f"\t{call}")
        L += ["}", ""]
    for name in GO_COMPLETIONS:
        g = pascal(fn_short(name))
        L += [f"// {g} wraps {name} (notify is goIshCompletion; arguments it does not take are ignored).",
              f"func (l *Lib) {g}(payload string, user uintptr, token *Token, callbackTimeoutMs, handlers uint32) (string, error) {{",
              "\tcPayload := C.CString(payload)", "\tdefer C.free(unsafe.Pointer(cPayload))",
              f"\treturn l.take(C.ish_go_{fn_short(name)}(l.p, cPayload, C.uintptr_t(user), token.ptr(), C.uint32_t(callbackTimeoutMs), C.uint32_t(handlers)))",
              "}", ""]
    return "\n".join(L)

# --------------------------------------------------------------------------------------
# ish/ generation: types from JSON Schema
# --------------------------------------------------------------------------------------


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

RUNTIME_GO = """\
// Code generated by sdks/generator/generate.py; DO NOT EDIT.

package ish

import (
	"bytes"
	"encoding/json"
	"errors"
	"math"
	"reflect"
)

// encodeJSON encodes v. Non-finite floats reachable through untyped values (any, maps, slices, pointers and structs
// holding them) are written as the bare tokens NaN, Infinity and -Infinity, which Rust rejects with invalid_argument.
func encodeJSON(v any) ([]byte, error) {
	out, err := encodeMarked(v)
	for token, mark := range nonFiniteMarks {
		out = bytes.ReplaceAll(out, []byte(`"\\u0000`+mark[1:len(mark)-1]+`\\u0000"`), []byte(token))
	}
	return out, err
}

var nonFiniteMarks = map[string]string{"NaN": "\\x00ish:NaN\\x00", "Infinity": "\\x00ish:+Inf\\x00", "-Infinity": "\\x00ish:-Inf\\x00"}

// encodeMarked encodes v with each non-finite float written as its mark string (encodeJSON replaces the marks).
func encodeMarked(v any) ([]byte, error) {
	out, err := encodePlain(v)
	var unsupported *json.UnsupportedValueError
	if errors.As(err, &unsupported) && v != nil {
		out, err = encodePlain(markNonFinite(reflect.ValueOf(v)).Interface())
	}
	return out, err
}

func encodePlain(v any) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return nil, err
	}
	return bytes.TrimSuffix(buf.Bytes(), []byte("\\n")), nil
}

// markNonFinite copies v (same type) with every non-finite float held in an interface replaced by its mark.
func markNonFinite(v reflect.Value) reflect.Value {
	switch v.Kind() {
	case reflect.Interface:
		if v.IsNil() || v.NumMethod() > 0 {
			return v
		}
		inner := v.Elem()
		out := reflect.New(v.Type()).Elem()
		if f := 0.0; inner.CanFloat() {
			f = inner.Float()
			switch {
			case math.IsNaN(f):
				out.Set(reflect.ValueOf(nonFiniteMarks["NaN"]))
			case math.IsInf(f, 1):
				out.Set(reflect.ValueOf(nonFiniteMarks["Infinity"]))
			case math.IsInf(f, -1):
				out.Set(reflect.ValueOf(nonFiniteMarks["-Infinity"]))
			default:
				out.Set(inner)
			}
		} else {
			out.Set(markNonFinite(inner))
		}
		return out
	case reflect.Pointer:
		if v.IsNil() {
			return v
		}
		out := reflect.New(v.Type().Elem())
		out.Elem().Set(markNonFinite(v.Elem()))
		return out
	case reflect.Struct:
		out := reflect.New(v.Type()).Elem()
		out.Set(v)
		for i := range v.NumField() {
			if out.Field(i).CanSet() {
				out.Field(i).Set(markNonFinite(v.Field(i)))
			}
		}
		return out
	case reflect.Map:
		if v.IsNil() {
			return v
		}
		out := reflect.MakeMapWithSize(v.Type(), v.Len())
		for it := v.MapRange(); it.Next(); {
			out.SetMapIndex(it.Key(), markNonFinite(it.Value()))
		}
		return out
	case reflect.Slice:
		if v.IsNil() {
			return v
		}
		out := reflect.MakeSlice(v.Type(), v.Len(), v.Len())
		for i := range v.Len() {
			out.Index(i).Set(markNonFinite(v.Index(i)))
		}
		return out
	}
	return v
}

func decodeJSON(raw []byte, target any) error {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	return dec.Decode(target)
}

func decodeStrict(raw []byte, target any) error {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	dec.DisallowUnknownFields()
	return dec.Decode(target)
}

// marshalWithExtra encodes plain and merges extra properties into the object.
func marshalWithExtra(plain any, extra map[string]any) ([]byte, error) {
	base, err := encodeMarked(plain)
	if err != nil || len(extra) == 0 {
		return base, err
	}
	var merged map[string]json.RawMessage
	if err := json.Unmarshal(base, &merged); err != nil {
		return nil, err
	}
	for k, v := range extra {
		raw, err := encodeMarked(v)
		if err != nil {
			return nil, err
		}
		if _, exists := merged[k]; !exists {
			merged[k] = raw
		}
	}
	return encodeMarked(merged)
}

// unmarshalWithExtra decodes the known fields into plain and returns every other property.
func unmarshalWithExtra(data []byte, plain any, known []string) (map[string]any, error) {
	if err := decodeJSON(data, plain); err != nil {
		return nil, err
	}
	var all map[string]any
	if err := decodeJSON(data, &all); err != nil || all == nil {
		return nil, nil
	}
	for _, k := range known {
		delete(all, k)
	}
	if len(all) == 0 {
		return nil, nil
	}
	return all, nil
}
"""


def gen_ops(ops, schemas, doc_abi, host_ops=()):
    T = Types()
    methods = []
    consts = []
    needs = []
    op_names = {}
    for op in ops:
        pn = pascal(op)
        if pn in op_names:
            raise SystemExit(f"operation names collide: {op} / {op_names[pn]}")
        op_names[pn] = op
        consts.append((f"Op{pn}", op))
    typed = {}
    for op in ops:
        pn = pascal(op)
        if op in schemas:
            sch = schemas[op]
            rq = T.root_struct(pn + "Request", sch["request_schema"], "request")
            rs = T.root_struct(pn + "Response", sch["response_schema"], "response")
            typed[op] = (rq, rs)
            if op in RUST_INTERNAL:  # Rust-internal: types and constant only, no public method
                continue
            if op in host_ops:
                methods.append(go_host.host_method(op, rq, rs))
                continue
            methods.append(
                f"// {pn} calls Rust operation {op!r}.\n"
                f"func (c *Client) {pn}(request {rq}) (*{rs}, error) {{\n\tvar out {rs}\n"
                f"\tif err := c.call(Op{pn}, request, &out); err != nil {{\n\t\treturn nil, err\n\t}}\n\treturn &out, nil\n}}\n")
            if "cancellation_token" in sch["request_schema"].get("properties", {}):
                continue  # its Async form carries ctx as the token (agent.go.tmpl)
            methods.append(
                f"// {pn}Async is the asynchronous form of {pn}: it returns at once with the future of its result.\n"
                f"func (c *Client) {pn}Async(request {rq}) *Future[*{rs}] {{\n\treturn Go(func() (*{rs}, error) {{\n\t\treturn c.{pn}(request)\n\t}})\n}}\n")
        else:
            needs.append(op)
            methods.append(
                f"// {pn} calls Rust operation {op!r}. NEEDS SCHEMA: Rust publishes no request/response schema, so\n"
                f"// the payload and result are untyped.\n"
                f"func (c *Client) {pn}(payload map[string]any) (json.RawMessage, error) {{\n\treturn c.Invoke(Op{pn}, payload)\n}}\n")
    return T, methods, consts, needs, typed


def absent_when_null(schema, fields):
    """A '*' facade result whose response members are all nullable (and nil-able in Go) is absent when they are all null."""
    props = schema.get("properties", {})
    nullable = lambda p: isinstance(p.get("type"), list) and "null" in p["type"]
    nilable = lambda t: t.startswith(("*", "map[", "[]")) or t == "any"
    return bool(props) and set(props) == set(fields) and all(nullable(p) for p in props.values()) \
        and all(nilable(t) for _, t in fields.values())


def zero_test(expr, gt, enums=()):
    """Go condition that is true when expr (of Go type gt) holds its zero value: the request left the field unset."""
    if gt.startswith(("*", "[]", "map[")) or gt == "any":
        return f"{expr} == nil"
    if gt == "string" or gt in enums:
        return f'{expr} == ""'
    if gt == "bool":
        return f"!{expr}"
    return f"{expr} == 0"


def fill_unset(lines, target, tgt, source, src, enums=()):
    """Copy a constructor field (source, Go type src) into a request field (target, Go type tgt) the request left unset. Two
    string enum types generated from the same field of different requests convert to each other."""
    if tgt.removeprefix("*") in enums and src.removeprefix("*") in enums and tgt.removeprefix("*") != src.removeprefix("*"):
        t, v = tgt.removeprefix("*"), source
        if src.startswith("*"):
            lines += [f"\tif {zero_test(target, tgt, enums)} && {source} != nil {{"]
            v = "*" + source
        else:
            lines += [f"\tif {zero_test(target, tgt, enums)} {{"]
        lines += [f"\t\tv := {t}({v})", f"\t\t{target} = {'&v' if tgt.startswith('*') else 'v'}", "\t}"]
        return
    if tgt == src:
        lines += [f"\tif {zero_test(target, tgt, enums)} {{", f"\t\t{target} = {source}", "\t}"]
    elif tgt == "*" + src:
        lines += [f"\tif {target} == nil {{", f"\t\tv := {source}", f"\t\t{target} = &v", "\t}"]
    elif src == "*" + tgt:
        lines += [f"\tif {zero_test(target, tgt, enums)} && {source} != nil {{", f"\t\t{target} = *{source}", "\t}"]
    else:
        raise SystemExit(f"constructor field {source}: Go type {src} does not fit request field type {tgt}")


def facade_constructor_fields(f, typed, T, hc):
    """[(prop, Go field name, Go type)] of the spec's constructor_fields: the type of a carrier request that requires the
    field (a plain value), else the first carrier's (a pointer: the constructor argument may be nil)."""
    carriers = [typed[m["op"]][0] for m in f["methods"]] + [hc.entries[c["entry"]]["req"] for c in f.get("callback_methods", [])]
    if f.get("graph"):
        carriers.append(hc.entries[f["graph"]["run"]]["req"])
    out = []
    for prop in f.get("constructor_fields", []):
        types = [T.fields[r][prop][1] for r in carriers if prop in T.fields[r]]
        out.append((prop, go_ident(camel(prop)), next((t for t in types if not t.startswith("*")), types[0])))
    return out


def gen_facade_graph(cls, f, hc, T, fill):
    """The graph builder half of a facade with a 'graph' spec key: the DurableWorkflow builder methods over the
    generated WorkflowGraphBuilder, Validate and Run (raise_on_pending_approval passed through to Rust)."""
    g = f["graph"]
    run = hc.entries[g["run"]]
    rq, rs = run["req"], run["resp"]
    rf = T.fields[rq]
    graph_field = rf["graph"][0]
    vop = g["validate"]
    vrq = pascal(vop) + "Request"
    skip = {"graph", "handle", *f.get("constructor_fields", [])}
    (state,) = [p for p in run["request_schema"].get("required", []) if p not in skip]
    W = f"*{cls}"
    L = [f"// RaiseOnPendingApproval sets the run request's raise_on_pending_approval: Rust then fails a run paused for approval",
         f"// with code approval_required (*ApprovalRequiredError). Unset, Rust's default applies.",
         f"func (s {W}) RaiseOnPendingApproval(enabled bool) {W} {{", "\ts.raiseOnPendingApproval = &enabled", "\treturn s", "}", "",
         "// node registers the node's callback under the node id and appends the node.",
         f"func (s {W}) node(id string, kind GraphNodeKind, step StepHandler, options *WorkflowStepOptions, set func(*GraphNode)) {W} {{",
         "\tif err := requireCallable(\"handler\", !absent(step)); err != nil {", "\t\tpanic(err)", "\t}",
         "\ts.steps[id] = step", "\tn := GraphNode{Id: id, Kind: &kind, Handler: id}",
         "\tif options != nil {", "\t\tn.MaxVisits, n.RequiresApproval, n.Compensate, n.OutputKey = options.MaxVisits, options.RequiresApproval, options.Compensate, options.OutputKey", "\t}",
         "\tif set != nil {", "\t\tset(&n)", "\t}", "\ts.graph.AddNode(n)", "\treturn s", "}", "",
         "// stepOf serves an executor as the step handler of a node: the node id is already the handler name.",
         "func stepOf(handler ExecutorHandler) StepHandler {",
         "\tif absent(handler) {", "\t\treturn nil", "\t}",
         "\treturn AsyncStepFunc(func(ctx context.Context, _ string, input any) *Future[any] { return handler.HandleExecutor(ctx, input) })", "}", "",
         "func joinNode(n *GraphNode) { join := true; n.Join = &join }", "",
         "func mapNode(itemsPath, outputKey string, maxConcurrency int64) func(*GraphNode) {",
         "\treturn func(n *GraphNode) {", "\t\tn.ItemsPath = &itemsPath", "\t\tif maxConcurrency > 0 {", "\t\t\tn.MaxConcurrency = &maxConcurrency", "\t\t}", "\t\tif n.OutputKey == nil {", "\t\t\tn.OutputKey = &outputKey", "\t\t}", "\t}", "}", "",
         "// Entry sets the entry node.", f"func (s {W}) Entry(stepID string) {W} {{", "\ts.graph.Entry(stepID)", "\treturn s", "}", "",
         "// AddStep appends a step node served by handler, registered under the node id; options may be nil.",
         f"func (s {W}) AddStep(id string, handler ExecutorHandler, options *WorkflowStepOptions) {W} {{",
         "\treturn s.node(id, GraphNodeKindStep, stepOf(handler), options, nil)", "}", "",
         "// AddJoinStep appends a join step node: Rust runs it once every incoming parallel branch has finished.",
         f"func (s {W}) AddJoinStep(id string, handler ExecutorHandler, options *WorkflowStepOptions) {W} {{",
         "\treturn s.node(id, GraphNodeKindStep, stepOf(handler), options, joinNode)", "}", "",
         "// AddMapStep appends a map_fan_out node over the list at itemsPath, collecting results under outputKey; maxConcurrency 0 leaves Rust's default.",
         f"func (s {W}) AddMapStep(id string, handler ExecutorHandler, itemsPath, outputKey string, maxConcurrency int64, options *WorkflowStepOptions) {W} {{",
         "\treturn s.node(id, GraphNodeKindMapFanOut, stepOf(handler), options, mapNode(itemsPath, outputKey, maxConcurrency))", "}", "",
         "// AddEdge adds an edge from -> to.", f"func (s {W}) AddEdge(from, to string) {W} {{", "\ts.graph.AddEdge(from, to)", "\treturn s", "}", "",
         "// AddParallel adds parallel edges from -> targets.", f"func (s {W}) AddParallel(from string, targets ...string) {W} {{",
         "\ts.graph.AddParallelEdge(from, targets...)", "\treturn s", "}", "",
         "// AddConditional routes from the first branch whose condition holds (evaluated by Rust), else defaultTo.",
         f"func (s {W}) AddConditional(from string, branches []ConditionalBranch, defaultTo string) {W} {{",
         "\ts.graph.SetConditionalEdge(from, ConditionalEdges{Branches: branches, Default: defaultTo})", "\treturn s", "}", "",
         "// SetReducer sets how Rust merges a state field written by several steps.",
         f"func (s {W}) SetReducer(field string, reducer StateReducer) {W} {{", "\ts.graph.SetReducer(field, reducer)", "\treturn s", "}", "",
         "// MaxSteps caps the number of steps Rust runs.", f"func (s {W}) MaxSteps(value int64) {W} {{", "\ts.graph.MaxSteps(value)", "\treturn s", "}", "",
         "// CompensateOnFailure asks Rust to run the compensation handlers of completed steps when the run fails.",
         f"func (s {W}) CompensateOnFailure(enabled bool) {W} {{", "\ts.graph.CompensateOnFailure(enabled)", "\treturn s", "}", "",
         "// Graph returns the assembled graph definition.", f"func (s {W}) Graph() WorkflowGraph {{ return s.graph.Build() }}", "",
         f"// Validate calls Rust operation {vop!r} on the assembled graph.",
         f"func (s {W}) Validate() (*{pascal(vop)}Response, error) {{",
         f"\treturn s.c.{pascal(vop)}({vrq}{{Graph: s.graph.Build()}})", "}", "",
         f"// Run executes the graph through {g['run']} with the facade's handle: each node's callback serves it.",
         "// Parallel and map steps may run concurrently, so callbacks must be safe for concurrent use. ctx reaches Rust's",
         "// cancellation token: once it is cancelled Rust starts no further step and fails the run. A run paused for approval",
         "// returns its response (status pending_approval) unless RaiseOnPendingApproval is on; then Rust fails it with code",
         "// approval_required (*ApprovalRequiredError) and Run returns only the error.",
         f"func (s {W}) Run(ctx context.Context, {go_ident(camel(state))} {rf[state][1]}) (*{rs}, error) {{",
         f"\treq := {rq}{{{graph_field}: s.graph.Build(), {rf[state][0]}: {go_ident(camel(state))}}}"]
    if "handle" in rf:
        L.append(f"\treq.{rf['handle'][0]} = s.Handle")
    fill(L, "req", rf)
    L += [f"\treq.{rf['raise_on_pending_approval'][0]} = s.raiseOnPendingApproval",
          "\tout, err := s.c.WorkflowGraphRunHandlers(ctx, req, s.steps, nil)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
          "\treturn out, nil", "}", ""]
    return L


def gen_facades(spec, schemas, typed, T, hc):
    """Host classes from the Rust-owned facade spec: one generated method per spec method."""
    kinds = spec["handle_kinds"]
    owner = {f["handle_kind"]: cls for cls, f in spec["facades"].items() if f["handle_kind"]}
    needs_context = any(f.get("callback_methods") or f.get("graph") or any(m.get("handlers") for m in f["methods"])
                        for f in spec["facades"].values())
    L = [BANNER, "", "package ish", ""] + (['import "context"', ""] if needs_context else [])
    counter = [0]

    def fresh():
        counter[0] += 1
        return f"v{counter[0]}"

    def assign(lines, req_var, fields, prop, value_go, required):
        gname, gt = fields[prop]
        if gt.startswith("*") and not required:
            tmp = fresh()
            lines += [f"\t{tmp} := {value_go}", f"\t{req_var}.{gname} = &{tmp}"]
        else:
            lines.append(f"\t{req_var}.{gname} = {value_go}")

    def literal(fields, prop, value):
        gt = fields[prop][1].lstrip("*")
        if isinstance(value, bool):
            return "true" if value else "false"
        if gt in T.enum_consts:
            return T.enum_consts[gt][value]
        return json.dumps(value)

    for cls, f in sorted(spec["facades"].items()):
        kind = f["handle_kind"]
        k = kinds.get(kind) if kind else None
        defaults = f.get("request_defaults", [])
        if defaults:
            # Request fields the host supplies once; a method fills them into a request that leaves them unset.
            carrier = next(m["op"] for m in f["methods"] if defaults[0] in T.fields[typed[m["op"]][0]])
            dfields = [(T.fields[typed[carrier][0]][d][0], T.fields[typed[carrier][0]][d][1]) for d in defaults]
            dw = max(len(n) for n, _ in dfields)
            L += [f"// {cls}Defaults are request fields set once on a {cls}; a request that leaves one unset gets it from here.",
                  f"type {cls}Defaults struct {{"] + [f"\t{n.ljust(dw)} {t}" for n, t in dfields] + ["}", ""]
        uses = f.get("uses_handle")
        uk = kinds[uses["kind"]] if uses else None
        hk = k or uk
        cfields = facade_constructor_fields(f, typed, T, hc)
        cparams = "".join(f", {n} {t}" for _, n, t in cfields)
        cinit = "".join(f", {n}: {n}" for _, n, _ in cfields)
        graph = f.get("graph")
        ginit = ", graph: NewWorkflowGraphBuilder(), steps: map[string]StepHandler{}" if graph else ""

        def fill(lines, var, rf, skip=()):
            for prop, n, t in cfields:
                if prop in rf and prop not in skip:
                    fill_unset(lines, f"{var}.{rf[prop][0]}", rf[prop][1], f"s.{n}", t, T.enum_consts)

        L += [f"// {cls} is generated from sdks/c/abi/facades.json: each method forwards one Rust operation."]
        if k:
            L += [f"// It owns a Rust {kind} handle; the Handle field of every request is filled by the facade and Close releases it."]
        if uk:
            L += [f"// It carries a Rust {uses['kind']} handle (Handle), filled into every request that takes one. A {cls} borrowing",
                  f"// a {owner[uses['kind']]}'s handle never releases it; one that created or was given its handle releases it on Close."]
        props_out = f.get("constructor_response_properties", {})
        rows = [("c", "*Client")] + ([("Handle", "string")] if hk else []) + ([("owned", "bool"), ("closed", "bool")] if uk else []) \
            + ([("defaults", f"{cls}Defaults")] if defaults else []) \
            + [(n, t) for _, n, t in cfields] \
            + ([("graph", "*WorkflowGraphBuilder"), ("steps", "map[string]StepHandler"), ("raiseOnPendingApproval", "*bool")] if graph else [])
        rw = max(len(n) for n, _ in rows)
        L += [f"type {cls} struct {{"] + [f"\t{n.ljust(rw)} {t}" for n, t in rows]
        prop_fields = T.fields[typed[k["creator"]][1]] if k and props_out else {}
        for prop, field in props_out.items():
            L += [f"\t// {pascal(prop)} is the {field!r} field of the {f['handle_kind']} creator's response; the zero value when Rust returned none.",
                  f"\t{pascal(prop)} {prop_fields[field][1].lstrip('*')}"]
        L += ["}", ""]
        if k:
            op = k["creator"]
            rq, rs = typed[op]
            rf, sf = T.fields[rq], T.fields[rs]
            hfields = f.get("constructor_handle_fields", {})
            free = [p for p in rf if p not in hfields]
            params = ["c *Client" + cparams] + (["req " + rq] if free else []) + [f"{kd} *{owner[kd]}" for kd in hfields.values()]
            L += [f"// New{cls} calls Rust operation {op!r} and wraps the returned handle.",
                  f"func New{cls}({', '.join(params)}) (*{cls}, error) {{"]
            if not free:
                L.append(f"\tvar req {rq}")
            for prop, kd in hfields.items():
                body = []
                assign(body, "req", rf, prop, f"{kd}.Handle", prop in schemas[op]["request_schema"].get("required", []))
                L += [f"\tif {kd} != nil {{"] + ["\t" + b for b in body] + ["\t}"]
            L += [f"\tout, err := c.{pascal(op)}(req)", "\tif err != nil {", "\t\treturn nil, err", "\t}"]
            hptr = sf["handle"][1].startswith("*")
            if hptr:
                L += ["\tif out.Handle == nil {", f'\t\treturn nil, &Error{{message: "{op} returned no handle"}}', "\t}"]
            if props_out:
                L += [f"\tfacade := &{cls}{{c: c, Handle: {'*' if hptr else ''}out.Handle{cinit}{ginit}}}"]
                for prop, field in props_out.items():
                    fname, ftype = sf[field]
                    L += ([f"\tif out.{fname} != nil {{", f"\t\tfacade.{pascal(prop)} = *out.{fname}", "\t}"] if ftype.startswith("*")
                          else [f"\tfacade.{pascal(prop)} = out.{fname}"])
                L += ["\treturn facade, nil", "}", ""]
            else:
                L += [f"\treturn &{cls}{{c: c, Handle: {'*' if hptr else ''}out.Handle{cinit}{ginit}}}, nil", "}", ""]
            cop = k["close"]
            crq, _ = typed[cop]
            cg = T.fields[crq][k["request_field"]][0]
            L += [f"// Close releases the Rust handle (operation {cop!r}).", f"func (s *{cls}) Close() error {{",
                  f"\t_, err := s.c.{pascal(cop)}({crq}{{{cg}: s.Handle}})", "\treturn err", "}", ""]
            L += [f"// {cls}FromHandle wraps a Rust {kind} handle the host already holds (for example one returned by a lower-level",
                  f"// call such as PersistenceOpenConnector) without creating one. Close releases it.",
                  f"func {cls}FromHandle(c *Client, handle string{cparams}) *{cls} {{", f"\treturn &{cls}{{c: c, Handle: handle{cinit}{ginit}}}", "}", ""]
        elif uk:
            ukind, oc = uses["kind"], owner[uses["kind"]]
            if uses["create"]:
                op = uk["creator"]
                rq, rs = typed[op]
                hptr = T.fields[rs]["handle"][1].startswith("*")
                pname = camel(ukind)
                L += [f"// New{cls} calls Rust operation {op!r} for a new {ukind} handle the facade owns (Close releases it), or, when {pname} is not nil,",
                      f"// borrows that {oc}'s handle instead (Close leaves it open; c and req are not used).",
                      f"func New{cls}(c *Client{cparams}, req {rq}, {pname} *{oc}) (*{cls}, error) {{",
                      f"\tif {pname} != nil {{", f"\t\treturn &{cls}{{c: {pname}.c, Handle: {pname}.Handle{cinit}{ginit}}}, nil", "\t}",
                      "\tif c == nil {", f'\t\treturn nil, &Error{{message: "New{cls}: nil Client"}}', "\t}",
                      f"\tout, err := c.{pascal(op)}(req)", "\tif err != nil {", "\t\treturn nil, err", "\t}"]
                if hptr:
                    L += ["\tif out.Handle == nil {", f'\t\treturn nil, &Error{{message: "{op} returned no handle"}}', "\t}"]
                L += [f"\treturn &{cls}{{c: c, Handle: {'*' if hptr else ''}out.Handle, owned: true{cinit}{ginit}}}, nil", "}", ""]
            else:
                L += [f"// New{cls} borrows the {oc}'s handle; Close leaves it open (the {oc} owns it).",
                      f"func New{cls}({camel(ukind)} *{oc}{cparams}) (*{cls}, error) {{", f"\tif {camel(ukind)} == nil {{",
                      f'\t\treturn nil, &Error{{message: "New{cls}: nil {oc}"}}', "\t}",
                      f"\treturn &{cls}{{c: {camel(ukind)}.c, Handle: {camel(ukind)}.Handle{cinit}{ginit}}}, nil", "}", ""]
            L += [
                  f"// {cls}FromHandle wraps a Rust {ukind} handle the host already holds; Close releases it.",
                  f"func {cls}FromHandle(c *Client, handle string{cparams}) *{cls} {{",
                  f"\treturn &{cls}{{c: c, Handle: handle, owned: true{cinit}{ginit}}}", "}", ""]
            cop = uk["close"]
            crq, _ = typed[cop]
            cg = T.fields[crq][uk["request_field"]][0]
            L += [f"// Close releases an owned handle (operation {cop!r}) once; a borrowed handle is left open.", f"func (s *{cls}) Close() error {{",
                  "\tif !s.owned || s.closed {", "\t\treturn nil", "\t}", "\ts.closed = true",
                  f"\t_, err := s.c.{pascal(cop)}({crq}{{{cg}: s.Handle}})", "\treturn err", "}", ""]
        else:
            if defaults:
                L += [f"// New{cls} returns the facade; it holds no Rust handle. Defaults, when given, are request fields it fills in",
                      "// when a request leaves them unset.",
                      f"func New{cls}(c *Client{cparams}, defaults ...{cls}Defaults) *{cls} {{",
                      f"\tf := &{cls}{{c: c{cinit}{ginit}}}", "\tif len(defaults) > 0 {", "\t\tf.defaults = defaults[0]", "\t}",
                      "\treturn f", "}", ""]
            else:
                L += [f"// New{cls} returns the facade; it holds no Rust handle.", f"func New{cls}(c *Client{cparams}) *{cls} {{",
                      f"\treturn &{cls}{{c: c{cinit}{ginit}}}", "}", ""]
        for m in f["methods"]:
            op = m["op"]
            if op in RUST_INTERNAL:  # Rust-internal operations get no public method, facades included
                continue
            rq, rs = typed[op]
            rf = T.fields[rq]
            rsch = schemas[op]["request_schema"]
            required = set(rsch.get("required", []))
            fixed = m.get("fixed", {})
            hf = hk["request_field"] if hk and hk["request_field"] in rf and (uk or op.startswith(k["owned_prefix"])) else None
            ctor = {p for p, _, _ in cfields}
            free = [p for p in rf if p != hf and p not in fixed and p not in ctor]
            if not free and not defaults:  # only constructor members remain: the call may override them, as every SDK's does
                free = [p for p in rf if p in ctor]
            res = m["result"]
            if res is None:
                ret, retsig = "error", "error"
            elif res == "*":
                ret, retsig = None, f"(*{rs}, error)"
            else:
                if rs not in T.fields:
                    raise SystemExit(f"facade {cls}.{m['name']}: response of {op} is not an object struct")
                gt = T.fields[rs][res][1]
                ret, retsig = gt, f"({gt}, error)"
            name = pascal(m["name"])
            absent = res == "*" and absent_when_null(schemas[op]["response_schema"], T.fields.get(rs, {}))
            L += [f"// {name} calls Rust operation {op!r}." + (" The Handle field of req is set by the facade." if hf and free else "")
                  + facade_field_note(schemas[op]["response_schema"], res)
                  + (" It returns nil, nil when Rust finds no record (every response member is null)." if absent else "")]
            handlers = m.get("handlers", [])
            hparams = "".join(f", {camel(h)} HostHandler" for h in handlers)
            if handlers:
                L[-1] += (" It runs through ish_ffi_call_with_handlers: " + ", ".join(camel(h) for h in handlers)
                          + " (nil: not registered, Rust decides) serves the host handler of the same name; ctx reaches Rust's cancellation.")
            L += [f"func (s *{cls}) {name}({'ctx context.Context, ' if handlers else ''}{'req ' + rq if free else ''}{hparams}) {retsig} {{"]
            if not free:
                L.append(f"\tvar req {rq}")
            body = []
            if hf:
                assign(body, "req", rf, hf, "s.Handle", hf in required)
            for prop, value in fixed.items():
                assign(body, "req", rf, prop, literal(rf, prop, value), prop in required)
            L += body
            fill(L, "req", rf)
            for d in defaults:
                if d in rf:
                    L += [f"\tif req.{rf[d][0]} == nil {{", f"\t\treq.{rf[d][0]} = s.defaults.{rf[d][0]}", "\t}"]
            call = f"s.c.{pascal(op)}(req)"
            if handlers:
                fail = ("\t\treturn " if res is None else "\t\treturn nil, " if res == "*" else f"\t\tvar zero {ret}\n\t\treturn zero, ")
                for h in handlers:
                    L += [f"\tif wrappedNil({camel(h)}) {{", f"{fail}nilHandler({HANDLER_ROLES.get(camel(h), camel(h))!r})".replace("'", '"'), "\t}"]
                L.append("\thandlers := HostHandlers{}")
                fail = ["\t\t\treturn err"] if res is None else ["\t\t\treturn nil, err"] if res == "*" else [f"\t\t\tvar zero {ret}", "\t\t\treturn zero, err"]
                for h in handlers:
                    L += [f"\tif {camel(h)} != nil {{", f"\t\tif err := handlers.Add({h!r}, {camel(h)}); err != nil {{".replace("'", '"'), *fail, "\t\t}", "\t}"]
                L += [f"\tvar out {rs}", f"\tif err := s.c.callHostOp(ctx, {op!r}, req, handlers, &out); err != nil {{".replace("'", '"')]
                if res is None:
                    L += ["\t\treturn err", "\t}", "\treturn nil", "}", ""]
                elif res == "*":
                    L += ["\t\treturn nil, err", "\t}", "\treturn &out, nil", "}", ""]
                else:
                    L += [f"\t\tvar zero {ret}", "\t\treturn zero, err", "\t}", f"\treturn out.{T.fields[rs][res][0]}, nil", "}", ""]
                continue
            if res is None:
                L += [f"\t_, err := {call}", "\treturn err"]
            elif absent:
                # every member is nullable: a response with all of them null names no record, so the method returns nil
                nulls = " && ".join(f"out.{g} == nil" for g, _ in T.fields[rs].values())
                L += [f"\tout, err := {call}", f"\tif err != nil || ({nulls}) {{", "\t\treturn nil, err", "\t}", "\treturn out, nil"]
            elif res == "*":
                L += [f"\treturn {call}"]
            else:
                L += [f"\tout, err := {call}", "\tif err != nil {", f"\t\tvar zero {ret}", "\t\treturn zero, err", "\t}",
                      f"\treturn out.{T.fields[rs][res][0]}, nil"]
            L += ["}", ""]
        for prop, n, t in cfields:
            L += [f"// {pascal(prop)} returns the {prop!r} request field given to the constructor.",
                  f"func (s *{cls}) {pascal(prop)}() {t} {{ return s.{n} }}", ""]
        for cm in f.get("callback_methods", []):
            e = hc.entries[cm["entry"]]
            if cm["result"] != "*":
                raise SystemExit(f"facade {cls}.{cm['name']}: Go supports only result '*' for callback methods")
            erf = T.fields[e["req"]]
            name = pascal(cm["name"])
            L += [f"// {name} runs {cm['entry']} with the facade's handle; execute serves the step. ctx reaches Rust's cancellation",
                  "// token and is passed to execute. When execute's error fails the step, the returned *Error carries it as Cause.",
                  f"func (s *{cls}) {name}(ctx context.Context, req {e['req']}, execute ExecutorHandler) (*{e['resp']}, error) {{"]
            reserved = cm.get("reserved", [])
            if reserved:
                # facades.json `reserved`: one optional host function per reserved name (nil: not registered, Rust decides);
                # the registered field names the dispatch field's value and the reserved names served
                d = e["dispatch"]
                params = "".join(f", {go_ident(camel(r.removeprefix('__ish_')))} ExecutorHandler" for r in reserved)
                L[-1] = L[-1].replace(") (*", params + ") (*", 1)
                L[-3] = L[-3].replace("execute serves the step.", "execute serves the callback and each reserved-name function (nil: not registered) the reserved callback of that name.")
            if hk and hk["request_field"] in erf:
                L.append(f"\treq.{erf[hk['request_field']][0]} = s.Handle")
            fill(L, "req", erf)
            if reserved:
                reg = erf[d["registered_field"]][0]
                L += ["\tif absent(execute) {", '\t\treturn nil, requiredHandler("execute handler")', "\t}",
                      *[line for r in reserved for line in (f"\tif wrappedNil({go_ident(camel(r.removeprefix('__ish_')))}) {{",
                        f"\t\treturn nil, nilHandler({json.dumps(HANDLER_ROLES.get(go_ident(camel(r.removeprefix('__ish_'))), go_ident(camel(r.removeprefix('__ish_')))))})", "\t}")],
                      "\tif err := ctx.Err(); err != nil {", "\t\treturn nil, err", "\t}",
                      "\thandlers := map[string]StepHandler{}", f"\tlisted := req.{reg} != nil", "\tif !listed {",
                      f"\t\treq.{reg} = []string{{req.{erf[d['by']][0]}}}", "\t}"]
                for r in reserved:
                    fn = go_ident(camel(r.removeprefix("__ish_")))
                    L += [f"\tif {fn} != nil {{",
                          f"\t\thandlers[{json.dumps(r)}] = stepOf({fn})",
                          f"\t\tif !listed {{", f"\t\t\treq.{reg} = append(req.{reg}, {json.dumps(r)})", "\t\t}", "\t}"]
                L += [f"\treturn s.c.{raw_name(e['base'])}(ctx, req, stepHandlers(handlers, stepOf(execute)))", "}", ""]
                continue
            L += [f"\treturn s.c.{e['base']}Handler(ctx, req, execute)", "}", ""]
        if graph:
            L += gen_facade_graph(cls, f, hc, T, fill)
    return "\n".join(L)


def gen_functions(spec, typed, T):
    """`ish/functions_gen.go`: the stateless module functions of surface/functions.json, one package function per Rust
    operation, without a client: they run on the process-wide native library (one client opened on first use)."""
    L = [BANNER, "", "package ish", "", 'import "sync"', "",
         "// processClient is the client of the process-wide native library the module functions call (opened on first use).",
         'var processClient = sync.OnceValues(func() (*Client, error) { return NewClient("") })', ""]
    for fn in surface_functions():
        op, res = fn["op"], fn["result"]
        if op is None:  # the generic entry point
            L += [f"// {pascal(fn['name'])} calls any Rust operation by name on the process-wide native library and returns its data.",
                  f"func {pascal(fn['name'])}(operation string, payload any) (json.RawMessage, error) {{", "\tc, err := processClient()", "\tif err != nil {",
                  "\t\treturn nil, err", "\t}", "\treturn c.Invoke(operation, payload)", "}", ""]
            continue
        rq, rs = typed[op]
        name = pascal(fn["name"])
        note = facade_field_note(spec.schemas[op]["response_schema"], res)
        L += [f"// {name} calls Rust operation {op!r} on the process-wide native library.{note}"]
        if res == "*":
            L += [f"func {name}(request {rq}) (*{rs}, error) {{", "	c, err := processClient()", "	if err != nil {", "		return nil, err", "	}",
                  f"	return c.{pascal(op)}(request)", "}", ""]
        else:
            gname, gt = T.fields[rs][res]
            L += [f"func {name}(request {rq}) ({gt}, error) {{", f"	var zero {gt}", "	c, err := processClient()", "	if err != nil {", "		return zero, err", "	}",
                  f"	out, err := c.{pascal(op)}(request)", "	if err != nil {", "		return zero, err", "	}", f"	return out.{gname}, nil", "}", ""]
    for c in surface_constants():
        L += [f"// {pascal(c['name'])} is a module constant (sdks/generator/surface/functions.json).",
              f"const {pascal(c['name'])} = {json.dumps(c['value']) if c['type'] == 'string' else str(c['value']).lower()}", ""]
    return "\n".join(L)


ENTRIES_HEAD = """\
{banner}

package ish

import (
	"context"
	"encoding/json"

	"{module}/internal/kernel"
	"{module}/native"
)

// Handler serves one request of a completion entry point: ctx is the request's own context, cancelled when Rust
// abandons the request (its "__ish_cancel" notice), when the call's ctx is cancelled or when the call ends; name and args
// are Rust's. It returns the result text (JSON for named handlers) or the request's failure.
type Handler = func(ctx context.Context, name, args string) (string, error)

// kernelHandlers maps a request name to its Handler; "*" serves every other name.
type kernelHandlers = kernel.Handlers

func decodeArg(s string) (map[string]any, error) {{
	if s == "" {{
		return map[string]any{{}}, nil
	}}
	var m map[string]any
	if err := decodeJSON([]byte(s), &m); err != nil {{
		return nil, err
	}}
	if m == nil {{
		m = map[string]any{{}}
	}}
	return m, nil
}}

// jsonHandler serves a request whose arguments and result are JSON.
func jsonHandler(fn func(context.Context, map[string]any) (any, error)) Handler {{
	return func(ctx context.Context, _, args string) (string, error) {{
		req, err := decodeArg(args)
		if err != nil {{
			return "", err
		}}
		out, err := settled(ctx)(fn(ctx, req))
		if err != nil {{
			return "", err
		}}
		return jsonText(out)
	}}
}}

// runEntry runs a completion entry point with handlers (bits: its handler bits) and returns the envelope's data.
func (c *Client) runEntry(ctx context.Context, entry kernel.Entry, req any, handlers kernelHandlers, bits uint32) (json.RawMessage, error) {{
	if c == nil {{
		return nil, requireClient()
	}}
	payload, err := encodeJSON(req)
	if err != nil {{
		return nil, err
	}}
	raw, failures, err := c.k.Run(ctx, entry, payload, handlers, bits)
	return c.finish(raw, failures, err)
}}

// decodeData decodes the data of a successful call.
func decodeData[T any](data json.RawMessage, err error) (*T, error) {{
	if err != nil {{
		return nil, err
	}}
	var out T
	if err := decodeJSON(data, &out); err != nil {{
		return nil, err
	}}
	return &out, nil
}}

// awaitIn serves h in an asynchronous context: retained handlers (storage connector, step store, fleet, HTTP server)
// serve no blocking call, so the futures they return are awaited.
func awaitIn(h Handler) Handler {{
	return func(ctx context.Context, name, args string) (string, error) {{ return h(asyncCall(ctx), name, args) }}
}}

// retainEntry runs a completion entry point whose handlers outlive the call: they stay registered until Rust's closed
// notice. A rejected call keeps nothing.
func retainEntry[T any](c *Client, entry kernel.Entry, req any, handlers kernelHandlers) (*T, error) {{
	if c == nil {{
		return nil, requireClient()
	}}
	payload, err := encodeJSON(req)
	if err != nil {{
		return nil, err
	}}
	awaited := kernelHandlers{{}}
	for name, h := range handlers {{
		awaited[name] = awaitIn(h)
	}}
	raw, release, failures, err := c.k.Retain(entry, payload, awaited)
	data, err := c.finish(raw, failures, err)
	if err != nil {{
		release()
		return nil, err
	}}
	var out T
	if err := decodeJSON(data, &out); err != nil {{
		c.discardHandle(data) // closing the handle sends the closed notice while the handlers are still registered
		release()
		return nil, err
	}}
	return &out, nil
}}
"""

# The completion form of each host-callbacks.json entry point (and of the untyped sequence run).
COMPLETION_OF = {"ish_ffi_call_with_handlers": "ish_ffi_call_with_completion_handlers"}


def raw_name(gname):
    """The unexported method of a completion entry that takes raw kernelHandlers (step dispatchers call it)."""
    return gname[0].lower() + gname[1:] + "Raw"


def gen_entries_go(hc):
    L = [ENTRIES_HEAD.format(banner=BANNER, module=MODULE)]
    for name in sorted(set(hc.entries) | {"ish_ffi_workflow_sequence_run"}):
        comp = COMPLETION_OF.get(name, name + "_completion")
        if comp not in GO_COMPLETIONS:
            raise SystemExit(f"{name}: no bound completion form ({comp})")
        gname, entry = pascal(fn_short(name)), f"(*native.Lib).{pascal(fn_short(comp))}"
        info = hc.entries.get(name)
        if info and info["until"]:
            unexported = camel(fn_short(name))
            L += [f"// {unexported} calls {comp}; handlers serve Rust's requests until the handle it returns is closed.",
                  f"func (c *Client) {unexported}(req {info['req']}, handlers kernelHandlers) (*{info['resp']}, error) {{",
                  f"\treturn retainEntry[{info['resp']}](c, {entry}, req, handlers)", "}", ""]
        elif info and name == "ish_ffi_call_with_handlers":
            L += [f"// callWithHandlersRaw calls {comp} with raw Handlers.",
                  f"func (c *Client) callWithHandlersRaw(ctx context.Context, req {info['req']}, handlers kernelHandlers) (*{info['resp']}, error) {{",
                  f"\treturn decodeData[{info['resp']}](c.runEntry(ctx, {entry}, req, handlers, 0))", "}", "",
                  f"// CallWithHandlers calls {comp}; handlers serve Rust's requests and cancelling ctx cancels the call.",
                  f"func (c *Client) CallWithHandlers(ctx context.Context, operation string, payload any, handlers HostHandlers) (json.RawMessage, error) {{",
                  "\tif err := handlers.check(); err != nil {", "\t\treturn nil, err", "\t}",
                  "\tbody, err := encodeJSON(payload)",
                  "\tif err != nil {", "\t\treturn nil, err", "\t}",
                  "\tvar obj map[string]any",
                  "\tif err := decodeJSON(body, &obj); err != nil {", "\t\treturn nil, err", "\t}",
                  "\tif obj == nil {", "\t\tobj = map[string]any{}", "\t}",
                  '\tobj["registered_handlers"] = handlers.Names()',
                  f"\tresp, err := c.callWithHandlersRaw(ctx, {info['req']}{{Operation: CallWithHandlersRequestOperation(operation), Payload: obj}}, handlers.table())",
                  "\tif err != nil {", "\t\treturn nil, err", "\t}",
                  "\treturn encodeJSON(resp)", "}", ""]
        elif info:
            L += [f"// {gname} calls {comp}; handlers serve Rust's requests by handler name and cancelling ctx cancels the call. The request and",
                  "// the result are typed from crates/ish-core/schemas/host-callbacks.json.",
                  f"func (c *Client) {gname}(ctx context.Context, req {info['req']}, handlers HostHandlers) (*{info['resp']}, error) {{",
                  "\tif err := handlers.check(); err != nil {", "\t\treturn nil, err", "\t}",
                  f"\treturn c.{raw_name(gname)}(ctx, req, handlers.table())", "}", "",
                  f"// {raw_name(gname)} is {gname} with the raw kernelHandlers of a step dispatcher.",
                  f"func (c *Client) {raw_name(gname)}(ctx context.Context, req {info['req']}, handlers kernelHandlers) (*{info['resp']}, error) {{",
                  f"\treturn decodeData[{info['resp']}](c.runEntry(ctx, {entry}, req, handlers, 0))", "}", ""]
        else:
            L += [f"// {gname} calls {comp}; handlers serve Rust's requests by handler name and cancelling ctx cancels the call. The request is",
                  "// JSON-encoded; the result is the envelope's data.",
                  f"func (c *Client) {gname}(ctx context.Context, request any, handlers HostHandlers) (json.RawMessage, error) {{",
                  "\tif err := handlers.check(); err != nil {", "\t\treturn nil, err", "\t}",
                  f"\treturn c.{raw_name(gname)}(ctx, request, handlers.table())", "}", "",
                  f"// {raw_name(gname)} is {gname} with the raw kernelHandlers of a step dispatcher.",
                  f"func (c *Client) {raw_name(gname)}(ctx context.Context, request any, handlers kernelHandlers) (json.RawMessage, error) {{",
                  f"\treturn c.runEntry(ctx, {entry}, request, handlers, 0)", "}", ""]
    return "\n".join(L)

CLIENT_GO = """\
{banner}

// Package ish is generated from Rust's operation manifest, JSON Schemas and C header.
// It contains no hand-written behaviour: every method forwards to kernel.Client.
package ish

import (
	"bytes"
	"encoding/json"
	"fmt"

	"{module}/internal/kernel"
)

// Error is a failure reported by the Rust core or by a host callback.
// Its fields mirror the error envelope: {{"ok":false,"error":...,"code":...,"details":...}}.
type Error struct {{
{error_fields}
	// cause is the error of the host callback that failed the call (named by details.callback_id), or of the failed
	// stream handler (code stream_handler_failed); nil otherwise.
	cause error
}}

// Error returns Rust's message verbatim.
func (e *Error) Error() string {{ return e.message }}

// Unwrap returns the cause: the host-callback failure, if any. errors.Is and errors.As also match the typed errors of
// the code (ErrBudgetExceeded, *BudgetExceededError, ...) through Is and As in errors_gen.go.
func (e *Error) Unwrap() error {{ return e.cause }}

// Client is a loaded ISH core.
type Client struct{{ k *kernel.Client }}

// NewClient returns a client of the process's native library, which is loaded and ABI-checked on first use (see
// native.Load). Library lookup, the same in every ISH SDK: the explicit path (loaded as given); else
// ISH_NATIVE_LIBRARY, which must name an existing file; else the platform file name for the system loader. One library
// is loaded per process: a later path naming another file fails. A load failure carries the loader's reason.
func NewClient(libraryPath string) (*Client, error) {{
	k, err := kernel.Open(libraryPath)
	if err != nil {{
		return nil, err
	}}
	return &Client{{k: k}}, nil
}}

// Close releases the client; later calls fail. The library stays mapped for the life of the process.
func (c *Client) Close() error {{ return c.k.Close() }}

// ABIVersion returns the loaded library's encoded ABI version.
func (c *Client) ABIVersion() uint32 {{ return c.k.ABIVersion() }}

// requireClient is the error of a missing client: a nil *Client has no native library to ask Rust, so the SDK's one error
// type reports it (plumbing, not a portable rule).
func requireClient() error {{ return NewError("client is required", "", nil, nil) }}

// Invoke calls any operation by name and returns the envelope's data. Prefer the typed methods.
func (c *Client) Invoke(operation string, payload any) (json.RawMessage, error) {{
	if c == nil {{
		return nil, requireClient()
	}}
	body, err := encodeJSON(payload)
	if err != nil {{
		return nil, err
	}}
	if bytes.Equal(body, []byte("null")) {{
		body = []byte("{{}}")
	}}
	raw, err := c.k.Call(operation, body)
	if err != nil {{
		return nil, err
	}}
	return c.finish(string(raw), nil, nil)
}}

// InvokeAsync is the asynchronous form of Invoke: it runs on its own goroutine and returns a *Future.
func (c *Client) InvokeAsync(operation string, payload any) *Future[json.RawMessage] {{
	return Go(func() (json.RawMessage, error) {{
		return c.Invoke(operation, payload)
	}})
}}

func (c *Client) call(op string, req any, out any) error {{
	data, err := c.Invoke(op, req)
	if err != nil {{
		return err
	}}
	return decodeJSON(data, out)
}}

func decodeEnvelope(raw []byte) (json.RawMessage, error) {{
	var env struct {{
{envelope_decl}
	}}
	if err := json.Unmarshal(raw, &env); err != nil {{
		return nil, &Error{{message: fmt.Sprintf("invalid envelope: %v", err), cause: err}}
	}}
	if !env.OK {{
		return nil, &Error{{{envelope_assign}}}
	}}
	if env.Data == nil {{
		return nil, &Error{{message: "successful envelope without data"}}
	}}
	return env.Data, nil
}}

// finish converts a result into data or an *Error. When Rust failed the call because of a failed host request (of this
// call's failures, or of a live storage connector, fleet or server), its envelope names the request
// (details.callback_id) and the *Error carries exactly that request's error as Cause. Otherwise Cause stays nil.
func (c *Client) finish(raw string, failures *kernel.Failures, err error) (json.RawMessage, error) {{
	if err != nil {{
		return nil, err
	}}
	data, err := decodeEnvelope([]byte(raw))
	if ishErr, ok := err.(*Error); ok && ishErr.Code != "" {{
		var named struct {{
			CallbackID *uint64 `json:"callback_id"`
		}}
		if json.Unmarshal(ishErr.Details, &named) == nil && named.CallbackID != nil {{
			ishErr.cause = kernel.Cause(failures, *named.CallbackID)
		}}
	}}
	return data, err
}}

// discardHandle closes the Rust handle named in a response the host could not decode, so that it does not leak.
func (c *Client) discardHandle(data json.RawMessage) {{
	var named struct {{
		Handle string `json:"handle"`
	}}
	if json.Unmarshal(data, &named) == nil && named.Handle != "" {{
		_ = c.CloseHandle(named.Handle)
	}}
}}

// CloseHandle releases a Rust handle ({close_op!r}).
func (c *Client) CloseHandle(id string) error {{
	_, err := c.Invoke(Op{close_pn}, map[string]any{{"handle": id}})
	return err
}}
"""


# --------------------------------------------------------------------------------------
# Host-callback surface (crates/ish-core/schemas/host-callbacks.json): typed entry points,
# the workflow graph types and builder, the Condition DSL, step dispatch and the storage connector
# --------------------------------------------------------------------------------------

GO_WORDS = {"break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for", "func", "go", "goto",
            "if", "import", "interface", "map", "package", "range", "return", "select", "struct", "switch", "type", "var"}


def go_ident(name: str) -> str:
    name = camel(name)
    return name + "_" if name in GO_WORDS else name

class HostCallbacks:
    """Everything derived from host-callbacks.json that other emitters need."""

    def __init__(self, spec):
        self.spec = spec
        self.entries = {}  # C function name -> dict(req, resp, until, dispatch, callback)


def host_entry_types(T, spec):
    hc = HostCallbacks(spec)
    for fn, entry in sorted(spec["entry_points"].items()):
        base = pascal(fn_short(fn))
        req = T.root_struct(base + "Request", entry["request_schema"], "request")
        resp = T.root_struct(base + "Response", entry["response_schema"], "response")
        outlive = entry.get("callbacks_outlive_call")
        hc.entries[fn] = {"req": req, "resp": resp, "until": outlive["until"] if outlive else None,
                          "dispatch": entry.get("dispatch"), "callback": entry["callback"], "base": base,
                          "request_schema": entry["request_schema"]}
    return hc


def go_param_type(T, schema, hint):
    """Go type of a connector parameter: integers with minimum 0 are uint64 (revisions, limits)."""
    t = schema.get("type")
    ts = [t] if isinstance(t, str) else list(t or [])
    nullable = "null" in ts
    kind = next((x for x in ts if x != "null"), None)
    if kind == "integer" and schema.get("minimum") == 0:
        base = "uint64"
    elif kind == "object":
        base = "map[string]any"
    else:
        base = T.go_type(schema, hint)[0]
    return ("*" + base) if nullable and base not in ("map[string]any", "any") else base


def gen_unions(T):
    """Opaque Go type per `oneOf` definition plus one constructor per closed variant. The constructors are the only way
    to build a value, so an invalid variant (unknown operator, mixed members) cannot be expressed."""
    L = []
    for gname, (defname, definition, defs) in sorted(T.unions.items()):
        T.defs = defs
        L += [f"// {gname} is one of the closed variants of the Rust schema definition {defname!r}. Build it with the",
              f"// constructors below; Rust validates and evaluates it.",
              f"type {gname} struct{{ v map[string]any }}", "",
              f"// MarshalJSON encodes the value; an empty {gname} (not built by a constructor) encodes as null, which Rust refuses.",
              f"func (c {gname}) MarshalJSON() ([]byte, error) {{", "\treturn encodeJSON(c.v)", "}", "",
              f"func (c *{gname}) UnmarshalJSON(data []byte) error {{ return decodeJSON(data, &c.v) }}", "",
              f"// Value returns the JSON value of the {gname}.", f"func (c {gname}) Value() map[string]any {{ return c.v }}", ""]
        for branch in definition["oneOf"]:
            ref = branch["$ref"].removeprefix("#/$defs/")
            variant = defs[ref]
            props, required = variant["properties"], variant.get("required", [])
            disc = next((p for p in props if p in required and isinstance(props[p].get("enum"), list)), None)
            if disc:
                names = [(gname + pascal(v), {disc: v}) for v in props[disc]["enum"]]
                params = [p for p in props if p != disc]
            else:
                if len(required) != 1:
                    raise SystemExit(f"{ref}: a union variant without a discriminator needs exactly one required member")
                names = [(gname + pascal(required[0]), {})]
                params = list(props)
            sig, body, doc = [], [], []
            for p in params:
                ps = props[p]
                if ps.get("type") == "array":
                    inner = T.go_type(ps["items"], gname + pascal(p))[0]
                    sig.append(f"items ...{inner}")
                    body.append((p, "items"))
                    doc.append("items")
                else:
                    gt = go_param_type(T, ps, gname + pascal(p))
                    sig.append(f"{go_ident(p)} {gt}")
                    (body if p in required else []).append((p, go_ident(p)))
            for cname, fixed in names:
                pairs = [(k, json.dumps(v)) for k, v in fixed.items()] + body
                width = max(len(json.dumps(k)) for k, _ in pairs) + 1
                fixed_items = [f"\t\t{(json.dumps(k) + ':').ljust(width)} {v}," for k, v in pairs]
                L += [f"// {cname} builds the {ref} variant" + (f" ({disc}={json.dumps(next(iter(fixed.values())))})" if fixed else "") + ".",
                      f"func {cname}({', '.join(sig)}) {gname} {{", f"\tc := map[string]any{{"] + fixed_items + ["\t}"]
                for p in params:
                    if p not in required:
                        L += [f"\tif {go_ident(p)} != nil {{", f'\t\tc["{p}"] = {go_ident(p)}', "\t}"]
                L += [f"\treturn {gname}{{v: c}}", "}", ""]
    return L


def gen_graph_builder(T, entry):
    """Fluent builder for the workflow graph, derived from the properties of the graph definition: a scalar becomes a
    setter, an array of objects an Add<item>, a map of arrays an appending Add<item>, a map of other values a Set<item>.
    Node helpers come from the node's `kind` enum and optional members."""
    T.defs = entry["request_schema"]["$defs"]
    graph_ref = entry["request_schema"]["properties"]["graph"]["$ref"]
    graph_name = graph_ref.removeprefix("#/$defs/")
    graph = T.defs[graph_name]
    gtype = T.ref_type(graph_ref)[0]
    builder = gtype + "Builder"
    L = [f"// {builder} assembles a {gtype}. Every method only records data; Rust validates, routes and runs the graph.",
         f"type {builder} struct{{ g {gtype} }}", "", f"// New{builder} starts an empty graph.",
         f"func New{builder}() *{builder} {{ return &{builder}{{}} }}", "",
         f"// Build returns the assembled graph (maps and slices are shared with the builder).",
         f"func (b *{builder}) Build() {gtype} {{ return b.g }}", ""]
    for prop, ps in graph["properties"].items():
        gfield, gt = T.fields[gtype][prop]
        t = ps.get("type")
        if t == "array" and "$ref" in ps.get("items", {}):
            item = singular(prop)
            itype = T.ref_type(ps["items"]["$ref"])[0]
            L += [f"// Add{pascal(item)} appends to {prop}.", f"func (b *{builder}) Add{pascal(item)}({go_ident(item)} {itype}) *{builder} {{",
                  f"\tb.g.{gfield} = append(b.g.{gfield}, {go_ident(item)})", "\treturn b", "}", ""]
        elif t == "object" and isinstance(ps.get("additionalProperties"), dict):
            item = singular(prop)
            value = ps["additionalProperties"]
            elem = gt.removeprefix("map[string]")
            if value.get("type") == "array":
                L += [f"// Add{pascal(item)} appends targets to {prop}[key].", f"func (b *{builder}) Add{pascal(item)}(key string, values ...{elem.removeprefix('[]')}) *{builder} {{",
                      f"\tif b.g.{gfield} == nil {{", f"\t\tb.g.{gfield} = {gt}{{}}", "\t}", f"\tb.g.{gfield}[key] = append(b.g.{gfield}[key], values...)", "\treturn b", "}", ""]
            else:
                L += [f"// Set{pascal(item)} sets {prop}[key].", f"func (b *{builder}) Set{pascal(item)}(key string, value {elem}) *{builder} {{",
                      f"\tif b.g.{gfield} == nil {{", f"\t\tb.g.{gfield} = {gt}{{}}", "\t}", f"\tb.g.{gfield}[key] = value", "\treturn b", "}", ""]
        elif gt.startswith("*"):
            L += [f"// {pascal(prop)} sets {prop}.", f"func (b *{builder}) {pascal(prop)}(value {gt[1:]}) *{builder} {{", f"\tb.g.{gfield} = &value", "\treturn b", "}", ""]
        else:
            L += [f"// {pascal(prop)} sets {prop}.", f"func (b *{builder}) {pascal(prop)}(value {gt}) *{builder} {{", f"\tb.g.{gfield} = value", "\treturn b", "}", ""]
    node_ref = graph["properties"]["nodes"]["items"]["$ref"]
    node = T.defs[node_ref.removeprefix("#/$defs/")]
    ntype = T.ref_type(node_ref)[0]
    props, required = node["properties"], node.get("required", [])
    kind_prop = next(p for p, ps in props.items() if isinstance(ps.get("enum"), list))
    kind_field, kind_gt = T.fields[ntype][kind_prop]
    req_params = [p for p in required if p != kind_prop]
    for value in props[kind_prop]["enum"]:
        const = T.enum_consts[kind_gt.removeprefix("*")][value]
        L += [f"// Add{pascal(value)} appends a {value} node (AddNode sets its optional members).",
              f"func (b *{builder}) Add{pascal(value)}({', '.join(go_ident(p) for p in req_params)} string) *{builder} {{",
              f"\tkind := {const}",
              f"\treturn b.AddNode({ntype}{{{', '.join(f'{T.fields[ntype][p][0]}: {go_ident(p)}' for p in req_params)}, {kind_field}: &kind}})", "}", ""]
    L += ["// WorkflowStepOptions are the options of a workflow step node (Rust's WorkflowStepOptions); a nil option is not sent.",
          "type WorkflowStepOptions struct {", "\t// MaxVisits caps how often Rust visits the node.", "\tMaxVisits *int64 `json:\"max_visits,omitempty\"`",
          "\t// RequiresApproval makes the step wait for approval.", "\tRequiresApproval *bool `json:\"requires_approval,omitempty\"`",
          "\t// Compensate names the node whose handler compensates this step.", "\tCompensate *string `json:\"compensate,omitempty\"`",
          "\t// OutputKey is the state key that receives the step result.", "\tOutputKey *string `json:\"output_key,omitempty\"`", "}", ""]
    return L


def gen_host_entries(T, hc):
    """Step dispatch for the entry points whose callback is dispatched by name."""
    L = []
    graph = hc.entries["ish_ffi_workflow_graph_run"]
    step = hc.entries["ish_ffi_workflow_callback_step_run"]
    d = graph["dispatch"]
    field = pascal(d["registered_field"])
    missing = d["missing_handler_error"].replace("<name>", "%s")
    L += [
          "// stepHandlers serves every step request: a handler is chosen by name, falling back to fallback, and runs with the",
          "// step request's own context.",
          "func stepHandlers(handlers map[string]StepHandler, fallback StepHandler) kernelHandlers {",
          "\treturn kernelHandlers{\"*\": func(ctx context.Context, name, argumentsJSON string) (string, error) {", "\t\thandler := handlers[name]", "\t\tif handler == nil {", "\t\t\thandler = fallback", "\t\t}",
          "\t\tif handler == nil {", f'\t\t\treturn "", fmt.Errorf("{missing}", name)', "\t\t}",
          "\t\tvar input any", "\t\tif argumentsJSON != \"\" {", "\t\t\tif err := decodeJSON([]byte(argumentsJSON), &input); err != nil {", "\t\t\t\treturn \"\", err", "\t\t\t}", "\t\t}",
          "\t\tout, err := settle(ctx, handler.HandleStep(ctx, name, input), nil)", "\t\tif err != nil {", "\t\t\treturn \"\", err", "\t\t}",
          "\t\tencoded, err := encodeJSON(out)", "\t\tif err != nil {", '\t\t\treturn "", fmt.Errorf("workflow result is not JSON serializable: %w", err)', "\t\t}",
          "\t\treturn string(encoded), nil", "\t}}", "}", "",
          "// checkSteps rejects a step handler or fallback that is a nil func held in StepHandler: it is no handler.",
          "func checkSteps(handlers map[string]StepHandler, fallback StepHandler) error {",
          "\tfor _, handler := range handlers {", "\t\tif absent(handler) {", '\t\t\treturn nilHandler("handler")', "\t\t}", "\t}",
          "\tif wrappedNil(fallback) {", '\t\treturn nilHandler("fallback")', "\t}", "\treturn nil", "}", "",
          f"// WorkflowGraphRunHandlers runs a graph and serves its steps from handlers (by handler name) and fallback. Without a",
          f"// fallback the handler names are sent as {d['registered_field']!r} unless req already sets them, so Rust fails before running",
          f"// a step nobody can serve. Steps of fan-out nodes run concurrently; handlers must be safe for concurrent use. ctx",
          f"// reaches Rust's cancellation token: once it is cancelled Rust starts no further step and fails the run. Each handler",
          f"// runs with its step request's own context. When a handler's error fails the run, the returned *Error carries it as",
          f"// Cause (errors.Is / errors.As).",
          f"func (c *Client) WorkflowGraphRunHandlers(ctx context.Context, req {graph['req']}, handlers map[string]StepHandler, fallback StepHandler) (*{graph['resp']}, error) {{",
          "\tif err := checkSteps(handlers, fallback); err != nil {", "\t\treturn nil, err", "\t}",
          f"\tif fallback == nil && req.{field} == nil {{", f"\t\treq.{field} = make([]string, 0, len(handlers))", "\t\tfor name := range handlers {",
          f"\t\t\treq.{field} = append(req.{field}, name)", "\t\t}", "\t}",
          f"\treturn c.{raw_name(graph['base'])}(ctx, req, stepHandlers(handlers, fallback))", "}", "",
          "// WorkflowSequenceRunHandlers runs a workflow sequence and serves its steps from handlers (by handler name) and fallback; each handler",
          "// runs with its step request's own context, and ctx reaches Rust's cancellation token.",
          "func (c *Client) WorkflowSequenceRunHandlers(ctx context.Context, request any, handlers map[string]StepHandler, fallback StepHandler) (json.RawMessage, error) {",
          "\tif err := checkSteps(handlers, fallback); err != nil {", "\t\treturn nil, err", "\t}",
          f"\treturn c.{raw_name('WorkflowSequenceRun')}(ctx, request, stepHandlers(handlers, fallback))", "}", "",
          f"// WorkflowCallbackStepRunHandler runs one durable callback step; execute receives the step input. When execute's error",
          f"// fails the step, the returned *Error carries it as Cause (errors.Is / errors.As).",
          f"func (c *Client) WorkflowCallbackStepRunHandler(ctx context.Context, req {step['req']}, execute ExecutorHandler) (*{step['resp']}, error) {{",
          "\tif absent(execute) {", '\t\treturn nil, requiredHandler("execute handler")', "\t}",
          f"\treturn c.{raw_name(step['base'])}(ctx, req, stepHandlers(nil, stepOf(execute)))", "}", ""]
    return L


# Optional storage dispatch ops (host-callbacks.json "optional": true) -> (capability interface, method). The method is the
# dispatch row's, the same name every SDK uses.
OPTIONAL_STORAGE = {"query": ("StorageQuerier", "Query")}


def storage_types(T, spec):
    """(interface source, handler source) for the storage callback, from its request schema and dispatch table."""
    storage = spec["callbacks"]["storage"]
    defs = storage["request_schema"]["$defs"]
    branch = {}
    for ref in storage["request_schema"]["oneOf"]:
        d = defs[ref["$ref"].removeprefix("#/$defs/")]
        branch[d["properties"]["op"]["const"]] = d["properties"]

    def results(kind, args_sig):
        return {"record_or_null": ("(map[string]any, bool, error)", None), "record_or_nil": ("(map[string]any, error)", None),
                "ack": ("error", None), "bool": ("(bool, error)", None), "records": ("([]map[string]any, error)", None)}[kind][0]

    methods, optional = [], []
    for op, row in storage["dispatch"].items():
        props = branch[op]
        # an optional op (query pushdown) is a capability interface a connector may add, detected by type assertion
        iface, method = OPTIONAL_STORAGE[op] if row.get("optional") else ("StorageConnector", row["method"])
        params = ", ".join(f"{go_ident(a)} {go_param_type(T, props[a], 'Storage' + pascal(a))}" for a in row["args"])
        line = f"\t{method}({params}) {results(row['result'], params)}"
        (optional if row.get("optional") else methods).append((op, row, line, iface, method))
    L = ["// StorageConnector is the host side of a Rust persistence handle: flat JSON records addressed by collection and key.",
         "// PutIf must be an atomic compare-and-swap on the record's integer \"revision\". Opened in scan mode, Rust applies",
         "// filters, ordering and limits to what Scan returns. Records, filters and step arguments keep exact numbers",
         "// (json.Number).", "type StorageConnector interface {"]
    L += [line for _, _, line, _, _ in methods] + ["}", ""]
    for op, row, line, iface, method in optional:
        L += [f"// {iface} is an optional StorageConnector capability. OpenStorageConnector opens a connector that implements it",
              f"// with pushdown (scan_mode false, unless the request asks for scan mode): Rust then sends each {op!r} with its",
              f"// filters (dotted path to expected value, all must match), ordering and limit to {method} instead of calling Scan.",
              f"type {iface} interface {{", line, "}", ""]
    adapter = storage["workflow_adapter_methods"]
    L += ["// WorkflowStepStore serves durable workflow step persistence (requests with op \"workflow_adapter\"); it supplies storage, never policy.",
          "type WorkflowStepStore interface {"]
    for method, row in adapter.items():
        res = {"record_or_nil": "(map[string]any, error)", "bool": "(bool, error)", "ack": "error"}[row["result"]]
        L.append(f"\t{row['method']}(request map[string]any) {res}")
    L += ["}", ""]
    L += async_storage_types(T, storage, branch, methods, optional, adapter)

    # handler
    H = ["// storageHandlers serve Rust's storage requests (\"__ish_storage\") with a connector or a workflow step store.",
         "func storageHandlers(connector StorageConnector, steps WorkflowStepStore) kernelHandlers {",
         "\treturn kernelHandlers{\"__ish_storage\": jsonHandler(func(_ context.Context, request map[string]any) (any, error) {",
         "\t\tswitch storageString(request, \"op\") {"]
    extract = {"string": "storageString(request, %s)", "map[string]any": "storageRecord(request, %s)", "*uint64": "storageUint(request, %s)",
               "*string": "storageOptString(request, %s)", "bool": "storageBool(request, %s)"}
    for op, row, _, iface, method in methods + optional:
        args = []
        for a in row["args"]:
            gt = go_param_type(T, branch[op][a], "x")
            args.append(extract[gt] % json.dumps(a))
        H += [f"\t\tcase {json.dumps(op)}:"]
        call = f"connector.{method}({', '.join(args)})"
        if row.get("optional"):
            H += [f"\t\t\tquerier, ok := connector.({iface})", "\t\t\tif !ok {", f'\t\t\t\treturn nil, errors.New("the connector does not implement {iface}")', "\t\t\t}"]
            call = f"querier.{method}({', '.join(args)})"
        if row["result"] == "record_or_null":
            H += [f"\t\t\trecord, found, err := {call}", "\t\t\tif err != nil || !found {", "\t\t\t\treturn nil, err", "\t\t\t}", "\t\t\treturn record, nil"]
        elif row["result"] == "ack":
            H += [f"\t\t\treturn nil, {call}"]
        elif row["result"] == "records":
            H += [f"\t\t\trows, err := {call}", "\t\t\tif err != nil || rows != nil {", "\t\t\t\treturn rows, err", "\t\t\t}", "\t\t\treturn []map[string]any{}, nil"]
        else:
            H += [f"\t\t\treturn {call}"]
    H += ['\t\tcase "workflow_adapter":', "\t\t\tif steps == nil {", '\t\t\t\treturn nil, errors.New("no WorkflowStepStore is registered for this handle")', "\t\t\t}",
          '\t\t\targuments := storageRecord(request, "arguments")', '\t\t\tswitch storageString(request, "method") {']
    for method, row in adapter.items():
        H += [f"\t\t\tcase {json.dumps(method)}:"]
        if row["result"] == "ack":
            H += [f"\t\t\t\treturn nil, steps.{row['method']}(arguments)"]
        else:
            H += [f"\t\t\t\treturn steps.{row['method']}(arguments)"]
    H += ["\t\t\t}", '\t\t\treturn nil, fmt.Errorf("unknown workflow persistence callback %q", storageString(request, "method"))',
          "\t\t}", '\t\treturn nil, fmt.Errorf("unknown storage connector operation %q", storageString(request, "op"))', "\t})}", "}", ""]
    return L, H


ASYNC_RESULTS = {"record_or_null": "map[string]any", "record_or_nil": "map[string]any", "ack": "any", "bool": "bool",
                 "records": "[]map[string]any"}


def async_storage_types(T, storage, branch, methods, optional, adapter):
    """The asynchronous forms of StorageConnector, its optional capabilities and WorkflowStepStore (each method returns
    at once with a future; a nil record of record_or_null is not found), and the adapters that await them: Rust's
    storage requests come to a retained handler, which serves no blocking call."""
    L = []

    def sig(op, row, method):
        params = ", ".join(f"{go_ident(a)} {go_param_type(T, branch[op][a], 'Storage' + pascal(a))}" for a in row["args"])
        names = ", ".join(go_ident(a) for a in row["args"])
        return params, names

    def adapt(kind, call):
        if kind == "record_or_null":
            return ["\trecord, err := " + call + ".Wait()", "\treturn record, record != nil, err"]
        if kind == "ack":
            return ["\t_, err := " + call + ".Wait()", "\treturn err"]
        return ["\treturn " + call + ".Wait()"]

    def result(kind):
        return {"record_or_null": "(map[string]any, bool, error)", "record_or_nil": "(map[string]any, error)", "ack": "error",
                "bool": "(bool, error)", "records": "([]map[string]any, error)"}[kind]

    L += ["// AsyncStorageConnector is the asynchronous form of StorageConnector: each method returns at once with a future",
          "// (a nil record from GetAsync is not found). OpenStorageConnectorAsync opens it.", "type AsyncStorageConnector interface {"]
    for op, row, _, _, method in methods:
        params, _ = sig(op, row, method)
        L.append(f"\t{method}Async({params}) *Future[{ASYNC_RESULTS[row['result']]}]")
    L += ["}", ""]
    for op, row, _, iface, method in optional:
        params, _ = sig(op, row, method)
        L += [f"// Async{iface} is the asynchronous form of {iface}, an optional AsyncStorageConnector capability.",
              f"type Async{iface} interface {{", f"\t{method}Async({params}) *Future[{ASYNC_RESULTS[row['result']]}]", "}", ""]
    L += ["// AsyncWorkflowStepStore is the asynchronous form of WorkflowStepStore.", "type AsyncWorkflowStepStore interface {"]
    for _, row in adapter.items():
        L.append(f"\t{row['method']}Async(request map[string]any) *Future[{ASYNC_RESULTS[row['result']]}]")
    L += ["}", "", "// awaitConnector serves an AsyncStorageConnector as a StorageConnector, awaiting each future.",
          "type awaitConnector struct{ a AsyncStorageConnector }", ""]
    for op, row, _, _, method in methods:
        params, names = sig(op, row, method)
        L += [f"func (c awaitConnector) {method}({params}) {result(row['result'])} {{"] + adapt(row["result"], f"c.a.{method}Async({names})") + ["}", ""]
    for op, row, _, iface, method in optional:
        params, names = sig(op, row, method)
        L += [f"// awaitQuerier also serves Async{iface}.", f"type awaitQuerier struct{{ awaitConnector }}", "",
              f"func (c awaitQuerier) {method}({params}) {result(row['result'])} {{"]
        L += adapt(row["result"], f"c.a.(Async{iface}).{method}Async({names})") + ["}", ""]
    L += ["// awaitSteps serves an AsyncWorkflowStepStore as a WorkflowStepStore, awaiting each future.",
          "type awaitSteps struct{ a AsyncWorkflowStepStore }", ""]
    for _, row in adapter.items():
        r = {"record_or_nil": "(map[string]any, error)", "bool": "(bool, error)", "ack": "error"}[row["result"]]
        L += [f"func (s awaitSteps) {row['method']}(request map[string]any) {r} {{"] + adapt(row["result"], f"s.a.{row['method']}Async(request)") + ["}", ""]
    return L


STORAGE_HELPERS = '''\
func storageString(request map[string]any, name string) string {
	value, _ := request[name].(string)
	return value
}

func storageOptString(request map[string]any, name string) *string {
	if value, ok := request[name].(string); ok {
		return &value
	}
	return nil
}

func storageBool(request map[string]any, name string) bool {
	value, _ := request[name].(bool)
	return value
}

// storageRecord returns an object of the request as decoded: numbers are exact json.Number values.
func storageRecord(request map[string]any, name string) map[string]any {
	value, _ := request[name].(map[string]any)
	return value
}

func storageUint(request map[string]any, name string) *uint64 {
	number, ok := request[name].(json.Number)
	if !ok {
		return nil
	}
	value, err := strconv.ParseUint(number.String(), 10, 64)
	if err != nil {
		return nil
	}
	return &value
}
'''


def gen_connector_open(T, hc, spec):
    entry = hc.entries["ish_ffi_persistence_open_connector"]
    req, resp, base = entry["req"], entry["resp"], entry["base"]
    queriers = [iface for iface, _ in OPTIONAL_STORAGE.values()]
    L = [f"// OpenStorageConnector opens a Rust persistence handle backed by a host connector (ish_ffi_persistence_open_connector).",
         f"// A connector that implements only StorageConnector (or a request with ScanMode true) is opened in scan mode: Rust",
         f"// applies filters, ordering and limits to what Scan returns. A connector that also implements {' / '.join(queriers)} gets",
         f"// the filters, ordering and limit pushed down. Closing the returned store releases the connector. The methods the",
         f"// connector implements are host facts; Rust decides between pushdown and scan mode.",
         f"func (c *Client) OpenStorageConnector(ctx context.Context, req {req}, connector StorageConnector) (*PersistenceStore, error) {{"]
    L += [f"\t_, is{q} := connector.({q})" for q in queriers]
    L += [f"\treq.ConnectorQuery = ref({' && '.join(f'is{q}' for q in queriers)})", "\treq.ConnectorScan = ref(connector != nil)",
         f"\tout, err := c.{camel(base)}(req, storageHandlers(connector, nil))",
         "\tif err != nil {", "\t\treturn nil, err", "\t}",
         "\treturn &PersistenceStore{c: c, Handle: out.Handle}, nil", "}", "",
         f"// OpenWorkflowStepStore registers a WorkflowStepStore as a handle for ish_ffi_workflow_callback_step_run.",
         f"func (c *Client) OpenWorkflowStepStore(ctx context.Context, steps WorkflowStepStore) (*PersistenceStore, error) {{",
         "\tif steps == nil {", '\t\treturn nil, &Error{message: "WorkflowStepStore is required"}', "\t}",
         f"\tout, err := c.{camel(base)}({req}{{WorkflowAdapter: ref(true)}}, storageHandlers(nil, steps))",
         "\tif err != nil {", "\t\treturn nil, err", "\t}",
         "\treturn &PersistenceStore{c: c, Handle: out.Handle}, nil", "}", "",
         "// OpenStorageConnectorAsync opens an AsyncStorageConnector, as OpenStorageConnector (Rust awaits each future: the",
         "// connector serves no blocking call).",
         f"func (c *Client) OpenStorageConnectorAsync(ctx context.Context, req {req}, connector AsyncStorageConnector) (*PersistenceStore, error) {{",
         "\tif connector == nil {", '\t\treturn nil, &Error{message: "AsyncStorageConnector is required"}', "\t}",
         "\tvar sync StorageConnector = awaitConnector{connector}"]
    L += [f"\tif _, ok := connector.(Async{q}); ok {{" for q in queriers][:1] + ["\t\tsync = awaitQuerier{awaitConnector{connector}}", "\t}"]
    L += ["\treturn c.OpenStorageConnector(ctx, req, sync)", "}", "",
         "// OpenWorkflowStepStoreAsync registers an AsyncWorkflowStepStore, as OpenWorkflowStepStore.",
         "func (c *Client) OpenWorkflowStepStoreAsync(ctx context.Context, steps AsyncWorkflowStepStore) (*PersistenceStore, error) {",
         "\tif steps == nil {", '\t\treturn nil, &Error{message: "AsyncWorkflowStepStore is required"}', "\t}",
         "\treturn c.OpenWorkflowStepStore(ctx, awaitSteps{steps})", "}", ""]
    return L


def gen_workflow_file(T, hc, spec):
    entry = hc.entries["ish_ffi_workflow_graph_run"]
    iface, handler = storage_types(T, spec)
    body = []
    body += gen_unions(T)
    body += gen_graph_builder(T, spec["entry_points"]["ish_ffi_workflow_graph_run"])
    body += gen_host_entries(T, hc)
    body += iface + handler + STORAGE_HELPERS.splitlines() + [""]
    body += gen_connector_open(T, hc, spec)
    head = [BANNER, "", "package ish", "", "import (", '\t"context"', '\t"encoding/json"', '\t"errors"', '\t"fmt"', '\t"strconv"', ")", "",
            "// Generated from crates/ish-core/schemas/host-callbacks.json and the workflow graph schema of operation-schemas.json.",
            "", "func ref[T any](v T) *T { return &v }", ""]
    return "\n".join(head + body).rstrip("\n") + "\n"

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

ERROR_JSON_TYPES = {"string": "string", "integer": "int64", "number": "float64", "boolean": "bool", "object": "map[string]any", "array": "[]any"}


def go_error_field(name: str) -> str:
    field = pascal(name)
    return field[:-2] + "ID" if field.endswith("Id") else field


def go_json_type(schema) -> str:
    kinds = schema.get("type")
    if isinstance(kinds, list):
        kinds = [k for k in kinds if k != "null"]
        kinds = kinds[0] if len(kinds) == 1 else None
    return ERROR_JSON_TYPES.get(kinds, "any")


def gen_errors_go(spec) -> str:
    """One sentinel and one typed error per canonical SurfaceSpec error type. The error every call returns stays *Error;
    its Is and As methods map the envelope code to the sentinel and fill a typed view of the details."""
    surface = spec.surface
    callback = surface.callback_details
    L = [BANNER, "", "package ish", "", "import (", '\t"encoding/json"', '\t"errors"', "", f'\t"{MODULE}/native"', ")", "",
         "// The sentinels of the typed errors of sdks/generator/surface/surface.json + crates/ish-core/schemas/error-codes.json: errors.Is(err, ErrBudgetExceeded) is",
         "// true for an *Error whose code has the BudgetExceeded type.", "var ("]
    for rec in surface.error_records:
        name = rec.stem
        words = re.sub(r"(?<=[a-z])(?=[A-Z])", " ", name).lower()
        L += [f"\t// Err{name} is the sentinel of the {', '.join(rec.codes)} code{'s' if len(rec.codes) > 1 else ''}.",
              f'\tErr{name} = errors.New("ish: {words}")']
    L += [")", "", "// errorTypes maps each error code to the sentinel of its type.", "var errorTypes = map[string]error{"]
    code_pairs = [(c, rec.stem) for rec in surface.error_records for c in rec.codes]
    w = max(len(c) for c, _ in code_pairs) + 3
    L += [f"\t{(chr(34) + c + chr(34) + ':').ljust(w)} Err{stem}," for c, stem in code_pairs]
    L += ["}", "", "// errorTypeNames maps each error code to the name of its typed error.", "var errorTypeNames = map[string]string{"]
    L += [f"\t{(chr(34) + c + chr(34) + ':').ljust(w)} \"{stem}Error\"," for c, stem in code_pairs]
    L += ["}", "",
          "func init() { native.Typed = typedReport }", "",
          "// typedReport is what a host callback that returns a typed ISH error reports to Rust (native.Report): the name of",
          "// its typed error (Error for no catalogued code), its code and its details.",
          "func typedReport(err error) (string, string, json.RawMessage, bool) {",
          "\tvar typed interface {", "\t\tfailureReport() (string, string, json.RawMessage)", "\t}",
          "\tif !errors.As(err, &typed) {", '\t\treturn "", "", nil, false', "\t}",
          "\tname, code, details := typed.failureReport()", "\treturn name, code, details, true", "}", "",
          "func (e *Error) failureReport() (string, string, json.RawMessage) {",
          "\tif name, ok := errorTypeNames[e.Code]; ok {", "\t\treturn name, e.Code, e.Details", "\t}",
          '\treturn "Error", e.Code, e.Details', "}", "",
          "// NewError creates the error a host raises: message, code, details (serialized to JSON) and the error that caused it.",
          "func NewError(message, code string, details map[string]any, cause error) *Error {",
          "\te := &Error{message: message, Code: code, cause: cause}", "\tif details != nil {", "\t\te.Details, _ = encodeJSON(details)", "\t}",
          "\treturn e", "}", "",
          "func (e *Error) detail(name string) json.RawMessage {", "\tvar members map[string]json.RawMessage",
          "\tif json.Unmarshal(e.Details, &members) != nil {", "\t\treturn nil", "\t}", "\treturn members[name]", "}", ""]
    for name, schema in callback.items():
        gt = "uint64" if name == "callback_id" else go_json_type(schema)
        doc = schema.get("description") or f"details.{name}"
        L += [f"// {go_error_field(name)}: {doc} (zero when absent).",
              f"func (e *Error) {go_error_field(name)}() {gt} {{", f"\tvar value {gt}",
              f'\t_ = json.Unmarshal(e.detail("{name}"), &value)', "\treturn value", "}", ""]
    L += ["// Is reports whether target is the sentinel of the type of the error's code (ErrBudgetExceeded for budget_exceeded).",
          "func (e *Error) Is(target error) bool { return target != nil && errorTypes[e.Code] == target }", "",
          "// As fills a **<Type>Error target (for example **BudgetExceededError) with the typed view of the error when its code",
          "// has that type.", "func (e *Error) As(target any) bool {", "\tswitch t := target.(type) {"]
    for rec in surface.error_records:
        name = rec.stem
        L += [f"\tcase **{name}Error:", f"\t\treturn errorAs(e, Err{name}, t, &{name}Error{{err: e}})"]
    L += ["\t}", "\treturn false", "}", "",
          "func errorAs[T any](e *Error, sentinel error, target **T, view *T) bool {", "\tif errorTypes[e.Code] != sentinel {", "\t\treturn false", "\t}",
          "\tif len(e.Details) > 0 {", "\t\t_ = decodeJSON(e.Details, view) // a member of an unexpected type stays zero", "\t}",
          "\t*target = view", "\treturn true", "}", ""]
    for rec in surface.error_records:
        name = rec.stem
        members = list(rec.details.items()) + [(k, v) for k, v in callback.items() if k not in rec.details]
        # callback_id is the kernel's uint64 failure id; a detail named like a member of the error is Detail<Name>
        fields = [("Detail" + go_error_field(k) if k in ("message", "code", "details", "cause") else go_error_field(k),
                   "uint64" if k == "callback_id" else go_json_type(v), k) for k, v in members]
        fields.append(("err", "*Error", "-"))
        fw = max(len(f) for f, _, _ in fields)
        tw = max(len(t) for _, t, _ in fields)
        codes = ", ".join(rec.codes)
        code = rec.codes[0]
        L += [f"// {name}Error is the typed view of an *Error with code {codes}: errors.As(err, &target) fills it",
              "// from the envelope's details; Unwrap returns the *Error it was read from."]
        L += [f"type {name}Error struct {{"]
        L += [f'\t{f.ljust(fw)} {t.ljust(tw)} `json:"{j}"`' for f, t, j in fields]
        L += ["}", "",
              f"// New{name}Error creates the error a host raises: a host callback that returns it fails with code {code}, message,",
              "// details and cause (Rust classifies the failure).",
              f"func New{name}Error(message string, details map[string]any, cause error) *{name}Error {{",
              f"\tview := &{name}Error{{err: NewError(message, \"{code}\", details, cause)}}",
              "\tif len(view.err.Details) > 0 {", "\t\t_ = decodeJSON(view.err.Details, view)", "\t}", "\treturn view", "}", "",
              f"// Code is the error's code ({code} for a view built by hand).",
              f"func (e *{name}Error) Code() string {{", "\tif e.err == nil {", f'\t\treturn "{code}"', "\t}", "\treturn e.err.Code", "}", "",
              "// Details is the error's details (the view's fields for a view built by hand).",
              f"func (e *{name}Error) Details() json.RawMessage {{", "\tif e.err == nil {", "\t\tdetails, _ := encodeJSON(e)", "\t\treturn details", "\t}",
              "\treturn e.err.Details", "}", "",
              f"func (e *{name}Error) Error() string {{", "\tif e.err == nil {", f"\t\treturn Err{name}.Error()", "\t}", "\treturn e.err.Error()", "}", "",
              f"func (e *{name}Error) failureReport() (string, string, json.RawMessage) {{",
              f"\treturn \"{name}Error\", e.Code(), e.Details()", "}", "",
              "// Unwrap returns the *Error the view was read from (nil for a view built by hand).",
              f"func (e *{name}Error) Unwrap() error {{", "\tif e.err == nil {", "\t\treturn nil", "\t}", "\treturn e.err", "}", "",
              f"// Is reports whether target is Err{name}.",
              f"func (e *{name}Error) Is(target error) bool {{", f"\treturn target == Err{name}", "}", ""]
    return "\n".join(L)



# Calls that serve host handlers, by receiver type: each gets an Async form (the naming rule of every SDK: the bare name
# blocks and serves its handlers synchronously, the Async form returns a *Future and awaits its handlers' futures).
ASYNC_CALLS = {
    "Client": ["CallWithHandlers", "TransactionalSideEffectRun", "WorkflowCallbackStepRun", "WorkflowGraphRun",
               "WorkflowSequenceRun", "AcpServeRpc", "A2aMessageSend", "DataPolicyEngineCheck", "DataPolicyEngineSanitize",
               "DataPolicyEngineUnmask", "McpServerHandle", "McpServerServeStdio", "WorkflowGraphRunHandlers", "WorkflowSequenceRunHandlers",
               "WorkflowCallbackStepRunHandler"],
    "DataPlanePolicy": ["CheckWithEngine", "SanitizeWithEngine", "UnmaskWithEngine"],
    "DurableWorkflow": ["RunHostStep", "Run"],
    "TransactionalSideEffect": ["Execute"],
    "McpServer": ["HandleRequest", "ServeStdio"],
    "A2ARouter": ["Send", "Request"],
    "ACPServer": ["HandleRPC"],
}


def split_params(text):
    parts, depth, cur = [], 0, ""
    for ch in text:
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip():
        parts.append(cur.strip())
    return parts


def add_async_forms(files):
    """Append the Async form of every ASYNC_CALLS method to the file that declares it."""
    import re
    found = set()
    for path in sorted(files):
        if not (path.startswith("ish/") and path.endswith(".go")):
            continue
        extra = []
        for line in files[path].splitlines():
            m = re.match(r"^func \((\w+) \*(\w+)\) (\w+)\(ctx context\.Context, (.*)\) \((.+), error\) \{$", line)
            if not m or m.group(3) not in ASYNC_CALLS.get(m.group(2), ()):
                continue
            recv, typ, name, params, result = m.groups()
            names = [p.split()[0] for p in split_params(params)]
            found.add((typ, name))
            extra += [f"// {name}Async is the asynchronous form of {name}: it returns at once with the future of its result,",
                      "// and the futures its handlers return are awaited (see settle). Cancel ctx to cancel the call.",
                      f"func ({recv} *{typ}) {name}Async(ctx context.Context, {params}) *Future[{result}] {{",
                      "\tctx = asyncCall(ctx)",
                      f"\treturn Go(func() ({result}, error) {{", f"\t\treturn {recv}.{name}(ctx, {', '.join(names)})", "\t})", "}", ""]
        if extra:
            files[path] = files[path].rstrip("\n") + "\n\n" + "\n".join(extra)
    missing = {(t, n) for t, ns in ASYNC_CALLS.items() for n in ns} - found
    if missing:
        raise SystemExit(f"Go: calls without an Async form (signature not found): {sorted(missing)}")


def render(spec):
    ops_doc, ops, schemas = spec.ops_doc, spec.ops, spec.schemas
    files = {}

    h, c, plain = gen_native(spec.header_text)
    files["native/bridge.h"] = h + "\n"
    files["native/bridge.c"] = c + "\n"
    files["native/ish.h"] = spec.header_text
    files["native/library_gen.go"] = native_library.go(BANNER)
    files["native/marshal_gen.go"] = native_library.go_marshal(BANNER)
    files["native/native.go"] = gen_native_go(plain, ops_doc["abi_version"]["major"], ops_doc["abi_version"]["minor"]).rstrip("\n") + "\n"

    T, methods, consts, needs, typed = gen_ops(ops, schemas, ops_doc, spec.host_ops)
    host_spec = spec.host
    hc = host_entry_types(T, host_spec)

    files["ish/runtime_gen.go"] = RUNTIME_GO
    files["ish/errors_gen.go"] = gen_errors_go(spec)
    ew = max(len(n) for _, n, _ in ENVELOPE_ERROR_FIELDS)
    go_name = {"Message": "message"}  # Rust's message is read through Error()
    error_fields = "\n".join(f"\t{go_name.get(n, n).ljust(ew)} {t}" for _, n, t in ENVELOPE_ERROR_FIELDS)
    dw = max(ew, len("Data"))
    tw = max(max(len(t) for _, _, t in ENVELOPE_ERROR_FIELDS), len("json.RawMessage"))
    envelope_decl = "\n".join(
        [f'\t\t{"OK".ljust(dw)} {"bool".ljust(tw)} `json:"ok"`', f'\t\t{"Data".ljust(dw)} {"json.RawMessage".ljust(tw)} `json:"data"`']
        + [f'\t\t{n.ljust(dw)} {t.ljust(tw)} `json:"{j}"`' for j, n, t in ENVELOPE_ERROR_FIELDS])
    envelope_assign = ", ".join(f"{go_name.get(n, n)}: env.{n}" for _, n, _ in ENVELOPE_ERROR_FIELDS)
    files["ish/client_gen.go"] = CLIENT_GO.format(
        banner=BANNER, module=MODULE, error_fields=error_fields, envelope_decl=envelope_decl, envelope_assign=envelope_assign,
        close_op=HANDLE_CLOSE_OP, close_pn=pascal(HANDLE_CLOSE_OP))
    width = max(len(n) for n, _ in consts)
    cl = [BANNER, "", "package ish", "", "// Operation names exposed by the Rust core ABI.", "const ("]
    cl += [f'\t{n.ljust(width)} = "{o}"' for n, o in consts]
    cl += [")", "", "// allOperations lists every Rust ABI operation.", "var allOperations = []string{"]
    cl += [f"\t{n}," for n, _ in consts]
    cl += ["}", "", "// needsSchema lists operations whose request/response Rust has not yet specified; their methods are untyped.",
           "var needsSchema = []string{}" if not needs else "var needsSchema = []string{"]
    cl += [f"\t{'Op' + pascal(o)}," for o in needs]
    cl += ([] if not needs else ["}"]) + [""]
    files["ish/ops_const_gen.go"] = "\n".join(cl)
    # encoding/json is only needed by the untyped (NEEDS SCHEMA) methods; Go rejects an unused import.
    json_import = ['import (', '\t"context"', '\t"encoding/json"', ')', ""] if needs else ['import "context"', ""]
    files["ish/ops_gen.go"] = "\n".join([BANNER, "", "package ish", ""] + json_import + methods)
    reg = [BANNER, "", "package ish", "", "// RequestTypes maps each operation an SDK exposes (not the rust_internal ones) to a constructor for its request struct.",
           "var RequestTypes = map[string]func() any{"]
    kw = max(len(op) for op in typed if op not in RUST_INTERNAL) + 3
    reg += [f'\t{(chr(34) + op + chr(34) + ":").ljust(kw)} func() any {{ return &{rq}{{}} }},' for op, (rq, _) in sorted(typed.items()) if op not in RUST_INTERNAL]
    reg += ["}", "", "// ResponseTypes maps each operation an SDK exposes (not the rust_internal ones) to a constructor for its response struct.",
            "var ResponseTypes = map[string]func() any{"]
    reg += [f'\t{(chr(34) + op + chr(34) + ":").ljust(kw)} func() any {{ return &{rs}{{}} }},' for op, (_, rs) in sorted(typed.items()) if op not in RUST_INTERNAL]
    reg += ["}", ""]
    files["ish/registry_gen.go"] = "\n".join(reg)
    files["ish/facades_gen.go"] = gen_facades(spec.facades, schemas, typed, T, hc).rstrip("\n") + "\n"
    files["ish/functions_gen.go"] = gen_functions(spec, typed, T).rstrip("\n") + "\n"
    files["ish/callbacks_gen.go"] = gen_entries_go(hc).rstrip("\n") + "\n"
    files["ish/workflow_gen.go"] = gen_workflow_file(T, hc, host_spec)
    files["ish/host_gen.go"] = go_host.render(spec, T, typed).rstrip("\n") + "\n"
    files["NEEDS_SCHEMA.txt"] = (
        f"# {len(needs)} of {len(ops)} operations have no request/response schema in\n"
        "# crates/ish-core/schemas/operation-schemas.json; their generated methods take map[string]any\n"
        "# and return json.RawMessage. Generated by sdks/generator/generate.py.\n" + "\n".join(needs) + "\n")
    tdir = Path(__file__).resolve().parent / "go_templates"
    abi = ops_doc["abi_version"]
    persistence_name, _ = host_persistence(T, host_spec)
    agent_skip = {"tools", "workflows", "subagents", "host_persistence"}
    agent_wire_fields = [(gf, gt) for prop, (gf, gt) in sorted(T.fields["AgentRunRequest"].items()) if prop not in agent_skip]
    agent_wire_fields.append(("Extra", "map[string]any"))
    field_lines = "\n".join(f"\t{gf} {gt}" for gf, gt in agent_wire_fields)
    key_width = max(len(gf) for gf, _ in agent_wire_fields) + 1
    wire_lines = "\n".join(f"\t\t{(gf + ':').ljust(key_width)} r.{gf}," for gf, _ in agent_wire_fields)
    files["ish/agent_gen.go"] = (tdir / "agent.go.tmpl").read_text().replace("@@BANNER@@", BANNER).replace("@@HANDLER_TYPES@@", gen_handler_types()).replace("@@MODEL_TYPES@@", callbacks.go_model_types()).replace("@@DELEGATION_SCOPE@@", callbacks.go_delegation_scope()).replace(
        "@@HOST_SUBAGENT@@", host_subagent_name(host_spec)).replace("@@HOST_PERSISTENCE@@", persistence_name).replace(
        "@@AGENT_REQUEST_FIELDS@@", field_lines).replace("@@AGENT_REQUEST_WIRE@@", wire_lines)
    files["ish/agent_gen.go"] = align_struct_fields(files["ish/agent_gen.go"], "AgentRequest")
    files["ish/sandboxes_gen.go"] = sandboxes.go(spec, BANNER)
    files["ish/module_items_gen.go"] = module_items.go(spec, BANNER)
    files["ish/runner_gen.go"] = runner.go(spec, T, BANNER)
    for struct in ("AgentResult", "RunnerOptions", "RunnerRunRequest", "Runner"):
        files["ish/runner_gen.go"] = align_struct_fields(files["ish/runner_gen.go"], struct)
    files["ish/subagents_gen.go"] = (tdir / "subagents.go.tmpl").read_text().replace("@@BANNER@@", BANNER)
    files["ish/streams_gen.go"] = (tdir / "streams.go.tmpl").read_text().replace("@@BANNER@@", BANNER)
    files["ish/fleet_gen.go"] = (tdir / "fleet.go.tmpl").read_text().replace("@@BANNER@@", BANNER)
    srv = spec.server
    server = (tdir / "server.go.tmpl").read_text().replace("@@BANNER@@", BANNER).replace(
        "@@APPROVAL_KEY@@", srv["approval_key"])
    for role, name in srv["roles"].items():
        server = server.replace("@@" + role.upper() + "@@", name)
    files["ish/server_gen.go"] = server
    files["README.md"] = (tdir / "README.md.tmpl").read_text().replace("@@MODULE@@", MODULE).replace(
        "@@ABI_MAJOR@@", str(abi["major"])).replace("@@ABI_MINOR@@", str(abi["minor"]))
    # The public-API inventory (sdks/conformance/public_api_inventory.py) runs this probe over the package directory.
    files["internal/apiprobe/main.go"] = BANNER + "\n\n" + (tdir / "apiprobe.go.tmpl").read_text()
    files["go.mod"] = f"module {MODULE}\n\ngo 1.26\n"
    # last: emitting the facades, entry points and workflow file may add types
    raw_import = ['import "encoding/json"', ""] if T.uses_raw_json else []
    files["ish/types_gen.go"] = "\n".join([BANNER, "", "package ish", ""] + raw_import + T.out)
    add_async_forms(files)
    # Operation names are the client's own: unexported (callers use the typed methods, or Invoke with the name).
    names = {n for n, _ in consts}
    unexport = lambda text: re.sub(r"\bOp([A-Z]\w*)\b", lambda m: "op" + m.group(1) if m.group(0) in names else m.group(0), text)
    # handle.close is the HandleClose operation method; closeHandle is the facades' own shorthand for it.
    unexport_ops = unexport
    unexport = lambda text: re.sub(r"(\.|\) )CloseHandle\(", r"\1closeHandle(", unexport_ops(text))
    # A comment directly after a closing brace is separated from it by a blank line (gofmt).
    spaced = lambda text: re.sub(r"\}\n(// schema-derived:end)", r"}\n\n\1", text)
    return {k: (spaced(with_json_import(unexport(v))) if k.startswith("ish/") and k.endswith(".go") else v) for k, v in files.items()}


def align_struct_fields(text, struct):
    """gofmt's layout of one struct: the field types of each run of consecutive fields start in one column."""
    start = text.index(f"type {struct} struct {{\n") + len(f"type {struct} struct {{\n")
    end = text.index("\n}\n", start)
    out, run = [], []

    def flush():
        width = max((len(name) for name, _ in run), default=0)
        out.extend(f"\t{name.ljust(width)} {rest}" for name, rest in run)
        run.clear()

    for line in text[start:end].split("\n"):
        m = re.fullmatch(r"\t(\w+)\s+(\S.*)", line)
        if m and not line.lstrip().startswith("//"):
            run.append((m.group(1), m.group(2)))
            continue
        flush()
        out.append(line)
    flush()
    return text[:start] + "\n".join(out) + text[end:]


def with_json_import(text):
    """A file that spells json.RawMessage (a non-object response) imports encoding/json."""
    if "json.RawMessage" not in text or '"encoding/json"' in text:
        return text
    m = re.search(r'\nimport \(\n((?:\t"[^"]+"\n)+)\)\n', text)
    if m:
        block = "".join(sorted(m.group(1).splitlines(keepends=True) + ['\t"encoding/json"\n']))
        return text[:m.start(1)] + block + text[m.end(1):]
    if "\nimport \"" in text:
        return re.sub(r'\nimport ("[^"]+")\n', lambda m: "\nimport (\n\t" + "\n\t".join(sorted([m.group(1), '"encoding/json"'])) + "\n)\n",
                      text, count=1)
    return text.replace("\npackage ish\n", '\npackage ish\n\nimport "encoding/json"\n', 1)


def gen_handler_types() -> str:
    """The handler interfaces and their blocking/async func types, from surface_spec.HANDLER_RECORDS (one naming rule:
    surface_spec.go_handler_names)."""
    out = []
    for rec in surface_spec.HANDLER_RECORDS:
        n = surface_spec.go_handler_names(rec["name"])
        params = rec["params"]
        names = ", ".join(p.split()[0] for p in params.split(", "))
        pascal = surface_spec.to_pascal(rec["name"])
        result = rec["result"]
        blocking_result = f"({result}, error)" if result else "error"
        call = f"f({names})"
        body = f"v, err := {call}\n\treturn resolved[any](v, err)" if result else f"return resolved[any](nil, {call})"
        out += [
            f"// {n['interface']} {rec['doc']}",
            f"// It is implemented by {n['blocking']} (blocking) and {n['async']} (asynchronous): a call accepts either. Its method",
            "// returns the handler's future, an already resolved one for a blocking handler; an asynchronous call awaits it, a",
            "// blocking call rejects it while still pending (see settle).",
            f"type {n['interface']} interface {{",
            f"\t{n['method']}({params}) *Future[any]",
            "}", "",
            f"// {n['blocking']} is the blocking {pascal} handler; pass a func literal as {n['blocking']}(func...).",
            f"type {n['blocking']} func({params}) {blocking_result}", "",
            f"// {n['method']} runs the handler and returns its resolved future.",
            f"func (f {n['blocking']}) {n['method']}({params}) *Future[any] {{", f"\t{body}", "}", "",
            f"// {n['async']} is the asynchronous {pascal} handler: it returns at once with the future of its result.",
            f"type {n['async']} func({params}) *Future[any]", "",
            f"// {n['method']} returns the handler's future.",
            f"func (f {n['async']}) {n['method']}({params}) *Future[any] {{", f"\treturn f({names})", "}", ""]
    return "\n".join(out)

"""Go emission of the errors namespace (`ish/errors`): the base error, one class per catalogue class with its typed details as the
property `Details`, and the registry that turns a code into its class. The runtime raises through `core.Raise`, which this package sets."""

from __future__ import annotations

import json
import sys
from pathlib import Path

from go_util import BANNER, doc, pascal_words

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library  # noqa: E402

IMPORT = "github.com/ish-harness/ish-harness/sdks/go"

SCALAR_TYPES = {"string": "string", "integer": "int64", "number": "float64", "boolean": "bool", "object": "map[string]any", "array": "[]any"}
OPTIONAL_TYPES = {"string": "*string", "integer": "*int64", "number": "*float64", "boolean": "*bool", "object": "map[string]any", "array": "[]any"}


def detail_type(spec: dict, required: bool) -> str:
    if spec.get("x-ish-type"):
        if spec.get("x-ish-list"):  # a list of that struct, like every other typed list (an optional list is a pointer to the slice)
            return ("[]" if required else "*[]") + "types." + spec["x-ish-type"]
        return "*types." + spec["x-ish-type"]
    kinds = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
    kinds = [k for k in kinds if k != "null"]
    if len(kinds) != 1:
        return "any"
    return (SCALAR_TYPES if required else OPTIONAL_TYPES)[kinds[0]]


def errors_go(d: dict) -> str:
    e = d["errors"]
    classes = e["classes"]
    uses_types = any(s.get("x-ish-type") for v in classes.values() for s in v["details"].values())
    out = [BANNER, f'''
// Package errors holds the errors of the ISH SDK: the base Error and one class per catalogue code.
package errors

import (
	"encoding/json"

	"{IMPORT}/internal/core"
	"{IMPORT}/internal/native"
	"{IMPORT}/internal/wire"
	{'"' + IMPORT + '/ish/types"' if uses_types else ''}
)

func init() {{ core.Raise = NewError }}

// Error is the one error of the SDK: Rust's message verbatim, its stable code (nil when Rust sent none), its details (a JSON object, never nil) and,
// when a host callback failed, the host error that caused it. Every class below carries one.
type Error struct {{
	code    *string
	message string
	// Details is the details object ({{}} when Rust sent none).
	Details map[string]any
	cause   error
}}

// Error is Rust's message, verbatim (empty for the zero value of an error class, which carries none).
func (e *Error) Error() string {{
	return e.Message()
}}

// Message is Rust's message, verbatim.
func (e *Error) Message() string {{
	if e == nil {{
		return ""
	}}
	return e.message
}}

// Code is the stable machine code, nil when Rust sent none.
func (e *Error) Code() *string {{
	if e == nil {{
		return nil
	}}
	return e.code
}}

// Cause is the host error that caused this one, when a host callback failed.
func (e *Error) Cause() error {{
	if e == nil {{
		return nil
	}}
	return e.cause
}}

// Unwrap is the host error that caused this one.
func (e *Error) Unwrap() error {{
	return e.Cause()
}}

// Type is the catalogue type of the error ("Ish" for the base error).
func (e *Error) Type() string {{
	return "Ish"
}}

// MarshalJSON is the report of the error: its type, message, code and details, as a failed host callback sends them to Rust.
func (e *Error) MarshalJSON() ([]byte, error) {{
	return report(e.Type(), e.Message(), e.Code(), e.Details)
}}

func report(kind, message string, code *string, details any) ([]byte, error) {{
	return json.Marshal(struct {{
		Type    string `json:"type"`
		Message string `json:"message"`
		Code    *string `json:"code,omitempty"`
		Details any `json:"details"`
	}}{{kind, message, code, details}})
}}

func orEmpty(details map[string]any) map[string]any {{
	if details == nil {{ return map[string]any{{}} }}
	return details
}}

// NewError builds the typed error of a code: what a host raises to report a failure of its own. details may be nil (an empty object) and cause the host error behind it.
func NewError(message string, code *string, details map[string]any, cause error) error {{
	base := &Error{{code: code, message: message, Details: orEmpty(details), cause: cause}}
	if code == nil {{ // a failure of the host's own code (no Rust code): it carries the host's cause
		return base
	}}
	wrap := errorClasses[*code]
	if wrap == nil {{
		return base
	}}
	return wrap(base)
}}

// typedDetails reads the record Rust assigns to an error's details.
func typedDetails[D any](e *Error) (*D, error) {{
	library := native.Loaded()
	if library == nil || e.code == nil {{ return nil, nil }}
	data, err := errorDetails(library, e); if err != nil {{ return nil, err }}
	var details D
	return &details, wire.DecodeOn(library, data, &details)
}}

func errorDetails(library *native.Lib, e *Error) ([]byte, error) {{
	raw, err := wire.EncodeMarked(e.Details)
	if err != nil {{ return nil, err }}
	answer, answered := library.ErrorDetails(*e.code, string(raw))
	data, err := wire.OpenData(library, answer, answered)
	if err != nil {{ return nil, err }}
	var reply struct {{ Required json.RawMessage `json:"required"` }}
	if err = json.Unmarshal(data, &reply); err != nil {{ return nil, err }}
	return core.OpenEnvelopeOn(library, string(reply.Required), true)
}}

// detailsMap is the details object of a typed record.
func detailsMap(value any) map[string]any {{
	raw, _ := wire.EncodeMarked(value)
	var out map[string]any
	_ = wire.DecodeInto(raw, &out)
	return out
}}

''']
    wraps = []
    for c, v in classes.items():
        cls = f"{c}Error"
        code = v["codes"][0]
        details = v["details"]
        required = set(v.get("required", []))
        if details:
            fields = []
            for member, spec in details.items():
                ty = detail_type(spec, member in required)
                tag = member if member in required else member + ",omitzero"
                fields.append(doc(spec.get("description", ""), "\t") + f'\t{pascal_words(member)} {ty} `json:"{tag}"`\n')
            out.append(doc(f"{c}Details are the details members of a {cls}.") + f"type {c}Details struct {{\n{''.join(fields)}}}\n\n")
            field = f"\t// Details are the details of the error, typed (nil when Rust's details lack a required member).\n\tDetails *{c}Details\n"
            wrap = f"details, err := typedDetails[{c}Details](b)\n\tif err != nil {{ return err }}\n\treturn &{cls}{{root: b, Details: details}}"
            report_details = "e.root.Details"
        else:
            field = "\t// Details is the details object ({} when Rust sent none).\n\tDetails map[string]any\n"
            wrap = f"return &{cls}{{root: b, Details: b.Details}}"
            report_details = "e.root.Details"
        out.append(doc(f"{cls} ({', '.join(v['codes'])}): {v['doc']}") + f"type {cls} struct {{\n\troot *Error\n{field}}}\n\n"
                   + "".join(f"func (e *{cls}) {m} {{\n\treturn {body}\n}}\n\n" for m, body in (
                       ("Error() string", "e.root.Message()"), ("Message() string", "e.root.Message()"), ("Code() *string", "e.root.Code()"),
                       ("Cause() error", "e.root.Cause()"), ("Unwrap() error", "e.root.Cause()"), ("Type() string", json.dumps(c))))
                   + f"// MarshalJSON is the report of the error: its type, message, code and details.\nfunc (e *{cls}) MarshalJSON() ([]byte, error) {{\n\treturn report(e.Type(), e.Message(), e.Code(), {report_details})\n}}\n\n"
                   + f"// As makes the error assignable to the base *Error.\nfunc (e *{cls}) As(target any) bool {{\n\tif out, ok := target.(**Error); ok {{\n\t\t*out = e.root\n\t\treturn true\n\t}}\n\treturn false\n}}\n\n")
        if details:
            out.append(f"// New{cls} builds a {cls} (code {code}) with typed details.\n"
                       f"func New{cls}(message string, details {c}Details) *{cls} {{\n\tcode := {json.dumps(code)}\n\troot := &Error{{code: &code, message: message, Details: orEmpty(detailsMap(details))}}\n"
                       f"\treturn &{cls}{{root: root, Details: &details}}\n}}\n\n")
        else:
            out.append(f"// New{cls} builds a {cls} (code {code}).\n"
                       f"func New{cls}(message string) *{cls} {{\n\tcode := {json.dumps(code)}\n\troot := &Error{{code: &code, message: message, Details: map[string]any{{}}}}\n\treturn &{cls}{{root: root, Details: root.Details}}\n}}\n\n")
        wraps.append((c, wrap))
    rows = "".join(f"\t{json.dumps(code)}: classWrap{cls},\n" for code, cls in e["codes"].items())
    out.append(f"var errorClasses = map[string]func(*Error) error{{\n{rows}}}\n\n")
    for c, wrap in wraps:
        out.append(f"func classWrap{c}(b *Error) error {{\n\t{wrap.strip()}\n}}\n\n")
    return "".join(out)


def host_errors_go(d: dict) -> str:
    """`core/host_errors.go`: the typed error of a failure the SDK raises itself. Rust writes it (`ish_ffi_host_error`: the catalogue's message with the
    details filled in); only the codes of targets/native_library.py PRELOAD_CODES keep their message here: the lookup's, raised before the library
    loads, and the two a library cannot word about itself (native_null, envelope_malformed)."""
    e = d["errors"]
    loader = native_library.PRELOAD_CODES
    messages = "".join(f"\t{json.dumps(code)}: {json.dumps(e['host'][code]['message'])},\n" for code in loader)
    return BANNER + f'''
package core

import (
	"fmt"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"github.com/ish-harness/ish-harness/sdks/go/internal/wire"
)

// loaderMessages are the messages of the failures the SDK words itself, never by asking a library: the lookup's, raised before the library
// loads, and the two a library cannot be trusted to word about itself (its normalize answered NULL, or text that is not an envelope).
var loaderMessages = map[string]string{{
{messages}}}

// HostError is the typed error of a failure the SDK raises itself: Rust fills the catalogue's message (`ish_ffi_host_error`); the host library's own text
// is only the cause.
func HostError(code string, details map[string]any, cause error) error {{
	return HostErrorOn(native.Loaded(), code, details, cause)
}}

// HostErrorOn is HostError asking the given library (nil: the loaded one, loaded first when need be); a code of loaderMessages asks none.
func HostErrorOn(library *native.Lib, code string, details map[string]any, cause error) error {{
	if template, own := loaderMessages[code]; own && (library == nil || code == "native_null" || code == "envelope_malformed") {{
		return Raise(fillLoader(template, details), &code, details, cause)
	}}
	if library == nil {{
		loaded, err := LoadedLibrary()
		if err != nil {{
			return err
		}}
		library = loaded
	}}
	return raiseFromRust(library, code, details, cause)
}}

// fillLoader writes the details into the message of a loader failure.
func fillLoader(template string, details map[string]any) string {{
	for name, value := range details {{
		template = strings.ReplaceAll(template, "{{"+name+"}}", fmt.Sprint(value))
	}}
	return template
}}

// raiseFromRust is the failure Rust's `ish_ffi_host_error` answers for the code and details, raised with the cause. Rust normalises its own answer, so
// it always has the shape of a failure; a code the errors package does not know is its envelope_malformed.
func raiseFromRust(library *native.Lib, code string, details map[string]any, cause error) error {{
	encoded, _ := wire.Encode(details)
	text, answered := library.HostError(code, encoded)
	normalised, _ := library.EnvelopeNormalize(text, answered)
	var answer Envelope
	_ = wire.DecodeOn(library, []byte(normalised), &answer)
	return Raise(answer.Error, &answer.Code, answer.Details, cause)
}}
'''

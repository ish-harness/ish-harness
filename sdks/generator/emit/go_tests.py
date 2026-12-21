"""Go tests generated from the description: the shape of the public API (every class, method and form the description names exists with the
documented receiver), checked by reflection so the test needs no native library."""

from __future__ import annotations

import json

from go_util import BANNER, MODULE, pascal_words


class TestsMixin:
    def method_forms(self, c: dict, m: dict) -> list[str]:
        """The Go method names a description method produces: the short form, its async form and, with options, the With form and its async form."""
        base = pascal_words(m["name"])
        forms = [base, base + "Async"]
        has_options = bool(m["options"]["host"] or m["options"]["members"])
        if m["call"]["kind"] in ("agent_run", "agent_stream") or (has_options and m.get("short_form", True) and m["request"]):
            forms += [base + "With", base + "WithAsync"]
        return forms

    def surface_test_go(self) -> str:
        rows = []
        for c in self.public_classes():
            n = c["name"]
            if c["name"] in ("AsyncTool", "AsyncSubagent", "Tool", "Subagent", "AgentStream"):
                continue
            methods: list[str] = []
            statics_as_functions: list[str] = []
            for m in c.get("methods", []):
                if m["call"]["kind"] == "connector":
                    statics_as_functions.append(n + pascal_words(m["name"]))
                    continue
                methods += self.method_forms(c, m)
            if c["kind"] == "handle" and c.get("close"):
                methods += ["Close", "CloseAsync"]
            if c["kind"] == "stream":
                methods += ["Events", "Close", "CloseAsync"]
            if c["kind"] == "handle" and c.get("handle_kind"):
                methods.append(n + "Handle")
            if c["kind"] == "static":
                subject = f"ish.{n}"
            elif c["kind"] == "value" and (c.get("creator") or {}).get("kind") != "borrowed":
                subject = f"ish.{n}{{}}"
            else:
                subject = f"&ish.{n}{{}}"
            rows.append(f"\t\t{{{json.dumps(n)}, reflect.TypeOf({subject}), []string{{{', '.join(json.dumps(x) for x in sorted(set(methods)))}}}}},\n")
        functions = [c["name"] + pascal_words(m["name"]) for c in self.public_classes() for m in c.get("methods", []) if m["call"]["kind"] == "connector"]
        refs = "".join(f"\t_ = ish.{f}\n" for f in functions)
        refs += "".join(f"\t_ = ish.{f}With\n" for f in functions)
        null_type, null_key = self.null_probe()
        return (BANNER + f'''
package ish_test

import (
	"errors"
	"reflect"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"{MODULE}/ish"
	isherrors "{MODULE}/ish/errors"
	"{MODULE}/ish/types"
)

// TestEveryClassHasTheMethodsTheDescriptionNames checks the shape of the public API: each class builds as a value and has every method the
// description lists, in its short, Async, With and WithAsync forms.
func TestEveryClassHasTheMethodsTheDescriptionNames(t *testing.T) {{
	for _, row := range []struct {{
		name    string
		subject reflect.Type
		methods []string
	}}{{
{"".join(rows)}	}} {{
		for _, method := range row.methods {{
			if _, ok := row.subject.MethodByName(method); !ok {{
				t.Errorf("%s has no method %s", row.name, method)
			}}
		}}
	}}
}}

// TestStaticMethodsOfHandleClassesArePackageFunctions references the package functions standing for the static methods of classes that are not static.
func TestStaticMethodsOfHandleClassesArePackageFunctions(t *testing.T) {{
{refs}}}

// A value decoded from Rust keeps three states per optional member: absent, null, set. A member Rust sent as an explicit null and the host left
// unset goes back as null; an absent one stays absent.
func TestAMemberRustSentAsNullIsWrittenBackAsNullAndAnAbsentOneStaysAbsent(t *testing.T) {{
	var sent, absent types.{null_type}
	if err := core.DecodeInto([]byte(`{{"{null_key}": null}}`), &sent); err != nil {{
		t.Fatal(err)
	}}
	if err := core.DecodeInto([]byte(`{{}}`), &absent); err != nil {{
		t.Fatal(err)
	}}
	written, err := core.Encode(sent)
	if err != nil || !strings.Contains(written, `"{null_key}":null`) {{
		t.Fatalf("a null member written back = %q, %v", written, err)
	}}
	written, err = core.Encode(absent)
	if err != nil || strings.Contains(written, "{null_key}") {{
		t.Fatalf("an absent member written back = %q, %v", written, err)
	}}
}}
// An error code outside the catalogue is the catalogue's envelope_malformed host error, never a silent base-class error.
func TestACodeOutsideTheCatalogueIsTheCataloguesMalformedEnvelope(t *testing.T) {{
	for _, code := range []*string{{new("not_in_the_catalogue")}} {{
		raised := isherrors.NewError("boom", code, nil, nil)
		var native *isherrors.NativeCallError
		if !errors.As(raised, &native) || native.Code() == nil || *native.Code() != "envelope_malformed" {{
			t.Fatalf("code %v raised %T %v, want envelope_malformed", code, raised, raised)
		}}
	}}
}}

// TestLoaderNulByteWorksBeforeLibraryLoads verifies the loader renders nul_byte locally without a loaded library.
func TestLoaderNulByteWorksBeforeLibraryLoads(t *testing.T) {{
	const wantMessage = {json.dumps(self.d["errors"]["host"]["nul_byte"]["message"])}
	_, failure := native.Locate("bad\\x00path")
	if failure == nil || failure.Code != "nul_byte" {{
		t.Fatalf("Locate with NUL = %v, want nul_byte", failure)
	}}
	raised := core.LoaderHostError(failure)
	var typed *isherrors.NativeCallError
	if !errors.As(raised, &typed) || typed.Code() == nil || *typed.Code() != "nul_byte" || typed.Message() != wantMessage {{
		t.Fatalf("LoaderHostError(nul_byte) = %T (%v), want NativeCallError with code nul_byte and message %q", raised, raised, wantMessage)
	}}
}}
''')

    def null_probe(self) -> tuple[str, str]:
        """A public request type with an optional pointer member of a scalar type, decoded by the generated plain decoder."""
        for t in self.d["types"].values() if isinstance(self.d["types"], dict) else self.d["types"]:
            if t["kind"] != "struct" or t.get("open") or t.get("union_member") or not t.get("public", True) or self.union_fields(t):
                continue
            for f in t["fields"]:
                if f.get("render") == "optional" and f["type"]["k"] in ("string", "integer", "boolean") and f.get("key"):
                    return t["name"], f["key"]
        raise SystemExit("no type to probe the explicit-null round trip")

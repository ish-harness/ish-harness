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
        return (BANNER + f'''
package ish_test

import (
	"reflect"
	"testing"

	"{MODULE}/ish"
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
''')

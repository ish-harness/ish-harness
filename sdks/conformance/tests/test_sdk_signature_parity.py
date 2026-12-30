"""The signature-level parity gate must fail on every kind of divergence the audit found, and pass on identical SDKs."""

import sys
import re
import tempfile
import unittest
import unittest.mock
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_sdk_signature_parity as gate  # noqa: E402

LOCKS = {
    "python": ["ish.client: class Thing()",
               "ish.client: def Thing.run(self, request: dto.ThingRequest, /) -> dto.ThingResponse",
               "ish.client: async def Thing.run_async(self, request: dto.ThingRequest, /) -> dto.ThingResponse"],
    "typescript": ["index: export declare class Thing",
                   "index: Thing.run(request: ThingRequest): ThingResponse",
                   "index: Thing.runAsync(request: ThingRequest): Promise<ThingResponse>"],
    "go": ["type ish.Thing struct",
           "func ish.(*Thing) Run(request ThingRequest) (*ThingResponse, error)",
           "func ish.(*Thing) RunAsync(request ThingRequest) *Future[*ThingResponse]"],
    "csharp": ["Thing.g: public sealed class Thing",
               "Thing.g/Thing: public ThingResponse Run(ThingRequest request)",
               "Thing.g/Thing: public Task<ThingResponse> RunAsync(ThingRequest request)"],
    "rust": ["struct ish.Thing",
             "fn ish.Thing::run(request: ThingRequest) -> Result<ThingResponse, IshError>",
             "async fn ish.Thing::run_async(request: ThingRequest) -> Result<ThingResponse, IshError>"],
    "java": ["Thing: public final class Thing",
             "Thing: public ThingResponse run(ThingRequest request)",
             "Thing: public java.util.concurrent.CompletableFuture<ThingResponse> runAsync(ThingRequest request)"],
}


def findings(**changes):
    locks = {sdk: list(lines) for sdk, lines in LOCKS.items()}
    for sdk, (old, new) in changes.items():
        locks[sdk] = [new if line == old else line for line in locks[sdk]]
        assert new in locks[sdk] or new == "", (sdk, old)
        locks[sdk] = [line for line in locks[sdk] if line]
    with tempfile.TemporaryDirectory() as directory:
        for sdk, lines in locks.items():
            (Path(directory) / f"{sdk}.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
        return [r for r in gate.run(Path(directory)).rows if r["feature"].startswith("Thing") or r["feature"].startswith("<module>")]


class SignatureParityTests(unittest.TestCase):
    def test_a_public_handle_on_a_class_is_reported_and_no_field_is_excused_for_ending_in_handle(self):
        def handles(name: str | None) -> list:
            with tempfile.TemporaryDirectory() as directory, unittest.mock.patch.object(gate, "CLASS_MEMBERS_ALL", gate.CLASS_MEMBERS_ALL | {"thing"}), \
                    unittest.mock.patch.dict(gate.HANDLE_FIELDS, {"thing": {"handle", "thinghandle"}}):
                for sdk, lines in LOCKS.items():
                    extra = [f"ish.values: field Thing.{name}: str"] if sdk == "python" and name else []
                    (Path(directory) / f"{sdk}.txt").write_text("\n".join(lines + extra) + "\n", encoding="utf-8")
                return [r for r in gate.run(Path(directory)).rows if r["feature"].startswith("Thing") and "handle" in r["feature"].lower()]

        # a field only one SDK declares needs parity, whatever its name ends in
        self.assertTrue(handles("native_handle"))
        self.assertTrue(handles("handle_id"))
        # the handle's own names are private state: declared in a public lock at all, they are a finding
        self.assertTrue(handles("thing_handle"))
        self.assertTrue(handles("handle"))
        # a handle no lock declares needs no parity
        self.assertEqual(handles(None), [])

    def test_a_function_that_may_be_left_out_has_each_languages_form(self):
        function = "function: Callable"
        forms = {
            "python": ["ish.values: def Thing.__init__(self, name: str, function: Callable | None=None) -> None"],
            "typescript": ["index: Thing.constructor(name: string, function_?: (arguments_: JsonObject) => unknown)"],
            "csharp": ["Thing.g/Thing: public Thing(string name, Func<JsonObject, object>? function = default)"],
            "java": ["Thing: public Thing(String name)", "Thing: public Thing(String name, Function<ObjectNode, Object> function)"],
            "rust": ["fn ish.Thing::new(name: impl Into<String>, function: impl Fn(Map<String, Json>) -> Result<R, Error>) -> Thing", "impl ish.Thing: Default"],
        }

        def constructed(**changed):
            with tempfile.TemporaryDirectory() as directory, unittest.mock.patch.dict(gate.OMISSIBLE, {"thing": "function"}):
                for sdk, lines in LOCKS.items():
                    (Path(directory) / f"{sdk}.txt").write_text("\n".join([*(lines[:1] if sdk in forms else lines), *{**forms, **changed}.get(sdk, [])]) + "\n", encoding="utf-8")
                return [r for r in gate.run(Path(directory)).rows if r["feature"] == "Thing.new (ctor)"]

        self.assertEqual(constructed(), [], function)
        for sdk, lines in {"python": ["ish.values: def Thing.__init__(self, name: str, function: Callable) -> None"], "java": forms["java"][1:],
                           "rust": forms["rust"][:1]}.items():
            rows = constructed(**{sdk: lines})
            self.assertTrue(any(row["sdks"] == [sdk] and "leaving 'function' out" in row["detail"] for row in rows), (sdk, rows))

    def test_identical_signatures_in_five_languages_have_no_finding(self):
        self.assertEqual(findings(), [])

    def test_gos_formatting_hook_is_debug_text_and_any_other_format_is_a_feature(self):
        run = "func ish.(*Thing) Run(request ThingRequest) (*ThingResponse, error)"
        self.assertEqual(findings(go=(run, run + "\nfunc ish.(Thing) Format(s fmt.State, verb rune)")), [])
        rows = findings(go=(run, run + "\nfunc ish.(*Thing) Format(request ThingRequest) (*ThingResponse, error)"))
        self.assertTrue(any("format" in row["feature"].lower() for row in rows), rows)

    def test_a_value_type_with_a_string_shorthand_has_one_constructor_in_typescript(self):
        def constructed(*lines):
            own = {"typescript": ["index: export declare class ModelConfig", *(f"index: ModelConfig.constructor({line})" for line in lines)]}
            with tempfile.TemporaryDirectory() as directory:
                for sdk, declared in LOCKS.items():
                    (Path(directory) / f"{sdk}.txt").write_text("\n".join([*declared, *own.get(sdk, [])]) + "\n", encoding="utf-8")
                return [r for r in gate.run(Path(directory)).rows if r["rule"] == "construction" and r["feature"] == "ModelConfig.new (ctor)"]

        self.assertEqual(constructed("members?: ModelConfig"), [])
        for wrong in ((), ("members: ModelConfig",), ("members?: object",), ("name: string",), ("members?: ModelConfig", "name: string")):
            self.assertEqual(len(constructed(*wrong)), 1, wrong)

    def test_a_constructor_of_any_other_value_type_is_a_finding(self):
        run = LOCKS["typescript"][1]
        rows = findings(typescript=(run, "index: Thing.constructor(members?: Thing)\n" + run))
        self.assertTrue(any("new" in r["feature"] for r in rows), rows)

    def test_an_optional_request_in_one_sdk_only_is_a_signature_difference(self):
        # a required positional that one SDK makes optional is not the options form (the trailing optional parameters are `request-shape`'s)
        rows = findings(python=(LOCKS["python"][1], "ish.client: def Thing.run(self, request: dto.ThingRequest | None=None, /) -> dto.ThingResponse"))
        self.assertTrue(any(r["rule"] == "signature" and "arity" in r["detail"] for r in rows), rows)

    def test_a_different_result_type_is_a_signature_difference(self):
        rows = findings(go=(LOCKS["go"][1], "func ish.(*Thing) Run(request ThingRequest) (*OtherResponse, error)"))
        self.assertTrue(any(r["rule"] == "signature" and "result" in r["detail"] for r in rows), rows)

    def test_a_renamed_or_retyped_parameter_is_a_signature_difference(self):
        rows = findings(java=(LOCKS["java"][1], "Thing: public ThingResponse run(ThingRequest req)"))
        self.assertTrue(any(r["rule"] == "signature" and "name" in r["detail"] for r in rows), rows)
        rows = findings(csharp=(LOCKS["csharp"][1], "Thing.g/Thing: public ThingResponse Run(string request)"))
        self.assertTrue(any(r["rule"] == "signature" and "type" in r["detail"] for r in rows), rows)

    def test_a_missing_async_form_is_found(self):
        rows = findings(typescript=(LOCKS["typescript"][2], ""))
        self.assertTrue(any(r["rule"] in ("member", "async-form") and "typescript" in r["detail"] for r in rows), rows)

    def test_java_prefix_overloads_are_one_method_with_optional_trailing_parameters(self):
        lines = LOCKS["java"][:]
        lines.insert(2, "Thing: public ThingResponse run()")
        with tempfile.TemporaryDirectory() as directory:
            for sdk, ls in LOCKS.items():
                (Path(directory) / f"{sdk}.txt").write_text("\n".join(lines if sdk == "java" else ls) + "\n", encoding="utf-8")
            rows = [r for r in gate.run(Path(directory)).rows if r["feature"].startswith("Thing.run") and r["rule"] != "overload"]
        self.assertTrue(any("arity" in r["detail"] or "optional" in r["detail"] for r in rows), rows)  # Java alone takes no request: still a difference

    def construction_findings(self, mutate):
        """The findings of the committed locks with the Java lock changed by `mutate` (a list of lines in, a list out)."""
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                lines = lock.read_text(encoding="utf-8").splitlines()
                (Path(directory) / lock.name).write_text("\n".join(mutate(lines) if lock.stem == "java" else lines) + "\n", encoding="utf-8")
            return [r for r in gate.run(Path(directory)).rows if r["rule"] == "construction"]

    def test_construction_that_matches_the_getters_has_no_finding(self):
        # every construction finding of the real locks is a real Java gap (see issues-checkers.md); this fixture only has to stay clean for the type it mutates
        self.assertEqual([r for r in self.construction_findings(lambda lines: lines) if r["feature"].startswith("SandboxExecuteRequest")], [])

    def test_a_getter_without_its_setter_or_a_setter_of_another_type_is_found(self):
        rows = self.construction_findings(lambda lines: [l for l in lines if not l.startswith("SandboxExecuteRequest: public SandboxExecuteRequest withTimeout(")])
        self.assertTrue(any("SandboxExecuteRequest" in r["feature"] and "no with<Member>" in r["feature"] for r in rows), rows)
        rows = self.construction_findings(lambda lines: [l.replace("SandboxExecuteRequest withTimeout(Double value)", "SandboxExecuteRequest withTimeout(String value)").replace("SandboxExecuteRequest withTimeout(double value)", "SandboxExecuteRequest withTimeout(String value)") for l in lines])
        self.assertTrue(any("must take the member's type" in r["feature"] for r in rows), rows)

    def test_a_setter_without_a_getter_is_found(self):
        rows = self.construction_findings(lambda lines: [*lines, "SandboxExecuteRequest: public SandboxExecuteRequest withNothing(String value)"])
        self.assertTrue(any("sets no member" in r["feature"] for r in rows), rows)

    def test_a_positional_constructor_or_a_staged_entry_is_found(self):
        rows = self.construction_findings(lambda lines: [*lines, "SandboxExecuteRequest: public SandboxExecuteRequest(String command, String other)"])
        self.assertTrue(any("exactly one public no-argument constructor" in r["feature"] for r in rows), rows)
        rows = self.construction_findings(lambda lines: [*lines, "SandboxExecuteRequest: public static NameStep withName(String value)"])
        self.assertTrue(any("staged construction" in r["feature"] for r in rows), rows)

    def committed_findings(self, rust=(), go=(), feature=lambda f: True):
        """The committed locks with some lines of the Rust and Go locks replaced, and the findings of the features chosen."""
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                text = lock.read_text(encoding="utf-8")
                for old, new in (rust if lock.stem == "rust" else go if lock.stem == "go" else ()):
                    self.assertIn(old, text)
                    text = text.replace(old, new)
                (Path(directory) / lock.name).write_text(text, encoding="utf-8")
            return [r for r in gate.run(Path(directory)).rows if feature(r)]

    def test_optionality_follows_what_api_json_renders_a_member_as(self):
        # `optional` in api.json: Option<T> in Rust, so a plain String there is a finding
        rows = self.committed_findings(rust=[("field ish.types.A2aMessageRouteResponse.error: Option<String>", "field ish.types.A2aMessageRouteResponse.error: String")],
                                       feature=lambda r: r["feature"] == "A2aMessageRouteResponse.error (field)")
        self.assertTrue(any(r["rule"] == "signature" and "rust: field is required" in r["detail"] and "`optional`" in r["detail"] for r in rows), rows)
        # `required` in a response: a plain value in Rust (an empty collection is not an optional member), so an Option there is a finding
        rows = self.committed_findings(rust=[("field ish.types.AgentRunResponse.history: Vec<ChatMessage>", "field ish.types.AgentRunResponse.history: Option<Vec<ChatMessage>>")],
                                       feature=lambda r: r["feature"] == "AgentRunResponse.history (field)")
        self.assertTrue(any(r["rule"] == "signature" and "rust: field is optional" in r["detail"] and "`required`" in r["detail"] for r in rows), rows)

    def test_a_plain_collection_in_rust_is_not_an_optional_member(self):
        rows = self.committed_findings(feature=lambda r: r["feature"] == "AgentRunResponse.history (field)" and r["rule"] == "signature")
        self.assertEqual([r for r in rows if r["sdks"] == ["rust"]], [], rows)

    def test_go_future_is_mapped_explicitly_as_go_async_type_and_not_excluded_elsewhere(self):
        # Positive: Go Future[T any] with Wait() (T, error) is mapped as Go's async type.
        rows = findings(go=(LOCKS["go"][0], LOCKS["go"][0] + "\ntype ish.Future[T any] struct\nfunc ish.(*Future[T]) Wait() (T, error)"))
        self.assertEqual(rows, [])
        # Negative: Go Future[T] with an extra method is reported.
        locks = {sdk: list(lines) for sdk, lines in LOCKS.items()}
        locks["go"].extend(["type ish.Future[T any] struct", "func ish.(*Future[T]) Wait() (T, error)", "func ish.(*Future[T]) Cancel()"])
        with tempfile.TemporaryDirectory() as directory:
            for sdk, lines in locks.items():
                (Path(directory) / f"{sdk}.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
            rows = [r for r in gate.run(Path(directory)).rows if r["feature"].startswith("Future")]
        self.assertTrue(any(r["rule"] == "type" and "Future" in r["feature"] for r in rows), rows)
        # Negative: Future in another SDK is not excluded by NATIVE_TYPES.
        locks = {sdk: list(lines) for sdk, lines in LOCKS.items()}
        locks["python"].append("ish.client: class Future()")
        with tempfile.TemporaryDirectory() as directory:
            for sdk, lines in locks.items():
                (Path(directory) / f"{sdk}.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
            rows = [r for r in gate.run(Path(directory)).rows if r["feature"].startswith("Future")]
        self.assertTrue(any(r["rule"] == "type" and "Future" in r["feature"] for r in rows), rows)

    def test_go_unexpected_zero_arg_constructor_is_reported(self):
        rows = findings(go=(LOCKS["go"][0], LOCKS["go"][0] + "\nfunc ish.NewThing() *Thing"))
        self.assertTrue(any(r["rule"] == "member" and "Thing.new (ctor)" in r["feature"] for r in rows), rows)

    def test_required_field_on_generated_type_is_found_even_if_all_sdks_agree(self):
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                text = lock.read_text(encoding="utf-8")
                if lock.stem == "java":
                    text = text.replace("A2aMessageRouteResponse: public String getError()", "A2aMessageRouteResponse: public int getError()")
                (Path(directory) / lock.name).write_text(text, encoding="utf-8")
            rows = [r for r in gate.run(Path(directory)).rows if r["feature"] == "A2aMessageRouteResponse.error (field)"]
        self.assertTrue(any(r["rule"] == "signature" and "type" in r["detail"] for r in rows), rows)

    def java_request_findings(self, drop=None):
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                text = lock.read_text(encoding="utf-8")
                if lock.stem == "java" and drop:
                    text = "\n".join(l for l in text.split("\n") if not re.match(drop, l))
                (Path(directory) / lock.name).write_text(text, encoding="utf-8")
            return [r for r in gate.run(Path(directory)).rows if r["rule"] == "request-shape" and r["sdks"] == ["java"]
                    and r["feature"].startswith("A2aRouter.register_endpoint")]

    def test_a_whole_request_value_keeps_every_member_the_positionals_replace_but_must_have_the_options(self):
        # Java's request object carries the positional `name` besides the option `has_handler`: allowed (options.names is a subset)
        self.assertEqual(self.java_request_findings(), [])
        # ... but without the option it is not the request
        rows = self.java_request_findings(r"^A2aEndpointRegisterRequest: .*\b(?:getHasHandler|withHasHandler)\(")
        self.assertTrue(any("lacks ['hashandler']" in r["detail"] for r in rows), rows)

    def with_form_findings(self, sdk, drop):
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                text = lock.read_text(encoding="utf-8")
                if lock.stem == sdk:
                    text = "\n".join(l for l in text.split("\n") if not re.match(drop, l))
                (Path(directory) / lock.name).write_text(text, encoding="utf-8")
            return [r for r in gate.run(Path(directory)).rows if r["rule"] == "request-shape" and r["feature"].startswith("Sandbox.execute")]

    def test_go_with_and_rust_with_are_whole_request_forms_read_from_the_locks(self):
        self.assertEqual(gate.WHOLE_REQUEST, {"java", "go", "rust"})
        self.assertEqual(self.with_form_findings("go", r"^\Z"), [])
        self.assertEqual(self.with_form_findings("rust", r"^\Z"), [])
        rows = self.with_form_findings("go", r"^func \w+\.\(\*Sandbox\) ExecuteWith(Async)?\(")
        self.assertTrue(any(r["sdks"] == ["go"] and "no whole-request form" in r["detail"] for r in rows), rows)
        rows = self.with_form_findings("rust", r"^(?:async )?fn \w+\.?Sandbox::execute_with(_async)?\(")
        self.assertTrue(any(r["sdks"] == ["rust"] and "no whole-request form" in r["detail"] for r in rows), rows)

    def test_the_options_value_name_comes_from_the_design_only_where_it_is_not_options(self):
        self.assertEqual(gate.DESIGN_OPTIONS_NAME, {("python", "agent", "run"): "overrides", ("python", "agent", "stream"): "overrides"})

    def test_go_error_without_root_base_is_found(self):
        import re
        text = (Path(__file__).resolve().parents[2] / "generator" / "api" / "go.txt").read_text(encoding="utf-8")
        line = re.search(r"^func \w+\.\(\*AmbiguityError\) As\(target any\) bool\n", text, re.M).group(0)
        rows = self.committed_findings(go=[(line, "")],
                                       feature=lambda r: r["rule"] == "error-class" and r["feature"] == "AmbiguityError")
        self.assertTrue(any("does not unwrap to the root error" in r["detail"] for r in rows), rows)

    def test_rust_error_that_is_not_a_variant_of_the_root_enum_is_found(self):
        rows = self.committed_findings(rust=[("variant ish.errors.Error::Ambiguity(", "variant ish.errors.Error::Other(")],
                                       feature=lambda r: r["rule"] == "error-class" and r["feature"] == "AmbiguityError")
        self.assertTrue(any("not a variant of the root `Error` enum" in r["detail"] for r in rows), rows)

    def test_typescript_int_union_maps_to_int_only_for_number_or_bigint(self):
        import sdk_signature_model as ssm

        ts = ssm.Canon("typescript", [])
        py = ssm.Canon("python", [])
        self.assertEqual(ts.cat("number | bigint"), ("int", False))
        self.assertEqual(ts.cat("(number | bigint)[]"), ("list<int>", False))
        self.assertEqual(ts.cat("string | bigint"), ("union(int|string)", False))
        self.assertEqual(py.cat("number | bigint"), ("union(int|number)", False))

    def shape(self, sdk, params, is_async=False, cls="sandbox", method="writefile"):
        """The request-shape findings for one hand-built Sandbox.write_file in `sdk` (described: required `path`, `content`, no options)."""
        import types
        import sdk_signature_model as ssm

        sig = ssm.Sig(params=tuple(params), ret="string")
        t = ssm.TypeInfo(cls, "Sandbox")
        t.members[("method", is_async, method)] = ssm.Member(method, "method", "writeFile", sigs=[sig])
        model = types.SimpleNamespace(types={cls: t}, module=ssm.TypeInfo("", ""))
        f = gate.Findings()
        gate.check_request_shape({sdk: model}, f)
        return [r for r in f.rows if r["feature"].startswith("Sandbox.write_file")]

    def test_request_shape_required_members_positionally_in_required_order(self):
        path, content = ("path", "string", False, False), ("content", "string", False, False)
        for sdk in ("python", "typescript", "go", "csharp", "java", "rust"):
            self.assertEqual(self.shape(sdk, [path, content]), [], sdk)
        self.assertTrue(self.shape("go", [content, path]), "swapped order is a finding")
        self.assertTrue(self.shape("java", [path]), "a missing required member is a finding")
        self.assertTrue(self.shape("typescript", [path, ("content", "string", True, False)]), "an optional required member is a finding")

    def test_request_shape_has_one_options_value_in_the_languages_that_spell_it_so(self):
        path, content = ("path", "string", False, False), ("content", "string", False, False)
        self.assertTrue(self.shape("python", [path, content, ("extra", "string", True, False)]), "an unknown extra parameter is a finding")
        self.assertTrue(self.shape("go", [path, content, ("options", "x", True, False)]), "Go's plain method has no options value")
        self.assertTrue(self.shape("java", [path, content, ("a", "x", True, False), ("b", "x", True, False)]), "two options values are a finding")

    def test_java_positional_value_classes_construct_with_required_params_and_setters_for_options(self):
        for cls in ("Model", "Subagent", "Tool"):
            self.assertEqual([r for r in self.construction_findings(lambda lines: lines) if r["feature"].startswith(f"{cls}:")], [], cls)
        rows = self.construction_findings(lambda lines: [l.replace("public Model(String model)", "public Model()") for l in lines])
        self.assertTrue(any(r["feature"].startswith("Model:") and "positional members ['model']" in r["feature"] for r in rows), rows)
        rows = self.construction_findings(lambda lines: [l for l in lines if not l.startswith("Model: public Model withTimeout(")])
        self.assertTrue(any(r["feature"].startswith("Model:") and "no with<Member>" in r["feature"] for r in rows), rows)

    def test_java_and_rust_is_async_accessor_is_the_isasync_field_not_an_async_method(self):
        rows = self.committed_findings(feature=lambda r: r["feature"] in ("Subagent.isAsync", "Tool.isAsync", "Subagent.is", "Tool.is", "Subagent.isasync (field)", "Tool.isasync (field)"))
        self.assertEqual(rows, [])
        rows = self.construction_findings(lambda lines: [l.replace("Subagent: public boolean isAsync()", "Subagent: public java.util.concurrent.CompletableFuture<Boolean> isAsync()") for l in lines])
        # CompletableFuture<Boolean> isAsync() is a real async method lacking a blocking `is` form.
        import tempfile
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                text = lock.read_text(encoding="utf-8")
                if lock.stem == "java":
                    text = text.replace("Subagent: public boolean isAsync()", "Subagent: public java.util.concurrent.CompletableFuture<Boolean> isAsync()")
                (Path(directory) / lock.name).write_text(text, encoding="utf-8")
            async_rows = [r for r in gate.run(Path(directory)).rows if r["rule"] == "async-form" and r["feature"] == "Subagent.is" and r["sdks"] == ["java"]]
        self.assertTrue(async_rows, async_rows)

    def test_every_root_error_has_the_raw_details_and_none_has_details(self):
        self.assertEqual(self.committed_findings(feature=lambda r: r["rule"] == "error-class"), [])
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        raw = "IshError: public Map<String, JsonNode> getRawDetails()"
        for sdk, old, new, want in [
            ("java", raw, "", "root error has no rawdetails"),
            ("java", raw, "IshError: public int getRawDetails()", "rawdetails is int, not JSON"),
            ("java", raw, raw + "\nIshError: public Map<String, JsonNode> getDetails()", "has details, but no record"),
            ("go", "func errors.(*RunnerClosedError) Error() string", "func errors.(*RunnerClosedError) Error() string\nfield errors.RunnerClosedError.Details map[string]any", "has details, but no record"),
        ]:
            with tempfile.TemporaryDirectory() as directory:
                for lock in real.glob("*.txt"):
                    text = lock.read_text(encoding="utf-8")
                    if lock.stem == sdk:
                        self.assertIn(old, text)
                        text = text.replace(old, new)
                    (Path(directory) / lock.name).write_text(text, encoding="utf-8")
                rows = [r for r in gate.run(Path(directory)).rows if r["rule"] == "error-class" and r["sdks"] == [sdk]]
            self.assertTrue(any(want in r["detail"] for r in rows), (new, rows))

    def test_bytes_and_runnable_canonicalisation(self):
        import sdk_signature_model as ssm

        self.assertEqual(ssm.Canon("java", []).cat("byte[]"), ("bytes", False))
        self.assertEqual(ssm.Canon("csharp", []).cat("byte[]"), ("bytes", False))
        self.assertEqual(ssm.Canon("rust", []).cat("Vec<u8>"), ("bytes", False))
        self.assertEqual(ssm.Canon("rust", []).cat("impl Into<Vec<u8>>"), ("bytes", False))
        self.assertEqual(ssm.Canon("java", []).cat("byte[][]"), ("list<bytes>", False))
        self.assertEqual(ssm.Canon("java", []).cat("Runnable"), ("callable", False))
        self.assertEqual(ssm.Canon("java", []).cat("java.lang.Runnable"), ("callable", False))

    def test_a_go_member_never_sent_is_optional_when_its_type_can_be_nil_and_a_sent_one_needs_a_pointer_or_omitzero(self):
        import sdk_signature_model as ssm
        import lock_parsers

        def optional(line):
            return ssm.field_optional("go", lock_parsers.parse_go("go", line))

        self.assertTrue(optional('field types.AgentRunRequest.ModelHandler func(types.HostModelRequest) error `json:"-"`'))
        self.assertTrue(optional('field types.AgentRunRequest.Tools []Tool `json:"-"`'))
        self.assertTrue(optional('field types.AgentRunRequest.Persistence core.Persistence `json:"-"`'))
        self.assertFalse(optional('field types.AgentRunRequest.Name string `json:"-"`'), "a string cannot be nil")
        self.assertFalse(optional('field types.AgentRunRequest.Tools []Tool `json:"tools"`'), "a sent member is optional only with omitzero or a pointer")
        self.assertTrue(optional('field types.AgentRunRequest.Tools []Tool `json:"tools,omitzero"`'))
        self.assertTrue(optional('field types.AgentRunRequest.Flag *bool `json:"flag"`'))

    def test_a_csharp_parameter_escaped_with_at_keeps_its_name(self):
        import lock_parsers

        d = lock_parsers.parse_brace("csharp", "Classes.g/Graph: public Graph AddBranch(string source, IReadOnlyList<ConditionalBranch> branches, string @default)")
        self.assertEqual([p.name for p in d.params], ["source", "branches", "default"])
        d = lock_parsers.parse_brace("csharp", "Classes.g/Evaluation: public object EvaluateCase(object @case, object agentResult = null)")
        self.assertEqual([p.name for p in d.params], ["case", "agentResult"])

    def test_python_classvar_is_the_type_it_wraps(self):
        import sdk_signature_model as ssm

        self.assertEqual(ssm.Canon("python", []).cat("ClassVar[bool]"), ("bool", False))
        self.assertEqual(ssm.Canon("python", []).cat("typing.ClassVar[bool]"), ("bool", False))

    def test_identical_rust_declarations_of_one_member_are_one_signature_and_different_ones_stay_overloads(self):
        import sdk_signature_model as ssm

        lines = [
            "struct ish.errors.IshError",
            "struct ish.errors.Error",
            "fn ish.errors.Error::code(&self) -> Option<&str>",
            "fn ish.errors.IshError::code(&self) -> Option<&str>",
            "fn ish.errors.Error::new(message: impl Into<String>, code: Option<&str>) -> Error",
            "fn ish.errors.IshError::new(message: impl Into<String>) -> IshError",
        ]
        model = ssm.Model("rust", [ssm.parse_rust(line) for line in lines])
        root = model.types["error:ish"]
        self.assertIn(("field", False, "code"), root.members)
        self.assertEqual(len(root.members[("ctor", False, "new")].sigs), 2)

    def test_a_get_accessor_beside_a_field_of_the_same_name_is_that_one_property_in_go_and_rust(self):
        import sdk_signature_model as ssm

        rust = ssm.Model("rust", [ssm.parse_rust(line) for line in [
            "struct ish.Sandbox",
            "field ish.Sandbox.root_dir: Option<String>",
            "fn ish.Sandbox::get_root_dir(&self) -> Result<String, Error>",
            "fn ish.Sandbox::get_other(&self) -> Result<String, Error>",
        ]])
        sandbox = rust.types["sandbox"]
        names = {k[2] for k in sandbox.members}
        self.assertIn("rootdir", names)
        self.assertNotIn("getrootdir", names)  # merged into the field of the same name
        self.assertIn("getother", names)  # no field `other`: a get_ accessor alone stays what it is

    def test_a_rust_async_function_setter_beside_the_blocking_one_is_one_member(self):
        import pathlib
        import sdk_signature_model as ssm

        text = "\n".join([
            "struct ish.types.XRequest",
            "fn ish.types.XRequest::engine(mut self, function: impl Fn(Map<String, Json>) -> Result<R, Error>) -> types.XRequest",
            "fn ish.types.XRequest::engine_async(mut self, function: impl Fn(Map<String, Json>) -> impl std::future::Future<Output = Result<R, Error>>) -> types.XRequest",
            "fn ish.types.XRequest::lone_async(mut self, function: impl Fn(Map<String, Json>) -> impl std::future::Future<Output = Result<R, Error>>) -> types.XRequest",
        ])
        saved = ssm.base.load_decls
        ssm.base.load_decls = lambda locks: {sdk: [] for sdk in ("python", "typescript", "go", "csharp", "java")}
        try:
            with tempfile.TemporaryDirectory() as directory:
                (pathlib.Path(directory) / "rust.txt").write_text(text)
                members = {k[2] for t in ssm.load_models(pathlib.Path(directory))["rust"].types.values() for k in t.members}
        finally:
            ssm.base.load_decls = saved
        self.assertIn("engine", members)
        self.assertNotIn("engineasync", members)  # the async form of the same member
        self.assertIn("loneasync", members)  # no blocking twin: it stays a member of its own

    def test_java_api_class_constructors_are_compared_while_dto_constructors_stay_consumed(self):
        for cls in ("AguiEvent", "Model", "RemoteAgent"):
            self.assertEqual(self.committed_findings(feature=lambda r, c=cls: r["feature"] == f"{c}.new (ctor)"), [], cls)
        self.assertEqual(self.committed_findings(feature=lambda r: r["feature"] == "SandboxExecuteRequest.new (ctor)"), [])

    def test_the_committed_locks_are_identical(self):
        self.assertEqual([row for row in gate.run().rows], [])

class FailClosedLockTests(unittest.TestCase):
    def test_a_missing_or_empty_rust_lock_fails_instead_of_becoming_no_declarations(self):
        import sdk_signature_model as model
        saved = model.base.load_decls
        model.base.load_decls = lambda locks: {sdk: [] for sdk in ("python", "typescript", "go", "csharp", "java")}
        try:
            with tempfile.TemporaryDirectory() as directory:
                locks = Path(directory)
                with self.assertRaises(FileNotFoundError):
                    model.load_models(locks)
                (locks / "rust.txt").write_text("\n\n", encoding="utf-8")
                with self.assertRaises(ValueError):
                    model.load_models(locks)
        finally:
            model.base.load_decls = saved



HANDLER_LOCKS = {
    "python": ["ish.client: def Thing.watch(self, handler: Callable[[str], Any], /) -> None"],
    "typescript": ["index: Thing.watch(handler: (value: string) => unknown): void"],
    "go": ["func ish.(*Thing) Watch(handler func(string) (any, error)) error"],
    "csharp": ["Thing.g/Thing: public void Watch(Func<string, object> handler)"],
    "java": ["Thing: public void watch(BiFunction<String, Cancellation, Object> handler)"],
}
RUST_HANDLER = ["fn ish.Thing::watch(&self, handler: ThingHandler)",
                "callback ish.ThingHandler = Arc<dyn Fn(String, &Cancellation) -> Result<Json, Error> + Send + Sync>"]


def findings_with(extra: dict, prefix: str = "Thing") -> list:
    """The findings of the base locks with the lines of `extra` ({sdk: [lines]}) added, for the features that start with `prefix`."""
    with tempfile.TemporaryDirectory() as directory:
        for sdk, lines in LOCKS.items():
            (Path(directory) / f"{sdk}.txt").write_text("\n".join([*lines, *extra.get(sdk, [])]) + "\n", encoding="utf-8")
        return [r for r in gate.run(Path(directory)).rows if r["feature"].startswith(prefix)]


class RustHandlerTypeTests(unittest.TestCase):
    """A Rust handler is an enum `Blocking` / `Async` over a function (the crate does not export it): the function the others take."""

    def test_a_handler_enum_is_the_function_the_other_sdks_take(self):
        self.assertEqual(findings_with({**HANDLER_LOCKS, "rust": RUST_HANDLER}), [])

    def test_a_name_the_lock_does_not_declare_as_a_callback_is_not_a_function(self):
        rows = findings_with({**HANDLER_LOCKS, "rust": ["fn ish.Thing::watch(&self, handler: ThingHandler)"]})
        self.assertTrue(any(r["rule"] == "signature" and "callable" in r["detail"] for r in rows), rows)

    def test_a_callback_is_not_a_type_of_the_api(self):
        self.assertEqual([r for r in findings_with({**HANDLER_LOCKS, "rust": RUST_HANDLER}, "ThingHandler")], [])

    def test_pairs_of_an_iterator_are_a_map_and_other_items_a_list(self):
        canon = gate.sm.Canon("rust", [])
        self.assertEqual(canon.cat("impl IntoIterator<Item = (impl Into<String>, impl Into<i64>)>")[0], "map<string,int>")
        self.assertEqual(canon.cat("impl IntoIterator<Item = impl Into<String>>")[0], "list<string>")
        self.assertNotIn("map<", canon.cat("impl IntoIterator<Item = (String, String, String)>")[0])  # a triple is not pairs

    def test_rust_callbacks_resolve_by_declaration_not_by_name(self):
        canon = gate.sm.Canon("rust", [])
        self.assertNotEqual(canon.cat("Option<ModelHandler>")[0], "callable")  # undeclared: just a type name
        declared = gate.sm.Canon("rust", [gate.sm.parse_rust("callback ish.ModelHandler = Arc<dyn Fn(String) -> Result<Json, Error> + Send + Sync>")])
        self.assertEqual(declared.cat("Option<ModelHandler>"), ("callable", True))
        self.assertEqual(declared.cat("crate::handlers::ModelHandler"), ("callable", False))


class PythonShapeTests(unittest.TestCase):
    def python_canon(self):
        kind = gate.sm.base.Decl("python", "ish.types: class Kind(str)", name="Kind", kind="type", type_kind="class", bases=["str"])
        plain = gate.sm.base.Decl("python", "ish.types: class Plain()", name="Plain", kind="type", type_kind="class")
        return gate.sm.Canon("python", [kind, plain])

    def test_a_literal_beside_the_open_enum_is_the_open_enum(self):
        canon = self.python_canon()
        self.assertEqual(canon.cat("Literal['a', 'b'] | Kind | None"), ("kind", True))
        self.assertEqual(canon.cat("Kind"), ("kind", False))

    def test_a_literal_beside_a_type_that_is_not_an_open_enum_stays_a_union(self):
        canon = self.python_canon()
        self.assertTrue(canon.cat("Literal['a', 'b'] | Plain")[0].startswith("union("))
        self.assertTrue(canon.cat("Kind | int")[0].startswith("union("))

    def test_a_field_call_without_a_default_is_a_required_member(self):
        has = gate.sm.python_has_default
        self.assertFalse(has("field(metadata={'key': 'spanId'})"))
        self.assertFalse(has(""))
        self.assertTrue(has("field(default=None, metadata={'key': 'spanId'})"))
        self.assertTrue(has("field(default_factory=list)"))
        self.assertTrue(has("None"))
        self.assertTrue(has("0"))


class HostFormTests(unittest.TestCase):
    """The host-ergonomics table's forms that the gate must not read as a missing member."""

    def test_an_optional_function_is_a_request_member_only_where_there_are_no_named_options(self):
        request = "datapolicyenginecheckrequest"
        for sdk in ("python", "typescript", "csharp"):
            self.assertTrue(gate.excused(sdk, request, ("field", False, "engine")), sdk)
        for sdk in ("go", "java", "rust"):
            self.assertFalse(gate.excused(sdk, request, ("field", False, "engine")), sdk)
        self.assertFalse(gate.excused("python", request, ("field", False, "agentname")))  # an ordinary option is not excused
        self.assertFalse(gate.excused("python", "thingrequest", ("field", False, "engine")))  # nor a function of a call the description does not have

    def test_an_async_kind_is_a_flag_of_the_base_type_in_go(self):
        def models(base_members):
            return {"go": SimpleNamespace(types={"tool": SimpleNamespace(members=base_members)}),
                    "java": SimpleNamespace(types={"tool": SimpleNamespace(members=base_members)})}
        self.assertTrue(gate.is_tool_kind(models({("field", False, "isasync"): 1}), "go", "asynctool"))
        self.assertFalse(gate.is_tool_kind(models({}), "go", "asynctool"))  # Go's Tool has no flag: the kind is missing
        self.assertFalse(gate.is_tool_kind(models({("field", False, "isasync"): 1}), "java", "asynctool"))
        self.assertFalse(gate.is_tool_kind(models({("field", False, "isasync"): 1}), "go", "thing"))  # not a kind of anything

    def test_rust_constructs_a_kind_with_new_returning_its_base(self):
        self.assertEqual(gate.sm.parse_rust("fn ish.AsyncTool::new(name: impl Into<String>) -> Tool").kind, "ctor")
        self.assertEqual(gate.sm.parse_rust("fn ish.Thing::new(name: impl Into<String>) -> Tool").kind, "method")  # no base: a method returning another type

    def test_go_pulls_with_next_and_next_async(self):
        both = SimpleNamespace(members={("method", False, "next"): 1, ("method", True, "next"): 1})
        blocking = SimpleNamespace(members={("method", False, "next"): 1})
        self.assertTrue(gate.pulls_instead("go", both, ("field", False, "aiter")))
        self.assertFalse(gate.pulls_instead("go", blocking, ("field", False, "aiter")))
        self.assertFalse(gate.pulls_instead("go", both, ("field", False, "result")))
        self.assertFalse(gate.pulls_instead("java", both, ("field", False, "aiter")))

    def test_a_python_subclass_is_built_by_its_base_constructor(self):
        ctor = {("ctor", False, "new"): 1}
        model = SimpleNamespace(sdk="python", types={"tool": SimpleNamespace(members=ctor)})
        self.assertTrue(gate.inherits(model, SimpleNamespace(bases=["tool"]), ("ctor", False, "new")))
        self.assertFalse(gate.inherits(model, SimpleNamespace(bases=["other"]), ("ctor", False, "new")))
        self.assertFalse(gate.inherits(model, SimpleNamespace(bases=["tool"]), ("method", False, "run")))
        self.assertFalse(gate.inherits(SimpleNamespace(sdk="java", types=model.types), SimpleNamespace(bases=["tool"]), ("ctor", False, "new")))

    def test_a_go_range_iterator_is_the_iteration_protocol(self):
        locks = {sdk: [] for sdk in LOCKS}
        stream = {"python": ["ish.streams: class ThingStream()", "ish.streams: def ThingStream.__iter__(self) -> ThingStream"],
                  "go": ["type ish.ThingStream struct", "func ish.(*ThingStream) Events() iter.Seq2[string, error]"]}
        self.assertEqual(locks, {sdk: [] for sdk in LOCKS})
        rows = findings_with(stream, "ThingStream")
        self.assertFalse(any("extra members" in r["detail"] and r["sdks"] == ["go"] for r in rows), rows)  # `Events` is `iter`, not an extra member

    def test_a_constructor_without_parameters_is_every_languages_default_constructor(self):
        kind = {"python": ["ish.client: class ThingKind()", "ish.client: def ThingKind.__init__(self) -> None"],
                "typescript": ["index: export declare class ThingKind"], "go": ["type ish.ThingKind struct"],
                "csharp": ["Thing.g: public sealed class ThingKind"], "rust": ["struct ish.ThingKind"], "java": ["ThingKind: public final class ThingKind"]}
        rows = findings_with(kind, "ThingKind")
        self.assertEqual([r for r in rows if r["rule"] == "member"], [])
        kind["typescript"].append("index: ThingKind.constructor(name: string)")  # one SDK that needs an argument is a real difference
        rows = findings_with(kind, "ThingKind")
        self.assertTrue(any(r["rule"] in ("member", "signature") and "ctor" in r["feature"] for r in rows), rows)


class EagerConstructionTests(unittest.TestCase):
    """0.2.1: a handle is built by its constructor, which takes the required members positionally, then ONE options value: Python
    `**options`, C# optional named parameters, TypeScript/Go/Rust/Java `<Type>Options` (declared by those four only). The handle used is the real
    `DocumentIndex` of api.json (`source` required; format_hint, full_read_chars, max_output_chars, max_read_lines optional)."""

    OPTION_FIELDS = ("format_hint", "full_read_chars", "max_output_chars", "max_read_lines")
    GOOD = {
        "python": ["ish.facades: class DocumentIndex(Object)",
                   "ish.facades: def DocumentIndex.__init__(self, source: str, /, **options: Unpack[types._DocumentIndexCreateRequestOptions]) -> None",
                   "ish.types: class _DocumentIndexCreateRequestOptions(TypedDict, total=False)",
                   "ish.types: field _DocumentIndexCreateRequestOptions.format_hint: str",
                   "ish.types: field _DocumentIndexCreateRequestOptions.full_read_chars: int",
                   "ish.types: field _DocumentIndexCreateRequestOptions.max_output_chars: int",
                   "ish.types: field _DocumentIndexCreateRequestOptions.max_read_lines: int"],
        "typescript": ["index: export declare class DocumentIndex",
                       "index: DocumentIndex.constructor(source: string, options?: DocumentIndexOptions)",
                       "index.types: export interface DocumentIndexOptions",
                       "index.types: DocumentIndexOptions.format_hint?: string",
                       "index.types: DocumentIndexOptions.full_read_chars?: number | bigint",
                       "index.types: DocumentIndexOptions.max_output_chars?: number | bigint",
                       "index.types: DocumentIndexOptions.max_read_lines?: number | bigint"],
        "go": ["type ish.DocumentIndex struct", "type ish.DocumentIndexOptions struct",
               "func ish.NewDocumentIndex(source string, opts DocumentIndexOptions) (*DocumentIndex, error)",
               'field ish.DocumentIndexOptions.FormatHint string `json:"format_hint,omitzero"`',
               'field ish.DocumentIndexOptions.FullReadChars *int `json:"full_read_chars,omitzero"`',
               'field ish.DocumentIndexOptions.MaxOutputChars *int `json:"max_output_chars,omitzero"`',
               'field ish.DocumentIndexOptions.MaxReadLines *int `json:"max_read_lines,omitzero"`'],
        "csharp": ["Classes.g: public sealed class DocumentIndex : IDisposable, IAsyncDisposable",
                   "Classes.g/DocumentIndex: public DocumentIndex(string source, long? maxOutputChars = default, long? maxReadLines = default, "
                   "long? fullReadChars = default, string? formatHint = default)"],
        "java": ["DocumentIndex: public final class DocumentIndex implements AutoCloseable, HandleOwner",
                 "DocumentIndex: public DocumentIndex(String source, DocumentIndexOptions options)",
                 "DocumentIndexOptions: public final class DocumentIndexOptions",
                 "DocumentIndexOptions: public DocumentIndexOptions()",
                 "DocumentIndexOptions: public DocumentIndexOptions withFormatHint(String value)",
                 "DocumentIndexOptions: public DocumentIndexOptions withFullReadChars(Long value)",
                 "DocumentIndexOptions: public DocumentIndexOptions withMaxOutputChars(Long value)",
                 "DocumentIndexOptions: public DocumentIndexOptions withMaxReadLines(Long value)",
                 "DocumentIndexOptions: public Long getFullReadChars()", "DocumentIndexOptions: public Long getMaxOutputChars()",
                 "DocumentIndexOptions: public Long getMaxReadLines()", "DocumentIndexOptions: public String getFormatHint()"],
        "rust": ["struct ish.DocumentIndex", "struct ish.DocumentIndexOptions",
                 "fn ish.DocumentIndex::new(source: impl Into<String>, opts: DocumentIndexOptions) -> Result<DocumentIndex, Error>",
                 "fn ish.DocumentIndexOptions::new() -> DocumentIndexOptions",
                 "field ish.DocumentIndexOptions.format_hint: String", "field ish.DocumentIndexOptions.full_read_chars: Option<i64>",
                 "field ish.DocumentIndexOptions.max_output_chars: Option<i64>", "field ish.DocumentIndexOptions.max_read_lines: Option<i64>"],
    }

    def rows(self, **changes):
        """The construction findings of DocumentIndex(Options) when each SDK's lines are replaced by `changes[sdk]` (a function of the good lines)."""
        extra = {sdk: (changes[sdk](lines) if sdk in changes else lines) for sdk, lines in self.GOOD.items()}
        return [r for r in findings_with(extra, "DocumentIndex") if r["rule"] in ("construction", "overload")]

    def test_the_declared_forms_have_no_finding(self):
        self.assertEqual(self.rows(), [])

    def test_a_go_constructor_without_the_options_value_is_found(self):
        rows = self.rows(go=lambda ls: [l.replace(", opts DocumentIndexOptions", "") for l in ls])
        self.assertTrue(any(r["sdks"] == ["go"] and "`opts: DocumentIndexOptions`" in r["detail"] for r in rows), rows)

    def test_a_rust_constructor_that_is_not_the_one_the_design_names_is_found(self):
        rows = self.rows(rust=lambda ls: [l.replace("source: impl Into<String>, opts", "opts") for l in ls])
        self.assertTrue(any(r["sdks"] == ["rust"] and "constructor must take" in r["detail"] for r in rows), rows)

    def test_java_takes_the_options_class_and_its_handle_has_no_with_setter(self):
        rows = self.rows(java=lambda ls: [l.replace(", DocumentIndexOptions options", "") for l in ls])
        self.assertTrue(any(r["sdks"] == ["java"] and "constructor must take" in r["detail"] for r in rows), rows)
        rows = self.rows(java=lambda ls: [*ls, "DocumentIndex: public DocumentIndex withFormatHint(String value)"])
        self.assertTrue(any(r["sdks"] == ["java"] and "no `with<Member>` setter" in r["detail"] for r in rows), rows)

    def test_typescript_takes_an_optional_options_parameter_and_declares_the_type(self):
        rows = self.rows(typescript=lambda ls: [l.replace("options?: DocumentIndexOptions", "options: DocumentIndexOptions") for l in ls])
        self.assertTrue(any(r["sdks"] == ["typescript"] and "an optional parameter" in r["detail"] for r in rows), rows)
        rows = self.rows(typescript=lambda ls: [l for l in ls if "DocumentIndexOptions.full_read_chars" not in l])
        self.assertTrue(any(r["sdks"] == ["typescript"] and "lacks the members ['fullreadchars']" in r["detail"] for r in rows), rows)
        rows = self.rows(typescript=lambda ls: [l for l in ls if "DocumentIndexOptions." not in l and "interface DocumentIndexOptions" not in l])
        self.assertTrue(any(r["sdks"] == ["typescript"] and "options type of DocumentIndex's constructor is not declared" in r["detail"] for r in rows), rows)

    def test_python_and_csharp_take_the_members_directly_and_declare_no_options_type(self):
        rows = self.rows(python=lambda ls: [l.replace("**options: Unpack[types._DocumentIndexCreateRequestOptions]", "options: dict") for l in ls])
        self.assertTrue(any(r["sdks"] == ["python"] and "`**options`" in r["detail"] for r in rows), rows)
        rows = self.rows(csharp=lambda ls: [*ls, "Classes.g: public sealed record DocumentIndexOptions"])
        self.assertTrue(any(r["sdks"] == ["csharp"] and "takes its members directly" in r["detail"] for r in rows), rows)
        rows = self.rows(csharp=lambda ls: [l.replace("long? maxReadLines = default, ", "") for l in ls])
        self.assertTrue(any(r["sdks"] == ["csharp"] and "optional parameters" in r["detail"] for r in rows), rows)

    def test_a_member_the_constructor_takes_as_another_type_is_found(self):
        # a required (positional) member
        rows = self.rows(go=lambda ls: [l.replace("NewDocumentIndex(source string,", "NewDocumentIndex(source int,") for l in ls])
        self.assertTrue(any(r["sdks"] == ["go"] and "member source is taken as different types" in r["detail"] for r in rows), rows)
        # an optional member: a C# parameter, a field of the Python `**options` TypedDict, a field of the options type
        rows = self.rows(csharp=lambda ls: [l.replace("long? maxReadLines", "string? maxReadLines") for l in ls])
        self.assertTrue(any(r["sdks"] == ["csharp"] and "member maxreadlines is taken as different types" in r["detail"] for r in rows), rows)
        rows = self.rows(python=lambda ls: [l.replace("max_read_lines: int", "max_read_lines: str") for l in ls])
        self.assertTrue(any(r["sdks"] == ["python"] and "member maxreadlines is taken as different types" in r["detail"] for r in rows), rows)
        rows = self.rows(rust=lambda ls: [l.replace("full_read_chars: Option<i64>", "full_read_chars: Option<bool>") for l in ls])
        self.assertTrue(any(r["sdks"] == ["rust"] and "member fullreadchars is taken as different types" in r["detail"] for r in rows), rows)

    def test_a_value_class_keeps_the_go_struct_literal_and_a_handle_does_not(self):
        self.assertTrue(gate.excused("go", "agent", ("ctor", False, "new")))  # a value class: a Go struct literal
        self.assertFalse(gate.excused("go", "documentindex", ("ctor", False, "new")))  # an eager handle: `NewDocumentIndex` is compared
        self.assertEqual(gate.options_name("HttpServer"), "HttpServerOptionsInit")  # `HttpServerOptions` is a schema type
        self.assertEqual(gate.options_name("Sandbox"), "SandboxOptions")

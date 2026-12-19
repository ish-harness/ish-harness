"""The signature-level parity gate must fail on every kind of divergence the audit found, and pass on identical SDKs."""

import sys
import re
import tempfile
import unittest
from pathlib import Path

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
    def test_identical_signatures_in_five_languages_have_no_finding(self):
        self.assertEqual(findings(), [])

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

    def test_java_root_error_accepts_raw_details_and_rejects_missing_or_non_json(self):
        self.assertEqual(self.committed_findings(feature=lambda r: r["rule"] == "error-class" and r["sdks"] == ["java"]), [])
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        for new_line, want in [("", "root error has no details"), ("IshError: public int getRawDetails()", "details is int, not JSON")]:
            with tempfile.TemporaryDirectory() as directory:
                for lock in real.glob("*.txt"):
                    text = lock.read_text(encoding="utf-8")
                    if lock.stem == "java":
                        text = text.replace("IshError: public Map<String, JsonNode> getRawDetails()", new_line)
                    (Path(directory) / lock.name).write_text(text, encoding="utf-8")
                rows = [r for r in gate.run(Path(directory)).rows if r["rule"] == "error-class" and r["sdks"] == ["java"]]
            self.assertTrue(any(want in r["detail"] for r in rows), (new_line, rows))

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


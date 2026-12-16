"""The signature-level parity gate must fail on every kind of divergence the audit found, and pass on identical SDKs."""

import sys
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
        rows = findings(python=(LOCKS["python"][1], "ish.client: def Thing.run(self, request: dto.ThingRequest | None=None, /) -> dto.ThingResponse"))
        self.assertTrue(any(r["rule"] == "signature" and "optional" in r["detail"] for r in rows), rows)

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

    def test_raw_json_and_inline_request_shapes_are_found(self):
        rows = findings(python=(LOCKS["python"][1], "ish.client: def Thing.run(self, request: dto.ThingRequest | Mapping[str, Any], /, *, extra: str) -> dict[str, Any]"))
        self.assertTrue(any(r["rule"] == "request-shape" for r in rows), rows)

    def test_java_prefix_overloads_are_one_method_with_optional_trailing_parameters(self):
        lines = LOCKS["java"][:]
        lines.insert(2, "Thing: public ThingResponse run()")
        with tempfile.TemporaryDirectory() as directory:
            for sdk, ls in LOCKS.items():
                (Path(directory) / f"{sdk}.txt").write_text("\n".join(lines if sdk == "java" else ls) + "\n", encoding="utf-8")
            rows = [r for r in gate.run(Path(directory)).rows if r["feature"].startswith("Thing.run") and r["rule"] != "overload"]
        self.assertTrue(any("optional" in r["detail"] for r in rows), rows)  # the request is optional only in Java: still a difference

    def construction_findings(self, mutate):
        """The findings of the committed locks with the Java lock changed by `mutate` (a list of lines in, a list out)."""
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                lines = lock.read_text(encoding="utf-8").splitlines()
                (Path(directory) / lock.name).write_text("\n".join(mutate(lines) if lock.stem == "java" else lines) + "\n", encoding="utf-8")
            return [r for r in gate.run(Path(directory)).rows if r["rule"] == "construction"]

    def test_construction_that_matches_the_getters_has_no_finding(self):
        self.assertEqual(self.construction_findings(lambda lines: lines), [])

    def test_a_getter_without_its_setter_or_a_setter_of_another_type_is_found(self):
        rows = self.construction_findings(lambda lines: [l for l in lines if not l.startswith("ToolDescriptor: public ToolDescriptor withParameters(")])
        self.assertTrue(any("ToolDescriptor" in r["feature"] and "no with<Member>" in r["feature"] for r in rows), rows)
        rows = self.construction_findings(lambda lines: [l.replace("ToolDescriptor withParameters(JsonNode value)", "ToolDescriptor withParameters(String value)") for l in lines])
        self.assertTrue(any("must take the member's type" in r["feature"] for r in rows), rows)

    def test_a_setter_without_a_getter_is_found(self):
        rows = self.construction_findings(lambda lines: [*lines, "ToolDescriptor: public ToolDescriptor withNothing(String value)"])
        self.assertTrue(any("sets no member" in r["feature"] for r in rows), rows)

    def test_a_positional_constructor_or_a_staged_entry_is_found(self):
        rows = self.construction_findings(lambda lines: [*lines, "ToolDescriptor: public ToolDescriptor(String name, String description)"])
        self.assertTrue(any("exactly one public no-argument constructor" in r["feature"] for r in rows), rows)
        rows = self.construction_findings(lambda lines: [*lines, "ToolDescriptor: public static NameStep withName(String value)"])
        self.assertTrue(any("staged construction" in r["feature"] for r in rows), rows)

    HANDLERS = {
        "python": ["ish.handlers: class AgentHandlers()", "ish.handlers: field AgentHandlers.tools: list[HostTool] = field(default_factory=list)",
                   "ish.handlers: field AgentHandlers.stream: StreamHandler | None = None"],
        "typescript": ["index: export declare class AgentHandlers", "index: AgentHandlers.tools?: HostTool[]", "index: AgentHandlers.stream?: StreamHandler"],
        "go": ["type ish.AgentHandlers struct", "field ish.AgentHandlers.Tools []HostTool", "field ish.AgentHandlers.Stream *StreamHandler"],
        "csharp": ["Handlers.g: public sealed record AgentHandlers", "Handlers.g/AgentHandlers: public IReadOnlyList<HostTool> Tools { get; set; } = []",
                   "Handlers.g/AgentHandlers: public StreamHandler? Stream { get; set; }"],
        "rust": ["struct ish.AgentHandlers", "impl ish.AgentHandlers: Default",
                 "field ish.AgentHandlers.tools: Vec<HostTool>", "field ish.AgentHandlers.stream: Option<StreamHandler>"],
        "java": ["AgentHandlers: public final class AgentHandlers", "AgentHandlers: public List<HostTool> getTools()", "AgentHandlers: public StreamHandler getStream()"],
    }

    def handler_findings(self, **changes):
        locks = {sdk: list(lines) for sdk, lines in self.HANDLERS.items()}
        for sdk, (old, new) in changes.items():
            locks[sdk] = [new if line == old else line for line in locks[sdk]]
        with tempfile.TemporaryDirectory() as directory:
            for sdk, lines in locks.items():
                (Path(directory) / f"{sdk}.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
            return [r for r in gate.run(Path(directory)).rows if r["feature"].startswith("AgentHandlers")]

    def test_the_lists_and_maps_of_the_handlers_start_empty_in_every_sdk_so_they_may_be_left_out(self):
        self.assertEqual(self.handler_findings(), [])  # TypeScript spells `tools?`, Python and the others a member with an empty default

    def test_goes_empty_constructor_is_the_default_construction_of_the_other_languages(self):
        self.assertEqual(self.handler_findings(go=("type ish.AgentHandlers struct", "type ish.AgentHandlers struct\nfunc ish.NewAgentHandlers() AgentHandlers")), [])
        rows = self.handler_findings(go=("type ish.AgentHandlers struct", "type ish.AgentHandlers struct\nfunc ish.NewAgentHandlers(name string) AgentHandlers"))
        self.assertTrue(any(r["feature"].startswith("AgentHandlers.new") for r in rows), rows)

    def test_a_handler_member_that_is_not_a_container_must_still_agree(self):
        rows = self.handler_findings(go=("field ish.AgentHandlers.Stream *StreamHandler", "field ish.AgentHandlers.Stream StreamHandler"))
        self.assertTrue(any(r["rule"] == "signature" and "optional" in r["detail"] for r in rows), rows)

    def test_agent_handlers_without_default_container_declaration_is_found(self):
        rows = self.handler_findings(rust=("impl ish.AgentHandlers: Default", ""))
        self.assertTrue(any(r["rule"] == "signature" and "required in rust" in r["detail"] for r in rows), rows)
        rows = self.handler_findings(python=("ish.handlers: field AgentHandlers.tools: list[HostTool] = field(default_factory=list)",
                                              "ish.handlers: field AgentHandlers.tools: list[HostTool]"))
        self.assertTrue(any(r["rule"] == "signature" and "required in python" in r["detail"] for r in rows), rows)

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

    def test_go_client_open_async_must_be_next_to_new_ish_client_not_on_client_options(self):
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                lines = lock.read_text(encoding="utf-8").splitlines()
                if lock.stem == "go":
                    lines = [l for l in lines if "NewIshClientAsync" not in l]
                    lines.append("func ish.(ClientOptions) OpenAsync() *Future[IshClient]")
                (Path(directory) / lock.name).write_text("\n".join(lines) + "\n", encoding="utf-8")
            rows = gate.run(Path(directory)).rows
        self.assertTrue(any("ClientOptions.openAsync" in r["feature"] or "IshClient.openAsync" in r["feature"] for r in rows), rows)

    def test_required_field_on_generated_type_is_found_even_if_all_sdks_agree(self):
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                text = lock.read_text(encoding="utf-8")
                if lock.stem == "java":
                    text = text.replace("A2aClearRequest: public String getHandle()", "A2aClearRequest: public int getHandle()")
                (Path(directory) / lock.name).write_text(text, encoding="utf-8")
            rows = [r for r in gate.run(Path(directory)).rows if r["feature"] == "A2aClearRequest.handle (field)"]
        self.assertTrue(any(r["rule"] == "signature" and "required in java" in r["detail"] for r in rows), rows)

    def test_go_error_without_root_base_is_found(self):
        real = Path(__file__).resolve().parents[2] / "generator" / "api"
        with tempfile.TemporaryDirectory() as directory:
            for lock in real.glob("*.txt"):
                text = lock.read_text(encoding="utf-8")
                if lock.stem == "go":
                    text = text.replace("type ish.AmbiguityError struct{ root *Error }", "type ish.AmbiguityError struct")
                (Path(directory) / lock.name).write_text(text, encoding="utf-8")
            rows = [r for r in gate.run(Path(directory)).rows if r["rule"] == "error-class" and r["feature"] == "AmbiguityError"]
        self.assertTrue(any("only base must be IshError" in r["detail"] for r in rows), rows)

    def test_typescript_int_union_maps_to_int_only_for_number_or_bigint(self):
        import sdk_signature_model as ssm

        ts = ssm.Canon("typescript", [])
        py = ssm.Canon("python", [])
        self.assertEqual(ts.cat("number | bigint"), ("int", False))
        self.assertEqual(ts.cat("(number | bigint)[]"), ("list<int>", False))
        self.assertEqual(ts.cat("string | bigint"), ("union(int|string)", False))
        self.assertEqual(py.cat("number | bigint"), ("union(int|number)", False))

    def test_the_committed_locks_are_identical(self):
        self.assertEqual([row for row in gate.run().rows], [])

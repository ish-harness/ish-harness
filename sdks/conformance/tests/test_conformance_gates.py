"""The conformance suite's own gates: scope, error codes, families, operation reach, identical requests, workflows, cap."""

import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent / "generator"))
import check_conformance_coverage as cov  # noqa: E402
import operation_exercise as ox  # noqa: E402

HOSTS = list(cov.HOSTS)


def tree(root: Path) -> None:
    (root / "sdks/conformance").mkdir(parents=True)
    (root / "crates/ish-core/schemas").mkdir(parents=True)
    w = lambda p, v: (root / p).write_text(v if isinstance(v, str) else json.dumps(v), encoding="utf-8")  # noqa: E731
    w("sdks/conformance/cases.json", {"cases": [{"id": "a", "level": "sdk", "items": ["A.1"], "expected": {"error": True, "code": "boom"}}]})
    w("sdks/conformance/release-items.json", {"items": [{"id": "A.1", "title": "reasoning"}]})
    w("crates/ish-core/schemas/error-codes.json", {"codes": {"boom": {"type": "Boom"}}})
    w("sdks/conformance/capabilities.json", {"feature_inventory": [{"id": "f", "scope": "portable", "differential_status": "covered", "cases": ["a"]}]})
    w("sdks/conformance/operation_exposure.json", {"rust_internal": {"x.internal": "internal: r"}, "exceptions": {}, "untested": {}})
    w("sdks/conformance/operation-conformance.json", {"operations": {"op.one": HOSTS, "x.internal": []}})
    w("sdks/conformance/operation-differential.json", {})
    (root / "sdks/generator/api").mkdir(parents=True)
    surface = {"sdk_locks": {}}
    for sdk in HOSTS:
        text = f"{sdk} lock\n"
        w(f"sdks/generator/api/{sdk}.txt", text)
        surface["sdk_locks"][sdk] = {"declarations": 1, "sha256": hashlib.sha256(text.encode()).hexdigest()}
    w("sdks/conformance/public-api-surface.json", surface)


class CoverageGateTests(unittest.TestCase):
    def check(self, mutate=None):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            tree(root)
            if mutate:
                mutate(root)
            return cov.check(root)

    def edit(self, rel, fn):
        def run(root):
            p = root / rel
            doc = json.loads(p.read_text())
            fn(doc)
            p.write_text(json.dumps(doc))
        return run

    def test_a_complete_suite_passes(self):
        self.assertEqual(self.check(), [])

    def test_every_case_declares_a_level(self):
        problems = self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].pop("level")))
        self.assertTrue(any("declares no level" in p for p in problems))
        problems = self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(level="cli")))
        self.assertTrue(any("declares no level" in p for p in problems))

    def test_a_rust_level_case_lists_only_rust_and_is_accepted(self):
        # a rust_tests case is level rust; it is checked by its own rules (here: it names no suites), never for its scope or level
        problems = self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(level="rust", kind="rust_tests", sdks=["rust"])))
        self.assertFalse(any("must list" in p or "only a `rust_tests` case" in p for p in problems), problems)
        # negative: a rust case without the one-SDK scope, or with more SDKs, fails
        self.assertTrue(any("must list" in p for p in self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(level="rust")))))
        self.assertTrue(any("must list" in p for p in self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(level="rust", sdks=["rust", "go"])))))

    def test_only_a_rust_tests_case_may_be_level_rust(self):
        problems = self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(level="rust", kind="basic", sdks=["rust"])))
        self.assertIn("case a is level `rust` but is a `basic` case: only a `rust_tests` case runs in Rust alone", problems)
        problems = self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(level="rust", sdks=["rust"])))
        self.assertTrue(any("only a `rust_tests` case runs in Rust alone" in p for p in problems), problems)

    def test_an_sdk_level_case_listing_sdks_lists_all_six(self):
        self.assertEqual(self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(sdks=list(HOSTS)))), [])
        self.assertTrue(any("skips" in p for p in self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(sdks=["rust"])))))

    def test_every_release_item_needs_a_case_and_a_case_names_only_real_items(self):
        problems = self.check(self.edit("sdks/conformance/release-items.json", lambda d: d["items"].append({"id": "B.9", "title": "extra"})))
        self.assertTrue(any("release item B.9" in p and "has no case" in p for p in problems))
        problems = self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(items=["A.1", "Z.9"])))
        self.assertTrue(any("unknown release item 'Z.9'" in p for p in problems))
        problems = self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].pop("items")))
        self.assertTrue(any("release item A.1" in p for p in problems))

    def test_a_case_may_not_skip_a_host_sdk_or_run_in_rust_alone(self):
        self.assertTrue(any("skips" in p for p in self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(sdks=["rust", "go", "java"])))))
        self.assertTrue(any("skips" in p for p in self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(sdks=["rust"])))))

    def test_every_error_code_must_be_asserted(self):
        problems = self.check(self.edit("crates/ish-core/schemas/error-codes.json", lambda d: d["codes"].update(other={"type": "Other"})))
        self.assertEqual([p for p in problems if "not asserted" in p], ["error code 'other' is not asserted by any `sdk` level case (no `code` value in the expected of a case the six SDKs run)"])

    def test_an_error_code_named_only_by_a_rust_tests_case_is_not_asserted(self):
        rust_case = {"id": "r", "level": "rust", "kind": "rust_tests", "sdks": ["rust"], "suites": [], "expected": {"passed": [], "codes": ["other"]}}

        def add(d):
            d["cases"].append(rust_case)
        problems = self.check(lambda root: (self.edit("crates/ish-core/schemas/error-codes.json", lambda d: d["codes"].update(other={"type": "Other"}))(root),
                                            self.edit("sdks/conformance/cases.json", add)(root)))
        self.assertTrue(any(p.startswith("error code 'other' is not asserted") for p in problems), problems)
        # the same code in the expected of a case the six SDKs run is asserted
        problems = self.check(lambda root: (self.edit("crates/ish-core/schemas/error-codes.json", lambda d: d["codes"].update(other={"type": "Other"}))(root),
                                            self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0]["expected"].update(error_code="other"))(root)))
        self.assertFalse(any("not asserted" in p for p in problems), problems)

    def test_a_covered_family_must_name_existing_cases(self):
        self.assertTrue(any("names no cases" in p for p in self.check(self.edit("sdks/conformance/capabilities.json", lambda d: d["feature_inventory"][0].update(cases=[])))))
        self.assertTrue(any("unknown case" in p for p in self.check(self.edit("sdks/conformance/capabilities.json", lambda d: d["feature_inventory"][0].update(cases=["zz"])))))

    def test_a_family_must_declare_its_scope_and_status(self):
        problems = self.check(self.edit("sdks/conformance/capabilities.json", lambda d: d["feature_inventory"][0].pop("scope")))
        self.assertTrue(any("feature family 'f' declares no scope" in p for p in problems), problems)
        problems = self.check(self.edit("sdks/conformance/capabilities.json", lambda d: d["feature_inventory"][0].update(scope="everywhere")))
        self.assertTrue(any("feature family 'f' declares no scope" in p for p in problems), problems)
        problems = self.check(self.edit("sdks/conformance/capabilities.json", lambda d: d["feature_inventory"][0].pop("differential_status")))
        self.assertTrue(any("feature family 'f' declares no `differential_status`" in p for p in problems), problems)

    def test_operations_must_be_reached_by_all_five_and_have_no_exceptions(self):
        self.assertTrue(any("reached only by" in p for p in self.check(self.edit("sdks/conformance/operation-conformance.json", lambda d: d["operations"].update({"op.one": ["go"]})))))
        self.assertTrue(any("exceptions.go" in p for p in self.check(self.edit("sdks/conformance/operation_exposure.json", lambda d: d.update(exceptions={"go": {"op.one": "not_applicable: x"}})))))

    def test_an_internal_operation_reason_names_a_function_not_a_line(self):
        problems = self.check(self.edit("sdks/conformance/operation_exposure.json", lambda d: d["rust_internal"].update({"x.internal": "internal: called by ffi.rs:3627"})))
        self.assertTrue(any("rust_internal.x.internal cites a source line" in p for p in problems), problems)
        problems = self.check(self.edit("sdks/conformance/operation_exposure.json", lambda d: d["rust_internal"].update({"x.internal": "internal: called by `plan_agent_request` in ffi/agent_request.rs"})))
        self.assertEqual(problems, [])

    def test_differing_requests_fail(self):
        self.assertTrue(any("different requests" in p for p in self.check(self.edit("sdks/conformance/operation-differential.json", lambda d: d.update({"c": {"o": {}}})))))

    def test_every_sdk_must_be_inventoried_and_current(self):
        self.assertTrue(any("does not inventory go" in p for p in self.check(self.edit("sdks/conformance/public-api-surface.json", lambda d: d["sdk_locks"].pop("go")))))
        self.assertTrue(any("stale java" in p for p in self.check(self.edit("sdks/conformance/public-api-surface.json", lambda d: d["sdk_locks"]["java"].update(sha256="0")))))

    def test_the_committed_suite_is_complete(self):
        self.assertEqual(cov.check(), [])


class OperationReachTests(unittest.TestCase):
    def test_request_differences_cover_keys_values_and_counts(self):
        a = {("c", "go"): [("op", '{"a":1}')], ("c", "java"): [("op", '{"a":1}')]}
        self.assertEqual(ox.differential_errors(a), [])
        keys = {("c", "go"): [("op", '{"a":1}')], ("c", "java"): [("op", '{"a":1,"b":2}')]}
        self.assertTrue(any("keys" in e for e in ox.differential_errors(keys)))
        values = {("c", "go"): [("op", '{"a":1}')], ("c", "java"): [("op", '{"a":2}')]}
        self.assertTrue(any("values" in e for e in ox.differential_errors(values)))
        counts = {("c", "go"): [("op", '{"a":1}')], ("c", "java"): [("op", '{"a":1}'), ("op", '{"a":1}')]}
        self.assertTrue(any("counts" in e for e in ox.differential_errors(counts)))

    def test_a_null_member_on_the_wire_fails(self):
        clean = {("c", "go"): [("a2a.clear", '{"handle":"h"}')]}
        self.assertEqual(ox.null_member_errors(clean), [])
        self.assertTrue(any("/handle" in e for e in ox.null_member_errors({("c", "go"): [("a2a.clear", '{"handle":null}')]})))
        untyped = {("c", "java"): [("abi.validate", '{"operation":"x","payload":{"a":null}}')]}
        self.assertEqual(ox.null_member_errors(untyped), [])

    def test_a_null_any_json_member_is_data_but_a_null_typed_member_still_fails(self):
        # abi.validate's `payload` is any JSON: validating the JSON value null is a request, not an SDK sending an unset member as null.
        self.assertEqual(ox.null_member_errors({("c", "go"): [("abi.validate", '{"operation":"x","payload":null}')]}), [])
        # a typed member of the same request (`operation` is text) stays refused when null.
        self.assertTrue(any("/operation" in e for e in ox.null_member_errors({("c", "go"): [("abi.validate", '{"operation":null,"payload":null}')]})))

    def test_spellings_of_one_request_compare_equal_but_a_real_difference_fails(self):
        # a plain member (the schema's zero stands for absent) holding its zero value is absent: Rust's typed value cannot tell them apart
        same = {("c", "go"): [("context.document.read", '{"handle":"h","key":"k","full":false}')],
                ("c", "rust"): [("context.document.read", '{"handle":"h","key":"k"}')]}
        self.assertEqual(ox.differential_errors(same), [])
        # ... a non-zero value of that member, or a member the other SDK lacks, still differs
        other = {("c", "go"): [("context.document.read", '{"handle":"h","key":"k","full":true}')],
                 ("c", "rust"): [("context.document.read", '{"handle":"h","key":"k"}')]}
        self.assertTrue(ox.differential_errors(other))
        extra_member = {("c", "go"): [("context.document.read", '{"handle":"h","key":"k","start_line":3}')],
                        ("c", "rust"): [("context.document.read", '{"handle":"h","key":"k"}')]}
        self.assertTrue(ox.differential_errors(extra_member))
        # the members of `extra` stand beside the object's own members
        extra_same = {("c", "go"): [("context.document.read", '{"handle":"h","key":"k","zzz":3}')],
                      ("c", "rust"): [("context.document.read", '{"handle":"h","key":"k","extra":{"zzz":3}}')]}
        self.assertEqual(ox.differential_errors(extra_same), [])
        # a key of `extra` that is a declared member (supplied or not) is refused by Rust, never folded
        collides = {("c", "go"): [("context.document.read", '{"handle":"h","key":"k","start_line":3}')],
                    ("c", "rust"): [("context.document.read", '{"handle":"h","key":"k","extra":{"start_line":3}}')]}
        self.assertTrue(ox.differential_errors(collides))
        # an optional member (zero is a value) is not dropped: `limit: 0` differs from an absent limit
        optional = {("c", "go"): [("events.poll", '{"subscription":"s","limit":0}')],
                    ("c", "rust"): [("events.poll", '{"subscription":"s"}')]}
        self.assertTrue(ox.differential_errors(optional))

    @unittest.skipIf(ox.native_library() is None, "layers are compared by Rust's own answer: build ish-core or set ISH_NATIVE_LIBRARY")
    def test_layers_that_merge_to_one_request_are_one_request(self):
        a = {("c", "go"): [("agent.request.layer", '{"layers":[{},{"name":"a","instructions":"i"},{"user_prompt":"p"}]}')]}
        b = {("c", "rust"): [("agent.request.layer", '{"layers":[{"name":"a"},{"instructions":"i","user_prompt":"p"},{"user_prompt":"p"}]}')]}
        self.assertEqual(ox.differential_errors({**a, **b}), [])
        c = {("c", "rust"): [("agent.request.layer", '{"layers":[{"name":"a"},{"instructions":"other","user_prompt":"p"},{"user_prompt":"p"}]}')]}
        self.assertTrue(ox.differential_errors({**a, **c}))
        # a later layer replaces an earlier one's member
        d = {("c", "rust"): [("agent.request.layer", '{"layers":[{"name":"z","instructions":"i"},{"name":"a"},{"user_prompt":"p"}]}')]}
        self.assertEqual(ox.differential_errors({**a, **d}), [])

    def test_a_null_member_of_a_union_variant_fails(self):
        types = json.loads(ox.DESCRIPTION.read_text(encoding="utf-8"))["types"]
        union = {"k": "type", "name": "Condition"}
        self.assertEqual(ox.null_members({"op": "eq", "path": "a", "value": {"x": None}}, union, types), [])  # the content of untyped JSON is data
        self.assertEqual(ox.null_members({"op": "eq", "path": "a"}, union, types), [])
        self.assertEqual(ox.null_members({"op": "eq", "path": None}, union, types), ["/path"])
        self.assertEqual(ox.null_members({"all": [{"op": "eq", "path": None}]}, union, types), ["/all/0/path"])

    def test_unit_test_traces_cannot_count_as_reach(self):
        self.assertFalse(hasattr(ox, "collect_unit_test_ops"))
        self.assertNotIn("unit_test_ops", ox.evaluate.__code__.co_varnames)

    def test_a_per_sdk_exception_is_not_allowed(self):
        errors = ox.evaluate({}, write=False)
        self.assertTrue(any("never reached" in e for e in errors))


class HardCapTests(unittest.TestCase):
    def test_the_generation_gate_runs_the_surface_checks_and_fails_with_them(self):
        import check_generated
        ran = []

        def run(argv):
            ran.append(Path(argv[-1]).name)
            return subprocess.CompletedProcess(argv, 1 if argv[-1].endswith("check_rust_features.py") else 0)

        self.assertEqual(check_generated.surface_problems(run), ["sdks/generator/check_rust_features.py failed"])
        self.assertEqual(ran, ["check_member_optionality.py", "check_rust_features.py"])

    def test_the_hand_written_cap_is_one_constant_for_every_sdk(self):
        import check_generated
        self.assertLessEqual(check_generated.HAND_WRITTEN_CAP, 150)
        self.assertEqual(set(check_generated.KERNELS), {"python", "typescript", "go", "csharp", "java"})
        self.assertEqual(check_generated.KERNEL_CAP, check_generated.HAND_WRITTEN_CAP)

    def test_the_budget_file_can_never_sit_above_the_cap(self):
        import check_generated
        budget = json.loads((HERE / "sdk_size_budget.json").read_text())["budget"]
        self.assertTrue(all(v <= check_generated.HAND_WRITTEN_CAP for v in budget.values()), budget)


if __name__ == "__main__":
    unittest.main()

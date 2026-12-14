"""The conformance suite's own gates: scope, error codes, families, operation reach, identical requests, workflows, cap."""

import hashlib
import json
import shutil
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
RUN = "python sdks/conformance/run.py --sdk all --require-complete --require-surface-complete"


def tree(root: Path) -> None:
    (root / "sdks/conformance").mkdir(parents=True)
    (root / "crates/ish-core/schemas").mkdir(parents=True)
    (root / ".github/workflows").mkdir(parents=True)
    (root / ".github/actions/sdk-conformance").mkdir(parents=True)
    w = lambda p, v: (root / p).write_text(v if isinstance(v, str) else json.dumps(v), encoding="utf-8")  # noqa: E731
    w("sdks/conformance/cases.json", {"cases": [{"id": "a", "expected": {"error": True, "code": "boom"}}]})
    w("crates/ish-core/schemas/error-codes.json", {"codes": {"boom": {"type": "Boom"}}})
    w("sdks/conformance/capabilities.json", {"feature_inventory": [{"id": "f", "differential_status": "covered", "cases": ["a"]}]})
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
    w(".github/actions/sdk-conformance/action.yml", f"runs:\n  steps:\n    - run: {RUN}\n")
    w(".github/workflows/ci.yml", "jobs:\n  c:\n    steps:\n      - uses: ./.github/actions/sdk-conformance\n")
    w(".github/workflows/parity.yml", f"jobs:\n  p:\n    steps:\n      - run: {RUN}\n")
    w(".github/workflows/release-all.yml",
      "jobs:\n  conformance:\n    steps:\n      - uses: ./.github/actions/sdk-conformance\n\n"
      "  approve:\n    needs: [prepare, conformance]\n    steps: []\n\n  publish-pypi:\n    needs: [approve, prepare]\n    steps: []\n")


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

    def test_a_case_may_not_skip_a_host_sdk_or_run_in_rust_alone(self):
        self.assertTrue(any("skips" in p for p in self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(sdks=["rust", "go", "java"])))))
        self.assertTrue(any("skips" in p for p in self.check(self.edit("sdks/conformance/cases.json", lambda d: d["cases"][0].update(sdks=["rust"])))))

    def test_every_error_code_must_be_asserted(self):
        problems = self.check(self.edit("crates/ish-core/schemas/error-codes.json", lambda d: d["codes"].update(other={"type": "Other"})))
        self.assertEqual([p for p in problems if "not asserted" in p], ["error code 'other' is not asserted by any case (no `code` value in a case's expected)"])

    def test_a_covered_family_must_name_existing_cases(self):
        self.assertTrue(any("names no cases" in p for p in self.check(self.edit("sdks/conformance/capabilities.json", lambda d: d["feature_inventory"][0].update(cases=[])))))
        self.assertTrue(any("unknown case" in p for p in self.check(self.edit("sdks/conformance/capabilities.json", lambda d: d["feature_inventory"][0].update(cases=["zz"])))))

    def test_operations_must_be_reached_by_all_five_and_have_no_exceptions(self):
        self.assertTrue(any("reached only by" in p for p in self.check(self.edit("sdks/conformance/operation-conformance.json", lambda d: d["operations"].update({"op.one": ["go"]})))))
        self.assertTrue(any("exceptions.go" in p for p in self.check(self.edit("sdks/conformance/operation_exposure.json", lambda d: d.update(exceptions={"go": {"op.one": "not_applicable: x"}})))))

    def test_differing_requests_fail(self):
        self.assertTrue(any("different requests" in p for p in self.check(self.edit("sdks/conformance/operation-differential.json", lambda d: d.update({"c": {"o": {}}})))))

    def test_release_must_wait_for_conformance(self):
        def drop(root):
            p = root / ".github/workflows/release-all.yml"
            p.write_text(p.read_text().replace("[prepare, conformance]", "prepare"))
        self.assertTrue(any("approve" in p for p in self.check(drop)))

    def test_ci_must_run_the_full_command(self):
        def drop(root):
            p = root / ".github/actions/sdk-conformance/action.yml"
            p.write_text(p.read_text().replace("--require-complete", ""))
        self.assertTrue(any("sdk-conformance action" in p for p in self.check(drop)))

    def test_every_sdk_must_be_inventoried_and_current(self):
        self.assertTrue(any("does not inventory go" in p for p in self.check(self.edit("sdks/conformance/public-api-surface.json", lambda d: d["sdk_locks"].pop("go")))))
        self.assertTrue(any("stale java" in p for p in self.check(self.edit("sdks/conformance/public-api-surface.json", lambda d: d["sdk_locks"]["java"].update(sha256="0")))))

    def test_the_committed_suite_is_not_complete_yet(self):
        self.assertGreater(len(cov.check()), 0)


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

    def test_unit_test_traces_cannot_count_as_reach(self):
        self.assertFalse(hasattr(ox, "collect_unit_test_ops"))
        self.assertNotIn("unit_test_ops", ox.evaluate.__code__.co_varnames)

    def test_a_per_sdk_exception_is_not_allowed(self):
        errors = ox.evaluate({}, write=False)
        self.assertTrue(any("never reached" in e for e in errors))


class HardCapTests(unittest.TestCase):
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

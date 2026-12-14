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

    def test_the_committed_locks_are_not_identical_until_the_goal_is_met(self):
        # The gate must fail on the current locks: they differ in thousands of signatures. When this starts failing, the
        # SDKs are identical and this test is to be deleted together with the work it tracked.
        self.assertGreater(len(gate.run().rows), 0)


if __name__ == "__main__":
    unittest.main()

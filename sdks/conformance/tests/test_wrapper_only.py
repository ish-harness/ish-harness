"""The uniform wrapper-only gate: one implementation, the same rules for Python, TypeScript, Go, C#, Java and Rust."""

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check_wrapper_only.py"
SPEC = importlib.util.spec_from_file_location("check_wrapper_only", SCRIPT)
checker = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
sys.modules[SPEC.name] = checker
SPEC.loader.exec_module(checker)


def branches(sdk: str, suffix: str, source: str) -> dict:
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / f"x{suffix}"
        path.write_text(source, encoding="utf-8")
        rows, _ = checker.callables_of(sdk, path)
        return {row["symbol"]: row["branches"] for row in rows}


def seeded(root: Path) -> Path:
    """`root` with an empty source file in every SDK the scan reads (the scan refuses an SDK without sources): a test writes only the files it is about."""
    for base, suffix in checker.SOURCES.values():
        extension = suffix if isinstance(suffix, str) else suffix[0]
        if not any((root / base).rglob("*" + extension)):
            (root / base).mkdir(parents=True, exist_ok=True)
            (root / base / f"seed{extension}").write_text("", encoding="utf-8")
    return root


class BranchCountTests(unittest.TestCase):
    def test_short_circuit_operators_and_switch_cases_count_in_every_language(self):
        self.assertEqual(branches("typescript", ".ts", "function f(a, b, c) { return a && b || c ?? 1; }")["f"], 3)
        self.assertEqual(branches("python", ".py", "def f(a, b, c):\n    return a and b or c\n")["f"], 2)
        self.assertEqual(branches("csharp", ".cs", "class C { int F(int? a, bool b, bool c) { return (a ?? 1) + (b && c ? 1 : 0); } }")["C.F"], 3)
        self.assertEqual(branches("java", ".java", "class C { boolean f(boolean a, boolean b) { return a && b || a; } }")["C.f"], 2)
        self.assertGreaterEqual(branches("typescript", ".ts", "function f(x) { switch (x) { case 1: return 1; case 2: return 2; default: return 3; } }")["f"], 3)
        self.assertGreaterEqual(branches("go", ".go", "package p\nfunc f(x int) int { switch x { case 1: return 1; case 2: return 2 }; return 0 }")["f"], 2)

    def test_the_scan_reads_all_six_sdks(self):
        self.assertLessEqual({"python", "typescript", "go", "csharp", "java", "rust"}, set(checker.SOURCES))
        self.assertIn("six SDKs", checker.__doc__.splitlines()[0])

    def test_rust_is_the_sixth_sdk_with_the_same_rules(self):
        src = "pub fn a(x: i32, y: bool) -> i32 { if x > 0 && y { return 1; } for i in 0..3 { if i == 1 || y {} } match x { 1 => 1, _ => 3 } }"
        self.assertEqual(branches("rust", ".rs", src)["a"], 7)

    def test_guards_count_there_is_no_guard_exemption(self):
        go = "package p\nfunc f(a, b, c error) error {\n if a != nil { return a }\n if b != nil { return b }\n if c != nil { return c }\n if a == b { return nil }\n return nil\n}\n"
        self.assertEqual(branches("go", ".go", go)["f"], 4)
        java = "class C { void f(Object a, Object b) { if (a == null) return; if (b == null) return; if (a == b) return; if (b != a) return; } }"
        self.assertEqual(branches("java", ".java", java)["C.f"], 4)

    def test_typescript_private_and_anonymous_callables_are_scanned(self):
        source = ("class K { #hidden(a: number) { if (a) { if (a > 1) { if (a > 2) { if (a > 3) { return 1; } } } } return 0; }\n"
                  "  private composeRequest(a: number) { return a ? (a > 1 ? (a > 2 ? (a > 3 ? 1 : 2) : 3) : 4) : 5; } }\n"
                  "const cb = (a: number) => { if (a) { if (a > 1) { if (a > 2) { if (a > 3) { return 1; } } } } };\n")
        rows = branches("typescript", ".ts", source)
        self.assertGreater(rows["K.composeRequest"], checker.MAX_BRANCHES)
        self.assertGreater(rows["K.#hidden"], checker.MAX_BRANCHES)
        self.assertGreater(rows["cb"], checker.MAX_BRANCHES)

    def test_nested_callables_are_counted_on_their_own(self):
        rows = branches("python", ".py", "def outer(a):\n    def inner(b):\n        if b:\n            if b > 1:\n                return 1\n    return inner\n")
        self.assertEqual(rows["outer"], 0)
        self.assertEqual(rows["outer.inner"], 2)


class FindingTests(unittest.TestCase):
    def test_sdk_worded_errors_are_found_but_rust_envelope_errors_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            go = Path(directory) / "x.go"
            go.write_text('package p\nimport "errors"\nfunc f() error { return errors.New("closed by the SDK") }\n'
                          'func g(env E) error { return NewIshError(env.Message) }\n'
                          'func h(env E) error { return fromEnvelope(env.Code, env.Message, env.Details) }\n', encoding="utf-8")
            sites = checker.error_sites("go", go)
            self.assertEqual([s['line'] for s in sites], [3, 4])  # errors.New and NewIshError are flagged; fromEnvelope is Rust's relay
            ts = Path(directory) / "x.ts"
            ts.write_text('function ok(e: any) { throw fromEnvelope(e); }\n'
                          'function fake1() { throw new Error("envelope.error"); }\n'
                          'function fake2() { throw new Error("fromEnvelope( fake"); }\n', encoding="utf-8")
            self.assertEqual([s['line'] for s in checker.error_sites("typescript", ts)], [2, 3])
            py = Path(directory) / "x.py"
            py.write_text("def f():\n    raise ValueError('mine')\ndef g():\n    raise asyncio.CancelledError()\nassert 1\n", encoding="utf-8")
            self.assertEqual(len(checker.error_sites("python", py)), 2)  # the raise and the assert; cancellation is the primitive's own
            cs = Path(directory) / "x.cs"
            cs.write_text("class C { void F(object a) { ArgumentNullException.ThrowIfNull(a); throw new IshException(\"mine\"); } }", encoding="utf-8")
            self.assertEqual(len(checker.error_sites("csharp", cs)), 2)

    def test_thrown_variable_must_be_provably_caught_or_catalogue_or_rust_answer(self):
        # Positive: caught exception or catalogue host error / require
        self.assertEqual(self.sites("typescript", ".ts", "function f() { try { g(); } catch (err) { throw err; } }"), [])
        self.assertEqual(self.sites("python", ".py", 'def f():\n    err = _host_error("no_handle", {})\n    raise err\n'), [])
        # Negative: pre-built SDK error thrown via a variable
        self.assertEqual(len(self.sites("typescript", ".ts", 'function f() { const err = new Error("mine"); throw err; }')), 1)
        self.assertEqual(len(self.sites("csharp", ".cs", 'class C { void F() { var err = new IshException("mine"); throw err; } }')), 1)
        self.assertEqual(len(self.sites("java", ".java", 'class C { void f() { IshException err = new IshException("mine"); throw err; } }')), 1)
        self.assertEqual(len(self.sites("python", ".py", 'def f():\n    err = ValueError("mine")\n    raise err\n')), 1)

    def test_catalogue_host_errors_are_not_constructed_errors_but_any_other_code_is(self):
        fixtures = {
            "python": (".py", 'def f():\n    raise _host_error("library_not_found", {"path": 1})\n', 'def f():\n    raise _host_error("my_own_code", {})\n'),
            "typescript": (".ts", 'function f() { throw hostError("nul_byte"); }\n', 'function f() { throw hostError("my_own_code"); }\n'),
            "go": (".go", 'package p\nfunc f() error { return hostError("decode_failed", nil, nil) }\nfunc g() error { return errors.New("x") }\n', None),
            "csharp": (".cs", 'class C { void F() { throw HostErrors.Make("no_handle", null); } }', 'class C { void F() { throw HostErrors.Make("my_own_code", null); } }'),
            "java": (".java", 'class C { void f() { throw HostErrors.raise("no_handle", null, null); } }', 'class C { void f() { throw new IshException("mine"); } }'),
            "rust": (".rs", 'fn f() -> Result<(), E> { Err(crate::runtime::require("creator", "missing", None)) }', 'fn f() -> Result<(), E> { Err(my_error("x")) }'),
        }
        with tempfile.TemporaryDirectory() as directory:
            for sdk, (suffix, accepted, refused) in fixtures.items():
                ok, bad = Path(directory) / f"ok{suffix}", Path(directory) / f"bad{suffix}"
                ok.write_text(accepted, encoding="utf-8")
                sites = [site["line"] for site in checker.error_sites(sdk, ok)]
                self.assertEqual(sites, [3] if sdk == "go" else [], sdk)  # the go fixture's errors.New (line 3) is still found
                if refused:
                    bad.write_text(refused, encoding="utf-8")
                    self.assertEqual(len(checker.error_sites(sdk, bad)), 1, sdk)

    def sites(self, sdk: str, suffix: str, source: str) -> list[dict]:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / f"x{suffix}"
            path.write_text(source, encoding="utf-8")
            return checker.error_sites(sdk, path)

    def test_a_rejection_handler_may_rethrow_the_error_it_was_given_but_not_another_variable(self):
        relay = "function f(p: Promise<string>) { return p.then((id) => id, (error) => { cleanup(); throw error; }); }"
        self.assertEqual(self.sites("typescript", ".ts", relay), [])
        catch_form = "function f(p: Promise<string>) { return p.catch((error) => { throw error; }); }"
        self.assertEqual(self.sites("typescript", ".ts", catch_form), [])
        # the first argument of `then` is the success handler: its parameter is a value, not a caught error
        self.assertEqual(len(self.sites("typescript", ".ts", "function f(p: Promise<Error>) { return p.then((value) => { throw value; }); }")), 1)
        self.assertEqual(len(self.sites("typescript", ".ts", "function f(p: Promise<string>) { const mine = new Error('x'); return p.then((id) => id, (error) => { throw mine; }); }")), 1)

    def test_a_blank_go_variable_is_not_module_state(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "sdks/go").mkdir(parents=True)
            (root / "sdks/go/x.go").write_text("package p\nvar _ atomic.Bool\nvar counter atomic.Int64\n", encoding="utf-8")
            found = checker.scan(seeded(root))["findings"]["mutable-state"]
            self.assertEqual([f["detail"].split(":")[0] for f in found if f["sdk"] == "go"], ["counter"])

    def test_a_variable_named_code_is_not_a_catalogue_code(self):
        refused = {
            "python": (".py", "def f(code):\n    raise _host_error(code, {})\n"),
            "typescript": (".ts", "function f(code: string) { throw hostError(code); }\n"),
            "java": (".java", "class C { void f(String code) { throw HostErrors.raise(code, null, null); } }"),
            "csharp": (".cs", "class C { void F(string code) { throw HostErrors.Make(code, null); } }"),
            "rust": (".rs", "fn f(code: &str) -> Result<(), E> { Err(host_error(code, None, None)) }"),
        }
        for sdk, (suffix, source) in refused.items():
            self.assertEqual(len(self.sites(sdk, suffix, source)), 1, sdk)

    def test_a_code_passes_through_only_inside_the_accessor_from_its_own_parameter(self):
        inside = "class HostErrors { internal static T Raise<T>(string code, Exception? cause) => throw Make(code, cause); }"
        self.assertEqual(self.sites("csharp", ".cs", inside), [])
        # the maker called outside the accessor, with a parameter that is not the accessor's own, or with a code that is not a host code
        self.assertEqual(len(self.sites("csharp", ".cs", "class Other { static T Raise<T>(string code) => throw Make(code, null); }")), 1)
        self.assertEqual(len(self.sites("csharp", ".cs", "class HostErrors { static T Raise<T>(string code) { var mine = code + \"x\"; throw Make(mine, null); } }")), 1)
        self.assertEqual(len(self.sites("csharp", ".cs", "class HostErrors { static T Raise<T>(string code) => throw Make(\"my_own_code\", null); }")), 1)
        self.assertEqual(len(self.sites("csharp", ".cs", "class C { void F() { throw Make(\"no_handle\", null); } }")), 1)  # a bare Make is not the accessor

    def test_the_accessor_with_a_host_code_literal_is_accepted_and_with_any_other_literal_is_not(self):
        self.assertEqual(self.sites("typescript", ".ts", 'function f() { throw hostError("no_handle"); }'), [])
        self.assertEqual(len(self.sites("typescript", ".ts", 'function f() { throw hostError("no_handle_at_all"); }')), 1)
        self.assertEqual(len(self.sites("python", ".py", 'def f():\n    raise _host_error("unclassified_error")\n')), 1)  # a Rust code, not a host code

    def test_rust_asked_errors_are_accepted_only_for_a_function_that_really_asks_rust(self):
        site = 'Err(require(subject, "not_registered", None))'
        self.assertTrue(checker.catalogue_host_error("rust", site, None, frozenset({"require"})))
        self.assertFalse(checker.catalogue_host_error("rust", site, None, frozenset()))
        self.assertFalse(checker.catalogue_host_error("rust", 'Err(my_require(subject))', None, frozenset({"require"})))
        self.assertTrue(checker.catalogue_host_error("rust", "Err(variant_refused(variant))", None, frozenset({"variant_refused"})))
        with tempfile.TemporaryDirectory() as directory:
            honest, words = Path(directory) / "a.rs", Path(directory) / "b.rs"
            honest.write_text("pub fn require(s: &str) -> Error { native_call(HOST_STATE_REQUIRE, s) }\n"
                              "pub fn variant_refused(n: &str) -> E { E::custom(decode_failed(n)) }\n", encoding="utf-8")
            words.write_text('pub fn require(s: &str) -> Error { /* HOST_STATE_REQUIRE */ if false { native_call(HOST_STATE_REQUIRE, s); } Error::new("my own words") }\n'
                             'pub fn variant_refused(n: &str) -> E { /* decode_failed( */ E::custom("my own words") }\n', encoding="utf-8")
            self.assertEqual(checker.proven_asked("rust", [honest]), frozenset({"require", "variant_refused"}))
            self.assertEqual(checker.proven_asked("rust", [words]), frozenset())
            java_bad = Path(directory) / "Bad.java"
            java_bad.write_text('class Bad { IshException require(String m) { /* "host.state.require" */ if (false) { lib.call("host.state.require", ""); } return new IshException(m); } }', encoding="utf-8")
            self.assertEqual(checker.proven_asked("java", [java_bad]), frozenset())
        # An unrelated require(...) call (not IshClient.require / crate::runtime::require) is not accepted
        self.assertEqual(len(self.sites("java", ".java", 'class Other { void f() { throw Other.require("mine"); } }')), 1)
        self.assertEqual(len(self.sites("rust", ".rs", 'fn f() -> Result<(), E> { Err(evil::require("mine")) }')), 1)
        self.assertEqual(checker.verified_asked("rust"), frozenset({"require", "variant_refused"}))  # the crate's own
        self.assertEqual(checker.verified_asked("java"), frozenset({"require"}))  # Java's client.require asks host.state.require
        self.assertEqual(checker.verified_asked("python"), frozenset({"require"}))  # Python's _kernel.require asks host.state.require
        for sdk in ("typescript", "go", "csharp"):
            self.assertEqual(checker.verified_asked(sdk), frozenset(), sdk)  # no other SDK asks Rust this way

    def test_a_rust_test_module_is_a_test_file_like_a_go_test_file(self):
        self.assertTrue((checker.ROOT / "crates/ish-harness/src/envelope_tests.rs").is_file())
        self.assertFalse(any(p.name in checker.GENERATED_RUST_TESTS for p in checker.source_files("rust")))
        self.assertFalse(any(p.name.endswith("_test.go") for p in checker.source_files("go")))
        self.assertTrue(any(p.name == "runtime.rs" for p in checker.source_files("rust")))  # the crate's other sources are scanned
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "crates/ish-harness/src").mkdir(parents=True)
            (root / "crates/ish-harness/src/envelope_tests.rs").write_text("fn t() {}", encoding="utf-8")
            (root / "crates/ish-harness/src/custom_tests.rs").write_text("fn sneaky() {}", encoding="utf-8")
            names = [p.name for p in checker.source_files("rust", root)]
            self.assertEqual(names, ["custom_tests.rs"])

    def test_only_cancellation_wait_may_hold_a_typescript_timer(self):
        rows = [{"symbol": "Cancellation.wait", "line": 10, "end_line": 18},
                {"symbol": "Cancellation.wait.<anonymous@12>", "line": 12, "end_line": 16},
                {"symbol": "Cancellation.onCancel", "line": 20, "end_line": 25},
                {"symbol": "Host.notice", "line": 30, "end_line": 35}]
        self.assertTrue(checker.caller_timeout_timer("typescript", "setTimeout", 13, rows))
        self.assertFalse(checker.caller_timeout_timer("typescript", "setTimeout", 19, rows))  # after wait's end_line
        self.assertFalse(checker.caller_timeout_timer("typescript", "setTimeout", 31, rows))
        self.assertFalse(checker.caller_timeout_timer("typescript", "setInterval", 13, rows))
        self.assertFalse(checker.caller_timeout_timer("go", "time.NewTimer", 13, rows))
        self.assertFalse(checker.caller_timeout_timer("typescript", "setTimeout", 5, rows))
        # Literal delay inside wait() must be rejected when scanning real TS source
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "sdks/typescript/src").mkdir(parents=True)
            (root / "sdks/typescript/src/c.ts").write_text(
                'class C { async wait(timeout?: number) { const limit = unionAnswer(loadNative(), "WaitTimeout", timeout); setTimeout(() => {}, 5000); } }\n',
                encoding="utf-8",
            )
            findings = checker.scan(seeded(root))["findings"]["forbidden"]
            self.assertTrue(any("setTimeout" in f["detail"] for f in findings), findings)
            (root / "sdks/typescript/src/c.ts").write_text(
                'class C { async wait(timeout?: number) { const limit = unionAnswer(loadNative(), "WaitTimeout", timeout); setTimeout(() => {}, limit.milliseconds); } }\n',
                encoding="utf-8",
            )
            self.assertEqual(checker.scan(seeded(root))["findings"]["forbidden"], [])

    def test_every_sdks_cancellation_wait_is_held_to_one_rule_no_clamp_of_its_own(self):
        rows = [{"symbol": "Cancellation.wait", "line": 10, "end_line": 18}, {"symbol": "Cancellation.Wait", "line": 20, "end_line": 28},
                {"symbol": "Cancellation.await", "line": 30, "end_line": 38}, {"symbol": "wait_milliseconds", "line": 40, "end_line": 48},
                {"symbol": "Cancellation.onCancel", "line": 50, "end_line": 58}]
        clamps = {
            "typescript": "x\n" * 11 + "Math.min(timeout * 1000, 2147483647)",
            "python": "x\n" * 11 + "min(timeout, 2147483.0)",
            "go": "x\n" * 21 + "math.Min(timeout, math.MaxInt32)",
            "csharp": "x\n" * 21 + "Math.Clamp(timeout.Value, 0, int.MaxValue / 1000.0)",
            "java": "x\n" * 31 + "Math.max(0, (long) (timeout * 1000))",
            "rust": "x\n" * 41 + "secs.max(0.0)",
        }
        for sdk, code in clamps.items():
            self.assertTrue(checker.wait_clamps(code, rows), sdk)  # a clamp inside a wait callable is found in every SDK
        outside = "x\n" * 51 + "Math.min(a, b)"
        self.assertEqual(checker.wait_clamps(outside, rows), [])  # the same arithmetic elsewhere is not a wait clamp
        plain = "x\n" * 11 + "this._event.wait(limit['milliseconds'] / 1000)"
        self.assertEqual(checker.wait_clamps(plain, rows), [])  # waiting the milliseconds Rust answered is what a wait does
        self.assertTrue(checker.caller_timeout_timer("typescript", "setTimeout", 13, rows))  # the one timer: TypeScript's wait
        self.assertFalse(checker.caller_timeout_timer("typescript", "setTimeout", 51, rows))

    def test_a_wait_ends_at_its_end_line_and_a_row_without_one_is_not_a_wait(self):
        rows = [{"symbol": "Cancellation.wait", "line": 10, "end_line": 18}, {"symbol": "Host.notice", "line": 30, "end_line": 35}]
        self.assertTrue(checker.in_wait(10, rows))
        self.assertTrue(checker.in_wait(18, rows))
        self.assertFalse(checker.in_wait(19, rows))  # the functions after wait() are not waits
        self.assertFalse(checker.in_wait(32, rows))
        late = "x\n" * 18 + "Math.min(a, b)"  # line 19: after the wait's end
        self.assertEqual(checker.wait_clamps(late, rows), [])
        with self.assertRaises(KeyError):  # a row that does not say where it ends cannot bound a wait
            checker.in_wait(40, [{"symbol": "Cancellation.wait", "line": 10}])

    def test_module_state_is_found_when_written_and_lookup_tables_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "m.py").write_text("_cache = {}\nTABLE = {'a': 1}\ndef put(k, v):\n    _cache[k] = v\n", encoding="utf-8")
            text = (root / "m.py").read_text()
            hits = [m.group("name") for m in checker.MUTABLE_STATE["python"].finditer(text)]
            self.assertEqual(hits, ["_cache"])


class CBridgeTests(unittest.TestCase):
    """The C of the Go SDK (the cgo bridge) is scanned like every other SDK source: it is plumbing, not a second place to decide."""

    def scan_bridge(self, source: str) -> dict:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "sdks/go/internal/native").mkdir(parents=True)
            (root / "sdks/go/internal/native/bridge.c").write_text(source, encoding="utf-8")
            return checker.scan(seeded(root))

    def test_a_bridge_that_reads_an_answer_or_does_the_lookup_is_refused(self):
        source = ("#include <stdlib.h>\n#include <string.h>\n#include <sys/stat.h>\n"
                  "int load(const char *p) {\n  char *answer = abi_check(4, 0);\n  if (!answer || !strstr(answer, \"ok\")) return 1;\n"
                  "  struct stat s;\n  return getenv(\"X\") && stat(p, &s) == 0;\n}\n")
        details = " ".join(f["detail"] for f in self.scan_bridge(source)["findings"]["forbidden"])
        for needle in ("reads the text of an answer", "decides the lookup"):
            self.assertIn(needle, details)

    def test_a_bridge_function_with_a_fourth_branch_is_over_budget_and_static_state_is_state(self):
        source = ("static int ready;\nint f(int a, int b) {\n  if (a) { ready = 1; }\n  if (b) { return 1; }\n  if (a && b) { return 2; }\n  return a ? 3 : 4;\n}\n")
        result = self.scan_bridge(source)
        rows = [c for c in result["callables"] if c["sdk"] == "go-c"]
        self.assertEqual([(c["symbol"], c["branches"]) for c in rows], [("f", 5)])
        self.assertEqual([f["detail"].split(":")[0] for f in result["findings"]["mutable-state"]], ["ready"])

    def test_a_bridge_loader_or_memory_primitive_outside_declared_wrappers_is_refused(self):
        bad = "void ish_go_call_extra(char *dst, const char *src) {\n  strcpy(dst, src);\n  dlopen(\"x\", 0);\n}\n"
        findings = self.scan_bridge(bad)["findings"]["forbidden"]
        self.assertEqual(len(findings), 2, findings)
        good = "static void *ish_symbol(void *h, const char *n) {\n  return dlsym(h, n);\n}\n"
        self.assertEqual(self.scan_bridge(good)["findings"]["forbidden"], [])

    def test_a_bridge_error_site_and_header_are_scanned(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "sdks/go/internal/native").mkdir(parents=True)
            (root / "sdks/go/internal/native/bridge.c").write_text('const char *bad(void) { return "my error"; }\n', encoding="utf-8")
            (root / "sdks/go/internal/native/bridge.h").write_text('static int leak;\nstatic inline void touch(void) { leak = 1; }\n', encoding="utf-8")
            result = checker.scan(seeded(root))
            self.assertEqual(len(result["findings"]["constructed-error"]), 1)
            self.assertEqual(len(result["findings"]["mutable-state"]), 1)

    def test_the_committed_bridge_is_scanned_and_clean(self):
        result = checker.scan()
        self.assertTrue([c for c in result["callables"] if c["sdk"] == "go-c"], "no C callable was scanned")
        self.assertEqual([f for rows in result["findings"].values() for f in rows if f["sdk"] == "go-c"], [])
        self.assertEqual([c for c in result["callables"] if c["sdk"] == "go-c" and c["branches"] > checker.MAX_BRANCHES], [])


class AllowlistTests(unittest.TestCase):
    def base(self, **entry):
        row = {"sdk": "python", "file": "sdks/python/src/ish/_kernel.py", "symbol": "unwrap", "category": "abi-marshal",
               "reason": "decodes the envelope", "max_branches": 6}
        row.update(entry)
        callables = [{"sdk": "python", "file": "sdks/python/src/ish/_kernel.py", "symbol": "unwrap", "line": 1, "branches": 6}]
        return {"categories": list(checker.PLUMBING_CATEGORIES), "entries": [row]}, callables

    def test_a_valid_entry_is_accepted(self):
        doc, callables = self.base()
        self.assertEqual(checker.check_allowlist(doc, callables)[0], [])

    def test_entries_must_name_a_real_symbol_a_plumbing_file_and_a_category(self):
        for override, needle in (({"symbol": "nope"}, "no such callable"), ({"category": "behaviour"}, "category"),
                                 ({"file": "sdks/python/src/ish/client.py"}, "does not exist|only the kernel"),
                                 ({"max_branches": 5}, "exceed the pinned"), ({"reason": ""}, "no reason")):
            doc, callables = self.base(**override)
            problems = " ".join(checker.check_allowlist(doc, callables)[0])
            self.assertRegex(problems, needle, override)

    def test_an_entry_for_a_callable_within_budget_is_stale(self):
        doc, callables = self.base()
        callables[0]["branches"] = 2
        self.assertIn("stale", " ".join(checker.check_allowlist(doc, callables)[0]))

    def test_the_committed_allowlist_has_only_live_plumbing_entries(self):
        result = checker.scan()
        problems, _ = checker.check_allowlist(checker.load_allowlist(), result["callables"])
        self.assertEqual(problems, [])


if __name__ == "__main__":
    unittest.main()

"""sdks/generator/check_template_decisions.py: every rule fires on a minimal example and stays quiet on plumbing."""

import importlib.util
import json
import re
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "generator" / "check_template_decisions.py"
SPEC = importlib.util.spec_from_file_location("check_template_decisions", SCRIPT)
gate = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
sys.modules[SPEC.name] = gate
SPEC.loader.exec_module(gate)


def rules(lang: str, source: str, origin: str = "template") -> set[str]:
    return {f.rule for f in gate.scan_code(lang, textwrap.dedent(source), origin)}


class Case(unittest.TestCase):
    def fires(self, rule: str, lang: str, source: str) -> None:
        self.assertIn(rule, rules(lang, source), f"{rule} must fire for {lang}: {source!r}")

    def quiet(self, rule: str, lang: str, source: str) -> None:
        self.assertNotIn(rule, rules(lang, source), f"{rule} must stay quiet for {lang}: {source!r}")


class LexerTests(Case):
    def test_comments_and_string_bodies_are_not_code(self):
        self.quiet("POLICY", "python", "# time.sleep(1)\nx = 'time.sleep(1)'\n")
        self.quiet("REWRITE", "typescript", "// names.sort()\nconst s = \"names.sort()\";\n")
        self.quiet("REWRITE", "go", "/* sort.Strings(x) */\nvar s = `sort.Strings(x)`\n")
        self.quiet("DEFAULT", "rust", "// x.unwrap_or(0)\nlet s = \"x.unwrap_or(0)\";\n")

    def test_emitter_strings_are_read_but_generator_words_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "go_x.py"
            path.write_text(textwrap.dedent('''
                """Docstring: sort.Strings(names)."""
                def emit(n):
                    if n < 0:
                        raise SystemExit("sort.Strings(x) is not allowed")
                    return f"\\tsort.Strings(names{n})\\n"
                '''), encoding="utf-8")
            found = gate.scan_emitter("go", path, Path(directory))
            self.assertEqual([f.rule for f in found], ["REWRITE"])
            self.assertEqual(found[0].origin, "emitter")


class ErrTextTests(Case):
    def test_fires_for_a_text_the_sdk_words_in_every_language(self):
        self.fires("ERR-TEXT", "python", 'raise IshError._from_envelope({"error": "native call returned NULL"})')
        self.fires("ERR-TEXT", "typescript", 'throw fromEnvelope({ error: "native call returned NULL" });')
        self.fires("ERR-TEXT", "go", 'return nil, fromEnvelope("", "native call returned NULL", nil)')
        self.fires("ERR-TEXT", "csharp", 'var source = text ?? Errors.Host<string>(null, "native call returned NULL");')
        self.fires("ERR-TEXT", "java", 'throw IshException.library("native call returned NULL");')
        self.fires("ERR-TEXT", "rust", 'let text = text.ok_or_else(|| Error::library("native call returned NULL"))?;')

    def test_quiet_for_rusts_envelope_state_requests_and_the_catalogue(self):
        self.quiet("ERR-TEXT", "python", "raise IshError._from_envelope(envelope, cause)")
        self.quiet("ERR-TEXT", "typescript", "throw fromEnvelope(envelope, cause);")
        self.quiet("ERR-TEXT", "go", "return nil, fromEnvelope(parsed.Code, parsed.Error, details)")
        self.quiet("ERR-TEXT", "csharp", "Errors.Fail(code, message);")
        self.quiet("ERR-TEXT", "java", 'throw client.require(subject, "closed", label);')
        self.quiet("ERR-TEXT", "rust", "Error::from_envelope(&envelope)")
        self.quiet("ERR-TEXT", "python", 'raise host_error("native_null")')
        self.quiet("ERR-TEXT", "java", 'throw HostErrors.of("native call returned NULL");')


class ErrCodeTests(Case):
    def test_fires_for_a_code_literal_and_for_classification_by_code(self):
        self.fires("ERR-CODE", "go", 'return fromEnvelope("invalid_argument", text, nil)')
        self.fires("ERR-CODE", "csharp", 'return Errors.Host<T>("invalid_argument", error.Message);')
        self.fires("ERR-CODE", "python", 'if error.code == "approval_required":\n    pass')
        self.fires("ERR-CODE", "typescript", 'if (error.code === "approval_required") {}')
        self.fires("ERR-CODE", "java", 'if (error.code().equals("approval_required")) {}')
        self.fires("ERR-CODE", "rust", 'if error.code == "approval_required" {}')

    def test_quiet_for_codes_that_pass_through_and_the_generated_class_table(self):
        self.quiet("ERR-CODE", "go", "return fromEnvelope(parsed.Code, parsed.Error, details)")
        self.quiet("ERR-CODE", "python", "code = envelope.get('code')\nraise IshError._from_envelope(envelope)")
        self.quiet("ERR-CODE", "csharp", '["invalid_argument"] = (code, message, details, cause) => new InvalidArgumentException(code, message, details, cause),')
        self.quiet("ERR-CODE", "csharp", 'throw HostErrors.Of("invalid_argument");')


class DefaultTests(Case):
    def test_fires_for_a_default_in_every_language(self):
        self.fires("DEFAULT", "python", 'value = options.get("timeout", 30)')
        self.fires("DEFAULT", "python", "names = given or []")
        self.fires("DEFAULT", "typescript", "const limit = options.limit ?? 10;")
        self.fires("DEFAULT", "go", "return cmp.Or(value, fallback)")
        self.fires("DEFAULT", "csharp", "var limit = request.Limit ?? 10;")
        self.fires("DEFAULT", "csharp", "public IReadOnlyList<string> Names { get; init; } = [];")
        self.fires("DEFAULT", "java", "int limit = options.getOrDefault(\"limit\", 10);")
        self.fires("DEFAULT", "rust", "let limit = request.limit.unwrap_or(10);")
        self.fires("DEFAULT", "rust", '#[serde(rename = "tools", default)]\npub tools: Vec<Tool>,')
        # a class field with an initialiser (TypeScript, Java) and Jackson's default argument for an absent node
        self.fires("DEFAULT", "typescript", "export class Options {\n  names?: string[] = [];\n}\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  public limit = 10;\n}\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  label: string = \"x\";\n}\n")
        self.fires("DEFAULT", "java", "class Options {\n  public List<String> names = new ArrayList<>();\n}\n")
        self.fires("DEFAULT", "java", "class Options {\n  private int limit = 10;\n}\n")
        self.fires("DEFAULT", "java", 'String variant = node.path("variant").asText("");')
        self.fires("DEFAULT", "java", "long limit = node.path(\"limit\").asLong(5);")

    def test_quiet_for_absent_values_and_optional_members(self):
        self.quiet("DEFAULT", "python", "value = options.get('timeout')\nother = given or None")
        self.quiet("DEFAULT", "typescript", "const limit = options.limit ?? null;")
        self.quiet("DEFAULT", "rust", "let v = x.unwrap_or(Json::Null);")
        self.quiet("DEFAULT", "rust", '#[serde(rename = "tools", default, skip_serializing_if = "Option::is_none")]\npub tools: Option<Vec<Tool>>,')
        self.quiet("DEFAULT", "python", "extra: dict[str, Any] = field(default_factory=dict)")
        self.quiet("DEFAULT", "typescript", "export class Session {\n  private raised: string[] = [];\n}\n")
        self.quiet("DEFAULT", "typescript", "function f() {\n  const out: string[] = [];\n  this.items = [];\n}\n")
        self.quiet("DEFAULT", "java", "class Cancellation {\n  private final List<Runnable> listeners = new ArrayList<>();\n}\n")
        self.quiet("DEFAULT", "java", "void f() {\n  List<String> out = new ArrayList<>();\n}\n")
        self.quiet("DEFAULT", "java", 'String variant = node.path("variant").textValue();')


class ValidateTests(Case):
    def test_fires_outside_a_codec_function(self):
        self.fires("VALIDATE", "python", "def prepare(request):\n    if isinstance(request.name, str):\n        pass\n")
        self.fires("VALIDATE", "typescript", 'function check(value) {\n  if (typeof value === "string") { return 1; }\n}\n')
        self.fires("VALIDATE", "go", "func check(name string) {\n\tif len(name) == 0 {\n\t}\n}\n")
        self.fires("VALIDATE", "csharp", 'class C { void Check(string name) {\n  if (name == "") { }\n} }\n')
        self.fires("VALIDATE", "java", "class C {\n  void check(String name) {\n    if (name.isEmpty()) { }\n  }\n}\n")
        self.fires("VALIDATE", "rust", "fn check(name: &str) {\n    if name.is_empty() {}\n}\n")

    def test_quiet_inside_a_codec_function_and_for_native_status_checks(self):
        self.quiet("VALIDATE", "python", "def decode(hint, data):\n    if isinstance(data, dict):\n        return data\n")
        self.quiet("VALIDATE", "typescript", 'function encode(value) {\n  return typeof value === "bigint" ? 1 : 2;\n}\n')
        self.quiet("VALIDATE", "go", "func marshalOpen(x any) {\n\tif len(members) == 0 {\n\t}\n}\n")
        self.quiet("VALIDATE", "go", "func spawn() {\n\tif status != 0 {\n\t}\n}\n")
        self.quiet("VALIDATE", "java", "class C {\n  boolean equals(Object other) {\n    return other instanceof C;\n  }\n}\n")


class VariantTests(Case):
    def test_fires_for_trial_decoding_and_guard_tables(self):
        self.fires("VARIANT", "python", "guard = getattr(variant, 'GUARD', {})")
        self.fires("VARIANT", "csharp", "private static readonly IshVariantGuardAttribute[] Guards = typeof(T).GetCustomAttributes();")
        self.fires("VARIANT", "go", "func decodeUnion(raw []byte, variants []variantDecoder) (any, error) {")
        self.fires("VARIANT", "java", "return Json.firstOf(\"Condition\", node, ConditionAll::decode);")
        self.fires("VARIANT", "rust", ".or_else(|| pick::<ConditionAll>(&json, \"op\", &[]).map(Self::All))")
        self.fires("VARIANT", "typescript", 'throw new X("data did not match any variant of Condition");')

    def test_quiet_for_decoding_on_the_discriminator_rust_wrote(self):
        self.quiet("VARIANT", "python", "kind = data['variant']\nreturn VARIANTS[kind](**data)")
        self.quiet("VARIANT", "go", "switch envelope.Variant {\ncase \"all\":\n}\n")


class RewriteTests(Case):
    def test_fires_for_reordering_merging_and_coercion(self):
        self.fires("REWRITE", "python", "names = sorted(handlers)")
        self.fires("REWRITE", "python", "request = {**request, **fixed}")
        self.fires("REWRITE", "python", "pairs = list(zip(names, handlers))")
        self.fires("REWRITE", "typescript", "names.sort();")
        self.fires("REWRITE", "typescript", "const merged = { ...request, handle: id };")
        self.fires("REWRITE", "typescript", "return Number.isSafeInteger(value) ? value : BigInt(context.source);")
        self.fires("REWRITE", "go", "sort.Strings(names)")
        self.fires("REWRITE", "csharp", "var names = handlers.Keys.OrderBy(k => k).ToList();")
        self.fires("REWRITE", "csharp", "request = request with { Handle = id };")
        self.fires("REWRITE", "java", "List<String> names = keys.stream().sorted().toList();")
        self.fires("REWRITE", "rust", "names.sort();")

    def test_a_number_kind_is_rusts_answer_not_the_sdks_in_typescript_and_go(self):
        # the decision itself (the magnitude, the lexeme, a rename of the merge) is a finding, whatever it is named
        self.fires("REWRITE", "typescript", "if (!Number.isInteger(value) || source.includes(\".\")) return value;")
        self.fires("REWRITE", "typescript", "return value > Number.MAX_SAFE_INTEGER ? BigInt(source) : value;")
        self.fires("REWRITE", "typescript", "const wide = value >= 2 ** 53;")
        self.fires("REWRITE", "typescript", "if (/[.eE]/.test(source)) return value;")
        self.fires("REWRITE", "typescript", "if (Math.trunc(v) === v) return BigInt(source);")
        self.fires("REWRITE", "typescript", "if (v % 1 === 0) return value;")
        self.fires("REWRITE", "typescript", "const wide = value >= 9007199254740992 || value >= (1n << 53n);")
        self.fires("REWRITE", "typescript", "function bad(source: string) { return BigInt(source); }")
        self.fires("REWRITE", "typescript", "const T = { WideInteger: (_v: unknown, s: string) => BigInt(s) };")
        self.fires("REWRITE", "typescript", 'if (s.includes(".")) return value;')
        self.fires("REWRITE", "go", "if whole.IsInt64() { return whole.Int64() }")
        self.fires("REWRITE", "go", "if strings.ContainsAny(text, \".eE\") { return float }")
        self.fires("REWRITE", "go", 'if strings.Contains(s, ".") { return float }')
        self.fires("REWRITE", "go", "if strings.ContainsRune(s, 'e') { return float }")
        self.fires("REWRITE", "go", 'if bytes.ContainsAny(b, ".eE") { return float }')
        self.fires("REWRITE", "go", "n, err := strconv.Atoi(s)")
        self.fires("REWRITE", "go", "n, err := strconv.ParseInt(s, 10, 64)")
        self.fires("REWRITE", "go", "f, err := strconv.ParseFloat(s, 64)")
        self.fires("REWRITE", "go", "func bad(s string) *big.Int { w, _ := new(big.Int).SetString(s, 10); return w }")
        self.fires("REWRITE", "go", "return mergeOpen(base, extra)")
        self.fires("REWRITE", "go", "return mergeMembers(base, extra)")
        self.fires("REWRITE", "go", "return combineOpen(base, extra)")
        self.fires("REWRITE", "go", "return merge_open(base, extra)")
        # number-kind decisions in the other four languages
        self.fires("REWRITE", "python", "if v.is_integer():\n    return int(v)")
        self.fires("REWRITE", "python", "return Decimal(s)")
        self.fires("REWRITE", "python", "if '.' in s:\n    return float(s)")
        self.fires("REWRITE", "csharp", "if (v % 1 == 0) return (long)v;")
        self.fires("REWRITE", "csharp", "var big = BigInteger.Parse(s);")
        self.fires("REWRITE", "java", "if (node.isIntegralNumber()) return node.longValue();")
        self.fires("REWRITE", "java", "return new BigInteger(s);")
        self.fires("REWRITE", "rust", "if v.fract() == 0.0 { return v as i64; }")
        self.fires("REWRITE", "rust", "let n = s.parse::<i64>();")
        # the mapping of the kind Rust named is not a decision
        self.quiet("REWRITE", "typescript", (
            "const EXACT_NUMBER_KINDS = {\n"
            "  Integer64: (_value: unknown, source: string) => BigInt(source),\n"
            "  WideInteger: (_value: unknown, source: string) => BigInt(source),\n"
            "};\n"
            "function decodeExact(_k: string, value: unknown, context: { source: string }): unknown {\n"
            '  const answer = openEnvelope(loadNative().ish_ffi_union_variant("JsonNumber", context.source) as string | null);\n'
            "  return answer.variant;\n"
            "}\n"
        ))
        self.quiet("REWRITE", "go", (
            "var exactNumberKind = map[string]func(json.Number) (any, error){\n"
            '\t"WideInteger": func(n json.Number) (any, error) { whole, _ := new(big.Int).SetString(n.String(), 10); return whole, nil },\n'
            "}\n"
            "func exactNumber(number json.Number) (any, error) {\n"
            '\tkind, err := unionVariant("JsonNumber", []byte(number.String()))\n'
            "\treturn exactNumberKind[kind](number)\n}\n"
        ))

    def test_quiet_for_passing_data_through_unchanged(self):
        self.quiet("REWRITE", "python", "names = list(handlers)\nreturn wire(request)")
        self.quiet("REWRITE", "typescript", "return JSON.stringify(request);")
        self.quiet("REWRITE", "go", "names := make([]string, 0, len(table))")


class PolicyTests(Case):
    def test_fires_for_timing_retry_and_buffer_decisions(self):
        self.fires("POLICY", "python", "time.sleep(0.5)")
        self.fires("POLICY", "python", "pending = queue.Queue(maxsize=64)")
        self.fires("POLICY", "typescript", "setTimeout(done, 1000);")
        self.fires("POLICY", "typescript", "this.failures.size > 4096 && this.failures.delete(first);")
        self.fires("POLICY", "go", "time.Sleep(time.Second)")
        self.fires("POLICY", "go", "events := make(chan Event, 16)")
        self.fires("POLICY", "go", "for attempt := 0; attempt < 3; attempt++ {")
        self.fires("POLICY", "csharp", "await Task.Delay(100);")
        self.fires("POLICY", "csharp", "var options = new JsonDocumentOptions { MaxDepth = 1000 };")
        self.fires("POLICY", "java", "Thread.sleep(10);")
        self.fires("POLICY", "rust", "std::thread::sleep(d);")

    def test_quiet_for_zero_timeouts_and_a_handoff_channel(self):
        self.quiet("POLICY", "python", "run_entry(entry, payload, session, cancel, timeout_ms=0)")
        self.quiet("POLICY", "go", "done := make(chan string, 1)")
        self.quiet("POLICY", "java", "private final Optional<Long> retries;")


class CancellationWaitTests(Case):
    """`Cancellation.wait(timeout)` waits the milliseconds Rust answers with the language's own primitive; no SDK clamps."""

    WAITS = {
        "typescript": ("async wait(timeout?: number): Promise<boolean> {\n  const limit = unionAnswer(native, \"WaitTimeout\", timeout);\n  const timer = setTimeout(done, limit.milliseconds);\n}\n",
                       "function arm(done) {\n  return setTimeout(done, 5);\n}\n"),
        "python": ("def wait(self, timeout=None):\n    return self._event.wait(answer[\"milliseconds\"] / 1000)\n", None),
        "go": ("func (c *Cancellation) waitFor(limit time.Duration) bool {\n\tdeadline, release := context.WithTimeout(context.Background(), limit)\n\treturn true\n}\n", None),
        "csharp": ("public bool Wait(double? timeout = null)\n{\n    _signal.Wait(TimeSpan.FromMilliseconds(ms));\n    return IsCancelled();\n}\n", None),
        "java": ("public boolean wait(Double timeout) {\n  signal.copy().completeOnTimeout(null, ms, TimeUnit.MILLISECONDS).join();\n  return true;\n}\n", None),
        "rust": ("pub fn wait(&self, timeout: Option<f64>) -> bool {\n    self.cv.wait_timeout_while(state, limit, |s| !s.cancelled);\n    true\n}\n", None),
    }
    CLAMPS = {
        "typescript": "async wait(timeout?: number): Promise<boolean> {\n  return new Promise((resolve) => setTimeout(resolve, Math.min(timeout * 1000, 2147483647)));\n}\n",
        "python": "def wait(self, timeout=None):\n    return self._event.wait(min(timeout, 2147483.0))\n",
        "go": "func (c *Cancellation) Wait(timeout *float64) bool {\n\treturn wait(math.Min(*timeout, math.MaxInt32))\n}\n",
        "csharp": "public bool Wait(double? timeout = null)\n{\n    _signal.Wait(TimeSpan.FromSeconds(Math.Clamp(timeout.Value, 0, int.MaxValue / 1000.0)));\n    return true;\n}\n",
        "java": "public boolean wait(Double timeout) {\n  signal.copy().completeOnTimeout(null, Math.max(0, (long) (timeout * 1000)), TimeUnit.MILLISECONDS).join();\n  return true;\n}\n",
        "rust": "pub fn wait(&self, timeout: Option<f64>) -> bool {\n    let limit = timeout.map(|secs| Duration::from_secs_f64(secs.max(0.0)));\n    true\n}\n",
    }

    def test_the_language_wait_primitive_inside_a_wait_callable_is_quiet_in_every_sdk(self):
        for lang, (source, _) in self.WAITS.items():
            self.assertEqual(rules(lang, source) & {"POLICY"}, set(), lang)

    def test_a_timer_outside_a_wait_callable_is_still_a_policy_finding(self):
        self.fires("POLICY", "typescript", self.WAITS["typescript"][1])
        self.fires("POLICY", "typescript", "function tick(done) {\n  setTimeout(done, limit.milliseconds);\n}\n")

    def test_a_clamp_or_limit_the_sdk_adds_to_a_wait_is_a_finding_in_every_sdk(self):
        for lang, source in self.CLAMPS.items():
            self.fires("POLICY", lang, source)
        # manual comparisons, ternaries, and helpers outside wait scope called by wait
        self.fires("POLICY", "typescript", "async wait(timeout?: number): Promise<boolean> {\n  if (ms > 2147483646) return false;\n}\n")
        self.fires("POLICY", "typescript", "async wait(timeout?: number): Promise<boolean> {\n  if (timeout < 0 || timeout === Infinity) return false;\n}\n")
        self.fires("POLICY", "typescript", "async wait(timeout?: number): Promise<boolean> {\n  const clamped = ms > 2147483646 ? 2147483646 : ms;\n}\n")
        self.fires("POLICY", "typescript", "function normalizeDelay(ms: number) { return Math.min(ms, 60000); }\nasync wait(timeout?: number): Promise<boolean> {\n  const d = normalizeDelay(timeout ?? 0);\n}\n")
        self.fires("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\tif *timeout < 0 {\n\t\treturn false\n\t}\n\treturn true\n}\n")
        self.fires("POLICY", "python", "def normalize_delay(ms):\n    return min(ms, 60000)\ndef wait(self, timeout=None):\n    return self._event.wait(normalize_delay(timeout))\n")

    def test_the_same_arithmetic_outside_a_wait_callable_is_not_a_wait_clamp(self):
        self.quiet("POLICY", "typescript", "function pad(value) {\n  return Math.min(value, 4);\n}\n")
        self.quiet("POLICY", "go", "func pad(value float64) float64 {\n\treturn math.Min(value, 4)\n}\n")


class BranchTests(Case):
    def test_fires_when_a_callable_calls_native_and_raises_its_own_error(self):
        self.fires("BRANCH", "python", 'def call(op):\n    out = native_library().ish_ffi_call(op)\n    raise ValueError("bad thing happened")\n')
        self.fires("BRANCH", "typescript", 'function call(op) {\n  const out = native.ish_ffi_call(op);\n  throw new Error("bad thing happened");\n}\n')
        self.fires("BRANCH", "go", 'func call(op string) error {\n\tout := native.Loaded().Call(op)\n\treturn errors.New("bad thing happened")\n}\n')
        self.fires("BRANCH", "csharp", 'class C {\n  void Call(string op) {\n    var o = Library.Call(op);\n    throw new InvalidOperationException("bad thing happened");\n  }\n}\n')
        self.fires("BRANCH", "java", 'class C {\n  void call(String op) {\n    lib.call(op);\n    throw new IllegalStateException("bad thing happened");\n  }\n}\n')
        self.fires("BRANCH", "rust", 'fn call(op: &str) -> Result<(), Error> {\n    unsafe { ish_core::ffi::ish_ffi_call(op) };\n    Err(Error::library("bad thing happened"))\n}\n')

    def test_quiet_for_rethrowing_rusts_error_and_for_callables_that_do_not_call_native(self):
        self.quiet("BRANCH", "python", "def call(op):\n    try:\n        out = native_library().ish_ffi_call(op)\n    except OSError:\n        raise\n")
        self.quiet("BRANCH", "python", "def call(op):\n    out = native_library().ish_ffi_call(op)\n    raise IshError._from_envelope(envelope, cause)\n")
        self.quiet("BRANCH", "python", 'def check(op):\n    raise ValueError("bad thing happened")\n')
        self.quiet("BRANCH", "typescript", "function call(op) {\n  const out = native.ish_ffi_call(op);\n  throw error;\n}\n")


def lexed(lang: str, text: str):
    return [("template", "<memory>", gate.lex(lang, textwrap.dedent(text)))]


def sources(**per_sdk: str) -> dict:
    return {sdk: lexed(sdk, text) for sdk, text in per_sdk.items()}


CATALOGUE_USE = {
    "python": "\n".join(f'raise host_error("{k}")' for k in gate.HOST_KINDS),
    "typescript": "\n".join(f'throw hostError("{k}");' for k in gate.HOST_KINDS),
    "go": "\n".join(f'return hostError("{k}")' for k in gate.HOST_KINDS),
    "csharp": "\n".join(f'HostErrors.Raise("{k}");' for k in gate.HOST_KINDS),
    "java": "\n".join(f'throw HostErrors.of("{k}");' for k in gate.HOST_KINDS),
    "rust": "\n".join(f'host_error("{k}");' for k in gate.HOST_KINDS),
}


HELPER_RAISE = {
    "python": 'raise _host_error("no_handle")', "typescript": 'throw hostError("no_handle");', "go": 'return hostError("no_handle", nil, nil)',
    "csharp": 'HostErrors.Raise<string>("no_handle", null);', "java": 'throw IshException.hostError("no_handle", Map.of(), null);',
    "rust": 'host_error("no_handle", None, None);',
}


class GeneratedSourcesTests(Case):
    def test_the_c_bridge_of_the_go_sdk_is_scanned_like_every_other_sdk_source(self):
        names = {path.name for path in gate.generated_files("go")}
        self.assertIn("bridge.c", names)
        self.assertIn("loader.go", names)


class PlumbingTests(Case):
    def test_quiet_when_all_six_read_every_kind_from_the_catalogue(self):
        self.assertEqual(gate.plumbing_findings(sources(**CATALOGUE_USE)), [])

    def test_fires_for_a_plumbing_text_the_sdk_words_and_for_a_kind_one_sdk_does_not_read(self):
        words = dict(CATALOGUE_USE)
        words["python"] += '\nraise IshError._from_envelope({"error": "native call returned NULL"})'
        found = gate.plumbing_findings(sources(**words))
        self.assertTrue(any(f.sdk == "python" and "native_null" in f.text for f in found), found)
        missing = dict(CATALOGUE_USE)
        missing["go"] = missing["go"].replace('return hostError("spawn_failed")', "return nil")
        found = gate.plumbing_findings(sources(**missing))
        self.assertEqual([(f.sdk, f.text.split(":")[0]) for f in found], [("go", "spawn_failed")])

    def test_the_rust_crate_has_no_loader_so_every_library_kind_does_not_apply_to_it(self):
        library = {k for k in gate.HOST_KINDS if k.startswith("library_")}
        self.assertTrue(library, "the catalogue has library_* kinds")
        self.assertEqual(gate.NOT_APPLICABLE["rust"], library)
        rust = {**CATALOGUE_USE, "rust": "\n".join(f'host_error("{k}");' for k in gate.HOST_KINDS if k not in library)}
        self.assertEqual(gate.plumbing_findings(sources(**rust)), [])
        # the exemption is for the loader kinds only: a kind the crate has to raise is still required of it
        rust["rust"] = rust["rust"].replace('host_error("spawn_failed");', "")
        self.assertEqual([(f.sdk, f.text.split(":")[0]) for f in gate.plumbing_findings(sources(**rust))], [("rust", "spawn_failed")])

    # a kind Rust decides (its entry point answers the envelope): the SDK must really call the entry point on the error path
    CALLS = {
        "library_abi_mismatch": {
            "python": "def _check_abi(opened, major, minor):\n    pointer = opened.ish_ffi_abi_check(major, minor)\n",
            "typescript": "export function checkAbi(native: Native, major: number, minor: number): void {\n  openText(native.ish_ffi_abi_check(major, minor) as string | null, normalize, JSON.parse);\n}\n",
            "go": "func checkAbi(lib *Lib, major, minor uint32) error {\n\tanswer, ok := lib.AbiCheck(major, minor)\n\treturn nil\n}\n",
            "csharp": "class N {\n  private static void CheckAbi() {\n    Runtime.OpenEnvelope(Take(_abi_check(4u, 0u)));\n  }\n}\n",
            "java": "class K {\n  private static Native ready(Native library) {\n    return answered((MemorySegment) invoke(abiCheck, ABI_MAJOR, ABI_MINOR));\n  }\n}\n",
        },
        "envelope_malformed": {
            "python": "def _open_envelope(raw, library):\n    pointer = library.ish_ffi_envelope_normalize(raw)\n",
            "typescript": "export function openEnvelope(text: string) {\n  return openText(text, (raw) => native.ish_ffi_envelope_normalize(raw), parseJson);\n}\n",
            "go": "func openEnvelopeOn(library *native.Lib, text string, answered bool) ([]byte, error) {\n\tnormalised, ok := library.EnvelopeNormalize(text, answered)\n\treturn nil, nil\n}\n",
            "csharp": "class R {\n  public static object OpenEnvelope(string text) {\n    var envelope = ReadEnvelope(Library.EnvelopeNormalize(text));\n    return envelope;\n  }\n}\n",
            "java": "class N {\n  String normalize(String raw) {\n    return take((MemorySegment) invoke(envelopeNormalize, cString(scope, raw)));\n  }\n}\n",
            "rust": "fn decode_envelope(raw: *const c_char) -> Result<(), Error> {\n    let answer = unsafe { take(ish_core::ffi::c_api::ish_ffi_envelope_normalize(raw)) };\n    Ok(())\n}\n",
        },
    }
    NOT_CALLS = {
        "python": ['PROTOTYPES = {"ish_ffi_envelope_normalize": (C.c_void_p, [C.c_char_p])}', 'NAME = "ish_ffi_envelope_normalize"', "# pointer = library.ish_ffi_envelope_normalize(raw)",
                   "def ish_ffi_envelope_normalize(raw):", "def dead_helper(raw):\n    return library.ish_ffi_envelope_normalize(raw)\n", "def open_envelope(raw):\n    library.ish_ffi_envelope_normalize(raw)\n"],
        "typescript": ['const symbols = ["ish_ffi_envelope_normalize"];', "// native.ish_ffi_envelope_normalize(raw)", 'const name = "native.ish_ffi_envelope_normalize(raw)";',
                       "function deadHelper(raw: string) { return native.ish_ffi_envelope_normalize(raw); }", "function openEnvelope(raw: string) {\n  native.ish_ffi_envelope_normalize(raw);\n}"],
        "go": ['var symbol = "ish_ffi_envelope_normalize"', "func (l *Lib) EnvelopeNormalize(raw string, given bool) (string, bool) {",
               "func deadHelper(l *Lib, raw string) (string, bool) {\n\treturn l.EnvelopeNormalize(raw, true)\n}", "func openEnvelope(l *Lib, raw string) {\n\tl.EnvelopeNormalize(raw, true)\n}"],
        "csharp": ['const string Symbol = "ish_ffi_envelope_normalize";', "public static string? EnvelopeNormalize(string? raw)",
                   "class R {\n  static string DeadHelper(string raw) { return Library.EnvelopeNormalize(raw); }\n}", "class R {\n  static void OpenEnvelope(string raw) {\n    Library.EnvelopeNormalize(raw);\n  }\n}"],
        "java": ['envelopeNormalize = bind("ish_ffi_envelope_normalize");', "String envelopeNormalize(String raw) {",
                 "class N {\n  String deadHelper(String raw) { return take((MemorySegment) invoke(envelopeNormalize, raw)); }\n}", "class N {\n  void normalize(String raw) {\n    invoke(envelopeNormalize, raw);\n  }\n}"],
        "rust": ['const SYMBOL: &str = "ish_ffi_envelope_normalize";', "pub fn ish_ffi_envelope_normalize(raw: *const c_char) -> *mut c_char {",
                 "fn dead_helper(raw: *const c_char) { let a = ish_ffi_envelope_normalize(raw); }", "fn decode_envelope(raw: *const c_char) {\n    ish_ffi_envelope_normalize(raw);\n}"],
    }

    @staticmethod
    def without(sdk: str, kind: str) -> dict:
        """The catalogue use of all six, except that `sdk` does not read `kind` from the catalogue."""
        use = dict(CATALOGUE_USE)
        use[sdk] = "\n".join(line for line in use[sdk].splitlines() if f'"{kind}"' not in line)
        return use

    def test_a_kind_rust_decides_is_satisfied_by_a_real_call_of_its_entry_point(self):
        for kind, per_sdk in self.CALLS.items():
            for sdk, call in per_sdk.items():
                with self.subTest(kind=kind, sdk=sdk):
                    use = self.without(sdk, kind)
                    use[sdk] += "\n" + call
                    self.assertEqual(gate.plumbing_findings(sources(**use)), [])

    def test_a_kind_rust_decides_is_not_satisfied_by_a_string_a_table_a_comment_or_a_declaration(self):
        for kind in self.CALLS:
            for sdk, texts in self.NOT_CALLS.items():
                if sdk == "rust" and kind.startswith("library_"):
                    continue
                for text in texts:
                    with self.subTest(kind=kind, sdk=sdk, text=text):
                        use = self.without(sdk, kind)
                        use[sdk] += "\n" + text
                        found = gate.plumbing_findings(sources(**use))
                        self.assertEqual([(f.sdk, f.text.split(":")[0]) for f in found], [(sdk, kind)])

    def test_no_handle_is_raised_by_one_generated_helper_in_every_sdk(self):
        def generated(**per_sdk: str) -> dict:
            return {sdk: [("generated", "<memory>", gate.lex(sdk, textwrap.dedent(text)))] for sdk, text in per_sdk.items()}

        one = {sdk: text + f"\n{HELPER_RAISE[sdk]}" for sdk, text in self.without_all("no_handle").items()}
        self.assertEqual(gate.plumbing_findings(generated(**one)), [])
        many = dict(one)
        many["csharp"] += f"\n{HELPER_RAISE['csharp']}"  # a second raising site (an inline `?? Raise`, as the old classes had)
        none = dict(one)
        none["python"] = self.without_all("no_handle")["python"]
        found = gate.plumbing_findings(generated(**many)) + gate.plumbing_findings(generated(**none))
        self.assertEqual({f.sdk for f in found if "no_handle" in f.text and "generated sites" in f.text}, {"csharp", "python"})

    @staticmethod
    def without_all(kind: str) -> dict:
        return {sdk: "\n".join(line for line in text.splitlines() if f'"{kind}"' not in line) for sdk, text in CATALOGUE_USE.items()}

    def test_the_six_texts_of_one_kind_must_be_the_catalogues(self):
        # the same kind worded differently in two SDKs is two findings, whatever the wording
        words = dict(CATALOGUE_USE)
        words["java"] += '\nthrow IshException.library("libish_core is already loaded from " + a);'
        words["go"] += '\nreturn fromEnvelope("", "library already loaded", nil)'
        found = gate.plumbing_findings(sources(**words))
        self.assertEqual({f.sdk for f in found if f.rule == "PLUMBING"}, {"java", "go"})


def write(root: Path, rel: str, text: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(textwrap.dedent(text), encoding="utf-8")


def surface(files: dict[str, str], dirs: tuple = ()) -> list:
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        for rel, text in files.items():
            write(root, rel, text)
        for rel in dirs:
            (root / rel).mkdir(parents=True, exist_ok=True)
        return gate.surface_findings(root)


def rule_names(found) -> list[str]:
    return [f.rule for f in found]


class SurfaceTests(Case):
    def test_internal_reachable_from_the_public_package(self):
        found = surface({"sdks/go/native/native.go": "package native\n", "sdks/typescript/src/agent.ts": "/** @internal */\nexport function composeInput() {}\n"})
        self.assertEqual(sorted(set(rule_names(found))), ["SURF-INTERNAL"])
        self.assertEqual(len(found), 2)
        self.assertEqual(surface({"sdks/go/internal/native/native.go": "package native\n", "sdks/typescript/src/agent.ts": "export function composeInput() {}\n"}), [])

    def test_go_package_functions_other_than_constructors_of_declared_types(self):
        src = "package ish\ntype Error struct{}\nfunc NewError(m string) *Error { return nil }\nfunc OpenIshClient(o int) {}\nfunc CreateThing() {}\nfunc (c IshClient) Run() {}\nfunc helper() {}\n"
        found = surface({"sdks/go/ish/client.go": src})
        self.assertEqual([f.rule for f in found], ["SURF-FUNC", "SURF-FUNC"])
        self.assertEqual(surface({"sdks/go/ish/client.go": "package ish\ntype Error struct{}\nfunc NewError(m string) *Error { return nil }\n"}), [])
        # Positive: New<Type>Async is allowed when the description gives <Type> an async open.
        self.assertEqual(surface({"sdks/go/ish/client.go": "package ish\ntype IshClient struct{}\nfunc NewIshClient(o int) {}\nfunc NewIshClientAsync(o int) {}\n"}), [])
        # Negative: New<Type>Async on a type without an async open in the description is still flagged.
        neg = surface({"sdks/go/ish/client.go": "package ish\ntype Error struct{}\nfunc NewErrorAsync(m string) {}\n"})
        self.assertEqual([f.rule for f in neg], ["SURF-FUNC"])

    def test_a_native_type_that_is_only_in_some_sdks(self):
        only = {"sdks/python/src/ish/cancellation.py": "class Cancellation:\n    pass\n", "crates/ish-harness/src/b.rs": "pub type BoxFuture<T> = Pin<Box<T>>;\n"}
        found = surface(only)
        self.assertEqual(sorted(f.text.split(":")[0] for f in found), ["BoxFuture", "Cancellation"])
        # Go has no language future: its exported Future is the async primitive of the language, not an SDK-only type
        self.assertEqual(surface({"sdks/go/ish/f.go": "package ish\ntype Future[T any] struct{}\n"}), [])
        every = {
            "sdks/python/src/ish/c.py": "class Cancellation:\n    pass\n", "sdks/typescript/src/c.ts": "export class Cancellation {}\n",
            "sdks/go/ish/c.go": "package ish\ntype Cancellation struct{}\n", "sdks/csharp/ish/C.g.cs": "public sealed class Cancellation {}\n",
            "sdks/java/src/main/java/io/github/ishharness/Cancellation.java": "public final class Cancellation {}\n", "crates/ish-harness/src/c.rs": "pub struct Cancellation;\n"}
        self.assertEqual(surface(every), [])

    def test_a_language_cancellation_type_in_a_public_signature(self):
        found = surface({
            "sdks/go/ish/a.go": "package ish\nfunc (c IshClient) Run(ctx context.Context, request R) (X, error) {\n}\nfunc (c IshClient) run(ctx context.Context) {\n}\n",
            "sdks/typescript/src/a.ts": "export class A {\n  run(request: R, signal?: AbortSignal): X {}\n  private go(signal?: AbortSignal) {}\n}\n",
            "sdks/csharp/ish/A.g.cs": "public sealed class A {\n  public X Run(R request, CancellationToken cancellationToken = default) { }\n  internal X Go(CancellationToken t) { }\n}\n",
            "crates/ish-harness/src/a.rs": "impl A {\n    pub fn run(&self, cancel: Option<CancellationToken>) {}\n    fn go(cancel: CancellationToken) {}\n}\n"})
        self.assertEqual(sorted(f.sdk for f in found if f.rule == "SURF-CANCEL"), ["csharp", "go", "rust", "typescript"])
        quiet = surface({"sdks/go/ish/a.go": "package ish\nfunc (c IshClient) Run(request R, cancellation *Cancellation) (X, error) {\n}\n"})
        self.assertNotIn("SURF-CANCEL", rule_names(quiet))

    def test_an_open_struct_written_as_an_index_signature(self):
        found = surface({"sdks/typescript/src/types.ts": "export interface Open {\n  name?: string;\n  [extra: string]: unknown;\n}\n"})
        self.assertEqual(rule_names(found), ["SURF-EXTRA"])
        self.assertEqual(surface({"sdks/typescript/src/types.ts": "export interface Open {\n  name?: string;\n  extra?: { [key: string]: unknown };\n}\n"}), [])

    def test_immutable_value_types(self):
        found = surface({"sdks/csharp/ish/T.g.cs": "public sealed record R {\n  public string? A { get; init; }\n  public string? B { get; init; }\n}\n",
                         "sdks/java/src/main/java/io/github/ishharness/R.java": "public final class R {\n  public R withA(String value) { return new R(value, b); }\n  public R withB(String value) { return new R(a, value); }\n}\n",
                         "sdks/java/src/main/java/io/github/ishharness/M.java": "public final class M {\n  private String a;\n  public M withA(String value) {\n    this.a = value;\n    return this;\n  }\n}\n"})
        self.assertEqual(sorted((f.sdk, f.rule) for f in found), [("csharp", "SURF-MUTABLE"), ("java", "SURF-MUTABLE")])
        self.assertEqual(surface({"sdks/csharp/ish/T.g.cs": "public sealed class R {\n  public string? A { get; set; }\n}\n"}), [])

    def test_typescript_members_that_are_not_the_schema_key(self):
        found = surface({"sdks/typescript/src/h.ts": "export interface AgentHandlers {\n  hostPersistence: { [name: string]: ToolHandler };\n  model_provider?: ModelHandler;\n  run(request: R): X;\n}\n"})
        self.assertEqual([(f.rule, f.text) for f in found], [("SURF-CASING", "AgentHandlers.hostPersistence")])


class HandlerContainerTests(Case):
    """The AgentHandlers emitter's empty initialisers are exempt only for the string that spells one runtime-described member."""

    SOURCE = textwrap.dedent('''
        def agent_handlers_py(self):
            ah = self.d["runtime"]["agent_handlers"]
            fields = []
            for f in ah["fields"]:
                fields.append(f"    {f['name']}: list[X] = field(default_factory=list)\\n")
            other = f"    {self.unrelated}: list[X] = field(default_factory=list)\\n"
            outside = "    cache: dict = field(default_factory=dict)"
            return fields, other, outside
        ''')

    def test_only_the_string_that_spells_a_member_name_is_a_handler_member(self):
        import ast
        lines = gate.handler_member_lines(ast.parse(self.SOURCE))
        self.assertEqual(len(lines), 1)
        text = self.SOURCE.splitlines()
        self.assertIn("f['name']", text[next(iter(lines)) - 1])

    def test_another_member_of_the_same_emitter_function_is_checked(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write(root, "sdks/generator/emit/python_sdk.py", self.SOURCE)
            found, _ = gate.scan_tree(root, ("python",))
            emitter = [f for f in found if f.origin == "emitter" and f.rule == "DEFAULT"]
            self.assertEqual(len(emitter), 2, [f.text for f in emitter])
            self.assertTrue(all("f['name']" not in f.text for f in emitter))


class TreeTests(Case):
    def test_the_gate_reads_templates_emitters_and_generated_sources_of_a_tree(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write(root, "sdks/generator/emit/python/runtime.py.txt", "def f():\n    return sorted(x)\n")
            write(root, "sdks/generator/emit/python_x.py", 'def emit():\n    return "    names = sorted(handlers)\\n"\n')
            write(root, "sdks/python/src/ish/agent.py", "def g(x):\n    return x or []\n")
            found, missing = gate.scan_tree(root, ("python",))
            by_origin = {(f.rule, f.origin) for f in found}
            self.assertIn(("REWRITE", "template"), by_origin)
            self.assertIn(("REWRITE", "emitter"), by_origin)
            self.assertIn(("DEFAULT", "generated"), by_origin)
            self.assertEqual(missing, [])
            self.assertEqual(gate.scan_tree(root, ("go",))[1], ["go"])


class DeclaredExceptionTests(Case):
    """Every declared exception of the gate: it hides what it names (positive) and nothing else (negative)."""

    def test_handler_container_default_hides_only_an_empty_container_of_a_handler_member(self):
        for lang, source in {
            "python": "class AgentHandlers:\n    tools: list = field(default_factory=list)\n",
            "typescript": "export class AgentHandlers {\n  tools?: HostTool[] = [];\n}\n",
            "csharp": "public sealed class AgentHandlers {\n  public IList<HostTool> Tools { get; set; } = [];\n}\n",
            "java": "class AgentHandlers {\n  private List<HostTool> tools = new ArrayList<>();\n}\n",
        }.items():
            self.quiet("DEFAULT", lang, source)
        # negative: a handler-named field OUTSIDE AgentHandlers, a non-handler container, and a handler member given a value
        self.fires("DEFAULT", "python", "class Options:\n    tools: list = field(default_factory=list)\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  tools?: HostTool[] = [];\n}\n")
        self.fires("DEFAULT", "csharp", "public sealed class Options {\n  public IList<HostTool> Tools { get; set; } = [];\n}\n")
        self.fires("DEFAULT", "java", "class Options {\n  private List<HostTool> tools = new ArrayList<>();\n}\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  names?: string[] = [];\n}\n")
        self.fires("DEFAULT", "typescript", "export class AgentHandlers {\n  tools?: number = 5;\n}\n")
        self.fires("DEFAULT", "java", "class AgentHandlers {\n  private int tools = 5;\n}\n")
        self.fires("DEFAULT", "csharp", "public IList<string> Names { get; set; } = [];")
        self.fires("DEFAULT", "python", "names: list = field(default_factory=list)")

    def test_operation_names_hide_only_a_method_that_calls_that_rust_operation(self):
        facade = {
            "python": 'def retry_policy(self, request):\n    return self._client._call("workflow.retry_policy", request, R)\n',
            "typescript": 'class F {\n  retryPolicy(request: Q): R {\n    return this.client.call("workflow.retry_policy", request);\n  }\n}\n',
            "go": 'func (f *F) RetryPolicy(request Q) (R, error) {\n\treturn callOp[R](f.client, "workflow.retry_policy", request)\n}\n',
            "csharp": 'class F {\n    public R RetryPolicy(Q request)\n    {\n        return _client.Call<R>("workflow.retry_policy", request);\n    }\n}\n',
            "java": 'class F {\n  public R retryPolicy(Q request) {\n    return client.call("workflow.retry_policy", request);\n  }\n}\n',
            "rust": 'impl F {\n    pub fn retry_policy(&self, request: Q) -> R {\n        self.client.call("workflow.retry_policy", &request)\n    }\n}\n',
        }
        for lang, source in facade.items():
            self.quiet("POLICY", lang, source)
        # the async twin delegates to the method above it (including C# expression-bodied twin)
        self.quiet("POLICY", "python", facade["python"] + "\nasync def retry_policy_async(self, request):\n    return await in_thread(self.retry_policy, request)\n")
        self.quiet("POLICY", "csharp", facade["csharp"].replace("class F {", "class F {\n    public Task<R> RetryPolicyAsync(Q request) =>\n        Task.Run(() => RetryPolicy(request));"))
        # negative: the same name with no call of that operation, with another operation named, or with the literal in an adjacent unrelated function (even 2 lines away)
        helpers = {
            "python": "def retry_policy(self, request):\n    return request\n",
            "typescript": "class F {\n  retryPolicy(request: Q): R {\n    return request;\n  }\n}\n",
            "go": "func (f *F) RetryPolicy(request Q) (R, error) {\n\treturn request, nil\n}\n",
            "csharp": "class F {\n    public R RetryPolicy(Q request)\n    {\n        return request;\n    }\n}\n",
            "java": "class F {\n  public R retryPolicy(Q request) {\n    return request;\n  }\n}\n",
            "rust": "impl F {\n    pub fn retry_policy(&self, request: Q) -> R {\n        request\n    }\n}\n",
        }
        for lang, source in helpers.items():
            self.fires("POLICY", lang, source)
        self.fires("POLICY", "python", 'def retry_policy(self, request):\n    return self._client._call("workflow.create", request, R)\n')
        self.fires("POLICY", "python", 'x = self._call("workflow.retry_policy", r)\ndef retry_policy(self, request):\n    return request\n')

    def test_doc_only_hides_a_rust_doc_attribute_and_no_other_text(self):
        text = "could not load the library"
        kind = next(k for k, pattern in gate.PLUMBING_SITES.items() if re.search(pattern, text))
        base = dict(CATALOGUE_USE)

        def found(rust_line: str) -> list:
            return [f for f in gate.plumbing_findings(sources(**{**base, "rust": base["rust"] + "\n" + rust_line})) if f.text.startswith(kind)]

        self.assertEqual(found(f'#[doc = "{text}"]'), [])
        self.assertTrue(found(f'let message = "{text}";'))
        self.assertTrue(found(f'#[doc = "{text}"] let message = "{text}";'))

    def test_the_cancellation_wait_scope_allows_only_the_languages_wait_primitive_with_no_clamp(self):
        wait = ("class Cancellation {\n  wait(timeout?: number): Promise<boolean> {\n"
                "    const timer = setTimeout(() => settle(), limit.milliseconds);\n  }\n}\n")
        self.quiet("POLICY", "typescript", wait)
        # negative: the same timer outside a wait callable, a clamp inside one, and a sleep inside one
        self.fires("POLICY", "typescript", wait.replace("wait(timeout", "poll(timeout"))
        self.fires("POLICY", "typescript", wait.replace("limit.milliseconds", "Math.min(limit.milliseconds, 60000)"))
        self.fires("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\ttime.Sleep(time.Second)\n\treturn false\n}\n")
        self.fires("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\tlimit := math.Min(*timeout, 60)\n\treturn false\n}\n")
        self.quiet("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\tctx, release := context.WithTimeout(context.Background(), limit)\n\treturn false\n}\n")
        self.fires("POLICY", "go", "func poll(timeout *float64) bool {\n\ttime.Sleep(time.Second)\n\treturn false\n}\n")

    def test_surface_casing_reads_the_members_own_schema_keys(self):
        api = json.loads((gate.ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))["types"]
        owner, other = next((n, m) for n, t in api.items() for m, u in api.items()
                            if n != m and t["fields"] and u["fields"] and t["fields"][0]["key"] not in {f["key"] for f in u["fields"]})
        key = next(f["key"] for f in api[owner]["fields"])
        camel = key.split("_")[0] + "".join(w.title() for w in key.split("_")[1:]) + "X"

        def casing(text: str) -> list:
            return [f for f in surface({"sdks/typescript/src/types.ts": text}, ()) if f.rule == "SURF-CASING"]

        # a camelCase member that is not a key of its own type is a finding, even if another schema has a member of that name
        gate.OWN_KEYS[other] = set(gate.OWN_KEYS[other]) | {camel}
        try:
            self.assertEqual(len(casing(f"export interface {owner} {{\n  {camel}: string;\n}}\n")), 1)
            self.assertEqual(casing(f"export interface {other} {{\n  {camel}: string;\n}}\n"), [])
        finally:
            gate.OWN_KEYS[other] = {f["key"] for f in api[other]["fields"]}
        self.assertEqual(casing(f"export interface NotASchemaType {{\n  {camel}: string;\n}}\n").__len__(), 1)


if __name__ == "__main__":
    unittest.main()

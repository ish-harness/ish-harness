"""The syntax-tree rules of the decision gate (sdks/generator/decision_syntax.py, run by check_template_decisions.py).

The line rules of the gate are lists of spellings; each source below spelled a decision in a way none of them lists and passed. The
gate now reads the syntax tree and names the decision whatever it is called. Every case plants one such decision in a small source of
its language and expects the gate's own entry point (`scan_code`, and `scan_tree` for a generated file) to report it on that line.
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import pytest

GENERATOR = Path(__file__).resolve().parents[2] / "generator"


def _load():
    spec = importlib.util.spec_from_file_location("check_template_decisions_syntax", GENERATOR / "check_template_decisions.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


gate = _load()


def found(lang: str, source: str, origin: str = "template") -> set[tuple[str, int]]:
    return {(f.rule, f.line) for f in gate.scan_code(lang, source, origin)}


# (name, language, rule, line of the decision, source). The first twelve are the spellings the review listed, each in the language it
# was written in; the rest are the same decisions in the other languages.
PLANTED = [
    ("a fallback to a named constant", "typescript", "DEFAULT", 2,
     "function turns(o: Options): number {\n  return o.maxTurns ?? DEFAULT_TURNS;\n}\n"),
    ("a literal parameter default of a member", "python", "DEFAULT", 2,
     "class Agent:\n    def run(self, prompt, max_turns=20):\n        return prompt\n"),
    ("a value assigned where the member is zero", "go", "DEFAULT", 5,
     "package ish\n\nfunc run(o *Options) {\n\tif o.MaxTurns == 0 {\n\t\to.MaxTurns = 20\n\t}\n}\n"),
    ("a property initialiser of a member", "csharp", "DEFAULT", 2,
     "public sealed class Options {\n  public int MaxTurns { get; set; } = 20;\n}\n"),
    ("a fallback call", "rust", "DEFAULT", 2,
     "fn turns(o: &Options) -> u32 {\n    o.max_turns.map_or(20, |v| v)\n}\n"),
    ("a clamp against a number", "python", "POLICY", 2,
     "def turns(max_turns):\n    return min(max_turns, 50)\n"),
    ("a retry loop that waits a computed time", "python", "POLICY", 3,
     "def call(token, send):\n    for i in range(5):\n        if token.wait(0.2 * 2 ** i):\n            return None\n        send()\n"),
    ("a deadline the SDK sets", "go", "POLICY", 4,
     "package ish\n\nfunc call(ctx context.Context) {\n\tctx, cancel := context.WithTimeout(ctx, 30*time.Second)\n\tdefer cancel()\n}\n"),
    ("a timeout on a future", "java", "POLICY", 3,
     "class Calls {\n  void bound(CompletableFuture<String> future) {\n    future.orTimeout(30, TimeUnit.SECONDS);\n  }\n}\n"),
    ("a cancel after a time", "csharp", "POLICY", 3,
     "class Calls {\n  void Bound(CancellationTokenSource source) {\n    source.CancelAfter(30000);\n  }\n}\n"),
    ("a name respelled", "python", "REWRITE", 2,
     "def key(name):\n    return name.replace(\"-\", \"_\").lower()\n"),
    ("a cache in an instance field", "python", "CACHE", 6,
     "class Agent:\n    def schema(self, name):\n        hit = self._schemas.get(name)\n        if hit is None:\n            hit = build(name)\n"
     "            self._schemas[name] = hit\n        return hit\n"),
    # ---- the same decisions, the other languages
    ("a fallback to a named constant", "csharp", "DEFAULT", 3,
     "class Calls {\n  int Turns(int? given) {\n    return given ?? DefaultTurns;\n  }\n}\n"),
    ("a fallback to a constant of the file", "go", "DEFAULT", 7,
     "package ish\n\nconst turns = 20\n\nfunc run(o *Options) {\n\tif o.MaxTurns == 0 {\n\t\to.MaxTurns = turns\n\t}\n}\n"),
    ("a fallback to a named constant", "python", "DEFAULT", 2,
     "def turns(given):\n    return given or DEFAULT_TURNS\n"),
    ("a fallback call", "java", "DEFAULT", 3,
     "class Calls {\n  int turns(Integer given) {\n    return Objects.requireNonNullElse(given, 20);\n  }\n}\n"),
    ("a value chosen where the member is absent", "python", "DEFAULT", 2,
     "def turns(given):\n    return given if given is not None else 20\n"),
    ("a value chosen where the member is absent", "typescript", "DEFAULT", 2,
     "function turns(given?: number): number {\n  return given === undefined ? 20 : given;\n}\n"),
    ("a value chosen where the member is absent", "rust", "DEFAULT", 4,
     "fn turns(given: Option<u32>) -> u32 {\n    match given {\n        Some(value) => value,\n        None => 20,\n    }\n}\n"),
    ("a value assigned where the member is absent", "java", "DEFAULT", 4,
     "class Calls {\n  void run(Options o) {\n    if (o.maxTurns == null) {\n      o.maxTurns = 20;\n    }\n  }\n}\n"),
    ("a value assigned where the member is absent", "python", "DEFAULT", 3,
     "def run(options):\n    if options.max_turns is None:\n        options.max_turns = 20\n"),
    ("a literal parameter default of a member", "typescript", "DEFAULT", 1,
     "function run(prompt: string, maxTurns = 20): void {\n  send(prompt, maxTurns);\n}\n"),
    ("a literal parameter default of a member", "csharp", "DEFAULT", 2,
     "class Agent {\n  void Run(string prompt, int maxTurns = 20) {\n    Send(prompt, maxTurns);\n  }\n}\n"),
    ("a field initialiser of a member", "java", "DEFAULT", 2,
     "class Options {\n  private int maxTurns = 20;\n}\n"),
    ("a field initialiser of a member", "typescript", "DEFAULT", 2,
     "class Options {\n  maxTurns = TURNS_LIMIT;\n}\n"),
    ("a class attribute of a member", "python", "DEFAULT", 2,
     "class Options:\n    max_turns: int = 20\n"),
    ("a dataclass default of a member", "python", "DEFAULT", 2,
     "class Options:\n    max_turns: int = field(default=20)\n"),
    ("a constructor value of a member", "rust", "DEFAULT", 3,
     "impl Default for Options {\n    fn default() -> Self {\n        Self { max_turns: 20, name: String::new() }\n    }\n}\n"),
    ("a clamp against a number", "rust", "POLICY", 2,
     "fn turns(max_turns: u32) -> u32 {\n    max_turns.min(50)\n}\n"),
    ("a clamp against a named constant", "typescript", "POLICY", 2,
     "function turns(maxTurns: number): number {\n  return Math.min(maxTurns, TURNS_LIMIT);\n}\n"),
    ("a clamp against a number", "go", "POLICY", 4,
     "package ish\n\nfunc turns(maxTurns int) int {\n\treturn min(maxTurns, 50)\n}\n"),
    ("a wait of a chosen time", "java", "POLICY", 3,
     "class Calls {\n  void pause(CountDownLatch done) throws InterruptedException {\n    done.await(250, TimeUnit.MILLISECONDS);\n  }\n}\n"),
    ("a wait of a chosen time", "rust", "POLICY", 2,
     "fn pause() {\n    std::thread::park_timeout(std::time::Duration::from_millis(250));\n}\n"),
    ("a wait of a chosen time", "typescript", "POLICY", 2,
     "async function pause(token: Cancellation): Promise<void> {\n  await token.wait(0.25);\n}\n"),
    ("a wait of a chosen time", "csharp", "POLICY", 3,
     "class Calls {\n  bool Pause(ManualResetEventSlim done) {\n    return done.Wait(TimeSpan.FromMilliseconds(250));\n  }\n}\n"),
    ("a name respelled", "typescript", "REWRITE", 2,
     "function key(name: string): string {\n  return name.replaceAll(\"-\", \"_\").toLowerCase();\n}\n"),
    ("a name respelled", "go", "REWRITE", 4,
     "package ish\n\nfunc key(name string) string {\n\treturn strings.ToLower(strings.ReplaceAll(name, \"-\", \"_\"))\n}\n"),
    ("a name respelled", "csharp", "REWRITE", 3,
     "class Names {\n  string Key(string name) {\n    return name.Replace(\"-\", \"_\").ToLowerInvariant();\n  }\n}\n"),
    ("a name respelled", "java", "REWRITE", 3,
     "class Names {\n  String key(String name) {\n    return name.replace(\"-\", \"_\").toLowerCase(Locale.ROOT);\n  }\n}\n"),
    ("a name respelled", "rust", "REWRITE", 2,
     "fn key(name: &str) -> String {\n    name.replace(\"-\", \"_\").to_lowercase()\n}\n"),
    ("a cache in an instance field", "typescript", "CACHE", 4,
     "class Agent {\n  private schemas = new Map<string, Schema>();\n  schema(name: string): Schema {\n"
     "    if (!this.schemas.has(name)) this.schemas.set(name, build(name));\n    return this.schemas.get(name)!;\n  }\n}\n"),
    ("a cache in an instance field", "go", "CACHE", 8,
     "package ish\n\nfunc (a *Agent) schema(name string) Schema {\n\tif hit, ok := a.schemas[name]; ok {\n\t\treturn hit\n\t}\n"
     "\thit := build(name)\n\ta.schemas[name] = hit\n\treturn hit\n}\n"),
    ("a cache in an instance field", "csharp", "CACHE", 5,
     "class Agent {\n  Schema Get(string name) {\n    if (!this._schemas.TryGetValue(name, out var hit)) {\n      hit = Build(name);\n"
     "      this._schemas[name] = hit;\n    }\n    return hit;\n  }\n}\n"),
    ("a cache in an instance field", "java", "CACHE", 6,
     "class Agent {\n  Schema schema(String name) {\n    Schema hit = this.schemas.get(name);\n    if (hit == null) {\n      hit = build(name);\n"
     "      this.schemas.put(name, hit);\n    }\n    return hit;\n  }\n}\n"),
    ("a cache in an instance field", "rust", "CACHE", 7,
     "impl Agent {\n    fn schema(&mut self, name: &str) -> Schema {\n        if let Some(hit) = self.schemas.get(name) {\n"
     "            return hit.clone();\n        }\n        let hit = build(name);\n        self.schemas.insert(name.to_string(), hit.clone());\n"
     "        hit\n    }\n}\n"),
    # ---- the unset value chosen in other shapes: a return, a setter, an arm, a spread
    ('a decided return under an unset test', 'python', 'DEFAULT', 3, 'def turns(max_turns):\n    if not max_turns:\n        return 20\n    return max_turns\n'),
    ('a case None arm', 'python', 'DEFAULT', 4, 'def turns(max_turns):\n    match max_turns:\n        case None:\n            return 20\n    return max_turns\n'),
    ('a decided member beside a spread', 'python', 'DEFAULT', 2, 'def request(r):\n    return {"max_turns": 20, **r}\n'),
    ('a value chosen where the key is missing', 'python', 'DEFAULT', 5, 'def turns(o):\n    try:\n        n = o["max_turns"]\n    except KeyError:\n        n = 20\n    return n\n'),
    ('a bounded retry loop', 'python', 'POLICY', 2, 'def call(send):\n    for _ in range(3):\n        try:\n            return send()\n        except OSError:\n            continue\n'),
    ('a decided member beside a spread', 'typescript', 'DEFAULT', 2, 'function request(o: Options) {\n  return { maxTurns: 20, ...o };\n}\n'),
    ('a decided return under an unset test', 'typescript', 'DEFAULT', 2, 'function turns(o: Options) {\n  if (o.maxTurns === undefined) return 20;\n  return o.maxTurns;\n}\n'),
    ('a value assigned where the key is missing', 'typescript', 'DEFAULT', 2, 'function fill(o: Options) {\n  if (!("maxTurns" in o)) o.maxTurns = 20;\n}\n'),
    ('a case undefined arm', 'typescript', 'DEFAULT', 4, 'function turns(o: Options) {\n  switch (o.maxTurns) {\n    case undefined:\n      return 20;\n  }\n  return o.maxTurns;\n}\n'),
    ('a wrapped value assigned under a nil test', 'go', 'DEFAULT', 5, 'package ish\n\nfunc run(o *Options) {\n\tif o.MaxTurns == nil {\n\t\to.MaxTurns = Ptr(20)\n\t}\n}\n'),
    ('a decided return under a nil test', 'go', 'DEFAULT', 5, 'package ish\n\nfunc turns(o *Options) int {\n\tif o.MaxTurns == nil {\n\t\treturn 20\n\t}\n\treturn *o.MaxTurns\n}\n'),
    ('a zero case of a switch', 'go', 'DEFAULT', 6, 'package ish\n\nfunc turns(o *Options) int {\n\tswitch {\n\tcase o.MaxTurns == 0:\n\t\treturn 20\n\t}\n\treturn o.MaxTurns\n}\n'),
    ('a decided member of a literal outside a constructor', 'go', 'DEFAULT', 4, 'package ish\n\nfunc run() {\n\tsend(&O{MaxTurns: 20})\n}\n'),
    ('a null arm of a switch', 'csharp', 'DEFAULT', 3, 'class Calls {\n  int Turns(Options o) {\n    return o.MaxTurns switch { null => 20, var v => v.Value };\n  }\n}\n'),
    ('a value chosen where there is none', 'csharp', 'DEFAULT', 3, 'class Calls {\n  int Turns(Options o) {\n    return o.MaxTurns.HasValue ? o.MaxTurns.Value : 20;\n  }\n}\n'),
    ('a decided return under a null test', 'csharp', 'DEFAULT', 3, 'class Calls {\n  int Turns(Options o) {\n    if (o.MaxTurns is null) return 20;\n    return o.MaxTurns.Value;\n  }\n}\n'),
    ('a setter call under a null test', 'java', 'DEFAULT', 3, 'class Calls {\n  void run(Options o) {\n    if (o.getMaxTurns() == null) o.setMaxTurns(20);\n  }\n}\n'),
    ('a with call in the unset arm', 'java', 'DEFAULT', 3, 'class Calls {\n  Options run(Options o) {\n    return o.getMaxTurns() == null ? o.withMaxTurns(20) : o;\n  }\n}\n'),
    ('a decided return under a null test', 'java', 'DEFAULT', 3, 'class Calls {\n  int turns(Options o) {\n    if (o.maxTurns == null) return 20;\n    return o.maxTurns;\n  }\n}\n'),
    ('a put where the key is missing', 'java', 'DEFAULT', 3, 'class Calls {\n  void run(ObjectNode n) {\n    if (!n.has("max_turns")) n.put("max_turns", 20);\n  }\n}\n'),
    ('a value assigned where the member is none', 'rust', 'DEFAULT', 3, 'fn fill(o: &mut Options) {\n    if o.max_turns.is_none() {\n        o.max_turns = Some(20);\n    }\n}\n'),
    ('an or fallback', 'rust', 'DEFAULT', 2, 'fn turns(o: &Options) -> Option<u32> {\n    o.max_turns.or(Some(20))\n}\n'),
    ('an if let with a decided else', 'rust', 'DEFAULT', 2, 'fn turns(o: &Options) -> u32 {\n    if let Some(turns) = o.max_turns { turns } else { 20 }\n}\n'),
    ('a wildcard arm of an option match', 'rust', 'DEFAULT', 4, 'fn turns(o: &Options) -> u32 {\n    match o.max_turns {\n        Some(turns) => turns,\n        _ => 20,\n    }\n}\n'),
    ('a let else that returns a value', 'rust', 'DEFAULT', 2, 'fn turns(o: &Options) -> u32 {\n    let Some(turns) = o.max_turns else { return 20 };\n    turns\n}\n'),
]


@pytest.mark.parametrize("name,lang,rule,line,source", PLANTED, ids=[f"{lang}-{rule}-{i}" for i, (_, lang, rule, _, _) in enumerate(PLANTED)])
def test_a_decision_is_found_however_it_is_spelled(name: str, lang: str, rule: str, line: int, source: str) -> None:
    assert (rule, line) in found(lang, source), f"{name} ({lang}) must be a {rule} finding on line {line}:\n{source}"


# What decides nothing: the absent marker, the zero and the empty text of a plain member, the caller's own value, a member of the
# description handed on under its own name, a table that is only filled, and a lookup the SDK answers from without keeping anything.
QUIET = [
    ("python", "class Options:\n    max_turns: int | None = None\n    name: str = \"\"\n    stream: bool = False\n\n"
               "    def run(self, prompt, max_turns=None, timeout=0):\n        return prompt or None\n"),
    ("typescript", "class Options {\n  maxTurns?: number = undefined;\n  run(o: Options, turns = 0, name = \"\"): number | undefined {\n"
                   "    return o.maxTurns ?? undefined;\n  }\n}\n"),
    ("go", "package ish\n\nfunc run(o *Options, limit int) int {\n\tif o.MaxTurns == 0 {\n\t\to.MaxTurns = o.Turns\n\t}\n\treturn min(o.MaxTurns, limit)\n}\n"),
    ("rust", "fn run(o: &Options, limit: u32) -> u32 {\n    let turns = o.max_turns.map_or(0, |v| v);\n    let any = o.name.as_ref().map_or(false, |n| n == &o.model);\n"
             "    if any { turns.min(limit) } else { turns }\n}\n"),
    ("csharp", "class Options {\n  public int MaxTurns { get; set; }\n  public string Name { get; set; } = \"\";\n"
               "  int? Turns(int? given, int turns = 0) {\n    return given ?? null;\n  }\n}\n"),
    ("java", "class Options {\n  private int maxTurns;\n  private static final int ABI = 3;\n  void run(CompletableFuture<String> future, Object lock) throws Exception {\n"
             "    future.get();\n    lock.wait();\n  }\n}\n"),
    # the caller's own time, and a unit, are no length of time the SDK chooses
    ("python", "def pause(token, seconds):\n    return token.wait(seconds)\n"),
    ("python", "def pause(event, answer):\n    return event.wait(answer[\"milliseconds\"] / 1000)\n"),
    ("rust", "fn limit(milliseconds: u64) -> Duration {\n    Duration::from_secs_f64(milliseconds as f64 / 1e3)\n}\n"),
    ("java", "class Calls {\n  void pause(CountDownLatch done, long limit) throws InterruptedException {\n    done.await(limit, TimeUnit.MILLISECONDS);\n  }\n}\n"),
    ("go", "package ish\n\nfunc bound(ctx context.Context, limit time.Duration) {\n\tctx, cancel := context.WithTimeout(ctx, limit)\n\tdefer cancel()\n}\n"),
    # a member of the description handed on under its own name is the caller's value, whatever the name starts with
    ("rust", "fn request(opts: Options) -> Request {\n    Request { default_mode: opts.default_mode, max_turns: opts.max_turns }\n}\n"),
    # a table that is filled on what Rust answered, and read elsewhere, is no cache
    ("typescript", "class Server {\n  private served = new Map<string, Handler>();\n  register(tool: Tool): Handler {\n"
                   "    const entry = register(tool);\n    if (entry.added) this.served.set(entry.handler, tool.handler());\n"
                   "    return this.served.get(entry.handler) as Handler;\n  }\n}\n"),
    ("python", "class Session:\n    def remember(self, request, handler):\n        self._handlers[request] = handler\n\n"
               "    def handler(self, request):\n        return self._handlers.get(request)\n"),
    # a text replaced by what the caller gave, and a comparison without respelling, rewrite nothing
    ("python", "def render(text, name, value):\n    return text.replace(name, value)\n"),
    # a catalogue code or message is Rust's word, not a value of the SDK's; JSON's own null and a rendering of the input choose nothing
    ("go", "package ish\n\nfunc fail(err error) error {\n\treturn &Failure{Code: \"encode_failed\", Cause: err}\n}\n"),
    ("csharp", "class W {\n  string Encode(object? value) {\n    return value is null ? \"null\" : Write(value);\n  }\n}\n"),
    ("csharp", "class W {\n  string Payload(string subject, string? name) {\n    return name is null ? $\"{subject}\" : $\"{subject} {name}\";\n  }\n}\n"),
]


@pytest.mark.parametrize("lang,source", QUIET, ids=[f"{lang}-{i}" for i, (lang, _) in enumerate(QUIET)])
def test_what_decides_nothing_is_no_finding(lang: str, source: str) -> None:
    import decision_syntax

    assert decision_syntax.scan(lang, source) == [], f"nothing here is a decision ({lang}):\n{source}"


def test_a_member_is_recognised_in_every_casing_and_no_other_name_is() -> None:
    import decision_syntax

    members = decision_syntax.api_members()
    assert decision_syntax.canon("max_turns") in members and decision_syntax.canon("maxTurns") in members and decision_syntax.canon("MaxTurns") in members
    assert ("DEFAULT", 1) in found("python", "def run(self, prompt, max_turns=20):\n    return prompt\n")
    # a parameter that is no member of the description is the callable's own: its default is not a member's default
    assert ("DEFAULT", 1) not in found("python", "def chunks(text, zzz_width=20):\n    return text\n")
    assert decision_syntax.canon("zzz_width") not in members


def test_a_constant_of_the_file_answers_by_what_it_holds() -> None:
    """A fallback to a name the file binds to a decided value is a default; to a name it binds to nothing it is not."""
    decided = "const turns = 20;\nfunction run(o: Options): number {\n  return o.maxTurns ?? turns;\n}\n"
    empty = "const none: Json = Object.freeze(Object.create(null));\nfunction kept(o: Options): Json {\n  return o.kept ?? none;\n}\n"
    assert ("DEFAULT", 3) in found("typescript", decided)
    assert ("DEFAULT", 3) not in found("typescript", empty)


def test_an_emitter_string_is_judged_where_the_generator_writes_it(tmp_path: Path) -> None:
    """An emitter's string is a fragment no parser reads whole; the decision it writes is found in the generated source."""
    sdk, rel = "csharp", "ish/Planted.g.cs"
    path = tmp_path / gate.SDK_ROOTS[sdk] / rel
    path.parent.mkdir(parents=True)
    path.write_text("// Code generated by sdks/generator/generate.py. DO NOT EDIT.\nnamespace Ish;\n\npublic sealed class Planted\n{\n"
                    "    public int MaxTurns { get; set; } = 20;\n}\n", encoding="utf-8")
    (tmp_path / "sdks/generator/describe").mkdir(parents=True)
    (tmp_path / "sdks/generator/describe/api.json").write_bytes((GENERATOR / "describe/api.json").read_bytes())
    findings, _ = gate.scan_tree(tmp_path, (sdk,))
    assert [(f.rule, f.origin, f.path, f.line) for f in findings if f.path.endswith(rel)] == [("DEFAULT", "generated", f"{gate.SDK_ROOTS[sdk]}/{rel}", 6)]


def test_the_report_names_the_cache_rule() -> None:
    assert "CACHE" in gate.RULES

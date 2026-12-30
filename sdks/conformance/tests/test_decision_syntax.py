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


# A rejection through the error catalogue's accessor: the accessor words the error, the SDK still chose to refuse the value and its code.
REJECTIONS = [
    ("typescript", 2, 'export function addTool(agent: Agent, tool: Tool): void {\n  if (!tool.name) throw hostError("decode_failed", { subject: "tool" });\n'
                      "  agent.tools.push(tool);\n}\n"),
    ("python", 3, 'def add_tool(agent, tool):\n    if not tool.name:\n        raise _host_error("decode_failed")\n    agent.tools.append(tool)\n'),
    ("go", 4, 'package ish\n\nfunc AddSink(a *Agent, sink Sink) error {\n\tif sink == nil {\n\t\treturn HostError("decode_failed", nil, nil)\n\t}\n'
              "\treturn a.add(sink)\n}\n"),
    ("csharp", 3, 'class Agent {\n  void AddTool(Tool tool) {\n    if (tool.Name == null) HostErrors.Fail("decode_failed", null);\n  }\n}\n'),
    ("csharp", 3, 'class Agent {\n  string Name(Tool tool) {\n    return tool.Name ?? HostErrors.Raise<string>("decode_failed", null);\n  }\n}\n'),
    ("java", 3, 'class Agent {\n  void addTool(Tool tool) {\n    if (tool.name() == null) { throw HostErrors.raise("decode_failed", Map.of(), null); }\n  }\n}\n'),
    ("java", 3, 'class Agent {\n  void addTool(Tool tool) {\n    Objects.requireNonNull(tool.name(), "name");\n  }\n}\n'),
    ("rust", 2, 'pub fn add_tool(tool: Tool) -> Result<(), Error> {\n    if tool.name.is_empty() { return Err(host_error("decode_failed", None, None)); }\n'
                "    Ok(())\n}\n"),
    ("rust", 2, 'pub fn label(tool: Tool) -> Result<String, Error> {\n    tool.label.ok_or_else(|| host_error("decode_failed", None, None))\n}\n'),
    ("typescript", 3, 'export function limit(options: Options): void {\n  if (options.maxTurns) return run(options);\n  throw hostError("decode_failed");\n}\n'),
    ("python", 3, 'def limit(options):\n    if options.max_turns > 100:\n        raise _host_error("decode_failed")\n'),
]


@pytest.mark.parametrize(("lang", "line", "source"), REJECTIONS, ids=[f"{lang}-{i}" for i, (lang, _, _) in enumerate(REJECTIONS)])
def test_a_rejection_of_the_callers_value_is_found_whatever_raises_it(lang: str, line: int, source: str) -> None:
    assert ("VALIDATE", line) in found(lang, source)


# glue of the same shapes: what is tested is native code's answer, or Rust's error is handed on
RELAYS = [
    ("csharp", 'class Runtime {\n  static JsonElement Parse(string? text) {\n    if (text is null) return HostErrors.Raise<JsonElement>("native_null", null);\n'
               "    return JsonDocument.Parse(text).RootElement;\n  }\n  static JsonElement Read(object v) => Parse(Encode(v));\n  static JsonElement Null = Parse(\"null\");\n}\n"),
    ("typescript", 'export function open(input: Input): Handle {\n  const answer = native.ish_ffi_open(input);\n  if (!answer) throw hostError("native_null");\n'
                   "  return answer;\n}\n"),
    ("python", 'def send(payload):\n    answer = native_call(payload)\n    if answer.error:\n        raise _from_envelope(answer.error)\n    return answer\n'),
    ("go", 'package ish\n\nfunc decode(raw []byte) (any, error) {\n\tif err := json.Unmarshal(raw, &v); err != nil {\n\t\treturn nil, HostError("decode_failed", nil, err)\n\t}\n'
           "\treturn v, nil\n}\n"),
    ("rust", 'fn read(rx: Receiver) -> Result<String, Error> {\n    let envelope = rx.recv().map_err(|_| host_error("native_null", None, None))?;\n    Ok(envelope)\n}\n'),
    ("java", 'class Wire {\n  static Object read(String text) {\n    try { return MAPPER.readTree(text); } catch (JacksonException error) { throw HostErrors.raise("decode_failed", Map.of(), error); }\n  }\n}\n'),
]


@pytest.mark.parametrize(("lang", "source"), RELAYS, ids=[f"{lang}-{i}" for i, (lang, _) in enumerate(RELAYS)])
def test_reporting_what_native_code_answered_is_no_rejection(lang: str, source: str) -> None:
    assert not [line for rule, line in found(lang, source) if rule == "VALIDATE"]


# A line that calls the function which asks Rust for an error excuses that error's text and code, and nothing else on the line.
BESIDE_REQUIRE = [
    ("typescript", ("VALIDATE", "REWRITE"), 'const names = list.length === 0 ? requireState(native, "tools", "empty") : list.sort().slice(0, 16);\n'),
    ("python", ("VALIDATE", "REWRITE"), 'def names(self, values):\n    return require("tools", "empty") if len(values) == 0 else sorted(values)[:16]\n'),
    ("go", ("VALIDATE", "REWRITE"), 'package ish\n\nfunc names(v []string) { if len(v) == 0 { require("tools", "empty") }; sort.Strings(v) }\n'),
    ("csharp", ("VALIDATE", "REWRITE"), 'class A { void F(List<string> v) { if (v.Count == 0) require("tools", "empty"); v.Sort(); } }\n'),
    ("java", ("VALIDATE", "REWRITE"), 'class A { void f(String v) { if (v.isEmpty()) Ish.require("tools", "empty"); v.chars().sorted(); } }\n'),
    ("rust", ("VALIDATE", "REWRITE"), 'fn f(mut v: Vec<String>) { if v.is_empty() { require("tools", "empty"); } v.sort(); }\n'),
    ("typescript", ("REWRITE",), 'const table = { x: (code, message, details, cause) => new IshError(code, message, details.sort(), cause) };\n'),
]


@pytest.mark.parametrize(("lang", "rules", "source"), BESIDE_REQUIRE, ids=[f"{lang}-{i}" for i, (lang, _, _) in enumerate(BESIDE_REQUIRE)])
def test_a_require_call_or_the_class_table_hides_no_other_rule(lang: str, rules: tuple, source: str) -> None:
    assert set(rules) <= {rule for rule, _ in found(lang, source)}


def test_only_the_proven_function_that_asks_rust_excuses_an_error_text() -> None:
    """`require` of Rust asks Rust (check_wrapper_only proves it) and Rust words the error; another function that only has the name,
    or a method of another object, excuses nothing. Java and Python define no such function: a `require` there excuses nothing."""
    source = 'fn f() { crate::runtime::require("the tool", "not open yet"); }\n'
    assert not [rule for rule, _ in found("rust", source) if rule.startswith("ERR")]
    assert ("ERR-TEXT", 1) in found("java", 'class A { void f() { Ish.require("the tool", "not open yet"); } }\n')
    assert not [rule for rule, _ in found("python", 'require("the tool", "not open yet")\n') if rule.startswith("ERR")]  # a call that words no error
    assert gate.asks_rust("rust", 'require(subject, state)')
    assert not gate.asks_rust("python", 'require(subject, state)')
    assert not gate.asks_rust("python", 'guards.require(subject, state)')
    assert not gate.asks_rust("typescript", 'requireState(native, "tools", "empty")')


def test_a_comparison_of_what_rust_answered_on_a_require_line_is_no_validation() -> None:
    """The handler a callback runs is Rust's answer (`HostDispatch`); comparing that answer validates no value that crosses the boundary."""
    source = ('class A {\n  Route route(String name) {\n    var choice = Wire.read(library.unionVariant("HostDispatch", name)).asText();\n'
              '    return Optional.ofNullable(choice.equals("named") ? routes.get(name) : null).orElseThrow(() -> Ish.require("handler", "not_registered", name));\n  }\n}\n')
    assert ("VALIDATE", 4) not in found("java", source)
    assert ("VALIDATE", 3) in found("java", 'class A {\n  Route route(String choice) {\n    return choice.equals("named") ? Ish.require("a", "b", choice) : routes.get(self);\n  }\n}\n')


# A fallback for a member through a call: the function chooses the value, whatever the call is named.
COMPUTED = [
    ("typescript", 2, "function turns(): number { return 20; }\nconst request = { max_turns: options.maxTurns ?? turns() };\n"),
    ("typescript", 2, "function turns(): number { return 20; }\nrequest.maxTurns ??= turns();\n"),
    ("typescript", 1, "const request = { max_turns: options.maxTurns || turns() };\n"),
    ("python", 1, 'request = {"max_turns": options.max_turns or turns()}\n'),
    ("python", 3, "def run(o):\n    if o.max_turns is None:\n        o.max_turns = turns()\n"),
    ("go", 5, "package ish\n\nfunc run(o *Options) {\n\tif o.MaxTurns == nil {\n\t\to.MaxTurns = defaults()\n\t}\n}\n"),
    ("csharp", 1, "class A { int F(Options o) => o.MaxTurns ?? Turns(); }\n"),
    ("java", 1, "class A { int f(Options o) { return o.maxTurns().orElseGet(() -> turns()); } }\n"),
    ("rust", 1, "fn f(o: &Options) -> u32 { o.max_turns.unwrap_or_else(|| turns()) }\n"),
    ("rust", 1, "fn f(o: &Options) -> u32 { o.max_turns.map_or_else(|| turns(), |v| v) }\n"),
]


@pytest.mark.parametrize(("lang", "line", "source"), COMPUTED, ids=[f"{lang}-{i}" for i, (lang, _, _) in enumerate(COMPUTED)])
def test_a_fallback_for_a_member_through_a_call_is_a_default(lang: str, line: int, source: str) -> None:
    assert ("DEFAULT", line) in found(lang, source)


# glue of the same shapes: the absent marker, what Rust answered, and a slot that is no member of the description
NOT_COMPUTED = [
    ("typescript", "const request = { max_turns: options.maxTurns ?? undefined };\n"),
    ("typescript", 'const request = { max_turns: options.maxTurns ?? answer.get("max_turns") };\n'),
    ("typescript", "const request = { max_turns: options.maxTurns ?? native.ish_ffi_default_turns() };\n"),
    ("java", "class A {\n  private static Functions zzzTable;\n  static Functions table() {\n    if (zzzTable == null) { zzzTable = new Functions(); }\n    return zzzTable;\n  }\n}\n"),
    ("csharp", "class A { int? F(Options o) => o.MaxTurns ?? answer.MaxTurns(); }\n"),
    ("typescript", "this.zzzPump ??= createPump();\n"),
    ("typescript", 'this.zzzPort ??= new MessageChannel().port1.on("message", () => undefined);\n'),
    ("go", "package ish\n\nfunc walk(value reflect.Value) {\n\tif value.IsNil() {\n\t\treturn\n\t}\n\tvalue = value.Elem()\n}\n"),
    ("python", "def f(ended):\n    return ended.cancelled() or ended.exception()\n"),
    ("rust", "fn f(c: &mut Cell) { c.zzz_runtime.get_or_insert_with(|| Runtime::new()); }\n"),
]


# The same resources made into a slot that has the name of a member of the description: what a member holds is the caller's or Rust's,
# whatever fills it, a `static` field included.
NAMED_AS_A_MEMBER = [
    ("java", 4, "class A {\n  private static Functions functions;\n  static Functions functions() {\n    if (functions == null) { functions = new Functions(); }\n    return functions;\n  }\n}\n"),
    ("typescript", 1, 'this.port ??= new MessageChannel().port1.on("message", () => undefined);\n'),
    ("csharp", 1, "class A { D _details; public D Details => _details ??= Decode<D>(); }\n"),  # a cached answer: it is read afresh
]


@pytest.mark.parametrize(("lang", "line", "source"), NAMED_AS_A_MEMBER, ids=[lang for lang, _, _ in NAMED_AS_A_MEMBER])
def test_a_resource_made_into_a_member_is_a_finding(lang: str, line: int, source: str) -> None:
    assert ("REWRITE", line) in found(lang, source)


@pytest.mark.parametrize(("lang", "source"), NOT_COMPUTED, ids=[f"{lang}-{i}" for i, (lang, _) in enumerate(NOT_COMPUTED)])
def test_reading_an_answer_or_making_a_resource_is_no_default(lang: str, source: str) -> None:
    assert not [line for rule, line in found(lang, source) if rule in ("DEFAULT", "REWRITE")]


# A one-slot memo: no key, so no lookup, and the test of the slot is whatever the language writes.
MEMOS = [
    ("typescript", 4, "class Session {\n  async info(): Promise<SessionInfo> {\n    if (this.cached) return this.cached;\n"
                      '    this.cached = decodeSessionInfo(await this.call("session.info", {}));\n    return this.cached;\n  }\n}\n'),
    ("python", 4, 'class Session:\n    def info(self):\n        if not self._info:\n            self._info = decode(self._call("session.info"))\n'
                  "        return self._info\n"),
    ("go", 7, 'package ish\n\nfunc (s *Session) Info() (*Info, error) {\n\tif s.info != nil {\n\t\treturn s.info, nil\n\t}\n'
              '\ts.info = decode(s.call("session.info"))\n\treturn s.info, nil\n}\n'),
    ("csharp", 4, 'class Session {\n  SessionInfo cached;\n  SessionInfo Info() {\n    if (cached is null) cached = Decode(Call("session.info"));\n'
                  "    return cached;\n  }\n}\n"),
    ("java", 5, 'class Session {\n  private SessionInfo cached;\n  SessionInfo info() {\n    if (cached != null) return cached;\n'
                '    cached = decode(call("session.info"));\n    return cached;\n  }\n}\n'),
    ("rust", 3, 'impl Session {\n    fn info(&mut self) -> Info {\n        if let Some(info) = &self.cached { return info.clone(); }\n'
                '        let info = self.call("session.info");\n        self.cached = Some(info.clone());\n        info\n    }\n}\n'),
    ("typescript", 4, "let cached: Info | undefined;\nexport function info(): Info {\n  if (cached !== undefined) return cached;\n"
                      '  cached = decode(call("session.info"));\n  return cached;\n}\n'),
]


@pytest.mark.parametrize(("lang", "line", "source"), MEMOS, ids=[f"{lang}-{i}" for i, (lang, _, _) in enumerate(MEMOS)])
def test_a_one_slot_memo_is_a_cache(lang: str, line: int, source: str) -> None:
    assert "CACHE" in {rule for rule, _ in found(lang, source)}


NOT_MEMOS = [
    ("typescript", "class Pump {\n  get(): Shared {\n    if (this.shared === undefined) this.shared = new Shared();\n    return this.shared;\n  }\n}\n"),
    ("go", "package ish\n\nfunc (c *Cell) Token() *Token {\n\tif c.token == nil {\n\t\tc.token = &Token{}\n\t}\n\treturn c.token\n}\n"),
    ("rust", "impl Cell {\n    fn token(&mut self) -> Token {\n        if self.token.is_none() { self.token = Some(Token::new()); }\n"
             "        self.token.clone()\n    }\n}\n"),
    ("python", "class Session:\n    def refresh(self):\n        if self.closed:\n            return None\n        self._info = self._call()\n"
               "        return self._info\n"),
]


@pytest.mark.parametrize(("lang", "source"), NOT_MEMOS, ids=[f"{lang}-{i}" for i, (lang, _) in enumerate(NOT_MEMOS)])
def test_a_resource_made_once_or_a_value_read_again_is_no_cache(lang: str, source: str) -> None:
    assert "CACHE" not in {rule for rule, _ in found(lang, source)}


def test_a_handle_given_to_a_finalizer_and_the_loaded_library_are_no_cache() -> None:
    """A handle the object owns and releases, and what the loader reads once per process, hold no result of Rust's; the same shape
    anywhere else, or with no finalizer, is a cache."""
    handle = ('package ish\n\nfunc (c *Cancellation) mint() *State {\n\tif c.token != nil {\n\t\treturn c.token\n\t}\n'
              '\tc.token = newState(c.parent)\n\truntime.AddCleanup(c, release, c.token)\n\treturn c.token\n}\n')
    assert "CACHE" not in {rule for rule, _ in found("go", handle)}
    assert "CACHE" in {rule for rule, _ in found("go", handle.replace("\truntime.AddCleanup(c, release, c.token)\n", ""))}
    loaded = ('class Kernel {\n  private static Native loaded;\n  static Native load() {\n    if (loaded != null) return loaded;\n'
              '    loaded = ready(Native.open(path()));\n    return loaded;\n  }\n}\n')
    loader = gate.loader_template("java")
    assert loader and "CACHE" not in {f.rule for f in gate.scan_code("java", loaded, "template", loader)}
    assert "CACHE" in {f.rule for f in gate.scan_code("java", loaded, "template", "sdks/generator/emit/java/Session.java")}


# An error type no list names: the value is an error because its type is one, whatever the type and the function are called.
REFUSALS = [
    ("go", 9, 'package ish\n\ntype refusal struct{ text string }\n\nfunc (r refusal) Error() string { return r.text }\n\nfunc toolName(name string) (string, error) {\n'
              '\tif name == "" {\n\t\treturn "", refusal{"a tool needs a name"}\n\t}\n\treturn name, nil\n}\n'),
    ("rust", 4, 'struct Refusal { text: String }\nimpl std::error::Error for Refusal {}\nfn tool_name(name: &str) -> Result<&str, Refusal> {\n'
                '    Err(Refusal { text: name.into() })\n}\n'),
    ("typescript", 3, "class Base extends Error {}\nclass Refusal extends Base {}\nexport function refuse(): unknown { return Promise.reject(new Refusal()); }\n"),
    ("java", 2, 'class Refusal extends RuntimeException {}\nclass A { CompletableFuture<String> f() { return CompletableFuture.failedFuture(new Refusal()); } }\n'),
    ("csharp", 2, "class Refusal : Exception {}\nclass A { Task F() => Task.FromException(new Refusal()); }\n"),
    ("python", 4, "class Refusal(Exception):\n    pass\ndef f(future):\n    future.set_exception(Refusal())\n"),
]


@pytest.mark.parametrize(("lang", "line", "source"), REFUSALS, ids=[lang for lang, _, _ in REFUSALS])
def test_an_error_type_of_any_name_built_by_the_sdk_is_an_error_of_its_own(lang: str, line: int, source: str) -> None:
    assert ("ERR-TEXT", line) in found(lang, source)


def test_a_converter_that_refuses_its_value_is_no_codec() -> None:
    assert "VALIDATE" in {rule for rule, _ in found("go", REFUSALS[0][2])}


BUILT_FROM_RUST = [
    ("go", 'package ish\n\ntype IshError struct{ Message string }\n\nfunc (e *IshError) Error() string { return e.Message }\n\n'
           'func fromEnvelope(f Failure) error { return &IshError{Message: f.Message} }\n'),
    ("typescript", "class IshError extends Error {}\nexport function fromEnvelope(f: Failure): IshError { return new IshError(f.message); }\n"),
    ("go", 'package ish\n\ntype panicked struct{ text string }\n\nfunc (p panicked) Error() string { return p.text }\n\n'
           'func run(f func()) (err error) {\n\tdefer func() {\n\t\tif r := recover(); r != nil {\n\t\t\terr = panicked{text: fmt.Sprint(r)}\n\t\t}\n\t}()\n\tf()\n\treturn nil\n}\n'),
    ("go", 'package ish\n\ntype nativeText string\n\nfunc (t nativeText) Error() string { return string(t) }\n\n'
           'func load(reason *C.char) error { return fail("library_load_failed", nativeText(C.GoString(reason))) }\n'),
    ("go", 'package ish\n\ntype point struct{ x int }\n\nfunc (p point) String() string { return "p" }\nfunc make_() point { return point{1} }\n'),
]


@pytest.mark.parametrize(("lang", "source"), BUILT_FROM_RUST, ids=[f"{lang}-{i}" for i, (lang, _) in enumerate(BUILT_FROM_RUST)])
def test_the_error_made_from_rusts_envelope_is_not_the_sdks(lang: str, source: str) -> None:
    assert "ERR-TEXT" not in {rule for rule, _ in found(lang, source)}


# `status`, `token`, `handle` and `error` are members of the description: a test of one is a validation unless it is native code's value.
DESCRIBED_AS_NATIVE = [
    ("typescript", 2, 'function f(self: Client, options: Options) {\n  if (typeof options.token !== "string") self.go(options);\n}\n'),
    ("python", 2, 'def f(self, result):\n    if result.status == "":\n        self.go()\n'),
    ("go", 4, 'package ish\n\nfunc (c *Client) f(o Options) {\n\tif o.Handle == "" {\n\t\tc.g()\n\t}\n}\n'),
    ("csharp", 3, 'class A {\n  void F(Options o) {\n    if (string.IsNullOrEmpty(o.Token)) this.G();\n  }\n}\n'),
    ("java", 3, 'class A {\n  void f(Options o) {\n    if (o.status().isEmpty()) this.g();\n  }\n}\n'),
    ("rust", 3, 'impl A {\n    fn f(&self, o: Options) {\n        if o.token.is_empty() { self.g(); }\n    }\n}\n'),
    ("typescript", 2, 'function f(self: Client, token: unknown) {\n  if (typeof token !== "string") self.go();\n}\n'),
    ("typescript", 3, 'function f(self: Client, options: Options) {\n  const status = options.status;\n  if (status === "") self.go();\n}\n'),
]


@pytest.mark.parametrize(("lang", "line", "source"), DESCRIBED_AS_NATIVE, ids=[f"{lang}-{i}" for i, (lang, _, _) in enumerate(DESCRIBED_AS_NATIVE)])
def test_a_member_named_like_a_native_value_is_still_validated(lang: str, line: int, source: str) -> None:
    assert ("VALIDATE", line) in found(lang, source)


# A bare parameter named like a native value is the caller's: testing it is a validation in every language and for every such name.
NAMED_PARAMETERS = {
    "typescript": (2, 'function f(self: Client, {n}: unknown) {{\n  if (typeof {n} !== "string") self.go();\n}}\n'),
    "python": (2, 'def f(self, {n}):\n    if not isinstance({n}, str):\n        self.go()\n'),
    "go": (4, 'package ish\n\nfunc (c *Client) f({n} any) {{\n\tif _, ok := {n}.(string); !ok {{\n\t\tc.g()\n\t}}\n}}\n'),
    "csharp": (3, 'class A {{\n  void F(object {n}) {{\n    if ({n} is string) this.G();\n  }}\n}}\n'),
    "java": (3, 'class A {{\n  void f(Object {n}) {{\n    if ({n} instanceof String) this.g();\n  }}\n}}\n'),
    "rust": (3, 'impl A {{\n    fn f(&self, {n}: Json) {{\n        if {n}.is_string() {{ self.g(); }}\n    }}\n}}\n'),
}


@pytest.mark.parametrize("name", ["token", "handle", "status"])
@pytest.mark.parametrize("lang", list(NAMED_PARAMETERS))
def test_a_parameter_named_like_a_native_value_is_validated(lang: str, name: str) -> None:
    line, source = NAMED_PARAMETERS[lang]
    assert ("VALIDATE", line) in found(lang, source.format(n=name))


# The two excuses a later change tried, taken back: a member of the caller's options is still data.
STILL_DECIDED = [
    ("VALIDATE", 2, 'function f(self: Client, options: Options) {\n  if (typeof options.status !== "number") self.go();\n}\n'),
    ("REWRITE", 4, 'package ish\n\nfunc (c *Client) f() {\n\tif c.token == nil {\n\t\tc.token = c.mint()\n\t}\n}\n'),
]

@pytest.mark.parametrize(("rule", "line", "source"), STILL_DECIDED, ids=["status-tested-as-a-number", "a-value-the-object-makes-for-its-own-slot"])
def test_a_member_is_data_whoever_makes_or_numbers_it(rule: str, line: int, source: str) -> None:
    assert (rule, line) in found("go" if source.startswith("package") else "typescript", source)

NATIVE_VALUES = [
    ("typescript", 'function f(self: Client) {\n  const status = native.ish_ffi_run();\n  if (typeof status !== "number") self.go();\n}\n'),
    ("typescript", "function f(self: Client, error: unknown) {\n  if (error instanceof Error) self.go(error);\n}\n"),
    ("python", "def f(self):\n    if isinstance(self.status, int):\n        self.go()\n"),
    ("typescript", "function f(self: Client, ptr: unknown) {\n  if (typeof ptr !== \"bigint\") self.go();\n}\n"),
]


@pytest.mark.parametrize(("lang", "source"), NATIVE_VALUES, ids=[f"{lang}-{i}" for i, (lang, _) in enumerate(NATIVE_VALUES)])
def test_a_test_of_a_native_value_is_no_validation(lang: str, source: str) -> None:
    assert "VALIDATE" not in {rule for rule, _ in found(lang, source)}


@pytest.mark.parametrize(("sdk", "rel"), [("go", "sdks/go/internal/inner/inner.go"), ("go", "sdks/go/internal/native/bridge.h")], ids=["go-folder", "c-header"])
def test_a_file_the_generator_writes_is_read_with_no_banner(tmp_path: Path, sdk: str, rel: str) -> None:
    """The files to read are the generator's own output: a template copied as it is, with no banner, hides in no folder."""
    assert Path(rel) in gate.written_files(sdk)
    path = tmp_path / rel
    path.parent.mkdir(parents=True)
    path.write_text("package inner\n\nfunc f(v []string) { sort.Strings(v) }\n", encoding="utf-8")
    assert path in gate.generated_test_files(sdk, tmp_path)


def test_a_file_of_no_banner_that_the_generator_does_not_write_is_left_to_the_hand_written_gate(tmp_path: Path) -> None:
    path = tmp_path / "sdks/go/internal/inner/notes.go"
    path.parent.mkdir(parents=True)
    path.write_text("package inner\n", encoding="utf-8")
    assert path not in gate.generated_test_files("go", tmp_path)


def test_an_empty_container_answered_for_nothing_given_is_a_default() -> None:
    """A container made for a member the caller left out is a default like any other, the empty one too: Rust is the one to read that
    nothing was given."""
    empty = ('class Wire {\n  static ObjectNode object() { return NODES.objectNode(); }\n  static <T> ObjectNode bodyOf(T options) {\n'
             '    if (options == null) {\n      return object();\n    }\n    return body(options);\n  }\n'
             '  static List<String> namesOf(Map<String, ?> table) {\n    if (table == null) {\n      return List.of();\n    }\n'
             '    return List.copyOf(table.keySet());\n  }\n}\n')
    assert {("DEFAULT", 5), ("DEFAULT", 11)} <= found("java", empty)
    filled = empty.replace("return NODES.objectNode();", 'return NODES.objectNode().put("turns", 20);')
    assert ("DEFAULT", 5) in found("java", filled)
    assert ("DEFAULT", 3) in found("python", "def run(o):\n    if o.max_turns is None:\n        return turns()\n    return o.max_turns\n")

#!/usr/bin/env python3
"""Fail when a non-Rust SDK owns portable decisions or state: the same rules, applied the same way, to all five SDKs.

Every non-test source file of Python, TypeScript, Go, C# and Java (the kernel, the native layer and every generated file
included: a "generated" banner exempts nothing) is parsed with tree-sitter and every callable in it, public or private,
nested or anonymous, is checked by ONE implementation:

  branches     a callable may contain at most MAX_BRANCHES branch points of its own (nested callables are counted on
               their own). Counted: if/else-if, for/foreach/while/do, ternary, switch cases and match arms, catch/except,
               comprehension filters and the short-circuit operators `&&`, `||`, `and`, `or`, `??` and `??=`. A guard is a
               branch: `if err != nil`, a null check and `x ?? y` all count, and there is no guard exemption.
  forbidden    timers/sleeps, regular expressions, path-traversal logic, retry/backoff loops and the checker-evasion
               idioms of FORBIDDEN_PATTERNS, every occurrence;
  errors       an error the SDK words itself (raise/throw/errors.New/fmt.Errorf/panic/assert/null-guard helpers). The one
               thing an SDK may construct is the typed error of the envelope Rust returned (RUST_ENVELOPE);
  state        module-level or static mutable collections (registries, caches, pending tables, handle maps).

wrapper_allowlist.json exempts nothing by file or type. An entry names one callable of one hand-written plumbing file
(the kernel and the native library layer), a plumbing category from the fixed list PLUMBING_CATEGORIES, a reason, and the
branch count it is pinned to (`max_branches`, only ever lowered). The gate fails when an entry names a file that does
not exist, a symbol that does not exist in it, a category outside the list, a callable that is not over budget (stale),
a file that is not plumbing, or a callable above its pin. An SDK-specific behaviour is not plumbing: it moves to Rust.

Usage: check_wrapper_only.py [--list] [--json FILE]      (needs sdks/python's dev extra for tree-sitter)
"""

from __future__ import annotations

import argparse
import collections
import json
import re
import sys
from functools import lru_cache
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent

try:
    from tree_sitter_language_pack import get_parser
except ImportError:  # pragma: no cover - environment bootstrap
    if __name__ == "__main__":
        import subprocess
        raise SystemExit(subprocess.call(["uv", "run", "--directory", str(ROOT / "sdks/python"), "--extra", "dev",
                                          "python", str(Path(__file__).resolve()), *sys.argv[1:]]))
    raise RuntimeError("tree-sitter-language-pack is required; run with sdks/python extra 'dev'")

ALLOWLIST = HERE / "wrapper_allowlist.json"
MAX_BRANCHES = 3
# What an allowlisted callable may be: host plumbing. Anything else (a default, a decision, validation, a computation,
# conversion policy, state) is behaviour and belongs in Rust.
PLUMBING_CATEGORIES = (
    "native-load",       # locate/load the native library, ABI version check
    "abi-marshal",       # C-ABI argument/result marshalling, status decoding
    "handle-ownership",  # handle lifetime: acquire, release, close
    "async-bridge",      # thread/event-loop/future/cancellation bridging
    "callback-invoke",   # invoking a host callback Rust asked for
    "host-fact",         # reporting a host fact to Rust
    "transport-io",      # native transport I/O (sockets, stdio) the host owns
)
# The only hand-written files that may carry plumbing entries: the kernels and the native library layer.
PLUMBING_FILES = {
    "python": ("sdks/python/src/ish/_kernel.py", "sdks/python/src/ish/_native.py"),
    "typescript": ("sdks/typescript/src/kernel.ts", "sdks/typescript/src/generated/library.ts", "sdks/typescript/src/generated/ffi.ts"),
    "go": ("sdks/go/internal/kernel/", "sdks/go/native/"),
    "csharp": ("sdks/csharp/ish/Runtime.g.cs", "sdks/csharp/ish/Errors.g.cs", "sdks/csharp/ish/Agent.g.cs", "sdks/csharp/native/"),
    "java": ("sdks/java/src/main/java/io/github/ishharness/Kernel.java", "sdks/java/src/main/java/io/github/ishharness/Cancellation.java",
             "sdks/java/src/main/java/io/github/ishharness/ffi/"),
    "rust": ("crates/ish-harness/src/kernel.rs",),
}
SOURCES = {
    "python": ("sdks/python/src/ish", ".py"),
    "typescript": ("sdks/typescript/src", ".ts"),
    "go": ("sdks/go", ".go"),
    "csharp": ("sdks/csharp", ".cs"),
    "java": ("sdks/java/src/main/java", ".java"),
    "rust": ("crates/ish-harness/src", ".rs"),  # the sixth SDK: the crate `ish-harness`, generated like the others
}
IGNORED_PARTS = {"tests", "test", "node_modules", "target", "bin", "obj", "dist", ".venv", "build", "__pycache__",
                 "cmd", "conformance", "examples", "example", "apiprobe"}
TREE_SITTER_NAME = {"python": "python", "typescript": "typescript", "go": "go", "csharp": "csharp", "java": "java", "rust": "rust"}

CALLABLES = {
    "python": {"function_definition", "lambda"},
    "typescript": {"function_declaration", "method_definition", "arrow_function", "function_expression", "generator_function_declaration",
                   "generator_function"},
    "go": {"function_declaration", "method_declaration", "func_literal"},
    "csharp": {"method_declaration", "constructor_declaration", "local_function_statement", "lambda_expression",
               "anonymous_method_expression", "accessor_declaration", "operator_declaration", "destructor_declaration"},
    "java": {"method_declaration", "constructor_declaration", "lambda_expression", "compact_constructor_declaration"},
    "rust": {"function_item", "closure_expression"},
}
BRANCH_NODES = {
    "python": {"if_statement", "elif_clause", "for_statement", "while_statement", "conditional_expression", "boolean_operator",
               "except_clause", "for_in_clause", "if_clause", "case_clause"},
    "typescript": {"if_statement", "for_statement", "for_in_statement", "while_statement", "do_statement", "ternary_expression",
                   "switch_case", "switch_default", "catch_clause"},
    "go": {"if_statement", "for_statement", "expression_case", "type_case", "default_case", "communication_case"},
    "csharp": {"if_statement", "for_statement", "foreach_statement", "while_statement", "do_statement", "conditional_expression",
               "switch_section", "switch_expression_arm", "catch_clause"},
    "java": {"if_statement", "for_statement", "enhanced_for_statement", "while_statement", "do_statement", "ternary_expression",
             "switch_block_statement_group", "switch_rule", "catch_clause"},
    "rust": {"if_expression", "for_expression", "while_expression", "loop_expression", "match_arm"}  # `?` propagates an error from Rust; it decides nothing,
}
SHORT_CIRCUIT = {"&&", "||", "??"}
SHORT_CIRCUIT_NODES = {"binary_expression", "augmented_assignment_expression", "assignment_expression"}
FORBIDDEN_PATTERNS = (
    ("timer/sleep", re.compile(r"\b(?:time\.sleep|asyncio\.sleep|Thread\.sleep|Task\.Delay|setTimeout|setInterval|time\.Sleep|time\.After|time\.NewTimer|new\s+Timer|Timer\s*\()")),
    ("regex implementation", re.compile(r"\b(?:re\.(?:compile|search|match|findall|sub|fullmatch)|regexp\.(?:Compile|MustCompile|Match)|Pattern\.compile|Regex\.(?:IsMatch|Match|Replace)|new\s+RegExp)\s*\(")),
    ("path-security/traversal implementation", re.compile(r"\b(?:canonicalize|realpath|resolve_path|is_path_within|ensure_within_root|startsWithPathTraversal|path_traversal|commonpath|commonPath|os\.walk|rglob)\b|(?:Path|path|candidate)\.resolve\s*\(|[\"']\.\.[\"']|startsWith\(\s*[\"']\.\.|\.\.\s*\+\s*(?:path\.)?(?:sep|Separator)")),
    ("SDK retry/backoff loop", re.compile(r"\b(?:for|while)\s*(?:\([^)]*(?:retry|retries|attempt|backoff)[^)]*\)|[^\n{]*(?:retry|retries|attempt|backoff)[^\n{]*)")),
    ("generator-throw checker evasion", re.compile(r"\(_\s*for\s+_\s+in\s+\(\)\s*\)\s*\.\s*throw\s*\(")),
    ("try-wrapper checker evasion", re.compile(r"\b(?:_tc|_w)\s*\(")),
    ("side-effect comprehension checker evasion", re.compile(r"\[\s*(?:setattr\s*\(|[A-Za-z_]\w*\.(?:append|extend|update|pop|remove)\s*\()[^\]]*\bfor\b")),
    ("boolean side-effect assignment checker evasion", re.compile(r"\b(?:and|or)\s+setattr\s*\(")),
)
NULL_GUARD_CALL = re.compile(r"^(?:Objects\.requireNonNull|ArgumentNullException\.ThrowIf\w+|ArgumentException\.ThrowIf\w+|"
                             r"ArgumentOutOfRangeException\.ThrowIf\w+|ObjectDisposedException\.ThrowIf\w*)\s*\(")
# The one error an SDK may build: the typed error of the envelope Rust returned.
RUST_ENVELOPE = ("FromEnvelope(", "fromEnvelope(", "from_envelope(", "error(envelope", "envelope.error", "envelope.Error",
                 "env.Message", "env.message")
# Module-level / static mutable collections. A declaration alone is a lookup table; it is state when the code writes to it
# (WRITES) or when its type exists to be written to (concurrent/sync/atomic holders).
MUTABLE_STATE = {
    "python": re.compile(r"^(?P<name>[A-Za-z_]\w*)\s*(?::[^=\n]+)?=\s*(?:\{\s*\}|\[\s*\]|(?:dict|list|set|defaultdict|OrderedDict|deque|WeakValueDictionary|WeakKeyDictionary|WeakSet)\s*\()", re.M),
    "typescript": re.compile(r"^(?:export\s+)?(?:const|let|var)\s+(?P<name>\w+)(?:\s*:[^=\n]+)?\s*=\s*(?:new\s+(?:Map|Set|WeakMap|WeakSet|Array)\b|\[\s*\]|\{\s*\})", re.M),
    "go": re.compile(r"^var\s+(?P<name>\w+)(?:\s+[\w.\[\]*]+)?\s*=\s*(?:map\[|\[\]|make\(|&?sync\.|new\()|^var\s+(?P<name2>\w+)\s+(?:map\[|\[\]|sync\.|atomic\.)", re.M),
    "csharp": re.compile(r"\bstatic\s+(?:readonly\s+)?(?:[\w.]*(?:Dictionary|List|HashSet|ConcurrentBag|Queue|Stack|Concurrent\w+)\b[^;(=]*?)\s+(?P<name>\w+)\s*(?:=|;)"),
    "java": re.compile(r"\bstatic\s+(?:final\s+)?(?:(?:java\.util\.(?:concurrent\.)?)?(?:Map|HashMap|ConcurrentHashMap|List|ArrayList|Set|HashSet|Deque|ArrayDeque|Queue|ConcurrentLinkedQueue|WeakHashMap|Atomic\w+|ThreadLocal|Concurrent\w+))\b[^;(=]*?\s+(?P<name>\w+)\s*(?:=|;)"),
    "rust": re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?static\s+(?:mut\s+)?(?P<name>\w+)\s*:[^=;]*(?:Mutex|RwLock|Atomic\w+|OnceCell|OnceLock|Lazy|RefCell|HashMap|Vec)\b", re.M),
}
ALWAYS_STATE = re.compile(r"\b(?:sync\.(?:Map|Mutex|RWMutex)|atomic\.|Concurrent\w+|Atomic\w+|ThreadLocal|WeakMap|WeakHashMap|WeakValue\w+|WeakKey\w+)\b")
IMMUTABLE_INIT = re.compile(r"\bIReadOnly\w+|\bReadOnly\w+|\bImmutable\w+|\b(?:List|Map|Set)\.(?:of|copyOf|ofEntries)\(|unmodifiable\w*\(|ImmutableList|ImmutableDictionary|FrozenSet|frozenset|MappingProxyType|ReadOnly\w*\(|\.AsReadOnly\(\)")
WRITES = (r"{n}\s*(?:\[[^\]\n]*\]|\.\w+)?\s*(?:\+|-)?=(?!=)", r"\b{n}\s*\.\s*(?:append|add|put|putIfAbsent|set|push|pop|remove|clear|update|setdefault|extend|insert|"
          r"Add|TryAdd|TryRemove|Remove|Clear|Store|Delete|Set|Enqueue|Push|Pop|AddOrUpdate|GetOrAdd|computeIfAbsent|compute|merge|offer|poll|"
          r"delete|splice|unshift|shift|discard|popitem|Swap|CompareAndSwap|LoadOrStore)\(", r"\bdelete\(\s*{n}\s*,", r"\b{n}\s*=\s*append\(")
CONTROL_FLOW = re.compile(r"CancelledError|StopIteration|StopAsyncIteration|OperationCanceledException|TaskCanceledException|"
                          r"CancellationException|InterruptedException|AbortError|NoSuchElementException")
@lru_cache(maxsize=None)
def parser(sdk: str):
    return get_parser(TREE_SITTER_NAME[sdk])


def walk(node):
    stack = [node]
    while stack:
        n = stack.pop()
        yield n
        stack.extend(reversed(n.children))


def source_files(sdk: str, root: Path = ROOT) -> list[Path]:
    base, suffix = SOURCES[sdk]
    out = []
    for p in sorted((root / base).rglob("*" + suffix)):
        rel = p.relative_to(root / base).parts
        if any(part in IGNORED_PARTS for part in rel[:-1]) or p.name.endswith(("_test.go", ".d.ts")) or ".Tests." in p.name:
            continue
        out.append(p)
    return out


def text_of(node) -> str:
    return node.text.decode("utf-8", "replace")


def callable_name(sdk: str, node) -> str:
    named = node.child_by_field_name("name")
    if named is not None:
        name = text_of(named)
        if sdk == "go" and node.type == "method_declaration":
            recv = node.child_by_field_name("receiver")
            owner = re.sub(r"[^A-Za-z0-9_]", " ", text_of(recv)).split()[-1] if recv is not None and text_of(recv).strip("() ") else ""
            return f"{owner}.{name}" if owner else name
        return name
    if sdk == "csharp" and node.type == "accessor_declaration":
        return text_of(node.children[0]) if node.children else "accessor"
    parent = node.parent
    if parent is not None and parent.type in {"variable_declarator", "assignment", "pair", "public_field_definition", "field_definition",
                                              "assignment_expression", "short_var_declaration", "var_spec"}:
        target = parent.child_by_field_name("name") or parent.child_by_field_name("left") or (parent.children[0] if parent.children else None)
        if target is not None:
            return text_of(target).split("\n")[0][:60]
    return f"<anonymous@{node.start_point.row + 1}>"


def owner_chain(sdk: str, node) -> str:
    owners = []
    p = node.parent
    while p is not None:
        if p.type in {"class_definition", "class_declaration", "interface_declaration", "struct_declaration", "record_declaration",
                      "enum_declaration", "class_specifier"} or (sdk == "go" and False):
            n = p.child_by_field_name("name")
            if n is not None:
                owners.append(text_of(n))
        if p.type in CALLABLES[sdk] and p is not node:
            n = p.child_by_field_name("name")
            owners.append(text_of(n) if n is not None else "<fn>")
        p = p.parent
    return ".".join(reversed(owners))


def operator_of(node) -> str:
    op = node.child_by_field_name("operator")
    if op is not None:
        return text_of(op)
    for c in node.children:
        if c.type in SHORT_CIRCUIT or c.type in {"&&", "||", "??", "??=", "and", "or"}:
            return c.type
    return ""


def own_branches(sdk: str, fn) -> int:
    """Branch points inside `fn` itself (nested callables are counted on their own)."""
    count = 0
    stack = list(fn.children)
    callables = CALLABLES[sdk]
    branch = BRANCH_NODES[sdk]
    while stack:
        n = stack.pop()
        if n.type in callables:
            continue
        if n.type in branch:
            count += 1
        elif n.type in SHORT_CIRCUIT_NODES and (operator_of(n) in SHORT_CIRCUIT or operator_of(n) == "??="):
            count += 1
        stack.extend(n.children)
    return count


def callables_of(sdk: str, path: Path):
    tree = parser(sdk).parse(path.read_bytes())
    rows = []
    for node in walk(tree.root_node):
        if node.type in CALLABLES[sdk]:
            if sdk == "go" and node.type == "method_declaration" and node.child_by_field_name("body") is None:
                continue
            owner = owner_chain(sdk, node)
            name = callable_name(sdk, node)
            rows.append({"sdk": sdk, "file": path.relative_to(ROOT).as_posix() if ROOT in path.parents else str(path),
                         "symbol": f"{owner}.{name}" if owner and not name.startswith(owner + ".") else name,
                         "line": node.start_point.row + 1, "branches": own_branches(sdk, node)})
    return rows, tree.root_node.has_error


def error_sites(sdk: str, path: Path) -> list[dict]:
    tree = parser(sdk).parse(path.read_bytes())
    rel = path.relative_to(ROOT).as_posix() if ROOT in path.parents else str(path)
    rows = []

    def add(node, snippet=None):
        rows.append({"sdk": sdk, "file": rel, "line": node.start_point.row + 1, "snippet": (snippet or text_of(node)).strip()[:200]})

    for node in walk(tree.root_node):
        if sdk == "python":
            if node.type == "raise_statement" and any(c.type == "call" for c in node.children) or node.type == "assert_statement":
                add(node)
        elif sdk == "go":
            if node.type == "call_expression":
                fn = node.child_by_field_name("function")
                name = text_of(fn) if fn is not None else ""
                args = node.child_by_field_name("arguments")
                arg = text_of(args).strip("() \t\n") if args is not None else ""
                reraise = name == "panic" and re.fullmatch(r"\w+(?:\(.*\))?", arg, re.S) and not arg.startswith(("fmt.", "errors."))
                if (name in {"errors.New", "fmt.Errorf", "panic"} and not reraise) or re.fullmatch(r"New\w*Error", name):
                    add(node)
        elif sdk == "rust":
            if node.type == "macro_invocation" and re.match(r"(?:panic|assert\w*|unreachable|todo|unimplemented|bail|anyhow)!", text_of(node)):
                add(node)
            elif node.type == "call_expression" and text_of(node).startswith("Err(") and not text_of(node).startswith("Err(e)"):
                add(node)
        else:
            if node.type in {"method_invocation", "invocation_expression"}:
                call = text_of(node)
                if NULL_GUARD_CALL.match(call):
                    add(node)
            elif node.type in {"throw_statement", "throw_expression"}:
                if any(c.type in {"new_expression", "object_creation_expression", "call_expression", "invocation_expression"} for c in walk(node)):
                    add(node)
    seen, out = set(), []
    for r in rows:
        ident = (r["file"], r["line"], r["snippet"][:30])
        if ident in seen or any(m in r["snippet"] for m in RUST_ENVELOPE) or CONTROL_FLOW.search(r["snippet"]):
            continue
        seen.add(ident)
        out.append(r)
    return out


def scan(root: Path = ROOT) -> dict:
    """Every finding of every rule over the five SDKs."""
    findings: dict[str, list[dict]] = collections.defaultdict(list)
    allcallables: list[dict] = []
    for sdk in SOURCES:
        for path in source_files(sdk, root):
            rel = path.relative_to(root).as_posix()
            rows, parse_error = callables_of(sdk, path)
            for r in rows:
                r["file"] = rel
            if parse_error:
                findings["parse"].append({"sdk": sdk, "file": rel, "detail": "tree-sitter reports a syntax error; the file was not fully checked"})
            allcallables += rows
            text = path.read_text(encoding="utf-8", errors="replace")
            code = re.sub(r"(?m)^\s*(?:import|export)\b[^\n]*(?:from\s+)?[\"'][^\"'\n]*[\"'];?[ \t]*$", "", text)  # module paths are not path logic
            for label, pattern in FORBIDDEN_PATTERNS:
                for m in pattern.finditer(code):
                    findings["forbidden"].append({"sdk": sdk, "file": rel, "line": text.count("\n", 0, m.start()) + 1,
                                                  "detail": f"{label}: {m.group(0).strip()[:60]}"})
            for site in error_sites(sdk, path):
                site["file"] = rel
                findings["constructed-error"].append({**site, "detail": site["snippet"]})
            for m in MUTABLE_STATE[sdk].finditer(text):
                name = m.groupdict().get("name") or m.groupdict().get("name2") or ""
                rest = text[m.end():m.end() + 400].split(";")[0] if sdk in ("java", "csharp") else ""
                if IMMUTABLE_INIT.search(m.group(0) + rest):
                    continue
                written = any(re.search(w.replace("{n}", re.escape(name)), text[: m.start()] + text[m.end():]) for w in WRITES)
                if name and (written or ALWAYS_STATE.search(m.group(0))):
                    findings["mutable-state"].append({"sdk": sdk, "file": rel, "line": text.count("\n", 0, m.start()) + 1,
                                                      "detail": f"{name}: {m.group(0).strip()[:70]}"})
    return {"callables": allcallables, "findings": findings}


def load_allowlist() -> dict:
    if not ALLOWLIST.exists():
        return {"schema_version": 2, "categories": list(PLUMBING_CATEGORIES), "entries": []}
    return json.loads(ALLOWLIST.read_text(encoding="utf-8"))


def check_allowlist(doc: dict, callables: list[dict], root: Path = ROOT) -> tuple[list[str], dict]:
    """Validate every entry; return (problems, {(sdk, file, symbol): max_branches} of the entries that are in force)."""
    problems: list[str] = []
    live: dict = {}
    if doc.get("categories") != list(PLUMBING_CATEGORIES):
        problems.append(f"wrapper_allowlist.json categories must be exactly {list(PLUMBING_CATEGORIES)}")
    index = {(c["sdk"], c["file"], c["symbol"]): c for c in callables}
    seen = set()
    for i, e in enumerate(doc.get("entries", [])):
        who = f"allowlist entry {i + 1} ({e.get('sdk')}:{e.get('file')}::{e.get('symbol')})"
        ident = (e.get("sdk"), e.get("file"), e.get("symbol"))
        if ident in seen:
            problems.append(f"{who} is a duplicate")
        seen.add(ident)
        if e.get("sdk") not in SOURCES:
            problems.append(f"{who}: unknown sdk")
            continue
        if not (root / str(e.get("file"))).is_file():
            problems.append(f"{who}: the file does not exist")
            continue
        if not any(e["file"] == p or (p.endswith("/") and e["file"].startswith(p)) for p in PLUMBING_FILES[e["sdk"]]):
            problems.append(f"{who}: only the kernel and native layer may carry plumbing entries; behaviour belongs in Rust")
            continue
        if e.get("category") not in PLUMBING_CATEGORIES:
            problems.append(f"{who}: category {e.get('category')!r} is not one of {list(PLUMBING_CATEGORIES)}")
        if not str(e.get("reason", "")).strip():
            problems.append(f"{who}: no reason")
        c = index.get(ident)
        if c is None:
            problems.append(f"{who}: no such callable in the file (stale entry)")
            continue
        if not isinstance(e.get("max_branches"), int) or e["max_branches"] <= MAX_BRANCHES:
            problems.append(f"{who}: max_branches must be an integer above {MAX_BRANCHES}")
            continue
        if c["branches"] <= MAX_BRANCHES:
            problems.append(f"{who}: the callable has {c['branches']} branches and is within budget (stale entry)")
            continue
        if c["branches"] > e["max_branches"]:
            problems.append(f"{who}: {c['branches']} branches exceed the pinned {e['max_branches']}")
        live[ident] = e["max_branches"]
    return problems, live


def run(root: Path = ROOT) -> tuple[list[str], dict]:
    result = scan(root)
    doc = load_allowlist()
    problems, live = check_allowlist(doc, result["callables"], root)
    over = [c for c in result["callables"] if c["branches"] > MAX_BRANCHES and (c["sdk"], c["file"], c["symbol"]) not in live]
    summary = {"callables": len(result["callables"]), "over_budget": len(over),
               "by_sdk": {sdk: {"callables": sum(c["sdk"] == sdk for c in result["callables"]),
                                "over_budget": sum(c["sdk"] == sdk for c in over),
                                **{rule: sum(f["sdk"] == sdk for f in rows) for rule, rows in sorted(result["findings"].items())}}
                          for sdk in SOURCES}}
    for c in over:
        problems.append(f"{c['sdk']}: {c['file']}:{c['line']} {c['symbol']} has {c['branches']} branches (budget {MAX_BRANCHES})")
    for rule, rows in sorted(result["findings"].items()):
        for f in rows:
            problems.append(f"{f['sdk']}: {f['file']}:{f.get('line', 0)} [{rule}] {f['detail']}")
    return problems, summary


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--list", action="store_true", help="print every problem (default: counts and the first few of each rule)")
    ap.add_argument("--json", type=Path)
    args = ap.parse_args(argv)
    problems, summary = run()
    if args.json:
        args.json.write_text(json.dumps({"summary": summary, "problems": problems}, indent=1) + "\n", encoding="utf-8")
    if problems:
        print(f"Wrapper-only check failed: {len(problems)} problems; {json.dumps(summary['by_sdk'])}", file=sys.stderr)
        shown = problems if args.list else problems[:40]
        for p in shown:
            print(f"- {p}", file=sys.stderr)
        if len(shown) < len(problems):
            print(f"- ... and {len(problems) - len(shown)} more (--list)", file=sys.stderr)
        return 1
    print(f"Wrapper-only check passed: {summary['callables']} callables in five SDKs, none over {MAX_BRANCHES} branches, "
          "no SDK-worded errors, no forbidden primitives, no module state.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

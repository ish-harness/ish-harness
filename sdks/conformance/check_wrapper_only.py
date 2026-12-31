#!/usr/bin/env python3
"""Fail when a non-Rust SDK owns portable decisions or state: the same rules, applied the same way, to all six SDKs.

Every non-test source file of Python, TypeScript, Go (its C bridge included), C#, Java and Rust (the crate `ish-harness`)
(the kernel, the native layer and every generated file included: a "generated" banner exempts nothing) is parsed with
tree-sitter and every callable in it, public or private, nested or anonymous, is checked by ONE implementation:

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

sys.path.insert(0, str(ROOT / "sdks/generator"))
import generate  # noqa: E402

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
    "python": ("sdks/python/src/ish/_kernel.py",),
    "typescript": ("sdks/typescript/src/runtime.ts", "sdks/typescript/src/native.ts"),
    "go": ("sdks/go/internal/core/", "sdks/go/internal/wire/", "sdks/go/internal/inner/", "sdks/go/internal/native/"),
    "csharp": ("sdks/csharp/ish/Runtime.g.cs", "sdks/csharp/ish/Errors.g.cs", "sdks/csharp/ish/Agent.g.cs", "sdks/csharp/native/"),
    "java": ("sdks/java/src/main/java/io/github/ishharness/internal/Kernel.java", "sdks/java/src/main/java/io/github/ishharness/Cancellation.java",
             "sdks/java/src/main/java/io/github/ishharness/ffi/"),
    "rust": ("crates/ish-harness/src/runtime.rs",),
    "go-c": ("sdks/go/internal/native/",),
}
SOURCES = {
    "python": ("sdks/python/src/ish", ".py"),
    "typescript": ("sdks/typescript/src", ".ts"),
    "go": ("sdks/go", ".go"),
    "csharp": ("sdks/csharp", ".cs"),
    "java": ("sdks/java/src/main/java", ".java"),
    "rust": ("crates/ish-harness/src", ".rs"),  # the sixth SDK: the crate `ish-harness`, generated like the others
    # The C of the Go SDK (the cgo bridge: dlopen, dlsym, one wrapper per entry point) is SDK code like any other and obeys the same rules.
    "go-c": ("sdks/go/internal/native", (".c", ".h")),
}
# The generated test module of the Rust crate, by its path under the crate's `src` (a file of that name anywhere else is SDK source).
GENERATED_RUST_TESTS = frozenset({"envelope_tests.rs"})
# What is not SDK source is decided once, for every gate: the exact test, runner and build roots of each SDK in generate.NOT_SDK_SOURCE.
# No folder is skipped for its name alone.
TARGET_OF = {"go-c": "go"}
TREE_SITTER_NAME = {"python": "python", "typescript": "typescript", "go": "go", "csharp": "csharp", "java": "java", "rust": "rust", "go-c": "c"}

CALLABLES = {
    "python": {"function_definition", "lambda"},
    "typescript": {"function_declaration", "method_definition", "arrow_function", "function_expression", "generator_function_declaration",
                   "generator_function"},
    "go": {"function_declaration", "method_declaration", "func_literal"},
    "csharp": {"method_declaration", "constructor_declaration", "local_function_statement", "lambda_expression",
               "anonymous_method_expression", "accessor_declaration", "operator_declaration", "destructor_declaration"},
    "java": {"method_declaration", "constructor_declaration", "lambda_expression", "compact_constructor_declaration"},
    "rust": {"function_item", "closure_expression"},
    "go-c": {"function_definition"},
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
    "go-c": {"if_statement", "for_statement", "while_statement", "do_statement", "conditional_expression", "case_statement"},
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
# The C bridge is plumbing: it opens the file and calls the entry points. It reads no answer's text, looks nothing up in the
# environment or the file system (the lookup is the one every SDK shares, in the SDK's own loader) and words no error.
FORBIDDEN_C = (
    ("C bridge reads the text of an answer", re.compile(r"\b(?:strstr|strcasestr|strchr|strrchr|strtok\w*|strcmp|strncmp|strcasecmp|strncasecmp|memcmp|sscanf|strtol|strtoul|atoi|regcomp|regexec)\s*\(")),
    ("C bridge decides the lookup", re.compile(r"\b(?:getenv|secure_getenv|stat|lstat|access|realpath|fopen|opendir)\s*\(")),
    ("C bridge words an error", re.compile(r"\b(?:abort|exit|perror|assert|snprintf|sprintf|fprintf|printf)\s*\(")),
)
FORBIDDEN_C_LOADER = re.compile(r"\b(?:dlopen|dlsym|dlerror|LoadLibrary[AW]?|GetProcAddress|memcpy|memmove|strcpy|strncpy|strcat|strncat)\s*\(")
C_LOADER_WRAPPERS = frozenset({"ish_symbol", "bind_symbols", "open_handle"})
NULL_GUARD_CALL = re.compile(r"^(?:Objects\.requireNonNull|ArgumentNullException\.ThrowIf\w+|ArgumentException\.ThrowIf\w+|"
                             r"ArgumentOutOfRangeException\.ThrowIf\w+|ObjectDisposedException\.ThrowIf\w*)\s*\(")
# The one error an SDK may build: the typed error of the envelope Rust returned.
RELAY_FUNCTIONS = {
    "python": frozenset({"_from_envelope"}),
    "typescript": frozenset({"fromEnvelope"}),
    "go": frozenset({"fromEnvelope"}),
    "csharp": frozenset({"FromEnvelope"}),
    "java": frozenset({"fromEnvelope"}),
    "rust": frozenset({"from_envelope"}),
}
# The catalogue's host-error accessor of each SDK: it reports a host fact by a code of error-codes.json `host_codes`, and the
# catalogue (Rust) owns that code's type and message. A site is a catalogue error in exactly three cases, nothing else:
#   1. the accessor called with a string LITERAL that is a key of `host_codes`;
#   2. inside the accessor's own definition (ACCESSOR_DEFINITION), a call of the accessor's maker whose first argument is a
#      parameter of that very definition: the code it was given, which every caller of the accessor gives as a literal (case 1);
#   3. a call of a function that ASKS Rust (ASKED), when the SDK defines that function and its body really makes the call that
#      asks Rust (the proof): `require` asks `host.state.require` for the error of a state the host found, and `variant_refused`
#      is the catalogue's decode_failed. A function of that name that does not do it is not accepted.
# A variable that merely holds some code, any other `require(`, or a maker called outside the definition is a constructed error.
HOST_ACCESSOR = {
    "python": r"_host_error", "typescript": r"hostError", "go": r"hostError", "rust": r"host_error", "go-c": r"(?!x)x",  # C words no error at all
    "csharp": r"HostErrors\s*\.\s*(?:Raise\s*<[^>]*>|Make|Fail|StateUnexpected)", "java": r"HostErrors\s*\.\s*raise",
}
ACCESSOR_DEFINITION = {"csharp": re.compile(r"^(?:.*\.)?HostErrors\.(?:Make|Raise|Fail|StateUnexpected)$")}
ACCESSOR_MAKER = {"csharp": r"(?<![\w.])Make"}
ASKED = {"rust": {"require": "HOST_STATE_REQUIRE", "variant_refused": "decode_failed("}, "java": {"require": "\"host.state.require\""}, "python": {"require": "_ops.HOST_STATE_REQUIRE"}}
# the function of each SDK that asks Rust's union function, by which `require` asks for the error of a host state
HOST_REQUIRE_UNION = {"python": "native_union_answer", "rust": "union_answer", "java": "unionVariant"}
HOST_CODES = frozenset(json.loads((ROOT / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))["host_codes"])


def parameter_names(parameters: str) -> set[str]:
    """The names a parameter list declares, in any of the six languages: the last identifier of each top-level segment."""
    depth, current, segments = 0, "", []
    for ch in parameters.strip()[1:-1] if parameters.strip()[:1] in "(|" else parameters:
        depth += ch in "<([{"
        depth -= ch in ">)]}"
        if ch == "," and depth == 0:
            segments.append(current)
            current = ""
        else:
            current += ch
    segments.append(current)
    names = set()
    for segment in segments:
        segment = re.sub(r"\s*=.*$", "", segment.strip())
        found = re.findall(r"[A-Za-z_]\w*", segment.split(":")[0])  # a name precedes its `: Type` (Python, TypeScript, Rust); C#/Java/Go name last
        if found:
            names.add(found[-1])
    return names


def _is_false_literal(node) -> bool:
    return node is not None and text_of(node).strip("() \t\n") in {"false", "False", "0"}


def _live_calls(sdk: str, root_node):
    """Yield call AST nodes inside `root_node`, skipping comments and statically false branches."""
    call_type = {"rust": "call_expression", "java": "method_invocation", "python": "call"}.get(sdk, "call_expression")
    stack = [root_node]
    while stack:
        n = stack.pop()
        if n.type in {"line_comment", "block_comment", "comment"}:
            continue
        if n.type in {"if_statement", "if_expression", "while_statement", "while_expression"}:
            cond = n.child_by_field_name("condition")
            if _is_false_literal(cond):
                alt = n.child_by_field_name("alternative")
                if alt is not None:
                    stack.append(alt)
                continue
        if n.type == call_type:
            yield n
        stack.extend(reversed(n.children))


def _call_asks_rust(sdk: str, fn_name: str, call_node) -> bool:
    """Whether `call_node` is a real call that asks Rust for `fn_name`: of the operation `host.state.require`, or of the union function
    with the type `HostRequire`, which is how the generated runtimes ask it."""
    if fn_name == "require" and sdk in HOST_REQUIRE_UNION:
        called = _call_base_name(sdk, call_node)
        args = call_node.child_by_field_name("arguments")
        if called == HOST_REQUIRE_UNION[sdk] and args is not None and args.named_children and text_of(args.named_children[0]).strip() == '"HostRequire"':
            return True
    if sdk == "python" and fn_name == "require":
        fn = call_node.child_by_field_name("function")
        callee = text_of(fn) if fn is not None else ""
        if callee == "native_call" or callee.endswith(".native_call"):
            args = call_node.child_by_field_name("arguments")
            arg_list = [c for c in (args.named_children if args is not None else [])]
            if arg_list and text_of(arg_list[0]).strip() in {"_ops.HOST_STATE_REQUIRE", "HOST_STATE_REQUIRE", '"host.state.require"'}:
                return True
    elif sdk == "rust":
        fn = call_node.child_by_field_name("function")
        callee = text_of(fn) if fn is not None else ""
        if fn_name == "require":
            if callee == "native_call" or callee.endswith("::native_call"):
                args = call_node.child_by_field_name("arguments")
                arg_list = [c for c in (args.named_children if args is not None else [])]
                if arg_list and text_of(arg_list[0]).strip() in {"HOST_STATE_REQUIRE", "crate::ops::HOST_STATE_REQUIRE", '"host.state.require"'}:
                    return True
        elif fn_name == "variant_refused":
            if callee == "decode_failed" or callee.endswith("::decode_failed"):
                return True
    elif sdk == "java" and fn_name == "require":
        method = call_node.child_by_field_name("name")
        if method is not None and text_of(method) == "call":
            args = call_node.child_by_field_name("arguments")
            arg_list = [c for c in (args.named_children if args is not None else [])]
            if arg_list and text_of(arg_list[0]).strip() == '"host.state.require"':
                return True
    return False


def proven_asked(sdk: str, paths) -> frozenset[str]:
    """The ASKED functions that `paths` define with a body that makes a real call asking Rust."""
    wanted = ASKED.get(sdk, {})
    proven = set()
    for path in paths if wanted else ():
        for node in walk(parser(sdk).parse(path.read_bytes()).root_node):
            if node.type in CALLABLES[sdk]:
                name = node.child_by_field_name("name")
                body = node.child_by_field_name("body")
                if name is not None and body is not None and text_of(name) in wanted:
                    fn_name = text_of(name)
                    if any(_call_asks_rust(sdk, fn_name, call) for call in _live_calls(sdk, body)):
                        proven.add(fn_name)
    return frozenset(proven)


@lru_cache(maxsize=None)
def verified_asked(sdk: str) -> frozenset[str]:
    """The ASKED functions the SDK defines whose body makes the call that asks Rust."""
    if sdk == "rust":
        runtime = ROOT / "crates/ish-harness/src/runtime.rs"
        if not runtime.is_file():
            raise FileNotFoundError(runtime)
        return proven_asked(sdk, [runtime])
    if sdk == "java":
        # 0.2.0: the class that asks Rust for the state error is `Ish` (the static runtime of the generated classes; there is no client).
        runtime = ROOT / "sdks/java/src/main/java/io/github/ishharness/Ish.java"
        if not runtime.is_file():
            raise FileNotFoundError(runtime)
        return proven_asked(sdk, [runtime])
    if sdk == "python":
        kernel = ROOT / "sdks/python/src/ish/_kernel.py"
        if not kernel.is_file():
            raise FileNotFoundError(kernel)
        return proven_asked(sdk, [kernel])
    return proven_asked(sdk, source_files(sdk))


@lru_cache(maxsize=None)
def _unproven_asked_owners(sdk: str) -> frozenset[tuple[str, str]]:
    """Any (file_rel, symbol) defining an ASKED-named function whose body does NOT ask Rust."""
    wanted = ASKED.get(sdk, {})
    bad: set[tuple[str, str]] = set()
    if not wanted:
        return frozenset()
    for path in source_files(sdk):
        rel = path.relative_to(ROOT).as_posix() if ROOT in path.parents else str(path)
        for node in walk(parser(sdk).parse(path.read_bytes()).root_node):
            if node.type in CALLABLES[sdk]:
                name = node.child_by_field_name("name")
                body = node.child_by_field_name("body")
                if name is not None and text_of(name) in wanted:
                    fn_name = text_of(name)
                    if body is None or not any(_call_asks_rust(sdk, fn_name, c) for c in _live_calls(sdk, body)):
                        bad.add((rel, fn_name))
    return frozenset(bad)


def catalogue_host_error(sdk: str, snippet: str, scope: tuple[str, frozenset[str]] | None = None, asked: frozenset[str] | None = None) -> bool:
    """Whether the site only reports a host fact through the catalogue (the three cases above). `scope` is the (symbol, parameter names)
    of the callable that holds the site; `asked` the ASKED functions proven to ask Rust (the SDK's own by default)."""
    asked = verified_asked(sdk) if asked is None else asked
    if asked and re.search(r"(?<!\w)(?:crate::runtime::|\w+\.)?(?:" + "|".join(map(re.escape, sorted(asked))) + r")\s*\(", snippet):
        return True
    if re.search(r"(?:" + HOST_ACCESSOR[sdk] + r")\s*(?:<[^>()]*>)?\s*\(\s*\"(" + "|".join(sorted(HOST_CODES)) + r")\"\s*[,)]", snippet):
        return True
    if scope is not None and sdk in ACCESSOR_DEFINITION and ACCESSOR_DEFINITION[sdk].match(scope[0]):
        for m in re.finditer(ACCESSOR_MAKER[sdk] + r"\s*\(\s*([A-Za-z_]\w*)\s*[,)]", snippet):
            if m.group(1) in scope[1]:
                return True
    return False


# Module-level / static mutable collections. A declaration alone is a lookup table; it is state when the code writes to it
# (WRITES) or when its type exists to be written to (concurrent/sync/atomic holders).
MUTABLE_STATE = {
    "python": re.compile(r"^(?P<name>[A-Za-z_]\w*)\s*(?::[^=\n]+)?=\s*(?:\{\s*\}|\[\s*\]|(?:dict|list|set|defaultdict|OrderedDict|deque|WeakValueDictionary|WeakKeyDictionary|WeakSet)\s*\()", re.M),
    "typescript": re.compile(r"^(?:export\s+)?(?:const|let|var)\s+(?P<name>\w+)(?:\s*:[^=\n]+)?\s*=\s*(?:new\s+(?:Map|Set|WeakMap|WeakSet|Array)\b|\[\s*\]|\{\s*\})", re.M),
    "go": re.compile(r"^var\s+(?P<name>\w+)(?:\s+[\w.\[\]*]+)?\s*=\s*(?:map\[|\[\]|make\(|&?sync\.|new\()|^var\s+(?P<name2>\w+)\s+(?:map\[|\[\]|sync\.|atomic\.)", re.M),
    "csharp": re.compile(r"\bstatic\s+(?:readonly\s+)?(?:[\w.]*(?:Dictionary|List|HashSet|ConcurrentBag|Queue|Stack|Concurrent\w+)\b[^;(=]*?)\s+(?P<name>\w+)\s*(?:=|;)"),
    "java": re.compile(r"\bstatic\s+(?:final\s+)?(?:(?:java\.util\.(?:concurrent\.)?)?(?:Map|HashMap|ConcurrentHashMap|List|ArrayList|Set|HashSet|Deque|ArrayDeque|Queue|ConcurrentLinkedQueue|WeakHashMap|Atomic\w+|ThreadLocal|Concurrent\w+))\b[^;(=]*?\s+(?P<name>\w+)\s*(?:=|;)"),
    "rust": re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?static\s+(?:mut\s+)?(?P<name>\w+)\s*:[^=;]*(?:Mutex|RwLock|Atomic\w+|OnceCell|OnceLock|Lazy|RefCell|HashMap|Vec)\b", re.M),
    # a `static` data object of the C bridge that is not constant (a function is `static type name(`; a table is `static const`)
    "go-c": re.compile(r"^static\s+(?!const\b|inline\b)[\w\s*]*?\b(?P<name>\w+)\s*(?:\[[^\]]*\])?\s*(?:=[^;(]*)?;", re.M),
}
ALWAYS_STATE = re.compile(r"\b(?:sync\.(?:Map|Mutex|RWMutex)|pthread_mutex_t|SRWLOCK|_Atomic|atomic\.|Concurrent\w+|Atomic\w+|ThreadLocal|WeakMap|WeakHashMap|WeakValue\w+|WeakKey\w+)\b")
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
    suffixes = (suffix,) if isinstance(suffix, str) else suffix
    target = generate.TARGETS[TARGET_OF.get(sdk, sdk)]
    tree = root / target.SOURCE_ROOT.relative_to(generate.ROOT)
    out = []
    for sfx in suffixes:
        for p in sorted((root / base).rglob("*" + sfx)):
            if not generate.is_sdk_source(target.NAME, p.relative_to(tree)) or p.name.endswith(("_test.go", ".d.ts")):
                continue
            if sdk == "rust" and p.relative_to(root / base).as_posix() in GENERATED_RUST_TESTS:
                continue
            if sdk == "go-c" and p.name == "ish.h":
                continue
            out.append(p)
    if not out:
        raise ValueError(f"{sdk}: no SDK source files under {root / base}")
    return sorted(set(out))


def text_of(node) -> str:
    return node.text.decode("utf-8", "replace")


def c_function_name(node) -> str:
    """The name of a C function definition: the identifier its declarator (a pointer declarator, a function declarator) holds."""
    declarator = node.child_by_field_name("declarator")
    while declarator is not None and declarator.type != "identifier":
        declarator = declarator.child_by_field_name("declarator") or next((c for c in declarator.children if c.type == "identifier"), None)
    return text_of(declarator) if declarator is not None else f"<anonymous@{node.start_point.row + 1}>"


def callable_name(sdk: str, node) -> str:
    if sdk == "go-c":
        return c_function_name(node)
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
                         "line": node.start_point.row + 1, "end_line": node.end_point.row + 1,
                         "branches": own_branches(sdk, node)})
    return rows, tree.root_node.has_error


def scope_of(sdk: str, node) -> tuple[str, frozenset[str]]:
    """The (owner.name, parameter names) of the callable that holds `node`: what a pass-through of a code may be proven against."""
    holder = node.parent
    while holder is not None and holder.type not in CALLABLES[sdk]:
        holder = holder.parent
    if holder is None:
        return "", frozenset()
    owner, name = owner_chain(sdk, holder), callable_name(sdk, holder)
    parameters = holder.child_by_field_name("parameters")
    return (f"{owner}.{name}" if owner and not name.startswith(owner + ".") else name), frozenset(parameter_names(text_of(parameters)) if parameters is not None else ())


def _call_base_name(sdk: str, call_node) -> str:
    if sdk == "java":
        m = call_node.child_by_field_name("name")
        return text_of(m) if m is not None else ""
    fn = call_node.child_by_field_name("function")
    if fn is None:
        return ""
    txt = text_of(fn).split("<")[0].strip()
    return txt.rsplit(".", 1)[-1].rsplit("::", 1)[-1]


def _unwrap_expr(node):
    while node is not None and node.type in {"parenthesized_expression"}:
        node = node.named_children[0] if node.named_children else None
    return node


def _relays_rust_envelope(sdk: str, node) -> bool:
    """Whether `node` directly throws/returns a real call to the SDK's Rust-envelope relay function."""
    relays = RELAY_FUNCTIONS.get(sdk, frozenset())
    if not relays:
        return False
    target = None
    if sdk == "python" and node.type == "raise_statement":
        target = node.named_children[0] if node.named_children else None
    elif sdk in {"typescript", "java"} and node.type == "throw_statement":
        target = node.named_children[0] if node.named_children else None
    elif sdk == "csharp":
        if node.type in {"throw_statement", "throw_expression"}:
            target = node.named_children[0] if node.named_children else None
        elif node.type == "invocation_expression" and _call_base_name(sdk, node) == "Raise":
            args = node.child_by_field_name("arguments")
            if args is not None and args.named_children:
                arg0 = args.named_children[0]
                target = arg0.named_children[0] if arg0.type == "argument" and arg0.named_children else arg0
    elif sdk == "rust" and node.type == "call_expression":
        args = node.child_by_field_name("arguments")
        if args is not None and args.named_children:
            target = args.named_children[0]
    target = _unwrap_expr(target)
    if target is None or target.type not in {"call", "call_expression", "invocation_expression", "method_invocation"}:
        return False
    return _call_base_name(sdk, target) in relays


def _is_valid_asked_call(sdk: str, call_node, file_text: str, rel: str, asked: frozenset[str]) -> bool:
    """Whether `call_node` is a call to the SDK's own generated ASKED helper (not an unrelated `require`)."""
    base = _call_base_name(sdk, call_node)
    if base not in asked:
        return False
    if sdk == "java":
        obj = call_node.child_by_field_name("object")
        owner = owner_chain(sdk, call_node).split(".")[0] if owner_chain(sdk, call_node) else ""
        if (rel, base) in _unproven_asked_owners(sdk):
            return False
        if obj is None or text_of(obj) == "this":
            return owner == "Ish"
        return text_of(obj) == "Ish"
    if sdk == "python":
        if (rel, base) in _unproven_asked_owners(sdk):
            return False
        return rel.endswith("_kernel.py") or bool(re.search(rf"\bfrom\s+[\w.]*_kernel\s+import\b.*\b{re.escape(base)}\b", file_text))
    if sdk == "rust":
        fn = call_node.child_by_field_name("function")
        callee = text_of(fn) if fn is not None else ""
        if "::" in callee:
            prefix = callee.rsplit("::", 1)[0]
            return prefix in {"crate::runtime", "runtime"}
        if (rel, base) in _unproven_asked_owners(sdk):
            return False
        if rel.endswith("runtime.rs") or "crate::runtime" in file_text:
            return True
        return bool(re.search(rf"\buse\s+crate::runtime::.*\b{re.escape(base)}\b", file_text))
    return True


def _site_calls(sdk: str, node) -> list:
    call_types = {"call", "call_expression", "invocation_expression", "method_invocation"}
    return [c for c in walk(node) if c.type in call_types]


def _expr_is_catalogue_or_relay(sdk: str, expr_node, scope: tuple[str, frozenset[str]], file_text: str, rel: str, asked: frozenset[str]) -> bool:
    expr_node = _unwrap_expr(expr_node)
    if expr_node is None:
        return False
    if expr_node.type in {"call", "call_expression", "invocation_expression", "method_invocation"}:
        if _call_base_name(sdk, expr_node) in RELAY_FUNCTIONS.get(sdk, frozenset()):
            return True
        if _is_valid_asked_call(sdk, expr_node, file_text, rel, asked):
            return True
    snippet = text_of(expr_node)
    if re.search(r"(?:" + HOST_ACCESSOR[sdk] + r")\s*(?:<[^>()]*>)?\s*\(\s*\"(" + "|".join(sorted(HOST_CODES)) + r")\"\s*[,)]", snippet):
        return True
    if scope[0] and sdk in ACCESSOR_DEFINITION and ACCESSOR_DEFINITION[sdk].match(scope[0]):
        for m in re.finditer(ACCESSOR_MAKER[sdk] + r"\s*\(\s*([A-Za-z_]\w*)\s*[,)]", snippet):
            if m.group(1) in scope[1]:
                return True
    return False


def _thrown_var_name(sdk: str, node) -> str | None:
    """If `node` throws/raises a bare variable identifier, return its name; else None."""
    target = None
    if sdk == "python" and node.type == "raise_statement":
        # `raise err` (exclude `raise err from cause`? named_children[0] is the exception)
        target = node.named_children[0] if node.named_children else None
    elif sdk in {"typescript", "csharp", "java"} and node.type in {"throw_statement", "throw_expression"}:
        target = node.named_children[0] if node.named_children else None
    elif sdk == "csharp" and node.type == "invocation_expression" and _call_base_name(sdk, node) == "Raise":
        args = node.child_by_field_name("arguments")
        if args is not None and args.named_children:
            arg0 = args.named_children[0]
            target = arg0.named_children[0] if arg0.type == "argument" and arg0.named_children else arg0
    target = _unwrap_expr(target)
    return text_of(target) if target is not None and target.type == "identifier" else None


def _is_rejection_handler_param(var_name: str, holder_node) -> bool:
    """Whether `var_name` is the parameter of a promise rejection handler (`promise.then(ok, (error) => ...)`, `promise.catch((error) => ...)`):
    the asynchronous form of a catch clause, so rethrowing it relays the error it was given and builds none."""
    if holder_node is None or holder_node.type not in {"arrow_function", "function_expression"}:
        return False
    arguments = holder_node.parent
    call = arguments.parent if arguments is not None and arguments.type == "arguments" else None
    function = call.child_by_field_name("function") if call is not None and call.type == "call_expression" else None
    method = function.child_by_field_name("property") if function is not None and function.type == "member_expression" else None
    if method is None:
        return False
    index = [c for c in arguments.named_children].index(holder_node)
    if not ((text_of(method) == "then" and index == 1) or (text_of(method) == "catch" and index == 0)):
        return False
    parameters = holder_node.child_by_field_name("parameters") or holder_node.child_by_field_name("parameter")
    return parameters is not None and var_name in parameter_names(text_of(parameters))


def _is_caught_var(var_name: str, node, holder_node) -> bool:
    if _is_rejection_handler_param(var_name, holder_node):
        return True
    p = node.parent
    while p is not None and p is not holder_node:
        if p.type in {"except_clause", "catch_clause"}:
            # Check bound identifier inside catch/except header (excluding body/block)
            for c in p.children:
                if c.type in {"block", "statement_block"}:
                    continue
                for id_node in walk(c):
                    if id_node.type == "identifier" and text_of(id_node) == var_name:
                        return True
        p = p.parent
    return False


def _var_proven_in_holder(sdk: str, var_name: str, node, holder_node, root_node, scope: tuple[str, frozenset[str]], file_text: str, rel: str, asked: frozenset[str]) -> bool:
    if holder_node is not None and _is_caught_var(var_name, node, holder_node):
        return True
    if sdk == "csharp" and re.search(r"(?:^|\.)(?:Errors|ErrorTable)\.Raise$", scope[0]) and var_name in scope[1]:
        return True
    if sdk == "python":
        for c in walk(root_node):
            if c.type == "class_definition":
                cname = c.child_by_field_name("name")
                supers = c.child_by_field_name("superclasses")
                if cname is not None and text_of(cname) == var_name and supers is not None and "BaseException" in text_of(supers):
                    return True
    if holder_node is None:
        return False
    # Check assignments to var_name inside holder_node before node
    assigns = []
    for c in walk(holder_node):
        if c.start_byte >= node.start_byte:
            continue
        if c.type in {"assignment", "assignment_expression"}:
            left = c.child_by_field_name("left")
            right = c.child_by_field_name("right")
            if left is not None and text_of(left) == var_name and right is not None:
                assigns.append(right)
        elif c.type == "variable_declarator":
            name_n = c.child_by_field_name("name")
            val_n = c.child_by_field_name("value") or c.child_by_field_name("initializer")
            if name_n is not None and text_of(name_n) == var_name and val_n is not None:
                assigns.append(val_n)
    return bool(assigns) and all(_expr_is_catalogue_or_relay(sdk, rhs, scope, file_text, rel, asked) for rhs in assigns)


def error_sites(sdk: str, path: Path) -> list[dict]:
    file_text = path.read_text(encoding="utf-8", errors="replace")
    tree = parser(sdk).parse(file_text.encode("utf-8"))
    rel = path.relative_to(ROOT).as_posix() if ROOT in path.parents else str(path)
    asked = verified_asked(sdk)
    rows = []

    def add(node, snippet=None):
        holder = node.parent
        while holder is not None and holder.type not in CALLABLES[sdk]:
            holder = holder.parent
        rows.append({"sdk": sdk, "file": rel, "line": node.start_point.row + 1,
                     "snippet": (snippet or text_of(node)).strip()[:200], "scope": scope_of(sdk, node),
                     "node": node, "holder": holder})

    for node in walk(tree.root_node):
        if sdk == "python":
            if (node.type == "raise_statement" and node.named_children) or node.type == "assert_statement":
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
        elif sdk == "go-c":
            if node.type == "call_expression":
                fn = node.child_by_field_name("function")
                if fn is not None and text_of(fn) in {"abort", "exit", "perror", "assert", "snprintf", "sprintf", "fprintf", "printf"}:
                    add(node)
            elif node.type == "return_statement" and any(c.type == "string_literal" for c in node.named_children):
                add(node)
        elif sdk == "rust":
            if node.type == "macro_invocation" and re.match(r"(?:panic|assert\w*|unreachable|todo|unimplemented|bail|anyhow)!", text_of(node)):
                add(node)
            elif node.type == "call_expression" and text_of(node).startswith("Err(") and not text_of(node).startswith("Err(e)"):
                add(node)
        else:
            if node.type in {"method_invocation", "invocation_expression"}:
                call = text_of(node)
                if NULL_GUARD_CALL.match(call) or (sdk == "csharp" and _call_base_name(sdk, node) == "Raise" and "Errors.Raise" in call):
                    add(node)
            elif node.type in {"throw_statement", "throw_expression"} and node.named_children:
                add(node)
    seen, out = set(), []
    for r in rows:
        ident = (r["file"], r["line"], r["snippet"][:30])
        scope = r.pop("scope")
        node = r.pop("node")
        holder = r.pop("holder")
        if ident in seen or CONTROL_FLOW.search(r["snippet"]) or _relays_rust_envelope(sdk, node):
            continue
        var_name = _thrown_var_name(sdk, node)
        if var_name is not None:
            if _var_proven_in_holder(sdk, var_name, node, holder, tree.root_node, scope, file_text, rel, asked):
                continue
        else:
            if any(_is_valid_asked_call(sdk, c, file_text, rel, asked) for c in _site_calls(sdk, node)):
                continue
            if catalogue_host_error(sdk, r["snippet"], scope, frozenset()):
                continue
        seen.add(ident)
        out.append(r)
    return out


# The callables that wait on a Cancellation (`Cancellation.wait`, Java's `await`, the helper that asks Rust for the milliseconds).
WAIT_CALLABLE = re.compile(r"(?i)^(?:\w+\.)*(?:wait|await)(?:_?(?:limit|milliseconds|async))?$")
# What a wait must not hold in any SDK: a clamp, a limit or timeout arithmetic of its own. Rust answers the milliseconds
# (`ish_ffi_union_variant("WaitTimeout", ..)`), including the longest wait; the SDK only waits that long.
WAIT_CLAMP = re.compile(r"\b(?:Math\.(?:[Mm]ax|[Mm]in|[Cc]lamp|[Cc]eiling|[Cc]eil|[Ff]loor|[Rr]ound)|math\.(?:Min|Max|MaxInt\w*|Inf|IsInf|IsNaN|Floor|Ceil)|"
                        r"(?:[Cc]lamp|min|max|Min|Max|saturating_\w+)\s*\(|(?:MaxValue|MAX_VALUE|MAX_SAFE_INTEGER|INFINITY|Infinity|NaN)\b|2147483647|"
                        r"f64::(?:MAX|INFINITY)|u32::MAX|i32::MAX|i64::MAX|isFinite|is_finite|IsFinite|isNaN|is_nan|IsNaN)|\.(?:min|max|clamp)\(")


def in_wait(line: int, rows: list[dict]) -> bool:
    """Whether `line` is inside a wait callable (or a closure of one), by the callables of its file."""
    enclosing = max(
        (r for r in rows if r["line"] <= line <= r["end_line"]),
        key=lambda r: r["line"],
        default=None,
    )
    return enclosing is not None and WAIT_CALLABLE.search(enclosing["symbol"].split(".<")[0]) is not None


def _wait_timeout_ms_vars(wait_node) -> set[str]:
    """Variable names in `wait_node` holding Rust's WaitTimeout answer (or its `.milliseconds`)."""
    limit_vars: set[str] = set()
    ms_vars: set[str] = set()
    for n in walk(wait_node):
        if n.type == "variable_declarator":
            name_n = n.child_by_field_name("name")
            val_n = n.child_by_field_name("value")
            if name_n is None or val_n is None:
                continue
            vname = text_of(name_n)
            if val_n.type == "call_expression":
                fn = val_n.child_by_field_name("function")
                args = val_n.child_by_field_name("arguments")
                arg_list = [c for c in (args.named_children if args is not None else [])]
                if fn is not None and text_of(fn).endswith("unionAnswer") and len(arg_list) >= 2 and text_of(arg_list[1]).strip() == '"WaitTimeout"':
                    limit_vars.add(vname)
            elif val_n.type == "member_expression":
                obj = val_n.child_by_field_name("object")
                prop = val_n.child_by_field_name("property")
                if obj is not None and prop is not None and text_of(obj) in limit_vars and text_of(prop) == "milliseconds":
                    ms_vars.add(vname)
    return {f"{v}.milliseconds" for v in limit_vars} | ms_vars


def caller_timeout_timer(sdk: str, token: str, line: int, rows: list[dict], tree=None) -> bool:
    """TypeScript has no blocking timed wait: `Cancellation.wait(timeout)` waits for the milliseconds Rust answered with a
    referenced `setTimeout`, which keeps the process alive while the wait is pending, as the blocking timed wait does in
    every other SDK (Go context.WithTimeout, C# ManualResetEventSlim.Wait, Rust Condvar::wait_timeout_while, ...).
    Only that timer, only inside a wait callable, and only with the Rust-normalised milliseconds variable (never a literal
    delay like 5000); any other timer anywhere is still forbidden. The wait of every SDK is held to the same rule by
    `wait_clamps`: no SDK adds a clamp or a limit of its own."""
    if not (sdk == "typescript" and token.strip() == "setTimeout" and in_wait(line, rows)):
        return False
    if tree is None:
        return True
    wait_nodes = [
        n for n in walk(tree.root_node)
        if n.type in CALLABLES["typescript"]
        and n.start_point.row + 1 <= line <= n.end_point.row + 1
        and WAIT_CALLABLE.search(callable_name("typescript", n))
    ]
    if not wait_nodes:
        return False
    wait_node = max(wait_nodes, key=lambda n: n.start_point.row)
    allowed_delays = _wait_timeout_ms_vars(wait_node)
    if not allowed_delays:
        return False
    for n in walk(wait_node):
        if n.type == "call_expression" and n.start_point.row + 1 <= line <= n.end_point.row + 1:
            fn = n.child_by_field_name("function")
            if fn is not None and text_of(fn) == "setTimeout":
                args = n.child_by_field_name("arguments")
                arg_list = [c for c in (args.named_children if args is not None else [])]
                if len(arg_list) >= 2 and text_of(arg_list[1]).strip() in allowed_delays:
                    return True
    return False


def wait_clamps(code: str, rows: list[dict]) -> list[tuple[int, str]]:
    """(line, text) of every clamp, limit or timeout arithmetic inside a wait callable of this file, in any SDK."""
    return [(code.count("\n", 0, m.start()) + 1, m.group(0).strip()[:60]) for m in WAIT_CLAMP.finditer(code)
            if in_wait(code.count("\n", 0, m.start()) + 1, rows)]


def scan(root: Path = ROOT) -> dict:
    """Every finding of every rule over the six SDKs."""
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
            tree = parser(sdk).parse(text.encode("utf-8")) if sdk == "typescript" else None
            code = re.sub(r"(?m)^\s*(?:import|export)\b[^\n]*(?:from\s+)?[\"'][^\"'\n]*[\"'];?[ \t]*$", "", text)  # module paths are not path logic
            for label, pattern in FORBIDDEN_PATTERNS + (FORBIDDEN_C if sdk == "go-c" else ()):
                for m in pattern.finditer(code):
                    line = code.count("\n", 0, m.start()) + 1
                    if label == "timer/sleep" and caller_timeout_timer(sdk, m.group(0), line, rows, tree):
                        continue
                    findings["forbidden"].append({"sdk": sdk, "file": rel, "line": line,
                                                  "detail": f"{label}: {m.group(0).strip()[:60]}"})
            if sdk == "go-c":
                for m in FORBIDDEN_C_LOADER.finditer(code):
                    line = code.count("\n", 0, m.start()) + 1
                    enclosing = max((r for r in rows if r["line"] <= line <= r["end_line"]), key=lambda r: r["line"], default=None)
                    if enclosing is None or enclosing["symbol"] not in C_LOADER_WRAPPERS:
                        findings["forbidden"].append({"sdk": sdk, "file": rel, "line": line,
                                                      "detail": f"C bridge loader/memory primitive outside declared loader wrapper: {m.group(0).strip()[:60]}"})
            for line, text in wait_clamps(code, rows):
                findings["forbidden"].append({"sdk": sdk, "file": rel, "line": line, "detail": f"timeout clamp inside a Cancellation wait: {text}"})
            for site in error_sites(sdk, path):
                site["file"] = rel
                findings["constructed-error"].append({**site, "detail": site["snippet"]})
            for m in MUTABLE_STATE[sdk].finditer(text):
                name = m.groupdict().get("name") or m.groupdict().get("name2") or ""
                rest = text[m.end():m.end() + 400].split(";")[0] if sdk in ("java", "csharp") else ""
                if IMMUTABLE_INIT.search(m.group(0) + rest):
                    continue
                written = any(re.search(w.replace("{n}", re.escape(name)), text[: m.start()] + text[m.end():]) for w in WRITES)
                declaration = text[m.start():text.find("\n", m.end()) if "\n" in text[m.end():] else len(text)]  # the whole line: `atomic.Int64`, not the `atomic.` the pattern stopped at
                if name and name != "_" and (written or ALWAYS_STATE.search(declaration)):  # a blank identifier holds nothing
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
    print(f"Wrapper-only check passed: {summary['callables']} callables in six SDKs, none over {MAX_BRANCHES} branches, "
          "no SDK-worded errors, no forbidden primitives, no module state.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

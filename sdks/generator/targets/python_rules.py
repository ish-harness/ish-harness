"""What a schema-derived (spec) part of the generated Python SDK may contain, shared by the generator and check_glue.py.

A spec body only marshals: it calls the kernel, an operation wrapper of `_ish_core` or a native handle, and shapes the
arguments and the result. It has no control flow of its own (branch_count == 0, the same counting as
sdks/conformance/check_wrapper_only.py, nested functions and lambdas included) and none of the primitives in BANNED.
Anything else is glue (declared in glue.json, emitted from python_templates/glue/) or belongs in Rust.
"""

from __future__ import annotations

import ast
import re

# Primitives that mean behaviour beyond marshalling: threads, the event loop, sockets, processes, clocks, files,
# environment, host-object introspection, context variables. Allowed only in declared glue. Import statements are
# not scanned (an import is not behaviour).
BANNED = [
    r"\b_?threading\.", r"\basyncio\.", r"\bsocket\.", r"\bsubprocess\.", r"\bselectors?\.", r"\bThreadPoolExecutor\b",
    r"\btime\.(time|sleep|monotonic|perf_counter|time_ns)\b", r"(?<![\w.])(?<!def )open\(", r"\bos\.(environ|getenv|path|walk|remove|makedirs|"
    r"listdir|getpid|kill|replace|rename|unlink|fsync|fspath)\b", r"\bhttp\.(client|server)\b", r"\burllib\b",
    r"\bsys\.(stdin|stdout|stderr|exit)\b", r"\bctypes\b", r"\bContextVar\(", r"\bcopy_context\(", r"\bcontextvars\.",
    r"\b_?inspect\.", r"\b_?importlib\.", r"\bweakref\b", r"(?<!def )\bexec\(", r"(?<!def )\beval\(",
]
# Banned everywhere, declared glue included: portable decisions never belong in host glue.
_RETRY = (r"\b(for|while)\b[^\n]*\b(retr(y|ies)|backoff|attempts?)\w*\b",
          r"\b(retr(y|ies)|backoff|attempts?)\w*\s*(\+=|-=|\*=)")
ALWAYS_BANNED = [("retry/backoff loop", p) for p in _RETRY] + [
    ("regular expression", r"^\s*import re\b|^\s*from re import|\bre\.(compile|match|search|sub|fullmatch|findall|split|finditer)\("),
    ("path traversal or normalisation", r'"\.\."|\bos\.path\.(normpath|realpath|abspath|commonpath)\b|\.resolve\(\)'),
    # A warning is Rust's to write: no SDK writes to the program's streams.
    ("print of its own", r"(?<![\w.])print\(|\bsys\.std(?:err|out)\b"),
    # Classifying a failure by its message text: Rust gives stable error codes (`error.code`) for that.
    ("error-message text classification",
     r"\bin\s+str\((?:error|exc|err|e)\)|\bstr\((?:error|exc|err|e)\)\s*(?:==|!=|\.(?:startswith|endswith|lower|find|count)\b)"
     r"|\b(?:message|text|error_text)\.(?:startswith|endswith)\(\s*[\"'][A-Za-z ]*(?:Error|error|not found|denied)"),
]
STATUS_DECISION = r"\b[sS]tatus\w*\s*(==|!=|<=|>=|<|>)\s*[1-5]\d\d\b|\bHTTPStatus\b"
_IMPORT = re.compile(r"^\s*(import|from)\s")
GLUE_BEGIN = "# glue:begin "
GLUE_END = "# glue:end"


def _guard(condition: str) -> bool:
    """A marshalling or resource guard, not a policy branch: check_wrapper_only.is_guard_condition, verbatim."""
    condition = re.sub(r"\s+", " ", condition.strip().strip("()"))
    if not condition:
        return False
    if re.fullmatch(
        r"(?:!?\s*[\w.]+(?:\(\))?\s*(?:==|!=|===|!==|is|is not)\s*(?:None|null|nil|true|false|0|empty|EMPTY_STRING|\{\})|"
        r"(?:None|null|nil|true|false|0|empty|EMPTY_STRING)\s*(?:==|!=|===|!==|is|is not)\s*[\w.]+(?:\(\))?|"
        r"!?\s*[\w.]+\.(?:HasValue|IsNull|IsEmpty|IsClosed|IsDisposed)|"
        r"!?\s*[\w.]+\.(?:TryGetProperty|TryGetValue)\s*\([^;]*\))",
        condition,
        re.I,
    ):
        return True
    return bool(re.fullmatch(
        r"(?:!\s*)?(?:[\w.]*?(?:err|error|exception|handle|token|result|response|envelope|option|options|payload|value|pointer|ptr|status|ok|available|cancelled)[\w.]*)\s*(?:==|!=|is not|is|===|!==)\s*(?:None|null|nil|true|false|0|empty|\"\"|''|\{\})"
        r"|(?:None|null|nil|true|false|0|empty|\"\"|'')\s*(?:==|!=|is not|is|===|!==)\s*[\w.]+"
        r"|!?\s*(?:result\.ok|response\.ok|envelope\.ok|cancelled|disposed|closed|isClosed|is_disposed)",
        condition,
        re.I,
    ))


def branch_count(tree: ast.AST) -> int:
    count = 0
    for node in ast.walk(tree):
        if isinstance(node, (ast.For, ast.AsyncFor, ast.While, ast.Match, ast.With, ast.AsyncWith)):
            count += 1
        elif isinstance(node, ast.Try):
            count += 1 + len(node.handlers)
        elif isinstance(node, (ast.If, ast.IfExp)):
            count += 0 if _guard(ast.unparse(node.test)) else 1
        elif isinstance(node, ast.BoolOp):
            count += len(node.values) - 1
        elif isinstance(node, (ast.ListComp, ast.SetComp, ast.DictComp, ast.GeneratorExp)):
            count += sum(len(g.ifs) for g in node.generators)
    return count


def code_lines(text: str) -> list[str]:
    return [ln for ln in text.splitlines() if ln.strip() and not ln.strip().startswith("#")]


def banned_hits(text: str) -> list[str]:
    scanned = "\n".join(ln for ln in code_lines(text) if not _IMPORT.match(ln))
    return [m.group(0) for p in BANNED if (m := re.search(p, scanned))]


def always_banned_hits(text: str, http_adapter: bool = False) -> list[tuple[str, str]]:
    scanned = "\n".join(code_lines(text))
    found = [(what, m.group(0)) for what, p in ALWAYS_BANNED if (m := re.search(p, scanned, re.M))]
    if not http_adapter and (m := re.search(STATUS_DECISION, scanned)):
        found.append(("HTTP status decision outside an HTTP adapter", m.group(0)))
    return found

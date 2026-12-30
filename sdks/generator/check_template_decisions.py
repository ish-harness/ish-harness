#!/usr/bin/env python3
"""Decision gate: an SDK relays what the Rust core decided; it decides nothing itself.

Scanned, for all six SDKs (Python, TypeScript, Go, C#, Java and the Rust crate `ish-harness`):

  template   the hand-written runtime templates under sdks/generator/emit/<lang>/ (build scripts, READMEs and project files are
             not SDK code and are not read);
  emitter    the static code strings the generator writes into SDK sources (the string constants of
             sdks/generator/emit/<lang>*.py, read with `ast`; docstrings, `raise SystemExit(...)` texts and prints are the
             generator's own words and are skipped);
  generated  the generated SDK sources themselves (run `python3 sdks/generator/generate.py` first), so an emitter cannot hide
             a decision from the template scan.

Every finding is a decision that belongs in Rust. There is no allowlist, no baseline and no per-file exemption; a rule that
is wrong is fixed here, in review.

The rules below read lines; a decision spelled another way is found by syntax tree (decision_syntax.py: tree-sitter, one grammar per
SDK language), over every template and every generated source: a parameter default or an initialiser of a member of the description,
a fallback however it is called, a value assigned where a member is unset, a limit, a length of time, a respelled name and a cache
kept in an instance field. An emitter's strings are fragments no parser reads whole; what they write is read in the generated
sources.

Rules (the nine of the behaviour plan, then the mechanical surface rules of the surface design):

  ERR-TEXT     a string literal that reads as an error message, passed to an error constructor (raise/throw/Err/fromEnvelope/
               Errors.Fail/errors.New/fmt.Errorf/HostErrors.raise(...), or an `{"error": "..."}` envelope the SDK writes). The
               only SDK-raised texts are the host error catalogue's, read through one accessor (HOST_CATALOGUE below).
  ERR-CODE     a code literal passed to an error constructor (or an empty/null code), and any `code ==`/`code in` /
               `switch (code)` classification of an error: classification is Rust's `category`.
  DEFAULT      a default for a member (`or []`, `?? 0`, `.get(k, 1)`, `getOrDefault`, `unwrap_or`, `orElse(x)`, `cmp.Or`,
               `#[serde(default)]`, `= []`/`= new Dictionary` property initialisers); only null/absent is allowed.
  VALIDATE     a type, emptiness or range test on a value that crosses the boundary (`isinstance`, `typeof x ===`,
               `instanceof`, `.as_str()`, `== ""`, `.isEmpty()`, `len(x) == 0`, `ValueKind ==`), outside codec scope
               (defined by role, see TYPE_SOURCES/CODEC_MODULES below: the generated type encoders/decoders and the pure value
               converters of each SDK's codec module, never by function name) and not on a native status, pointer or error value.
  VARIANT      a union variant chosen by trial or by member probing: guard tables, `firstOf`, `decodeUnion`, `pick::<V>`,
               `data did not match any variant`; decoding switches on the discriminator Rust wrote.
  REWRITE      sort/reorder/dedupe/merge/zip/truncate/slice/rename/coerce of data that crosses the boundary (`sorted(`,
               `.sort(`, `OrderBy`, `Distinct`, `zip`, `.slice(`, `{**x}`, `{...request}`, C# `with {`, `BigInt(`,
               `json.Number`, ...), including a first-wins dedupe of host routes or handlers (`not in` then insert, `setdefault`,
               `TryAdd`, `putIfAbsent`, `.entry().or_insert`, a Go map test then assignment), a merge of route tables where one
               wins (`update`, `putAll`, `Concat`, `extend`, a spread) and a reversal.
  OMIT         members dropped by truthiness (`if value` in a comprehension, `filter(None)`, `.filter(Boolean)`, `removeIf`) rather
               than by what the description says is absent: `0`, `False` and `""` go with the empty list.
  POLICY       a timeout/retry/backoff/sleep decision (`sleep`, `retry`, `backoff`, a non-zero timeout literal), a buffering
               bound (`maxsize=`, bounded channel/queue capacity, `if size > 4096`) or a depth limit literal.
  BRANCH       a callable that contains both a native call and an error it raises itself (the 3-branch budget stays in
               check_wrapper_only.py).
  CACHE        a result the SDK keeps and reuses: a callable that looks a key up in a field of its own object and, when it misses,
               stores under a key in the same field (found by syntax tree only).
  PLUMBING     the host-plumbing failures (library_unavailable, abi_mismatch, native_null, spawn_failed, codec_failed,
               state_unexpected) must come from the catalogue in all six SDKs: a plumbing site that words its own text, and
               a kind that one SDK reads from the catalogue while another does not, are findings. (library_unavailable and
               abi_mismatch do not exist in the Rust crate, which links the core in process.) The kinds Rust answers itself (no_handle,
               chunk_refused, spawn_failed) are the reverse: every SDK must ask Rust and raise the answer, and one that names the
               code or words the text is a finding.

Surface rules (sdks/generator surface design, read from the generated sources):

  SURF-INTERNAL  anything internal reachable from the public package: a `@internal` export in the TypeScript sources, a Go
                 package outside `internal/` that is not the public package (sdks/go/native).
  SURF-FUNC      an exported package-level Go function that is not the constructor `New<Type>` of a declared type.
  SURF-TYPE      a public type that is only in some SDKs: Cancellation, BoxFuture, Float, Json.
  SURF-CANCEL    a public signature that takes a language cancellation type (`context.Context`, `AbortSignal`, C#/Rust
                 `CancellationToken`) instead of the one generated `Cancellation`.
  SURF-EXTRA     a TypeScript open struct written as an inline index signature `[extra: string]` instead of an `extra` member.
  SURF-MUTABLE   an immutable value type: C# `{ get; init; }`, Java `with<Field>` copies.
  SURF-CASING    a TypeScript data member whose name is not the schema key (camelCase members of options/handlers/details).

Usage: check_template_decisions.py [--examples N] [--json FILE] [--rule RULE] [--sdk SDK]
Exit status 1 when any finding exists, 2 when generated sources are missing.
"""

from __future__ import annotations

import argparse
import functools
import ast
import collections
import json
import os
import re
import sys
import types
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT / "sdks/generator") not in sys.path:
    sys.path.insert(0, str(ROOT / "sdks/generator"))
EMIT = ROOT / "sdks/generator/emit"
SDKS = ("python", "typescript", "go", "csharp", "java", "rust")

RULES = {
    "ERR-TEXT": "an error text the SDK words itself",
    "ERR-CODE": "an error code the SDK chooses or classifies on",
    "DEFAULT": "a default value the SDK supplies",
    "VALIDATE": "a validation the SDK performs on a value",
    "VARIANT": "a union variant the SDK chooses",
    "REWRITE": "data the SDK reorders, merges, dedupes or coerces",
    "OMIT": "members the SDK drops by truthiness instead of the description",
    "POLICY": "a timeout/retry/buffer/order decision",
    "BRANCH": "a callable that calls native and raises its own error",
    "CACHE": "a result the SDK keeps in an instance field and reuses",
    "DROPPED": "an error of Rust the SDK drops",
    "PLUMBING": "a host-plumbing failure that is not the shared catalogue's",
    "SURF-INTERNAL": "an internal reachable from the public package",
    "SURF-FUNC": "an SDK-only package-level function",
    "SURF-TYPE": "an SDK-only public type",
    "SURF-CANCEL": "a language cancellation type in the public API",
    "SURF-EXTRA": "an open struct without an `extra` member",
    "SURF-MUTABLE": "an immutable value type",
    "SURF-CASING": "a data member that is not the schema key",
}

# The one way an SDK obtains a host-plumbing error: its code and text from the shared catalogue (error-codes.json `host`
# type), through one accessor per language: host_error("codec_failed"), hostError("native_null"), HostErrors.SpawnFailed, ...
# Go also names the accessor that asks a given library (`HostErrorOn(library, code, ...)`): it answers through the same
# `ish_ffi_host_error` call as `HostError`, so it is the catalogue as well.
HOST_ACCESSOR = r"(?i)host_?errors?(?:on)?\b"
# Every host-side failure kind the catalogue defines (crates/ish-core/schemas/error-codes.json `host_codes`).
HOST_KINDS = tuple(json.loads((ROOT / "crates/ish-core/schemas/error-codes.json").read_text())["host_codes"])
# Kinds that cannot occur in an SDK that links the core in process (the Rust crate).
NOT_APPLICABLE = {"rust": {kind for kind in HOST_KINDS if kind.startswith("library_")}}


@dataclass(frozen=True)
class Finding:
    rule: str
    sdk: str
    origin: str  # template | emitter | generated | tree
    path: str
    line: int
    text: str

    def key(self) -> tuple:
        return (self.sdk, self.rule, re.sub(r"\d+", "N", self.text))


# ----------------------------------------------------------------------------------------------------------------------
# Lexer: strips comments, blanks string literals, keeps their text
# ----------------------------------------------------------------------------------------------------------------------


@dataclass
class Line:
    no: int
    code: str  # comments removed, every string literal replaced by "" (empty) or "…" (non-empty)
    lits: list  # the raw text of the literals that start on this line
    comment: str = ""  # the text of the comments that sit on this line (the evidence markers of a proved merge are read from it)


def lex(lang: str, text: str) -> list[Line]:
    out: list[Line] = []
    i, n, no = 0, len(text), 1
    code: list[str] = []
    lits: list[str] = []
    notes: list[str] = []
    c_like = lang != "python"

    def flush() -> None:
        nonlocal code, lits, no, notes
        out.append(Line(no, "".join(code), lits, " ".join(notes)))
        code, lits, notes, no = [], [], [], no + 1

    def literal(body: str, start_no: int) -> None:
        # the literal belongs to the line it started on; its extra physical lines become empty code lines
        code.append('"…"' if body else '""')
        lits.append(body)

    while i < n:
        ch = text[i]
        two = text[i:i + 2]
        if ch == "\n":
            flush()
            i += 1
            continue
        if lang == "python" and ch == "#":
            start = i
            while i < n and text[i] != "\n":
                i += 1
            notes.append(text[start:i])
            continue
        if c_like and two == "//":
            start = i
            while i < n and text[i] != "\n":
                i += 1
            notes.append(text[start:i])
            continue
        if c_like and two == "/*":
            j = text.find("*/", i + 2)
            j = n if j < 0 else j + 2
            for _ in range(text.count("\n", i, j)):
                flush()
            i = j
            continue
        # string literals
        quote = None
        raw_hashes = 0
        j = i
        if lang == "python" and ch in "\"'":
            quote = text[i:i + 3] if text[i:i + 3] in ('"""', "'''") else ch
            j = i + len(quote)
        elif lang in ("typescript", "go", "csharp", "java", "rust"):
            if ch == '"':
                quote = '"""' if text[i:i + 3] == '"""' and lang in ("java", "csharp") else '"'
                j = i + len(quote)
            elif ch == "`" and lang in ("typescript", "go"):
                quote, j = "`", i + 1
            elif ch == "'" and lang == "typescript":
                quote, j = "'", i + 1
            elif ch == "'" and lang in ("go", "java", "csharp"):
                m = re.match(r"'(?:\\.[^']*|[^\\'])'", text[i:i + 12])
                if m:
                    code.append("'c'")
                    i += m.end()
                    continue
            elif ch == "'" and lang == "rust":
                m = re.match(r"'(?:\\.[^']*|[^\\'])'", text[i:i + 12])
                if m:
                    code.append("'c'")
                    i += m.end()
                    continue
            elif ch == "r" and lang == "rust" and re.match(r'r#*"', text[i:i + 8]) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
                m = re.match(r'r(#*)"', text[i:])
                raw_hashes = len(m.group(1))
                quote, j = '"' + "#" * raw_hashes, i + m.end()
            elif ch in "@$" and lang == "csharp" and re.match(r'[@$]{1,2}"', text[i:i + 4]):
                m = re.match(r'([@$]{1,2})"', text[i:])
                verbatim = "@" in m.group(1)
                body_start = i + m.end()
                k = body_start
                while k < n:
                    if text[k] == '"':
                        if verbatim and text[k + 1:k + 2] == '"':
                            k += 2
                            continue
                        break
                    if text[k] == "\\" and not verbatim:
                        k += 2
                        continue
                    k += 1
                body = text[body_start:k]
                literal(body, no)
                for _ in range(body.count("\n")):
                    flush()
                i = k + 1
                continue
        if quote is not None:
            k = j
            while k < n:
                if text.startswith(quote, k) and not (len(quote) == 1 and False):
                    break
                if text[k] == "\\" and quote not in ("`",) and not (lang == "go" and quote == "`"):
                    k += 2
                    continue
                if text[k] == "\n" and len(quote) == 1 and quote != "`":
                    break  # an unterminated single-line string ends at the line (template placeholders)
                k += 1
            body = text[j:k]
            literal(body, no)
            for _ in range(body.count("\n")):
                flush()
            i = k + len(quote)
            continue
        code.append(ch)
        i += 1
    flush()
    return out


# ----------------------------------------------------------------------------------------------------------------------
# Callables
# ----------------------------------------------------------------------------------------------------------------------

CONTROL = {"if", "for", "while", "switch", "catch", "foreach", "using", "lock", "fixed", "match", "return", "else", "synchronized",
           "try", "when", "do", "elif", "with", "unsafe", "loop", "new", "await", "throw", "sizeof", "typeof", "nameof"}
HEADER = {
    "typescript": re.compile(r"^\s*(?:export\s+)?(?:(?:public|private|protected|static|readonly|override|async|abstract|get|set)\s+)*"
                             r"(?:function\*?\s+)?(?P<name>[A-Za-z_$][\w$]*)\s*(?:<[^>(]*>)?\s*\("),
    "go": re.compile(r"^func\s*(?:\([^)]*\)\s*)?(?P<name>\w+)\s*(?:\[[^\]]*\])?\s*\("),
    "csharp": re.compile(r"^\s*(?:(?:public|private|protected|internal|static|override|virtual|abstract|async|unsafe|extern|sealed|new|partial)\s+)*"
                         r"(?:[\w<>\[\],.?*\s]+?\s+)?(?P<name>[A-Za-z_]\w*)\s*(?:<[^>(]*>)?\s*\("),
    "java": re.compile(r"^\s*(?:(?:public|private|protected|static|final|synchronized|abstract|native|default)\s+)*"
                       r"(?:<[^>]+>\s+)?(?:[\w<>\[\],.?\s]+?\s+)?(?P<name>[A-Za-z_]\w*)\s*\("),
    "rust": re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const|extern\s+\"C\")\s+)*fn\s+(?P<name>\w+)"),
}
PY_DEF = re.compile(r"^(?P<ind>\s*)(?:async\s+)?def\s+(?P<name>\w+)\s*\(")


def callables(lang: str, lines: list[Line]) -> list[tuple[str, int, int]]:
    """(name, first index, last index) of each callable in `lines`; nested callables are reported on their own too."""
    found: list[tuple[str, int, int]] = []
    if lang == "python":
        for idx, line in enumerate(lines):
            m = PY_DEF.match(line.code)
            if not m:
                continue
            indent = len(m.group("ind"))
            end = idx
            for j in range(idx + 1, len(lines)):
                body = lines[j].code
                if body.strip() and len(body) - len(body.lstrip()) <= indent:
                    break
                if body.strip():
                    end = j
            found.append((m.group("name"), idx, end))
        return found
    header = HEADER[lang]
    for idx, line in enumerate(lines):
        m = header.match(line.code)
        if not m or m.group("name") in CONTROL or line.code.strip().startswith(("return", "else", "}", "new ", "throw")):
            continue
        if lang in ("csharp", "java", "typescript") and re.search(r"[=;]\s*$", line.code) and "{" not in line.code and not (lang == "csharp" and "=>" in line.code):
            continue
        # the opening brace of the body: the first `{` at paren depth 0 within the next lines (or `=>` for C# expression-bodied methods)
        depth_paren, start, expr_body = 0, None, None
        for j in range(idx, min(idx + 8, len(lines))):
            seg = lines[j].code
            for col, ch in enumerate(seg):
                if ch == "(":
                    depth_paren += 1
                elif ch == ")":
                    depth_paren -= 1
                elif ch == ";" and depth_paren == 0:
                    start = -1
                    break
                elif lang == "csharp" and seg[col:col + 2] == "=>" and depth_paren <= 0:
                    expr_body = (j, col)
                    break
                elif ch == "{" and depth_paren <= 0:
                    start = (j, col)
                    break
            if start is not None or expr_body is not None:
                break
        if expr_body is not None:
            end_semi = None
            depth = 0
            for j in range(expr_body[0], min(expr_body[0] + 12, len(lines))):
                seg = lines[j].code[expr_body[1] + 2:] if j == expr_body[0] else lines[j].code
                for ch in seg:
                    if ch in "{(":
                        depth += 1
                    elif ch in "})":
                        depth -= 1
                    elif ch == ";" and depth <= 0:
                        end_semi = j
                        break
                if end_semi is not None:
                    break
            if end_semi is not None:
                found.append((m.group("name"), idx, end_semi))
            continue
        if not start or start == -1:
            continue
        depth, end = 0, None
        for j in range(start[0], len(lines)):
            seg = lines[j].code[start[1]:] if j == start[0] else lines[j].code
            for ch in seg:
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        end = j
                        break
            if end is not None:
                break
        if end is not None:
            found.append((m.group("name"), idx, end))
    return found


# ----------------------------------------------------------------------------------------------------------------------
# Line rules
# ----------------------------------------------------------------------------------------------------------------------

STR = r'"…?"'  # a blanked string literal
ERR_CALL = {
    "python": r"\braise\s+[\w.]+\(|\b_from_envelope\(|\bIshError\(|\bexcept\b[^:]*\bas\b.*\braise\b",
    "typescript": r"\bthrow\s+new\s+\w+\(|\bfromEnvelope\(|\bnew\s+\w*Error\(|\bthrow\s+\w+\(|[{,]\s*error\s*:\s*[`\"]",
    "go": r"\bfromEnvelope\(|\berrors\.New\(|\bfmt\.Errorf\(|\binvalidArgument\(|\bpanic\(",
    "csharp": r"\bErrors\.(?:Fail|Host)\b|\bnew\s+\w*(?:Exception|Error)\(|\bthrow\b",
    "java": r"\b(?:HostErrors\.raise|Ish\.require|Errors\.fromEnvelope)\(|\bnew\s+\w*(?:Exception|Error)\(|\bthrow\b",
    "rust": r"\bError::\w+\(|\bIshError::\w+\(|\bErr\(|\bpanic!\(|\bformat!\(",
}
# `{"error": "..."}` written by the SDK. The lexer blanks every string body to `"…"` (the body is in `line.lits`), so a quoted key is matched as a
# blanked string and `error` is checked in the literals (ENVELOPE_KEY_IN_LITS); matching the word `error` inside the quotes can never fire.
ENVELOPE_TEXT = {
    "python": r"\"…\"\s*:\s*" + STR,
    "typescript": r"\berror\s*:\s*" + STR,
    "go": r"fromEnvelope\(",
    "csharp": r"\[\s*\"…\"\s*\]\s*=",
    "java": r"\bput\(\s*\"…\"\s*,",
    "rust": r"\"…\"\s*:",
}
ENVELOPE_KEY_IN_LITS = {"python", "csharp", "java", "rust"}
ERR_PLAIN_TEXT = re.compile(r"[A-Za-z]{3,}")


def error_codes() -> set[str]:
    try:
        spec = json.loads((ROOT / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return set()
    return set(spec.get("codes", {})) | set(spec.get("host_codes", {}) if isinstance(spec.get("host_codes"), dict) else spec.get("host_codes", []))


CODES = error_codes() | {"invalid_argument", "library", "codec_failed", "native_null", "spawn_failed", "library_unavailable", "abi_mismatch",
                         "state_unexpected"}
SNAKE = re.compile(r"^[a-z][a-z0-9]*(?:_[a-z0-9]+)+$|^[a-z]+$")

CODE_COMPARE = {
    "python": r"\bcode\s*(?:==|!=|\bin\b|\bnot in\b)|\bmatch\b.*\bcode\b",
    "typescript": r"\bcode\s*(?:===?|!==?)\s*[\"'`]|switch\s*\([^)]*\bcode\b",
    "go": r"\bcode\s*(?:==|!=)\s*\"|switch\s+[\w.]*[cC]ode\b|\berrorTypeNames\[e\.code\]",
    "csharp": r"\bCode\s*(?:==|!=|\bis\b)|switch\s*\([^)]*\bcode\b",
    "java": r"\bcode\(\)\.equals\(|\bcode\s*(?:==|!=)|switch\s*\([^)]*\bcode\b",
    "rust": r"\.code\s*(?:==|!=)|match\s+[\w.]*\bcode\b|\bCODES\.iter\(\)",
}
EMPTY_CODE_ARG = {
    "python": r"_from_envelope\(\{\s*\"…\"\s*:",  # an envelope built without a code
    "typescript": r"fromEnvelope\(\s*\{\s*error\b",
    "go": r"fromEnvelope\(\s*\"\"",
    "csharp": r"Errors\.(?:Fail|Host)(?:<[^>]*>)?\(\s*(?:null|\"\")",
    "java": r"\bHostErrors\.raise\(\s*(?:null|\"\")",
    "rust": r"\bError::library\(",
}

DEFAULT = {
    "python": [r"\bor\s+(?:\[\]|\{\}|\(\)|-?\d|\"…?\"|f\"…?\"|True\b|False\b)", r"\.get\(\s*[^,()]+,\s*(?:\[\]|\{\}|-?\d|\"…?\"|True\b|False\b)",
               r"\.setdefault\(", r"default_factory\s*=\s*(?:list|dict)\b"],
    "typescript": [r"\?\?\s*(?:\[\]|\{\}|-?\d|\"…?\"|true\b|false\b)", r"\|\|\s*(?:\[\]|\{\}|-?\d|\"…?\")",
                   r"\(\s*\w+\??\s*:\s*[^)=]*=\s*(?:\[\]|\{\}|-?\d|\"…?\"|true\b|false\b)",
                   # a class field with an initialiser (`tools?: T[] = [];`, `public n = 0;`): not a private or `#` field, not a local
                   r"^\s*(?!private\b|#)(?:(?:public|protected|static|readonly)\s+)*\w+\??\s*(?::[^=;()]+)?=\s*(?:\[\]|\{\}|-?\d[\w.]*|\"…?\"|true\b|false\b)\s*;\s*$"],
    "go": [r"\bcmp\.Or\(", r"\borElse\(", r"\bcoalesce\w*\("],
    "csharp": [r"\?\?\s*(?:\[\]|new\b|-?\d|\"…?\"|true\b|false\b|default\b)", r"\}\s*=\s*(?:\[\]|new\s+Dictionary)", r"\bGetValueOrDefault\(",
               r"\.OrElse\("],
    "java": [r"\bgetOrDefault\(", r"\.orElse\(\s*(?!null\b)\S", r"\.orElseGet\(",
             # Jackson's `asText("")` / `asInt(0)` default for an absent node; a mutable field initialised with an empty collection or a literal
             r"\.as(?:Text|Int|Long|Double|Boolean)\(\s*[^)\s]",
             r"^\s*(?:public|protected|private)\s+(?!(?:static\s+)?final\b)(?:static\s+)?[\w<>,.?\[\] ]+\s\w+\s*=\s*(?:new\s+\w+(?:<[^>]*>)?\s*\(\s*\)|\w+\.of\(\)|-?\d[\w.]*|\"…?\"|true\b|false\b)\s*;\s*$"],
    "rust": [r"\bunwrap_or\((?!\s*(?:Json|Value)::Null\b)", r"\bunwrap_or_default\(", r"\bunwrap_or_else\(", r"#\[serde\((?![^\]]*skip_serializing_if)[^\]]*\bdefault\b",
             r"\bDefault::default\(\)"],
}

# Codec scope, by ROLE (not by function name): where type probing (VALIDATE) is the job. Defined the same way for all six SDKs:
#  1. a type source: code emitted for the description's types (the generated encoder/decoder of each type) is codec as a whole;
#  2. a runtime module of the SDK (a template, or the generated file a template is emitted to, found by template_outputs): a callable of it that is a
#     pure value converter - it neither crosses the host boundary (no ffi, dispatch, handler, callback, session, kernel or
#     receiver state) nor is a predicate (a bool result that is not its own argument handed back), and it returns a value;
#  3. the object protocol of a language (equality, hashing, text and JSON forms), which the language fixes by name.
# Renaming a function can therefore not move it in or out of scope: only where it is emitted and what it does decide.
TYPE_SOURCES = {
    "python": re.compile(r"(?:^|/)(?:types\.py|python_types\.py)$"),
    "typescript": re.compile(r"(?:^|/)(?:types\.ts|typescript_types?\.py)$"),
    "go": re.compile(r"(?:^|/)(?:types/[^/]+\.go|go_types?\.py)$"),
    "csharp": re.compile(r"(?:^|/)(?:Types\.g\.cs|csharp_types?\.py)$"),
    "java": re.compile(r"(?:^|/)(?:types/[^/]+\.java|java_types?\.py)$"),
    "rust": re.compile(r"(?:^|/)(?:types\.rs|rust_types\.py)$"),
}
_OUTPUT_CACHE: dict[str, set[str]] = {}


def template_outputs(lang: str) -> set[str]:
    """The generated files each language's templates are emitted to, found from the files themselves (a generated file that carries at
    least half of a template's lines is that template's output), so no module name is listed here and a rename cannot hide one."""
    if lang not in _OUTPUT_CACHE:
        def lineset(text: str) -> set[str]:
            return {ln.strip() for ln in text.splitlines() if len(ln.strip()) >= 12}

        generated = {p.relative_to(ROOT).as_posix(): lineset(p.read_text(encoding="utf-8", errors="replace")) for p in generated_files(lang)}
        out: set[str] = set()
        for _, tpl in template_files():
            if _ != lang:
                continue
            want = lineset(tpl.read_text(encoding="utf-8", errors="replace"))
            if not want:
                continue
            best = max(generated.items(), key=lambda kv: len(want & kv[1]), default=None)
            if best and len(want & best[1]) * 2 >= len(want):
                out.add(best[0])
        _OUTPUT_CACHE[lang] = out
    return _OUTPUT_CACHE[lang]


_LOADER_TEMPLATE: dict = {}


def loader_template(lang: str) -> "str | None":
    """The template whose output is the language's loader file (spec LOADER_FILES): the template the loader is emitted from, found by content like
    template_outputs, so the loader's own template is judged as the loader is."""
    if lang not in _LOADER_TEMPLATE:
        sys.path.insert(0, str(ROOT / "sdks/generator"))
        from targets import native_library as spec  # noqa: E402
        loader = ROOT / spec.LOADER_FILES.get(lang, "")
        found = None
        if loader.is_file():
            def lineset(text: str) -> set[str]:
                return {ln.strip() for ln in text.splitlines() if len(ln.strip()) >= 12}
            have = lineset(loader.read_text(encoding="utf-8", errors="replace"))
            best = 0
            for sdk, tpl in template_files():
                if sdk != lang:
                    continue
                want = lineset(tpl.read_text(encoding="utf-8", errors="replace"))
                shared = len(want & have)
                if want and shared * 2 >= len(want) and shared > best:
                    best, found = shared, tpl.relative_to(ROOT).as_posix()
        _LOADER_TEMPLATE[lang] = found
    return _LOADER_TEMPLATE[lang]


OBJECT_PROTOCOL = {
    "python": re.compile(r"^__(?:eq|ne|hash|repr|str|lt|le|gt|ge)__$"),
    "typescript": re.compile(r"^(?:toString|toJSON|equals|hashCode|valueOf)$"),
    "go": re.compile(r"^(?:String|Equal|Compare|MarshalJSON|UnmarshalJSON|MarshalText|UnmarshalText)$"),
    "csharp": re.compile(r"^(?:Equals|GetHashCode|ToString|CompareTo|Read|Write)$"),
    "java": re.compile(r"^(?:equals|hashCode|toString|compareTo)$"),
    "rust": re.compile(r"^(?:fmt|eq|ne|hash|partial_cmp|cmp|serialize|deserialize)$"),
}
BOUNDARY = re.compile(r"(?i)\b(?:ffi|dlsym|loadlib|dispatch|handler|callback|session|kernel|self|this|abort|cancel)\w*")
PREDICATE_RESULT = re.compile(r"(?:->\s*bool\b|\)\s*:\s*(?:boolean|bool)\b|\)\s*(?:bool|boolean)\s*\{|\b(?:bool|boolean)\s+\w+\s*\()")


# The pre-load native-library lookup runs before Rust is loaded, so Rust cannot decide it: the shared spec (targets/native_library.py) does, and
# lists the ONE generated file of each SDK that holds it (LOADER_FILES). By file: a callable of that file that never calls native
# (the environment variable, the platform file names, the bundled directory, the lookup's failure codes) - or that such a callable calls inside
# that file - is lookup code. Only that code is exempt from VALIDATE and REWRITE (the blank-is-none and trim decisions the spec makes); the
# rest of the loader, and every other file, is checked.
_LOOKUP_CACHE: dict[str, set[str]] = {}


def lookup_callables(lang: str) -> set[str]:
    if lang not in _LOOKUP_CACHE:
        sys.path.insert(0, str(ROOT / "sdks/generator"))
        from targets import native_library as spec  # noqa: E402

        names: set[str] = set()
        rel = spec.LOADER_FILES.get(lang)
        if rel and (ROOT / rel).is_file():
            lines = lex(lang, (ROOT / rel).read_text(encoding="utf-8", errors="replace"))
            vocabulary = {spec.ENV, spec.BUNDLED_DIRECTORY, *spec.FILES.values(), *spec.FAILURES}
            spans = callables(lang, lines)
            body = {name: lines[a:b + 1] for name, a, b in spans}
            calls_native = {name for name, text in body.items() if any(re.search(NATIVE_CALL[lang], ln.code) for ln in text)}

            def calls(caller: str, callee: str) -> bool:
                return any(re.search(rf"\b{re.escape(callee)}\b", ln.code) for ln in body[caller])
            # By file (spec LOADER_FILES): the seed is a callable of the SDK's loader file that uses the spec's vocabulary; the lookup is then every
            # callable of that file connected to it by calls in either direction (the lookup's entry point calls its readers; the readers are
            # called by it) that never calls the native library. Code that calls native runs after the load: checked.
            names = {name for name, text in body.items() if name not in calls_native and any(
                lit in vocabulary or any(v in lit for v in vocabulary if len(v) > 6) for ln in text for lit in ln.lits)}
            names |= {other for other in body if other not in calls_native and any(calls(other, seed) for seed in set(names))}  # the entry point above a reader
            changed = True
            while changed:
                changed = False
                for name in list(names):
                    for other in body:
                        if other not in names and other not in calls_native and calls(name, other):
                            names.add(other)
                            changed = True
        _LOOKUP_CACHE[lang] = names
    return _LOOKUP_CACHE[lang]


@functools.lru_cache(maxsize=None)
def sdk_error_types(lang: str) -> frozenset:
    """The error types of one SDK, read from all of its templates and generated sources: a file may build what another declares."""
    import decision_syntax

    files = [path for sdk, path in template_files() if sdk == lang] + generated_files(lang)
    return decision_syntax.error_types(lang, [path.read_text(encoding="utf-8", errors="replace") for path in files])


def codec_lines(lang: str, lines: list[Line], spans: list[tuple[str, int, int]], path: str, origin: str = "") -> list[bool]:
    """Per line: is it inside codec scope (see the definition above)?"""
    flags = [False] * len(lines)
    if TYPE_SOURCES[lang].search(path):
        return [True] * len(lines)
    import decision_syntax

    errors = sdk_error_types(lang) | decision_syntax.error_types(lang, ["\n".join(ln.code for ln in lines)])
    # a callable that builds an error value of its own refuses what it was given: it is no converter
    builds_error = re.compile(r"(?:\bnew\s+|&|\breturn\s+(?:[^;]*,\s*)?|\bErr\(\s*)(?:" + "|".join(sorted(errors) or ["(?!x)x"]) + r")\b\s*[({]")
    # the runtime modules: a template itself, or the generated file a template is emitted to (derived, see template_outputs)
    in_module = origin == "template" or path in template_outputs(lang)
    for name, a, b in sorted(spans, key=lambda s: s[2] - s[1], reverse=True):
        body = lines[a:b + 1]
        text = " ".join(ln.code for ln in body)
        header = lines[a].code
        if OBJECT_PROTOCOL[lang].match(name):
            ok = True
        elif in_module:
            params = set(re.findall(r"\b(\w+)\b", header[header.find("("):header.find(")") + 1]))
            returns_argument = any(re.search(r"\breturn\s+(\w+)\s*;?\s*$", ln.code) and re.search(r"\breturn\s+(\w+)", ln.code).group(1) in params
                                   for ln in body)
            # a bool-valued callable is a predicate (a test, not a conversion) unless it hands its argument back (a bool decoder)
            predicate = bool(PREDICATE_RESULT.search(header)) and not returns_argument
            ok = (not BOUNDARY.search(text) and not predicate and not builds_error.search(text) and any(re.search(r"\breturn\b|=>", ln.code) for ln in body))
        else:
            ok = False
        for k in range(a, b + 1):
            flags[k] = ok
    return flags


# A native status, pointer or error value is not data that crosses the boundary: a test of ONE OF THOSE is no validation. The test is
# read by its operand, never by what else stands on the line: `error instanceof Error` probes the error, while
# `typeof value === "string" && !token.cancelled` probes `value` and is a finding.
NATIVE_VALUE = re.compile(r"(?i)^(?:status|ptr|pointer|errno|rc|err|error|exception|handle|token|nullptr)$")
OPERAND_FOLLOWS = re.compile(r"^(?:isinstance|len|typeof|Array\.isArray|IsNullOrEmpty|not)\b")
CHAIN_BEFORE = re.compile(r"([A-Za-z_]\w*(?:\s*(?:\?\.|\.|::|->)\s*[A-Za-z_]\w*|!|\?|\[[^\[\]]*\]|\((?:[^()]|\([^()]*\))*\))*)\s*$")
CHAIN_AFTER = re.compile(r"[\s(!*&]*([A-Za-z_]\w*(?:\s*(?:\?\.|\.|::|->)\s*[A-Za-z_]\w*|!|\?|\[[^\[\]]*\]|\((?:[^()]|\([^()]*\))*\))*)")


def tested_operand(code: str, match: "re.Match[str]") -> str:
    """The expression a VALIDATE test probes: what follows a prefix test (`isinstance(x`, `typeof x`, `len(x)`), else what stands
    before the test (`x instanceof`, `x.(type)`, `x == ""`, `x.is_empty()`)."""
    found = OPERAND_FOLLOWS.match(match.group(0))
    if found:
        after = CHAIN_AFTER.match(code, match.start() + found.end())
        return after.group(1) if after else ""
    before = CHAIN_BEFORE.search(code[:match.start()])
    return before.group(1) if before else ""


def parameter_list(lang: str, header: str) -> set[str]:
    """The names the callable declared on `header` is given: the first word of each parameter in Go, the last in C# and Java, the word
    before the `:` in TypeScript, Python and Rust."""
    start, depth, segments, current = header.find("("), 0, [], ""
    if lang == "go" and header.startswith("func ("):
        start = header.find("(", header.find(")") + 1)
    for ch in header[start + 1:] if start >= 0 else "":
        depth += ch in "<([{"
        depth -= ch in ">)]}"
        if depth < 0:
            break
        if ch == "," and depth == 0:
            segments.append(current)
            current = ""
        else:
            current += ch
    names = set()
    for segment in segments + [current]:
        words = re.findall(r"[A-Za-z_]\w*", segment.split("=")[0].split(":")[0])
        if words:
            names.add(words[0] if lang == "go" else words[-1])
    return names


def probes_native_value(lang: str, code: str, match: "re.Match[str]", callable_lines: "list[Line]") -> bool:
    """Whether the operand of a VALIDATE test is a native status, pointer or error value: the value itself, or one of this object's
    (`error`, `error.details`, `self.status`). A member of another object is data whatever it is called (`options.token`,
    `result.status`), and so is a name of a member of the description that the callable was given or read from such a member."""
    chain = re.sub(r"\((?:[^()]|\([^()]*\))*\)|\[[^\[\]]*\]", "", tested_operand(code, match))
    names = [name for name in re.findall(r"[A-Za-z_]\w*", chain) if name not in ("self", "this", "Self")]
    if not names or not NATIVE_VALUE.match(names[0]):
        return False
    import decision_syntax

    name = names[0]
    if decision_syntax.canon(name) not in decision_syntax.api_members(ROOT) or re.match(r"(?i)err|exception", name) or not callable_lines:
        return True
    read = rf"(?<![\w.]){name}\s*(?::[^=;]*)?:?=(?!=)\s*(?!(?:self|this)\.)[A-Za-z_]\w*(?:\??\.\w+)+\s*;?\s*$"
    return name not in parameter_list(lang, callable_lines[0].code) and not any(re.search(read, ln.code) for ln in callable_lines)


VALIDATE = {
    "python": [r"\bisinstance\(", r"\blen\([^)]*\)\s*(?:==|!=|<|>|<=|>=)\s*\d", r"[!=]=\s*\"\"", r"\bnot\s+\w+\.strip\(\)"],
    "typescript": [r"\btypeof\s+[\w.\[\]]+\s*[!=]==?\s*\"…?\"", r"\binstanceof\b", r"\bArray\.isArray\(", r"[!=]==?\s*\"\"",
                   r"\.length\s*(?:===?|!==?|<|>|<=|>=)\s*\d"],
    "go": [r"\.\(type\)", r"\.\((?:string|bool|float64|int|int64|map\[[^)]*|\[\][^)]*)\)", r"[!=]=\s*\"\"", r"\blen\([^)]*\)\s*(?:==|!=|<|>|<=|>=)\s*\d"],
    "csharp": [r"\bis\s+(?:JsonElement|string|long|double|bool|\{)", r"\.ValueKind\s*(?:==|!=)", r"[!=]=\s*\"\"", r"\bIsNullOrEmpty\(",
               r"\.Length\s*(?:==|!=|<|>|<=|>=)\s*\d", r"\.Count\s*(?:==|!=|<|>|<=|>=)\s*\d"],
    "java": [r"\binstanceof\b", r"(?:\.|::)is(?:Textual|Object|Array|Number|Boolean|IntegralNumber|Missing)\b(?:\(\))?", r"\.isEmpty\(\)", r"\.equals\(\"",
             r"\.length\(\)\s*(?:==|!=|<|>|<=|>=)\s*\d"],
    "rust": [r"\.as_(?:str|object|array|i64|u64|f64|bool)\(\)", r"\.is_(?:string|object|array|number|boolean)\(\)", r"\.is_empty\(\)",
             r"[!=]=\s*\"\"", r"\.len\(\)\s*(?:==|!=|<|>|<=|>=)\s*\d"],
}

VARIANT = [r"(?i)\bguards?\b", r"_GUARD\b", r"\bguarded\b", r"\bholdsGuards\b", r"\bdecodeVariant\b", r"\bdecodeUnion\b", r"\bfirstOf\(",
           r"\bvariantDecoder\b", r"\bpick::<", r"\btry_variants\b", r"\buntagged\b", r"\bonlyKnown\b"]
VARIANT_TEXT = re.compile(r"(?i)(did not match any variant|matches no variant|no variant)")

SAFE_INT = r"\b(?:MAX|MIN)_SAFE_INTEGER\b|\b900719925474099[12][lLuU]*\b|\b2\s*\*\*\s*53\b|\b1n?\s*<<\s*53n?\b|\bMath\.pow\(\s*2\s*,\s*53\s*\)"
REWRITE = {
    "python": [r"\bsorted\(", r"\.sort\(", r"\bzip\(", r"\bdict\.fromkeys\(", r"\breversed\(",
               r"\.is_integer\(", r"\bmath\.(?:floor|ceil|trunc)\(", r"\bint\([^)]+\)\s*[!=]=", r"[!=]=\s*int\(", r"%\s*1(?:\.0)?\s*[!=]=", r"\bDecimal\(", SAFE_INT],
    # a number kind is Rust's answer (`JsonNumber`), never the SDK's: reading the lexeme or the magnitude of a number is a decision
    "typescript": [r"\.sort\(", r"\.slice\(", r"\.splice\(", r"\[\s*\.\.\.new Set\(", r"\.reverse\(",
                   r"\bNumber\.(?:isInteger|isSafeInteger)\b", r"\bisFraction\b", r"\bsource\.(?:includes|indexOf|match|test|search)\(",
                   r"\bMath\.(?:trunc|floor|ceil|round)\(", r"%\s*1\s*[!=]==?\s*0", r"/[^/\n]*(?:\\.|[eE])[^/\n]*/\s*\.(?:test|exec)\(", SAFE_INT],
    "go": [r"\bsort\.\w+\(", r"\bslices\.(?:Sort\w*|Compact\w*|Reverse)\(", r"\bsortedKeys\(",
           r"\.IsInt64\(\)|\.IsUint64\(\)|\.BitLen\(\)|\bstrconv\.(?:Atoi|Parse(?:Int|Uint|Float))\(",
           r"\b(?:strings|bytes)\.ContainsAny\(", r"\b(?:strings|bytes)\.ContainsRune\([^,]+,\s*'c'\)",
           r"\bmath\.(?:Trunc|Floor|Ceil|Mod|Modf)\(", r"\bbig\.NewInt\(", r"\bfloat64\(\s*int64\(", r"\bint64\([^)]+\)\s*[!=]=", SAFE_INT],
    "csharp": [r"\.OrderBy\w*\(", r"\.Distinct\(", r"\.Zip\(", r"\.Sort\(", r"\.Take\(", r"\.Skip\(", r"\bWriteFinite\(",
               r"\bMath\.(?:Truncate|Floor|Ceiling|Round)\(", r"%\s*1[mMdDfF]?\s*[!=]=", r"\.TryGet(?:Int64|Int32|Double|Decimal)\b", r"\bBigInteger\.|\bdecimal\.TryParse", SAFE_INT],
    "java": [r"\.sorted\(", r"\bCollections\.sort\(", r"\.distinct\(\)", r"\.limit\(", r"\.sort\(",
             r"\bMath\.(?:floor|ceil|rint)\(", r"\.(?:isIntegralNumber|canConvertToLong|canConvertToInt)\(", r"%\s*1(?:\.0)?\s*[!=]=", r"\bnew\s+Big(?:Integer|Decimal)\(", SAFE_INT],
    "rust": [r"\.sort\w*\(", r"\.dedup\w*\(", r"\.truncate\(", r"\.zip\(", r"\.retain\(", r"\.reverse\(\)",
             r"\.(?:fract|trunc|floor|ceil|round)\(\)", r"\.(?:is_i64|is_u64|is_f64)\(\)", r"\bi128::from_str\b", r"\.parse::<(?:i64|i128|u64|u128|f64)>\(", SAFE_INT],
}
# A route/handler table the SDK dedupes ("the first of a name wins"), merges ("the later table wins") or reorders is Rust's decision. The
# single-line shapes of each language, and (GUARDED_INSERT) the two-line shape: test that a key is absent, then insert it.
DEDUPE_REORDER = {
    "python": [r"\.setdefault\(", r"\.reverse\(\)"],
    "typescript": [r"\.to(?:Sorted|Reversed)\("],
    "go": [r"\bslices\.Reverse\("],
    "csharp": [r"\.TryAdd\(", r"\.Reverse\(\)", r"\.GetOrAdd\(", r"\.AddOrUpdate\("],
    "java": [r"\.putIfAbsent\(", r"\.computeIfAbsent\(", r"\bCollections\.reverse\(", r"\.merge\("],
    "rust": [r"\.or_insert(?:_with)?\(", r"\.rev\(\)", r"\.entry\("],
}
# A collection with the members that are in ANOTHER collection left out (a list of names Rust defines, a skip list): which members count is Rust's
# decision, so the SDK sends all of them and Rust leaves out what it does not register. Found whichever the list is called and wherever it comes from.
MEMBER_DROP = {
    "python": [r"\bfor\s+[\w, ()]+\s+in\s+[^{}\[\]]*\bif\s+[^{}\[\]]*\bnot\s+in\b", r"\bif\s+[\w.()]+\s+in\s+[\w.()]+\s*:\s*continue\b"],
    "typescript": [r"\.filter\(\s*\(?[\w\s,]*\)?\s*=>\s*!\s*\(?[^;]*?\.(?:includes|has)\("],
    # (Go: a loop that skips the members found in another collection: see GO_SKIP)
    "go": [r"\bslices\.DeleteFunc\(", r"\bif\s+_,\s*\w+\s*:?=\s*[\w.]+\[[^\]]+\]\s*;\s*(?:!\s*)?\w+\s*\{\s*continue\b"],
    "csharp": [r"\.Where\(\s*\(?[\w\s,]*\)?\s*=>\s*!\s*[^;]*?\.Contains\(", r"\.Except\("],
    "java": [r"\.filter\(\s*\(?[\w\s,]*\)?\s*->\s*!\s*[^;]*?\.contains\(", r"\.removeAll\(", r"\.retainAll\("],
    "rust": [r"\.filter\(\s*\|[^|]*\|\s*!\s*[^;]*?\.contains\(", r"\.retain\(\s*\|[^|]*\|\s*!?\s*[^;]*?\.contains\("],
}
GO_SKIP = re.compile(r"\bif\s+!?\s*slices\.Contains\(")
# A drop is excused only by `disjoint: <proof>` bound to the collection dropped from and the list it is dropped by (like a merge): the proof says
# the two sets are the description's, the binding says these are the two on the line.


def member_drop_without_proof(lang: str, lines: "list[Line]", idx: int, span: "tuple[int, int] | None" = None, origin: str = "") -> "str | None":
    """None when line `idx` drops no members found in another collection (or is a drop its `disjoint:` proof binds); else the finding prefix."""
    code = lines[idx].code
    nxt = lines[idx + 1].code.strip() if idx + 1 < len(lines) else ""
    if not (matches_any(tuple(MEMBER_DROP[lang]), code) or (lang == "go" and GO_SKIP.search(code) and re.match(r"continue\b", nxt))):
        return None
    marks = DISJOINT_MARK.findall(statement_comments(lines, idx))
    if not marks:
        return "members dropped by membership in another collection (the SDK sends them all and Rust leaves out what it does not register): "
    proofs = disjoint_proofs()
    failed = [f"{m}: {'unknown proof' if m not in proofs else proofs[m]}" for m in marks if m not in proofs or proofs[m] is not None]
    failed += [f"{m}: this drop is not of the collections the proof is about" for m in marks if m in proofs and proofs[m] is None
               and not disjoint_bound(m, code, statement_literals(lines, idx), function_scope(lines, idx, span), origin == "emitter")]
    return f"disjoint claim not proved ({'; '.join(failed)}): " if failed else None


# A merge of two tables: the later one wins a key both hold. Only a merge the description PROVES disjoint (DISJOINT_PROOFS) is not a decision.
MERGE = {
    "python": [r"\.update\(", r"\|=", r"\bChainMap\(", r"\bdict\(\s*\*\*", r"\{\s*\*\*"],
    "typescript": [r"\bObject\.assign\(", r"\{\s*\.\.\.\s*[\w.]+\s*\}", r"\{\s*\.\.\.\s*[\w.]+\s*,", r"\[\s*\.\.\.[\w.]+\s*,\s*\.\.\.", r"\bnew Map\(\s*\[\s*\.\.\.",
                   r"\.flatMap\("],
    "go": [r"\bmaps\.(?:Insert|Copy)\(", r"\bappend\(\s*[\w.]+\s*,\s*[\w.]+\.\.\.\s*\)", r"\bslices\.Concat\("],
    "csharp": [r"(?<!\bstring)(?<!\bString)\.Concat\(", r"\.Union\(", r"\.UnionWith\(", r"\.AddRange\(", r"\bwith\s*\{"],
    "java": [r"\.putAll\(", r"\.addAll\(", r"\bStream\.concat\("],
    "rust": [r"\.extend\(", r"\.append\(\s*&mut\b"],
}
# A copy loop is a merge written out: the header binds the key of another table, a line within two lines stores under that key.
MERGE_LOOP = {
    "python": r"\bfor\s+(?P<k>\w+)\s*,\s*\w+\s+in\s+[\w.()]+\.items\(\)\s*:",
    "typescript": r"\bfor\s*\(\s*const\s*\[\s*(?P<k>\w+)\s*,\s*\w+\s*\]\s*of\b",
    "go": r"\bfor\s+(?P<k>\w+)\s*,\s*\w+\s*:=\s*range\s+[\w.()]+\s*\{",
    "csharp": r"\bforeach\s*\(\s*var\s*(?:\(\s*(?P<k>\w+)\s*,\s*\w+\s*\)|(?P<kv>\w+))\s+in\b",
    "java": r"\bfor\s*\(\s*(?:final\s+)?(?:var|Map\.Entry<[^>]*>)\s+(?P<k>\w+)\s*:",
    "rust": r"\bfor\s*\(\s*(?P<k>\w+)\s*,\s*\w+\s*\)\s+in\b",
}
# Explicit literal keys are N key assignments written out in the source, not a merge of two tables: `d.update(code=a, details=b)`,
# `Object.assign(d, { code: a, details: b })`, `m.putAll(Map.of("code", a))`, `v.extend([("code", a)])`.
EXPLICIT_KEYS = {
    "python": r"\.update\(\s*(?:\w+\s*=[^=][^,()]*(?:\([^()]*\))?[^,()]*,?\s*)+\)",
    "typescript": r"\bObject\.assign\(\s*[\w.]+\s*,\s*\{(?![^}]*\.\.\.)",
    "java": r"\.putAll\(\s*Map\.of\(",
    "rust": r"\.extend\(\s*\[\s*\(",
}
# line that tests a container for a key and says it is absent -> the container; and the line that inserts into that container
ABSENT_TEST = {
    "python": r"\bnot\s+in\s+(?P<c>[\w.]+)\b|\b(?P<c2>[\w.]+)\.get\([^()]*\)\s+is\s+None",
    "typescript": r"!\s*(?P<c>[\w.]+)\.has\(|!\s*\(\s*[^()]*\bin\s+(?P<c2>[\w.]+)\s*\)",
    "go": r"_\s*,\s*\w+\s*:?=\s*(?P<c>[\w.]+)\[[^\]]+\]\s*;\s*!\w+",
    "csharp": r"!\s*(?P<c>[\w.]+)\.(?:ContainsKey|Contains)\(",
    "java": r"!\s*(?P<c>[\w.]+)\.(?:containsKey|contains)\(",
    "rust": r"!\s*(?P<c>[\w.]+)\.contains(?:_key)?\(",
}
INSERT_INTO = {
    "python": r"{c}\s*\[[^\]]+\]\s*=(?!=)|{c}\.(?:append|add|update|setdefault)\(",
    "typescript": r"{c}\.(?:set|add|push)\(|{c}\[[^\]]+\]\s*=(?!=)",
    "go": r"{c}\[[^\]]+\]\s*=(?!=)|{c}\s*=\s*append\(\s*{c}\b",
    "csharp": r"{c}\[[^\]]+\]\s*=(?!=)|{c}\.(?:Add|TryAdd)\(",
    "java": r"{c}\.(?:put|add)\(",
    "rust": r"{c}\.(?:insert|push)\(",
}
GUARD_WINDOW = 3


PROVEN_MARK = re.compile(r"\bproven:\s*([\w-]+)")
PROVABLE_RULES = {"VALIDATE"}
DISJOINT_MARK = re.compile(r"\bdisjoint:\s*([\w-]+)")
# What each `disjoint: <proof>` is ABOUT: the (target, source) tables of the merges it may excuse, as a pattern of each. A proof shows that two
# particular sets of keys do not overlap; a marker on a merge of any other tables says nothing, so the merge on the marked line must have the target
# (the table merged into) and, after it, the source (the table merged from) the proof is about. Adding a merge to a proof means adding its tables here.
WIRE_ORIGIN = r"\bwire\s*(?::[^=\n]+)?=\s*\{\s*\}"  # the wire form starts empty: its keys are exactly what the statements below add
PLAN_ORIGIN = r"\bplan\s*=\s*_plan\("  # the plan is the type's own, read from its class
# A binding is (target pattern, source pattern, string literals the statement must show, origins). `origins` names where each variable the binding
# is about comes from: variable -> a pattern that must match in the SAME function, above the statement (its parameter list, or the assignment/loop that
# introduces it). The proof is about key sets with a known origin (the request layer, the declared fields, the type's own keys); a line that merely
# shares a variable name with that table, in a function that never takes the variable from there, is a different collection and is not covered.
# (An emitter's fragment shows no function: the origins are judged in the generated code, where the function is.)
DISJOINT_BINDINGS = {
    # `layer.extend(row?...)`: one option row into the request layer (the rows of a call name keys no other source of the request names)
    "request-keys": [(r"layer", r"\brow\b", (), {"layer": r"\blayer\s*:\s*&mut\s+(?:serde_json::)?Map<", "row": r"\bfor\s+row\s+in\s+rows\b",
                                                    "rows": r"\brows\s*:\s*impl\s+IntoIterator<Item\s*=\s*Row>"})],
    # the wire form of a value: the declared fields (`plan.fields`), the extras the type does not declare and the kept unknown members
    "struct-keys": [(r"wire", r"\b_extra_members\(", (), {"wire": WIRE_ORIGIN, "plan": PLAN_ORIGIN, "obj": r"\bdef\s+\w+\(\s*obj\b"}),
                    (r"wire", r'\bgetattr\(obj,\s*"…"', ("_kept",), {"wire": WIRE_ORIGIN, "obj": r"\bdef\s+\w+\(\s*obj\b"}),
                    (r"wire", r"\bplan\.fields\b", (), {"wire": WIRE_ORIGIN, "plan": PLAN_ORIGIN}),
                    (r"aside\.extras", r"\bextra\(", (), {"aside": r"\bBeside\s+aside\s*=\s*beside\(", "known": r"\bSet<String>\s+known\b"}),
                    # the extras of a decoded value: the members of the data that the type does not declare
                    (r"data", r"\bnot in plan\.keys\b", (), {"data": r"\bdata\s*:\s*dict\[", "plan": r"\bplan\s*:\s*_Plan\b"}),
                    (r"node", r"\.filter\(\s*entry\s*->\s*!\s*known\.contains\(", (), {"node": r"\bJsonNode\s+node\b", "known": r"\bSet<String>\s+known\b"}),
                    (None, r"\.filter\(\s*\|\(key, _\)\|\s*!\s*\[[^\]]*\]\.contains\(", (), {"raw": r"\blet\s+raw\s*=\s*Json::deserialize\("})],
    # the members a class only holds (carried into its methods, or a host function) are not members of its creator's request: they are left out of it
    "held-members": [(r"self\._members", r"\bnot in\b", (), {"self": r"\bdef\s+\w+\(\s*self\b"}),
                     (r"members", r"\bname not in functions\b", (), {"members": r"\bmembers\s*:\s*dict\[", "functions": r"\bfunctions\s*:\s*tuple\["})],
    # the routes of the served primitives and the routes of the reserved callbacks
    "reserved-names": [(r"routes", r"\bcallback_routes\(", (), {"routes": r"\broutes\s*=\s*primitive_routes\(", "members": r"\bmembers\s*=\s*\{"})],
    # the top-level members of an open request and the objects nested under a wire parent
    "nested-parents": [(r"request", r"\bnested_requests\(", (), {"request": r"\brequest\s*=\s*wire_members\(", "nested": r"\bnested\s*:\s*dict\[", "members": r"\bmembers\s*:\s*dict\["}),
                       (r"members", r"\bname not in nested\b", (), {"nested": r"\bnested\s*:\s*dict\[", "members": r"\bmembers\s*:\s*dict\["})],
}
# The indexed get-or-create (`request[parent] ??= {}`) a proof is about: the pattern of its whole target.
# (a literal parent reaches the check with its text blanked to `…`, as every string literal does; an emitter's placeholder is `{}`)
DISJOINT_SLOTS = {"nested-parents": [(r"request\[(?:parent|\"…\"|'…'|\{\})\]", {"request": r"\brequest\s*:\s*JsonObject\b", "parent": r"\bparent\s*:\s*string\b"})]}


def origins_hold(origins: "dict[str, str]", scope: "str | None", fragment: bool) -> bool:
    """True when every variable of a binding comes from where the binding says, in the function around the statement (`scope`: that function's
    code up to and including the statement). An emitter's fragment (`fragment`) shows no function and is judged in the generated code."""
    if fragment:
        return True
    return scope is not None and all(re.search(pattern, scope) for pattern in origins.values())


def disjoint_bound(proof: str, code: str, literals: "list[str] | None" = None, scope: "str | None" = None, fragment: bool = False) -> bool:
    """True when the merge `code` is one of the merges `proof` is about: its target, then its source, as DISJOINT_BINDINGS names them (and, when
    a binding names string literals, those literals are on the statement: the code shows a literal blanked), and the variables of the binding
    come from where it says in the same function (`origins`)."""
    for target, source, named, origins in DISJOINT_BINDINGS.get(proof, []):
        found = re.search(r"(?<![\w.])" + target + r"(?![\w])", code) if target is not None else re.match(r"", code)
        if found and re.search(source, code[found.end():]) and all(name in (literals or []) for name in named) and origins_hold(origins, scope, fragment):
            return True
    return False


def disjoint_slot_bound(proof: str, target: str, scope: "str | None" = None, fragment: bool = False) -> bool:
    """True when the target of an indexed get-or-create is the slot `proof` is about, and its variables come from where the proof says."""
    return any(re.search(r"(?<![\w.])" + pattern + r"\s*$", target) and origins_hold(origins, scope, fragment) for pattern, origins in DISJOINT_SLOTS.get(proof, []))


def function_scope(lines: "list[Line]", idx: int, span: "tuple[int, int] | None") -> "str | None":
    """The code of the function around line `idx` (its header to the statement, where every variable the statement reads is introduced)."""
    if span is None:
        return None
    return "\n".join(ln.code for ln in lines[span[0]:idx + 1])


def serde_deserialize_lines(lines: "list[Line]") -> "list[bool]":
    """Per line: inside the body of `impl<'de> Deserialize<'de> for T { ... }` (Rust)."""
    flags = [False] * len(lines)
    depth, start = 0, None
    for i, ln in enumerate(lines):
        if start is None:
            if re.match(r"\s*impl\s*<\s*'de\s*>\s*(?:serde::)?Deserialize\s*<\s*'de\s*>\s+for\s+\w+", ln.code):
                start, depth = i, 0
            else:
                continue
        flags[i] = True
        depth += ln.code.count("{") - ln.code.count("}")
        if depth <= 0 and "{" in "".join(l.code for l in lines[start:i + 1]):
            start = None
    return flags


def statement_literals(lines: "list[Line]", idx: int) -> "list[str]":
    """The string literals of the statement line `idx` is part of (same span as statement_comments): the member names a read names."""
    out = list(lines[idx].lits)
    for k in range(idx - 1, max(-1, idx - 12), -1):
        code = lines[k].code.strip()
        if code and code[-1] in ";{}":
            break
        out += lines[k].lits
    return out


def statement_comments(lines: "list[Line]", idx: int) -> str:
    """The comments that belong to the statement line `idx` is part of: on the line itself, and on every line above it back to the end of the
    previous statement (a formatter may split one statement over several lines, so a marker sits above its first line)."""
    text = lines[idx].comment
    for k in range(idx - 1, max(-1, idx - 12), -1):
        code = lines[k].code.strip()
        if code and code[-1] in ";{}":
            break
        text += " " + lines[k].comment
    return text


def merge_without_proof(lang: str, lines: "list[Line]", idx: int, origin: str = "", in_deserialize: "list[bool] | None" = None,
                        span: "tuple[int, int] | None" = None) -> "str | None":
    """None when line `idx` is no merge of two tables, or is one the description proves disjoint; otherwise a prefix for the finding.
    A merge is excused only by `disjoint: <proof>` in a comment on the line or the line above, where <proof> is one of DISJOINT_PROOFS and
    holds NOW (it is recomputed from api.json / the Rust source on every run): the claim is checked, never trusted."""
    code = lines[idx].code
    loop = re.search(MERGE_LOOP[lang], code)
    key = None if not loop else (loop.groupdict().get("k") or (loop.groupdict().get("kv") or "") + ".Key")
    copies = bool(loop) and any(re.search(r"[\w.\])]\s*\[\s*" + re.escape(key) + r"\s*\]\s*=(?!=)|\.(?:put|set|insert)\(\s*" + re.escape(key) + r"\b", ln.code)
                                for ln in lines[idx + 1:idx + 3])
    if not copies and not matches_any(tuple(MERGE[lang]), code):
        return None
    explicit = EXPLICIT_KEYS.get(lang)
    if explicit and re.search(explicit, code):
        return None
    # a serde `Deserialize` impl builds the value from the raw JSON: filling a member of the value under construction is the decoder's own step.
    # Only a statement `value.<member>.extend(` inside a real `impl<'de> Deserialize<'de> for T` counts (an emitter's fragment cannot show its
    # impl header; it is judged in the generated code, where the header is).
    if lang == "rust" and re.match(r"\s*value\.\w+\.extend\(", code) and (origin == "emitter" or (in_deserialize and in_deserialize[idx])):
        return None
    marks = DISJOINT_MARK.findall(statement_comments(lines, idx))
    if not marks:
        return ""
    proofs = disjoint_proofs()
    failed = [f"{m}: {'unknown proof' if m not in proofs else proofs[m]}" for m in marks if m not in proofs or proofs[m] is not None]
    failed += [f"{m}: this merge is not of the tables the proof is about" for m in marks if m in proofs and proofs[m] is None and not disjoint_bound(m, code, statement_literals(lines, idx), function_scope(lines, idx, span), origin == "emitter")]
    return f"disjoint claim not proved ({'; '.join(failed)}): " if failed else None


_PROOFS: dict = {}
# proof id -> the member names the proof covers (a proof listed here excuses a read only when every member the statement names is in the set)
PROOF_FIELDS: dict = {}


# The callback each member `proven: callback-args` may read belongs to (host-callbacks.json): the request of the callback, or the arguments of the notice.
CALLBACK_OF = {"subagent_name": "callbacks.host_subagent", "hook": "callbacks.host_persistence", "id": "notices.cancel"}
# Where a callback's arguments enter a function: the parameter the statement reads them from.
CALLBACK_ARGS_PARAMETER = r"\bargs\s*:"


def receivers_bound(proof: str, lines: "list[Line]", idx: int, span: "tuple[int, int] | None", origin: str = "") -> bool:
    """A proof that names a receiver excuses a read only when the read is OF that receiver. `proven: callback-args` is about the members of what Rust
    sent to ONE callback: every `x["member"]` of the marked statement must read from the callback-arguments variable of the function (its `args`
    parameter, or the variable a closure binds from it in the same statement), and the members read must all belong to one callback of the contract.
    An unrelated object that carries a key of the same name (`config["hook"]`) is not covered."""
    if proof != "callback-args":
        return True
    start = idx
    for k in range(idx - 1, max(-1, idx - 12), -1):
        code = lines[k].code.strip()
        if code and code[-1] in ";{}":
            break
        start = k
    statement = " ".join(ln.code for ln in lines[start:idx + 1])
    bound: set[str] = set()
    scope = function_scope(lines, idx, span)
    if origin == "emitter" or (scope is not None and re.search(CALLBACK_ARGS_PARAMETER, scope.split("{", 1)[0])):
        bound.add("args")
    for closure in re.finditer(r"\|\s*(\w+)\s*\|", statement):  # a closure parameter fed by the arguments earlier in the statement
        if "args" in bound and re.search(r"(?<![\w.])args\b", statement[:closure.start()]):
            bound.add(closure.group(1))
    reads = re.findall(r"(?<![\w.])(\w+)\s*\[\s*\"…\"\s*\]", statement)
    owners = {CALLBACK_OF.get(name) for name in statement_literals(lines, idx)}
    return bool(reads) and set(reads) <= bound and len(owners) == 1 and None not in owners


def proof_covers(proof: str, literals: "list[str]") -> bool:
    """A proof that names members excuses a statement only when it names at least one literal member and every one is a member the proof verified
    against the contract (a read of an unlisted member, or by a computed name, is judged on its own)."""
    disjoint_proofs()
    if proof not in PROOF_FIELDS:
        return True
    return bool(literals) and set(literals) <= PROOF_FIELDS[proof]


def disjoint_proofs() -> dict:
    """proof id -> None when it holds, else why it does not. Each is computed from the description or the Rust source."""
    if _PROOFS:
        return _PROOFS
    import json as _json
    api = _json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
    calls = [m for c in api["classes"].values() for key in ("methods", "internal_methods") for m in c.get(key, [])]
    overlaps = []
    for m in calls:
        sets = {"carried": {x["key"] for x in m.get("carried", [])}, "options": {o["key"] for o in m["options"]["members"]},
                "params": {p["key"] for p in m["params"] if p["kind"] == "member"}, "fixed": set(m["call"].get("fixed", {})),
                "handle": {m["call"]["handle_field"]} if m["call"].get("handle_field") and not m.get("static") else set()}
        names = list(sets)
        overlaps += [f"{m['name']}: {a}/{b} {sorted(sets[a] & sets[b])}" for i, a in enumerate(names) for b in names[i + 1:] if sets[a] & sets[b]]
    _PROOFS["request-keys"] = None if not overlaps else f"{len(overlaps)} method(s) write one key from two sources, e.g. {overlaps[0]}"
    clashes = []
    for name, c in api["classes"].items():
        top = {m.get("key") for m in c["members"] if not m.get("wire_parent") and m.get("key")}
        clashes += [f"{name}.{parent}" for parent in {m["wire_parent"] for m in c["members"] if m.get("wire_parent")} & top]
    _PROOFS["nested-parents"] = None if not clashes else f"a wire parent is also a top-level member key: {clashes[:3]}"
    callbacks = {h["callback"] for h in _collect(api["classes"]["Agent"], "host") if isinstance(h, dict) and h.get("callback")}
    core = (ROOT / "crates/ish-core/src/ffi.rs").read_text(encoding="utf-8")
    refuses = "RESERVED_TOOL_PREFIX" in core and "starts_with(RESERVED_TOOL_PREFIX)" in core
    outside = sorted(c for c in callbacks if not c.startswith("__ish_"))
    _PROOFS["reserved-names"] = (None if refuses and not outside and callbacks else
                                 f"Rust does not refuse host tool names beginning '__ish_' (validate_unique_tool_names)" if not refuses else
                                 f"callback names outside the reserved prefix: {outside}" if outside else "the Agent declares no callbacks")
    split = [f"{n}: {sorted(keys)}" for n, t in api["types"].items() if t["kind"] == "struct"
             for keys in [{f["key"] for f in t["fields"] if f.get("filled")} & {f["key"] for f in t["fields"] if not f.get("filled")}] if keys]
    contract = _json.loads((ROOT / "crates/ish-core/schemas/host-callbacks.json").read_text(encoding="utf-8"))
    try:
        reads = {"subagent_name": contract["callbacks"]["host_subagent"]["request_schema"]["properties"]["subagent_name"]["type"] == "string",
                 "hook": contract["callbacks"]["host_persistence"]["request_schema"]["properties"]["hook"]["type"] == "string",
                 "id": str(contract["notices"]["cancel"]["args"]["id"]).startswith("integer")}
    except (KeyError, TypeError):
        reads = {}
    bad = sorted(name for name in ("subagent_name", "hook", "id") if not reads.get(name))
    PROOF_FIELDS["callback-args"] = {name for name in ("subagent_name", "hook", "id") if reads.get(name)}
    _PROOFS["callback-args"] = None if not bad else f"host-callbacks.json does not define these members of a Rust-sent message with the type read: {bad}"
    held = [f"{n}.{m['name']}" for n, c in api["classes"].items() if c.get("creator", {}).get("kind") == "operation" and c["creator"].get("request")
            for m in c["members"] if (m.get("carried_only") or (m.get("host") or {}).get("kind") == "function")
            and any(f["key"] == (m.get("key") or m["name"]) for f in api["types"][c["creator"]["request"]]["fields"])]
    _PROOFS["held-members"] = None if not held else f"a member the class only holds (carried, or a host function) is a member of its creator's request: {held[:3]}"
    _PROOFS["struct-keys"] = None if not split else f"a filled key is also a schema key: {split[:3]}"
    return _PROOFS


def _collect(node, key):
    """Every value stored under `key` anywhere in `node`, flattened when it is a list."""
    found = []
    if isinstance(node, dict):
        for k, v in node.items():
            if k == key:
                found += v if isinstance(v, list) else [v]
            found += _collect(v, key)
    elif isinstance(node, list):
        for v in node:
            found += _collect(v, key)
    return found


# A slot initialised unless it already holds a value (`x ??= v`, `get_or_insert_with`, `if (x == null) { x = v }`) is a first-wins pick. It is
# no decision when the value is made from nothing: a process or handle resource (a lazy singleton, a memoised promise). It stays a finding
# when the value is read from another source (`root ??= answer.root`: a member given vs a member answered), and an INDEXED slot
# (`request[parent] ??= {}`, a get-or-create of a table entry) needs the `nested-parents` proof that no entry is also a top-level key.
SLOT_INIT = {
    "python": [],
    "go": [],
    "java": [],
    "typescript": [r"\?\?="],
    "csharp": [r"\?\?="],
    "rust": [r"\.get_or_insert(?:_with)?\(", r"\.get_or_init\("],
}
SLOT_GUARD = {
    "python": r"\bif\s+(?P<t>[\w.]+)\s+is\s+None\s*:",
    "typescript": r"\bif\s*\(\s*(?P<t>[\w.!]+)\s*(?:===|==)\s*(?:undefined|null)\s*\)",
    "go": r"\bif\s+(?:len\()?(?P<t>[\w.]+)\)?\s*==\s*(?:nil\b|\"\"|0\b)\s*\{",
    "csharp": r"\bif\s*\(\s*(?P<t>[\w.]+)\s*==\s*null\s*\)",
    "java": r"\bif\s*\(\s*(?P<t>[\w.]+)\s*==\s*null\s*\)",
    "rust": r"\bif\s+(?P<t>[\w.]+)\.is_none\(\)",
}
# The same guard turned round: the kept value is returned early, and what follows fills the slot.
KEPT_GUARD = {
    "python": r"\bif\s+(?P<t>[\w.]+)\s+is\s+not\s+None\s*:\s*return\s+(?P=t)\b",
    "typescript": r"\bif\s*\(\s*(?P<t>[\w.!]+)\s*!==?\s*(?:undefined|null)\s*\)\s*\{?\s*return\s+(?P=t)\b",
    "go": r"\bif\s+(?:len\()?(?P<t>[\w.]+)\)?\s*(?:!=|>)\s*(?:nil\b|\"\"|0\b)\s*\{\s*return\s+(?P=t)\b",
    "csharp": r"\bif\s*\(\s*(?P<t>[\w.]+)\s*!=\s*null\s*\)\s*\{?\s*return\s+(?P=t)\b",
    "java": r"\bif\s*\(\s*(?P<t>[\w.]+)\s*!=\s*null\s*\)\s*\{?\s*return\s+(?P=t)\b",
    "rust": r"\bif\s+let\s+Some\(\w+\)\s*=\s*&?(?P<t>[\w.]+)\s*\{\s*return\b",
}
EMPTY_VALUE = re.compile(r"^(?:\{\s*\}|\[\s*\]|\"\"|0|false|true|null|nil|None|undefined|&?[A-Z]\w*\{\s*\}|map\[[^\]]+\][\w.*\[\]{}()]*\{\s*\}|\[\]\*?[\w.]+\{\s*\})$")
# a read of a member of another object; the process environment is a resource of the process, not a data source of the SDK
FIELD_READ = re.compile(r"(?<![\w.])(?!(?:os\.environ|process\.env)\b)[A-Za-z_]\w*\??\.[A-Za-z_]\w*\b(?!\s*[(<])")
CALL_HEAD = re.compile(r"^(?:await\s+|Some\(\s*|Box::pin\(\s*|&\s*)*(?P<new>new\s+)?(?P<callee>[\w.:!?<>{}]+?)\s*\(")


def balanced_args(text: str) -> "str | None":
    """The text inside the first parenthesis of `text` (up to its match), or None when it is not closed on this line."""
    start = text.find("(")
    depth = 0
    for i in range(start, len(text)):
        depth += (text[i] == "(") - (text[i] == ")")
        if depth == 0:
            return text[start + 1:i]
    return None


def member_target(target: str) -> bool:
    """Whether the slot written is a member of the description (`request.max_turns`, `o.MaxTurns`, `this.maxTurns`)."""
    found = re.search(r"(\w+)\s*$", target)
    if not found:
        return False
    import decision_syntax

    return decision_syntax.canon(found.group(1)) in decision_syntax.api_members(ROOT)


def made_from_nothing(rhs: str, target: str = "", lines: "list[Line] | None" = None, idx: int = 0) -> bool:
    """True for a value built from no data source: an empty literal, a constructor whose arguments read no member, or a call with no argument."""
    rhs = rhs.strip().rstrip(";").strip()
    if not rhs:
        return False
    if target and member_target(target):
        return False  # a member of the description holds what the caller gave or Rust answered: a value the SDK makes for it is a default
    if EMPTY_VALUE.match(rhs):
        return True
    head = CALL_HEAD.match(rhs)
    if not head:
        return False
    args = balanced_args(rhs[head.end() - 1:])
    if args is None or FIELD_READ.search(args):
        return False
    callee = head.group("callee").split("::")[-1].split(".")[-1].rstrip("!?")
    constructor = bool(head.group("new")) or callee[:1].isupper() or callee in ("new", "default", "make", "from_nothing")
    if constructor:
        return True
    callee_text = head.group("callee")
    owner = target.split(".")[0].lstrip("*&") if target else ""
    # a call with no argument is a factory unless it is a getter on another object (`answer.root()`); a method of the slot's own
    # object (`c.token = c.mint()`, `this.pending ??= this.create()`) is not another source
    return not args.strip() and ("." not in callee_text or callee_text.split(".")[0] in ("this", "self", owner))


def slot_init_without_proof(lang: str, lines: "list[Line]", idx: int, span: "tuple[int, int] | None" = None, origin: str = "") -> "str | None":
    """None when line `idx` initialises no slot, or one made from nothing (or an indexed one proved by `nested-parents`); else the finding prefix."""
    code = lines[idx].code
    rhs = target = None
    for pattern in SLOT_INIT.get(lang, []):
        m = re.search(pattern, code)
        if m:
            target, rhs = code[:m.start()], code[m.end():]
            if re.match(r"\s*\(\s*\(\s*\)\s*=>\s*\{\s*$", rhs):  # an immediately invoked zero-parameter arrow: its body is the value
                body = [ln.code for ln in lines[idx + 1:idx + 25]]
                end = next((i for i, ln in enumerate(body) if re.match(r"^\s*\}\s*\)\s*\(\s*\)", ln)), len(body))
                return None if not FIELD_READ.search(" ".join(body[:end])) else ""
            if rhs.lstrip().startswith("|"):  # a Rust closure: its body is the value
                rhs = re.sub(r"^\s*\|[^|]*\|\s*", "", rhs)
                if rhs.strip() in ("", "{"):
                    body = [ln.code for ln in lines[idx + 1:idx + 9]]
                    end = next((i for i, ln in enumerate(body) if re.match(r"^\s*\}\s*\)", ln)), len(body))
                    inner = " ".join(body[:end])
                    return None if not FIELD_READ.search(inner) else ""
            break
    else:
        joined = code + " " + (lines[idx + 1].code.strip() if idx + 1 < len(lines) else "")
        m = re.search(SLOT_GUARD.get(lang, r"(?!x)x"), code) or (re.search(KEPT_GUARD[lang], joined) if lang in KEPT_GUARD and re.search(r"\bif\b", code) else None)
        if not m:
            return None
        t = re.escape(m.group("t"))
        local = re.compile(rf"(?<![\w.]){t}(?:\s*,\s*\w+)*\s*:=|\b(?:var|let|const)\s+(?:mut\s+)?{t}\b|,\s*{t}\s*:=")
        if m.re.pattern == KEPT_GUARD.get(lang) and any(local.search(ln.code) for ln in lines[span[0] if span else max(0, idx - GUARD_WINDOW):idx]):
            return None
        assign = re.compile(r"(?<![\w.])\*?" + t + r"\s*:?=(?!=)\s*(?P<v>[^;]*)")
        found = next((assign.search(ln.code) for ln in lines[idx:idx + 1 + GUARD_WINDOW] if assign.search(ln.code)), None)
        if not found:
            return None
        target, rhs = m.group("t"), found.group("v")
    if target.rstrip().endswith("]"):
        marks = DISJOINT_MARK.findall(statement_comments(lines, idx))
        bound = disjoint_slot_bound("nested-parents", target.rstrip(), function_scope(lines, idx, span), origin == "emitter")
        if "nested-parents" in marks and disjoint_proofs().get("nested-parents") is None and bound:
            return None
        why = ("not the slot the proof is about" if not bound else disjoint_proofs().get("nested-parents")) if "nested-parents" in marks \
            else "no `disjoint: nested-parents` on an indexed get-or-create"
        return f"indexed slot ({why}): "
    return None if made_from_nothing(rhs, target, lines, idx) else ""



def complementary_filter(lang: str, lines: "list[Line]", idx: int, window: "tuple[int, int] | None" = None) -> bool:
    """A filter on `row.0` next to one on `!row.0` (within three lines) splits a collection in two: nothing is dropped."""
    m = re.search(r"\.filter\(\s*\|[^|]*\|\s*(?P<neg>!?)\s*(?P<expr>[\w.]+)\s*\)", lines[idx].code) if lang == "rust" else None
    if not m:
        return False
    other = r"\.filter\(\s*\|[^|]*\|\s*" + ("" if m["neg"] else "!") + r"\s*" + re.escape(m["expr"]) + r"\s*\)"
    lo, hi = window if window else (max(0, idx - 3), idx + 3)
    return any(re.search(other, lines[k].code) for k in range(lo, min(hi, len(lines) - 1) + 1) if k != idx)


def guarded_insert(lang: str, lines: "list[Line]", idx: int) -> bool:
    """`idx` tests that a key is absent from a container and one of the next lines inserts into that same container: a first-wins dedupe."""
    m = re.search(ABSENT_TEST[lang], lines[idx].code)
    if not m:
        return False
    container = next((g for g in m.groups() if g), None)
    if not container:
        return False
    insert = re.compile(INSERT_INTO[lang].replace("{c}", re.escape(container)))
    return any(insert.search(ln.code) for ln in lines[idx:idx + 1 + GUARD_WINDOW])


# Members dropped because the value is falsy, not because the description says the member is absent: `0`, `False` and `""` go with the empty list.
TRUTHY_DROP = {
    "python": [r"\bfilter\(\s*None\b", r"\bfor\s+[\w, ()]+\s+in\s+[^{}\[\]]*\bif\s+(?:not\s+)?\w+\s*[}\]]", r"\bif\s+not\s+\w+\s*:\s*(?:continue|del\b)"],
    "typescript": [r"\.filter\(\s*Boolean\s*\)", r"\.filter\(\s*\(?\s*\[?[\w\s,]*\]?\s*\)?\s*=>\s*!{0,2}\w+\s*\)"],
    "go": [r"\bif\s+len\(\w+\)\s*==\s*0\s*\{\s*(?:continue|delete\()", r"\bif\s+\w+\s*==\s*(?:\"…?\"|0|false)\s*\{\s*continue"],
    "csharp": [r"\.Where\(\s*\(?\w+\)?\s*=>\s*!?\s*string\.IsNullOrEmpty\(", r"\.Where\(\s*\w+\s*=>\s*\w+\.Value\s*(?:!=\s*null|\.Count\s*>\s*0)"],
    "java": [r"\.removeIf\(", r"\.filter\(\s*\w+\s*->\s*!?\s*\w+\.(?:isEmpty|isBlank)\(\)", r"\.filter\(\s*Objects::nonNull\s*\)", r"\.filter\(\s*\w+\s*->\s*!?\s*\w+\.getValue\(\)(?:\.(?:isEmpty|isBlank)\(\))?\s*\)"],
    "rust": [r"\.filter\(\s*\|[^|]*\|\s*!?\w+(?:\.[01])?\s*\)", r"\.retain\(\s*\|[^|]*\|\s*!?\w+(?:\.[01])?\s*\)", r"\.filter\(\s*\|[^|]*\|\s*!\s*\w+(?:\.[01])?\.is_empty\(\)"],
}

STRING_SEARCH_CALL = re.compile(
    r"(?:\.(?:includes|indexOf|lastIndexOf|search|match|find|index|count|contains|Contains|IndexOf|matches|startsWith|endsWith)\("
    r"|\b(?:strings|bytes)\.(?:Contains|ContainsAny|Index)\(|\bnew\s+RegExp\(|\bre\.(?:search|match|fullmatch)\(|\bRegex\.IsMatch\(|\"…\"\s+in\b|\bin\s+\"…\")"
)
NUMBER_LEXEME_LIT = re.compile(r"^(?:\.|[eE]|\.[eE]|[eE]\.|\[[^\]]*[.eE][^\]]*\]|\\\.|[.eE]{2,})$")
WIDE_INT_CALL = {
    "typescript": re.compile(r"\bBigInt\("),
    "go": re.compile(r"\bnew\s*\(\s*big\.Int\s*\)\s*\.SetString\("),
}
JSON_NUMBER_CALL = re.compile(r"(?i)\b(?:ish_ffi_union_variant|union_?variant|union_?answer|native_union_answer)\b")

# A declaration of a callable (`fn retry_attempts(mut self, ..)`, `def retry_policy(`, `func (x) RetryPolicy(`, a typed Java/C# method header): a
# setter or an operation facade that just stores/forwards a value is not a retry decision. The decision is the loop, sleep or clock around it,
# which the other POLICY patterns flag wherever it is written.
CALLABLE_DECLARATION = re.compile(r"^\s*(?:(?:pub(?:\([^)]*\))?|public|private|protected|internal|static|async|override|virtual|final|abstract|unsafe|const|extern\s+\"C\")\s+)*"
                                  r"(?:(?:fn|def|func|function)\s+(?:\([^)]*\)\s*)?|[\w<>\[\]?,.]+\s+)\w+\s*(?:<[^>]*>)?\(")
NAME_CALL_POLICY = r"(?i)\b(?:retry|backoff)\w*\s*\("
# What a callable DOES decides whether it is a decision: one that branches, loops, matches, selects with `?:` or ends in a comparison
# chooses between values, so it is one whatever it is called; a body that only stores or forwards its arguments does not.
DECIDES = re.compile(r"\b(?:if|else|elif|for|while|loop|match|switch|case|when|unless|try|catch|except|guard)\b|[^?]\?[^?:.\n][^:\n]*:|\bmin\(|\bmax\(|\bclamp\(|\bsaturating_\w+\(|&&|\|\||\band\b|\bor\b")


def decides(lines: "list[Line]", a: int, b: int) -> bool:
    """True when the callable spanning lines a..b (its declaration line a excluded) has a body that chooses: see DECIDES."""
    head = lines[a].code.split("{", 1)[1] if "{" in lines[a].code else ""  # a one-line body sits on the declaration line
    return bool(DECIDES.search(head)) or any(DECIDES.search(ln.code) for ln in lines[a + 1:b + 1])

POLICY = [r"\b(?:time\.sleep|asyncio\.sleep|Thread\.sleep|Task\.Delay|setTimeout|setInterval|time\.Sleep|tokio::time::sleep|thread::sleep)\b",
          r"(?i)\b(?:for|while)\b[^\n]*\b(?:retr(?:y|ies)|backoff|attempts?)\b", r"(?i)\btimeout\w*\s*[:=(,]\s*[1-9]\d*", r"\bmaxsize\s*=\s*\d", r"\bmake\(\s*chan\s+[^,)]+,\s*(?:[2-9]|\d{2,})",
          r"\bnew\s+(?:ArrayBlockingQueue|LinkedBlockingQueue)\w*(?:<[^>]*>)?\(\s*\d", r"\bChannel\.CreateBounded\b", r"\b(?:sync_channel|channel)\(\s*[1-9]\d*\s*\)",
          r"\.size\s*>\s*\d{2,}", r"\blen\([^)]*\)\s*>\s*\d{2,}", r"\bMaxDepth\s*=\s*\d+", r"\bmax_depth\s*=\s*\d+"]

NATIVE_CALL = {
    "python": r"\bnative_library\(\)|\.ish_ffi_|\bish_ffi_\w+\(",
    "typescript": r"\.ish_ffi_\w+\(|\bnative\.ish_ffi|\bnative\[",
    "go": r"\bnative\.Loaded\(\)|\bC\.ish_|\.ish_ffi_",
    "csharp": r"\bLibrary\.\w+\(|\bNative\.\w+\(|\bish_ffi_\w+\(",
    "java": r"\binvoke\(|\blib\.\w+\(|\bnative\.\w+\(",
    "rust": r"\bish_core::ffi::",
}
OWN_RAISE = {
    "python": r"\braise\b",
    "typescript": r"\bthrow\b",
    "go": r"\berrors\.New\(|\bfmt\.Errorf\(|\bpanic\(|\bfromEnvelope\(",
    "csharp": r"\bthrow\b|\bErrors\.(?:Fail|Host)\b",
    "java": r"\bthrow\b",
    "rust": r"\bErr\(|\bError::\w+\(",
}
NEW_ERROR = {  # an error the callable builds itself (not a re-raise of a caught or enveloped one)
    "python": r"\braise\s+[A-Za-z_][\w.]*\(",
    "typescript": r"\bthrow\s+(?:new\s+)?[A-Za-z_][\w.]*\(",
    "go": r"\berrors\.New\(|\bfmt\.Errorf\(|\bpanic\(|\bfromEnvelope\(\s*\"",
    "csharp": r"\bthrow\s+new\b|\bErrors\.(?:Fail|Host)\b",
    "java": r"\bthrow\s+new\b|\b(?:HostErrors\.raise|Ish\.require)\(",
    "rust": r"\bError::[a-z_]+\(|\bErr\(\s*Error::",
}
RUST_ENVELOPE_ONLY = re.compile(r"(?i)\benvelope\b|\bcause\b|\bfrom_envelope\b|\bfromEnvelope\(\s*envelope|\bFromEnvelope\b|\bErr\(\s*e\s*\)|\bErr\(\s*error\s*\)")


HOST_STATE_REQUIRE = r"(?<![\w.:])(?:Ish\.|_kernel\.|(?:crate::)?runtime::)?(?P<asked>require|requireState|require_state)\("
# The states a host finds with its own language's mechanics (a failed blocking task,
# an entry point its library table lacks): it may ask Rust to word those. Every other state of the core's table is Rust's to
# find, so an SDK that names one decided it (`not_registered`: Rust picks the handler and answers the failure itself).
HOST_OBSERVED_STATES = frozenset({("blocking task", "failed"), ("open_entry", "unknown")})
HOST_STATES = frozenset(re.findall(r'state: "(\w+)"', (ROOT / "crates/ish-core/src/ffi/host_argument_checks.rs").read_text(encoding="utf-8")))
STATE_ASK = re.compile(r"(?i)(?<!\w)(?:require(?:_?state|request)?|refuse)\s*(?:<[^<>()]*>)?\s*\(")
def asks_an_observed_state(line: "Line") -> bool:
    """Whether every state question of the line names, as its first two arguments, a subject and state the host finds itself."""
    asked = [m for m in STATE_ASK.finditer(line.code)]

    def pair(m: "re.Match[str]") -> "tuple[str, ...]":
        first = line.code[:m.end()].count('"…"')
        return tuple(line.lits[first:first + 2]) if re.match(r'\s*"…"\s*,\s*"…"', line.code[m.end():]) else ()

    return bool(asked) and all(pair(m) in HOST_OBSERVED_STATES for m in asked)


def stands_at_an_observed_failure(lang: str, lines: "list[Line]", line: "Line") -> bool:
    """Whether the question of `line` is asked where its failure is handled, by the syntax tree: the two literals alone say nothing."""
    import decision_syntax

    subject = next((t for t in line.lits if (t, "failed") in HOST_OBSERVED_STATES or (t, "unknown") in HOST_OBSERVED_STATES), "")
    text = [""] * max((ln.no for ln in lines), default=0)
    for ln in lines:
        text[ln.no - 1] = ln.code
    return line.no in decision_syntax.observed_failure_lines(lang, "\n".join(text), subject)


CODE_CLASS_TABLE = r"\(\s*code\s*,\s*message\s*,\s*details\s*,\s*cause\s*\)\s*=>|^\s*\[\"…?\"\]\s*=\s*\("


# Kinds the core decides itself: the SDK satisfies the catalogue by calling the operation and relaying its envelope.
DECIDED_BY_RUST = {"library_abi_mismatch": "ish_ffi_abi_check", "envelope_malformed": "ish_ffi_envelope_normalize",
                   "no_handle": "ish_ffi_union_variant", "chunk_refused": "ish_ffi_union_variant", "spawn_failed": "ish_ffi_union_variant"}
# The union function answers many questions, so a kind it decides names the one the SDK must ask: the union name, and for a
# completion status the kind of status. Rust answers these kinds whole: an SDK that names one is a finding.
UNION_QUESTIONS = {"no_handle": ("OpenedHandle", ""), "chunk_refused": ("HostStatus:", "chunk"), "spawn_failed": ("HostStatus:", "spawn")}
# The SDKs' own names of the union function (`unionVariant`, `union_answer`, `UnionAs[..]`).
UNION_CALL = re.compile(r"(?i)\b(?:ish_ffi_union_variant|(?:native_)?union_?(?:variant|answer)|union_?as)\s*[\[(<]")


# Names of Rust core operations (e.g. `workflow.retry_policy` -> retry_policy / retryPolicy / RetryPolicy): a generated
# method named after an operation is not a retry decision the SDK makes.
def _operation_names() -> "re.Pattern[str]":
    ops = json.loads((ROOT / "crates/ish-core/schemas/operation-schemas.json").read_text(encoding="utf-8"))["operations"]
    words = {tuple(part.split("_")) for name in ops for part in name.split(".")[1:]}
    forms = set()
    for w in words:
        forms |= {"_".join(w), w[0] + "".join(x.title() for x in w[1:]), "".join(x.title() for x in w)}
    return re.compile(r"\b(?:" + "|".join(sorted(map(re.escape, forms), key=len, reverse=True)) + r")(?:_with|_run|_impl|With|Run|Impl)?(?:_async|Async)?\b(?=\s*[(<])")


OPERATION_NAMES = _operation_names()


def _operations_by_name() -> "dict[str, set[str]]":
    """The Rust operations a name form can stand for: the form with its separators and case dropped -> the operations (dotted names)
    having that part (`retry_policy` / `retryPolicy` / `RetryPolicy` -> `workflow.retry_policy`)."""
    ops = json.loads((ROOT / "crates/ish-core/schemas/operation-schemas.json").read_text(encoding="utf-8"))["operations"]
    out: dict[str, set[str]] = {}
    for name in ops:
        for part in name.split(".")[1:]:
            out.setdefault(part.replace("_", ""), set()).add(name)
    return out


OPERATIONS_BY_NAME = _operations_by_name()


@functools.lru_cache(maxsize=None)
def _method_base(name: str) -> str:
    """The operation form of a method name: without the `Async` / `With` / `Impl` / `Run` forms the generated facade gives one operation, case and
    underscores ignored (`retry_policy_with_async`, `retryPolicyImpl` and `RetryPolicy` are one operation)."""
    stripped = name
    while True:
        shorter = re.sub(r"(?:_?[Aa]sync|_?[Ww]ith|_?[Ii]mpl|_?[Rr]un)$", "", stripped)
        if shorter == stripped or not shorter:
            break
        stripped = shorter
    return stripped.replace("_", "").lower()


def innermost_spans(count: int, spans: "list[tuple[str, int, int]]") -> "list[tuple[str, int, int] | None]":
    """The narrowest callable holding each of `count` lines."""
    out: "list[tuple[str, int, int] | None]" = [None] * count
    for span in sorted(spans, key=lambda s: s[2] - s[1], reverse=True):
        for k in range(span[1], min(span[2] + 1, count)):
            out[k] = span
    return out


def operation_literals(lines: "list[Line]", name: str, a: int, b: int, by_base: "dict[str, list[tuple[str, int, int]]]") -> set:
    """The literals of the callable at lines a..b, and of the siblings of its own name that it delegates to (the sync twin of an
    `*Async`, the `*With` / `*Impl` form of the same operation): the name is the operation's, in every language's casing."""
    named = {lit for ln in lines[a:b + 1] for lit in ln.lits}
    siblings = by_base.get(_method_base(name), [])
    reached, frontier = {name}, [(a, b)]
    while frontier:  # transitive: retry_policy -> retry_policy_with -> retry_policy_run (the one holding the operation literal)
        fa, fb = frontier.pop()
        for sname, sa, sb in siblings:
            if sname not in reached and any(re.search(rf"\b{re.escape(sname)}\b", ln.code) for ln in lines[fa:fb + 1]):
                reached.add(sname)
                frontier.append((sa, sb))
                named |= {lit for ln in lines[sa:sb + 1] for lit in ln.lits}
    return named


def own_operation_names(code: str, lines: "list[Line]", idx: int, spans: "list[tuple[str, int, int]]" = (), kept: "dict | None" = None) -> str:
    """`code` without the names of the Rust operations a method here really calls: a name form of an operation (`retryPolicy(`) is not a retry
    decision when the method's own body (or the sync twin an `*_async` / `*Async` method delegates to) has a literal naming that very operation
    (`"workflow.retry_policy"`), as the generated facade and client methods do; a hand-written helper of that name with no such call is read as
    the policy it is. `kept` holds what one scan of `lines` has already worked out about its callables."""
    if not names_an_operation(code):
        return code  # nothing to take out: the literals of the method need not be read
    kept = {} if kept is None else kept
    if "innermost" not in kept:
        kept["innermost"] = innermost_spans(len(lines), spans)
        kept["by_base"] = collections.defaultdict(list)
        for span in spans:
            kept["by_base"][_method_base(span[0])].append(span)
    enclosing = kept["innermost"][idx]
    if enclosing is None:
        named = set(lines[idx].lits)
    else:
        if enclosing not in kept:
            kept[enclosing] = operation_literals(lines, *enclosing, kept["by_base"])
        named = kept[enclosing]

    def drop(match: "re.Match[str]") -> str:
        exact = re.sub(r"(?:_async|Async)$", "", match.group(0)).replace("_", "").lower()
        ops = OPERATIONS_BY_NAME.get(exact) or OPERATIONS_BY_NAME.get(_method_base(match.group(0)), set())
        return "" if ops & named else match.group(0)

    return OPERATION_NAMES.sub(drop, code)
@functools.lru_cache(maxsize=None)
def matches_any(patterns: "tuple[str, ...]", code: str) -> bool:
    """Whether one of a rule's patterns is found in the line. Generated sources repeat many lines, so each is matched once."""
    return any(re.search(p, code) for p in patterns)


@functools.lru_cache(maxsize=None)
def names_an_operation(code: str) -> bool:
    """Whether the line calls or declares something named like an operation (OPERATION_NAMES needs a `(` or `<` after the name)."""
    return ("(" in code or "<" in code) and OPERATION_NAMES.search(code) is not None


# A generated documentation attribute (Rust `#[doc = "..."]`): its text is the schema's description, not an error.
DOC_ONLY = re.compile(r'^\s*#\[doc\s*=\s*"…?"\s*\]\s*$')


# `Agent` (and its per-run options type `AgentRunRequest`) holds the user's own callbacks in its host members (runtime description
# `agent.members`: tools, workflows, subagents, persistence_hooks, on_event, ...); they start empty in every SDK. An empty-collection
# initialiser on exactly those members is not a value Rust could own. (v1 named this container AgentHandlers.)
def _handler_container_default() -> "re.Pattern[str]":
    fields = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))["runtime"]["agent"]["members"]
    names = set()
    for f in fields:
        words = f["name"].split("_")
        names |= {f["name"], words[0] + "".join(w.title() for w in words[1:]), "".join(w.title() for w in words)}
    member = "|".join(sorted(map(re.escape, names), key=len, reverse=True))
    empty = r"(?:field\(default_factory=(?:list|dict)\)|\[\]|\{\}|new\s*\(\s*\)|new\s+\w+(?:<[^>]*>)?\s*\(\s*\))"
    return re.compile(r"\b(?:" + member + r")\b[^=\n]*=\s*" + empty + r"\s*;?\s*$")


HANDLER_CONTAINER_DEFAULT = _handler_container_default()


# `Cancellation.wait(timeout)` waits for the milliseconds Rust answers (`ish_ffi_union_variant("WaitTimeout", ..)`) with the language's
# own wait primitive: the only timer an SDK may arm, and only inside the wait callables (and the helper that asks Rust). The SDK adds no
# clamp, limit or timeout arithmetic of its own: WAIT_CLAMP is a finding in any SDK's wait callable.
CANCELLATION_WAIT_SCOPE = re.compile(r"(?i)^(?:\w+\.)*(?:wait|await)(?:_?(?:limit|milliseconds|async))?$")
WAIT_PRIMITIVE = {
    "python": re.compile(r"\._event\.wait\("),
    "typescript": re.compile(r"\bsetTimeout\b|\bclearTimeout\b"),
    "go": re.compile(r"\bcontext\.WithTimeout\b"),
    "csharp": re.compile(r"\b_signal\.Wait\("),
    "java": re.compile(r"\.completeOnTimeout\("),
    "rust": re.compile(r"\bwait_timeout_while\("),
}
WAIT_CLAMP = re.compile(
    r"\b(?:Math\.(?:[Mm]ax|[Mm]in|[Cc]lamp|[Cc]eiling|[Cc]eil|[Ff]loor|[Rr]ound)|math\.(?:Min|Max|MaxInt\w*|Inf|IsInf|IsNaN|Floor|Ceil)|"
    r"(?:[Cc]lamp|min|max|Min|Max|saturating_\w+)\s*\(|(?:MaxValue|MAX_VALUE|MAX_SAFE_INTEGER|INFINITY|Infinity|NaN)\b|214748364[67]|"
    r"f64::(?:MAX|INFINITY)|u32::MAX|i32::MAX|i64::MAX|isFinite|is_finite|IsFinite|isNaN|is_nan|IsNaN)|\.(?:min|max|clamp)\("
    r"|\b(?:timeout|ms|millis|milliseconds|seconds|secs|delay|limit|duration)\b\s*(?:<=|>=|(?<!-)(?<!=)>(?!>)|<(?!=)|[!=]==?\s*(?:-?\d|Infinity|NaN))"
    r"|(?:<=|>=|\s<\s|\s>\s)\s*(?:-?\d+|Infinity|NaN|\b(?:timeout|ms|millis|milliseconds|seconds|secs|delay|limit|duration)\b)"
    r"|\?[^?\n:]*-?\d+\s*:"
)


def _agent_handlers_lines(lang: str, lines: list[Line]) -> list[bool]:
    """True for each line inside the `Agent` / `AgentRunRequest` type declaration body (the holders of the host members)."""
    inside = [False] * len(lines)
    if lang == "python":
        for idx, line in enumerate(lines):
            m = re.match(r"^(?P<ind>\s*)class\s+Agent(?:RunRequest)?\b", line.code)
            if not m:
                continue
            indent = len(m.group("ind"))
            for j in range(idx + 1, len(lines)):
                body = lines[j].code
                if body.strip() and len(body) - len(body.lstrip()) <= indent:
                    break
                inside[j] = True
        return inside
    decl = re.compile(r"\b(?:class|interface|record|struct|type)\s+Agent(?:RunRequest)?\b")
    for idx, line in enumerate(lines):
        if not decl.search(line.code):
            continue
        start = None
        for j in range(idx, min(idx + 4, len(lines))):
            col = lines[j].code.find("{")
            if col >= 0:
                start = (j, col)
                break
        if start is None:
            continue
        depth = 0
        for j in range(start[0], len(lines)):
            seg = lines[j].code[start[1]:] if j == start[0] else lines[j].code
            for ch in seg:
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        inside[j] = True
                        break
            else:
                inside[j] = True
                continue
            break
    return inside


def _wait_clamp_scopes(lines: list[Line], spans: list[tuple[str, int, int]]) -> set[tuple[int, int]]:
    """Every callable in `spans` that is a wait scope or transitively called by one."""
    by_name: dict[str, list[tuple[str, int, int]]] = {}
    for sp in spans:
        by_name.setdefault(sp[0], []).append(sp)
    work = [sp for sp in spans if CANCELLATION_WAIT_SCOPE.search(sp[0])]
    seen: set[tuple[int, int]] = {(sp[1], sp[2]) for sp in work}
    while work:
        _, a, b = work.pop()
        for ln in lines[a:b + 1]:
            for cname, candidates in by_name.items():
                if re.search(rf"\b{re.escape(cname)}\s*\(", ln.code):
                    for sp in candidates:
                        if (sp[1], sp[2]) not in seen:
                            seen.add((sp[1], sp[2]))
                            work.append(sp)
    return seen


def _call_of(op: str) -> "tuple[re.Pattern[str], re.Pattern[str]]":
    """(a call of the Rust entry point `op`, a declaration of a function of that name) in any of the six languages: the C name, the
    snake_case wrapper, the PascalCase wrapper (`AbiCheck(`, `EnvelopeNormalize(`) and Java's `invoke(abiCheck, ...)` of a bound handle."""
    words = op.removeprefix("ish_ffi_").split("_")
    name = "_?".join(words)
    camel = words[0] + "".join(w.title() for w in words[1:])
    reversed_name = "|normalize_?envelope\\s*\\(" if op == "ish_ffi_envelope_normalize" else ""  # the Rust SDK calls the core's function
    call = re.compile(rf"(?i)(?<![A-Za-z0-9])(?:ish_(?:ffi|go)_)?{name}\s*\(|\binvoke\(\s*{camel}\b{reversed_name}")
    declared = re.compile(rf"(?i)(?:\b(?:def|fn|func|function)\s+(?:\([^)]*\)\s*)?|(?<![\w.])(?!(?:return|throw|new|await|else|yield|in|case|not|and|or|if|while)\b)[\w<>\[\],.?*]+\s+)(?:ish_(?:ffi|go)_)?{name}\s*\(")
    return call, declared


RELAY_SCOPE = {
    "library_abi_mismatch": re.compile(r"(?i)^(?:_?check_?abi|abi_?check|load\w*|open\w*|ready)$"),
    "envelope_malformed": re.compile(r"(?i)(?:envelope|open_?text|normali[sz]e)"),
    "no_handle": re.compile(r"(?i)handle"),
    "chunk_refused": re.compile(r"(?i)send|chunk"),
    "spawn_failed": re.compile(r"(?i)spawn"),
}


def relays(files, kind: str, sdk: str = "") -> bool:
    """The kind is decided by a Rust entry point and the SDK relays its envelope on the actual error path (inside the loader /
    envelope-opener callable, with its result used rather than discarded)."""
    op = DECIDED_BY_RUST.get(kind)
    if op is None:
        return False
    call, declared = _call_of(op)
    scope_re = RELAY_SCOPE.get(kind)

    def used_call(code: str) -> bool:
        if not (call.search(code) and not declared.search(code)):
            return False
        # a bare statement that ignores the return value (no assignment, return, or enclosing call) does not relay anything
        stmt = code.split("{", 1)[-1].rsplit("}", 1)[0].strip() if "{" in code else code.strip()
        if re.match(r"^(?:await\s+)?(?:[\w.]+\.)?(?:ish_(?:ffi|go)_)?\w+\([^()]*\)\s*;?\s*$", stmt):
            return False
        return True

    for _, _, lines in files:
        if sdk and scope_re is not None:
            for name, a, b in callables(sdk, lines):
                if scope_re.search(name) and any(used_call(ln.code) for ln in lines[a:b + 1]):
                    return True
        elif not sdk:
            if any(used_call(ln.code) for ln in lines):
                return True
    return False


def relays_answer(files, kind: str, sdk: str) -> bool:
    """A kind the union function decides: a callable of the kind's scope asks its question and uses the answer. A completion status
    is asked either there (`"HostStatus:spawn"`) or by a helper that asks `"HostStatus:" + kind`, reads the failure and raises or
    returns it, which the callable of the scope calls with the kind."""
    union, status = UNION_QUESTIONS[kind]
    scope = RELAY_SCOPE[kind]
    bodies = [(name, lines[a:b + 1]) for _, _, lines in files for name, a, b in callables(sdk, lines)]

    def reads_failure(body: "list[Line]") -> bool:
        return any(re.search(r"(?i)\bfailure\b|\brefused\(", ln.code) or "failure" in ln.lits for ln in body)

    def used(ln: Line, raises_alone: bool = False) -> bool:
        stmt = (ln.code.split("{", 1)[-1].rsplit("}", 1)[0] if "{" in ln.code else ln.code).strip()
        if re.match(r"^_(?:\s*,\s*_)*\s*:?=|^let\s+_\s*=", stmt):
            return False
        # a bare call discards a returned answer; a helper that throws (`raises_alone`) raises it through that very call
        return (raises_alone and sdk not in ("go", "rust")) or not re.match(r"^(?:await\s+)?(?:[\w.:]+(?:\.|::))?\w+\(.*\)\s*;?$", stmt)

    def names(ln: "Line", question: str) -> bool:  # `OpenedHandle:<member>` asks `OpenedHandle`
        return any(lit.rstrip(":") == question.rstrip(":") for lit in ln.lits)

    def asks(body: "list[Line]", question: str) -> bool:
        return any(UNION_CALL.search(ln.code) for ln in body) and any(names(ln, question) for ln in body)

    helpers = {name for name, body in bodies if status and asks(body, union) and reads_failure(body)
               and any(re.search(r"\bthrow\b|\braise\b|\bRaise|\breturn\b|\brefused\(", ln.code) for ln in body)}
    for name, body in bodies:
        if not scope.search(name):
            continue
        if not status:
            if asks(body, union) and any(names(ln, union) and used(ln) for ln in body):
                return True
            # the question on its own line of a call that spans several: the answer is part of the enclosing expression
            if asks(body, union) and any(names(ln, union) and not UNION_CALL.search(ln.code) for ln in body):
                return True
            continue
        if asks(body, union + status) and reads_failure(body):
            return True
        for ln in body[1:]:
            if status in ln.lits and used(ln, raises_alone=True) and any(re.search(rf"(?<![\w]){helper}\s*\(", ln.code) for helper in helpers):
                return True
    return False


def asks_rust(lang: str, code: str) -> bool:
    """Whether the line calls the SDK's own function that asks Rust for an error: the name alone proves nothing, so it must be one that
    check_wrapper_only has proved makes that call (`verified_asked`, read from the generated runtime)."""
    found = [m.group("asked") for m in re.finditer(HOST_STATE_REQUIRE, code)]
    if not found:
        return False
    if str(ROOT / "sdks/conformance") not in sys.path:
        sys.path.insert(0, str(ROOT / "sdks/conformance"))
    import check_wrapper_only

    return all(name in check_wrapper_only.ASKED.get(lang, {}) and name in check_wrapper_only.verified_asked(lang) for name in found)


def _catalogue(line: Line) -> bool:
    return bool(re.search(HOST_ACCESSOR, line.code))


ZERO_INIT = re.compile(r"^\s*(?P<member>\w+)\s*:\s*(?:Default::default\(\)|String::new\(\)|Vec::new\(\)|(?:BTreeMap|HashMap)::new\(\)|0(?:\.0)?|false)\s*,?\s*$")
# `impl Type {` and `impl Trait for Type {` (`impl Default for Type` is the value a class has before its first call): the type is the one after `for`
IMPL_HEADER = re.compile(r"^\s*impl(?:<[^>]*>)?\s+(?:[\w:]+(?:<[^>]*>)?\s+for\s+)?(?P<type>\w+)\b")
_DESCRIPTION: dict = {}


def plain_members() -> dict[str, set[str]]:
    """type or class name -> members whose `render` is `plain` in api.json (zero value means absent: initialising one to zero decides nothing)."""
    if not _DESCRIPTION:
        import json as _json
        api = _json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
        out: dict[str, set[str]] = {}
        for name, t in api["types"].items():
            out.setdefault(name, set()).update(f["name"] for f in t.get("fields", []) if f.get("render") == "plain")
        for name, c in api["classes"].items():
            out.setdefault(name, set()).update(m["name"] for m in c["members"] if m.get("render") == "plain")
        _DESCRIPTION["plain"] = out
    return _DESCRIPTION["plain"]


def zero_safe_classes() -> set[str]:
    """Classes none of whose members is `required`: the zero of every member is `absent` (optional is `None`, plain is its type's zero)."""
    plain_members()
    if "zero_safe" not in _DESCRIPTION:
        import json as _json
        api = _json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
        _DESCRIPTION["zero_safe"] = {n for n, c in api["classes"].items() if all(m.get("render") in ("plain", "optional") for m in c["members"])}
    return _DESCRIPTION["zero_safe"]


def struct_update_of_zero_safe_class(lang: str, lines: list[Line], idx: int, origin: str) -> bool:
    """`..Default::default()` fills the members a literal does not name with their zero. In `impl <Class>` of a class with no required member that
    zero is `absent`, so it decides nothing. An emitter's text cannot name its class (the impl header is in generated code, which is checked)."""
    if lang != "rust" or not re.fullmatch(r"\s*(?:.*[,{]\s*)?\.\.Default::default\(\)\s*\}?\s*[,;]?\s*|.*\.\.Default::default\(\)\s*\}.*", lines[idx].code):
        return False
    if origin == "emitter":
        return False
    for k in range(idx - 1, -1, -1):
        h = IMPL_HEADER.match(lines[k].code)
        if h:
            return h["type"] in zero_safe_classes()
    return False


def zero_init_of_plain_member(lang: str, lines: list[Line], idx: int) -> bool:
    """A constructor line `member: <zero value>` inside `impl <Type>` where api.json renders that member `plain`: zero means absent, so the
    initialiser is not a default the SDK supplies. Read from the render, never from the member's name."""
    if lang != "rust":
        return False
    m = ZERO_INIT.match(lines[idx].code)
    if not m:
        return False
    for k in range(idx - 1, -1, -1):
        h = IMPL_HEADER.match(lines[k].code)
        if h:
            return m["member"] in plain_members().get(h["type"], set())
    return False


# What the one slot of a loader holds: the library, its table of functions, or the facts it was loaded by.
# The calls that ask Rust, by the names of each runtime.
ASKS = {
    "go": re.compile(r"\b(?:ask\w*|listenerCommand|NativeCall\w*|OpenEnvelope\w*|UnionAs|MarkedUnionAs|MarkedAsk|UnionAnswer|CallbackFail|iteration)\s*[\[(]"),
    "rust": re.compile(r"\b(?:native_call|union_answer|call_cancellable|decode_envelope|raw_call|redacted)\s*[(<:]"),
    "python": re.compile(r"\b(?:native_call|native_union_answer|union_answer|_open_envelope|open_envelope|host_handle|_forget_causes|_command|_native|receive|call|call_async|ish_ffi_\w+)\s*\("),
    "typescript": re.compile(r"\b(?:nativeCall|unionAnswer|openEnvelope|openText|hostHandle|callNative|callEntry\w*|ish_ffi_\w+)\s*[(<]|core\(\)\.command\(|NOTICES\["),
    "csharp": re.compile(r"\b(?:OpenEnvelope\w*|UnionVariant|Listener|Causes|Call|Receive|ish_ffi_\w+)\s*[(<]"),
    "java": re.compile(r"\b(?:unionVariant|readEnvelope|listener|causes|hostHandle|command|call|notify|ish_ffi_\w+)\s*\("),
}
# A close or release asks Rust too: its error is one of Rust's.
CLOSES = re.compile(r"\b(?:[Cc]lose|[Ff]inish|[Dd]ispose|[Rr]elease)\w*\s*\(")
# Go: the call may be one of a package or a method (`core.UnionAs`, `stream.Close`, `s.held().release`).
GO_ASKS = (r"(?:\w+(?:\([^()]*\))?\.)*(?:ask\w*|listenerCommand|NativeCall\w*|OpenEnvelope\w*|UnionAs|MarkedUnionAs|MarkedAsk|UnionAnswer"
           r"|[Cc]lose\w*|Finish\w*|Dispose\w*|Release\w*)(?:\[.*?\])?\(")
RUST_ASKS = r"(?:native_call|union_answer|call_cancellable|decode_envelope)"
# A Rust answer's error bound to nothing where it is read: the line names the call.
HANDED_ON = re.compile(r"\.map_err\(\|error\|[^\n]*\berror\b")  # the error is given to something before the rest is dropped
DISCARDED = {
    "go": re.compile(r"(?:,\s*_|(?:^|[{;])\s*_(?:\s*,\s*_)*)\s*:?=\s*" + GO_ASKS),
    "csharp": re.compile(r"(?:^|[{;])\s*_\s*=\s*[\w.?]*(?:Close|Finish|Dispose|Release)\w*\("),
    "java": re.compile(r"\b(?:close|finish|dispose|release)\w*\([^;]*\)\s*\.(?:exceptionally|handle)\(\s*\(?\s*\w+\s*\)?\s*->\s*null\b"),
    "rust": re.compile(r"\b(?:let\s+)?_\s*=\s*[\w.:]*(?:close|finish|dispose|release)\w*\(|\b(?:close|finish|dispose|release)\w*\([^;]*\)\s*\.ok\(\)\s*;|\blet\s+_\s*=\s*" + RUST_ASKS + r"\b|\b(?:" + RUST_ASKS[3:-1] + r"|decode(?:::<[^>]*>)?)\s*\(.*\)\s*\.(?:ok|is_ok|is_ok_and|unwrap_or|unwrap_or_default|unwrap_or_else)\s*\("
                       r"|\blet\s+Ok\(.*\b(?:native_call|union_answer|decode_envelope|decode)\b.*\belse\s*\{\s*(?:return|continue|break)\s*;?\s*\}"),
    "typescript": re.compile(r"(?:ish_ffi_\w+|nativeCall|unionAnswer|openEnvelope|hostHandle|callNative|callEntry\w*)\s*[(<].*\.catch\(\s*\(\s*\)\s*=>"
                             r"|\b(?:close|finish|dispose|release)\w*\([^;]*\)\s*\.catch\(\s*\(?\s*\w*\s*\)?\s*=>\s*(?:\{\s*\}|undefined\b|null\b)"),
}
# A failure answered as an ordinary value, in a callable that asks Rust.
ANSWERED_ANYWAY = {
    "go": re.compile(r"\breturn\s+err\s*==\s*nil\s*&&|if\s+err\s*!=\s*nil[^{]*\{(?![^\n]*\berr\b)[^\n]*\breturn\b"
                     r"|:=\s*(?:\w+\.)?(?:ask\w*|UnionAnswer)\b[^;\n]*;\s*(?:failure|err)\s*==\s*nil\b"),
    "rust": re.compile(r"\bErr\(_\w*\)\s*=>"),
}
# A handler that swallows what the block it guards raises, where that block asks Rust.
SWALLOWS = {
    "python": re.compile(r"^\s*except(?:\s+(?:\w+\.)*(?:(?:Base)?Exception|IshError)(?:\s+as\s+\w+)?|\s*\([^)]*\b(?:IshError|(?:Base)?Exception)\b[^)]*\)(?:\s+as\s+\w+)?)?\s*:\s*(?:pass|return(?:\s+(?:None|False|True|[\w.]*[A-Z][A-Z_]{3,}))?)?\s*$"
                         r"|\bsuppress\(\s*(?:\w+\.)?(?:(?:Base)?Exception|IshError)\b"),
    "typescript": re.compile(r"\bcatch\s*(?:\([^)]*\))?\s*\{\s*(?:return[^;}]*;?)?\s*\}"),
    "csharp": re.compile(r"\bcatch\s*(?:\([^)]*\))?\s*\{\s*(?:return[^;}]*;?)?\s*\}"),
    "java": re.compile(r"\bcatch\s*\([^)]*\)\s*\{\s*(?:return[^;}]*;?)?\s*\}"),
}


# A handler hands its error on only where what it returns is that error itself, or a call of a function that raises with the error among
# its arguments: `catch (Exception error) { return Task.FromException(error); }`, never `return Log(error)` or `return error is null`.
HANDS_BACK = re.compile(r"\bcatch\s*\(\s*(?:[\w.]+\s+)?(?P<caught>\w+)\s*\)\s*\{\s*return\s+(?:await\s+)?(?:(?P=caught)|"
                        r"(?:[\w.]+\.)?(?:FromException|failedFuture|failedStage|reject|Raise\w*|raise\w*)(?:<[^()]*>)?"
                        r"\((?:[^()]*,\s*)?(?P=caught)(?:\s*,[^()]*)?\))\s*;?\s*\}")


def guarded(lang: str, lines: "list[Line]", idx: int) -> "list[Line]":
    """The lines a swallowing handler on line `idx` guards: the body of its `try`, or of its `with suppress`."""
    if lang == "python" and "suppress(" in lines[idx].code:
        depth = len(lines[idx].code) - len(lines[idx].code.lstrip())
        end = idx + 1
        while end < len(lines) and (not lines[end].code.strip() or len(lines[end].code) - len(lines[end].code.lstrip()) > depth):
            end += 1
        return lines[idx:end]
    if lang == "python":
        # `except ...:` whose body is only `pass` or a constant
        body = next((ln.code.strip() for ln in lines[idx + 1:] if ln.code.strip()), "")
        if lines[idx].code.rstrip().endswith(":") and not re.fullmatch(r"pass|return(?:\s+(?:None|False|True|[\w.]*[A-Z][A-Z_]{3,}))?", body):
            return []
    start = next((i for i in range(idx, -1, -1) if re.search(r"\btry\b", lines[i].code)), idx)
    return lines[start:idx + 1]


def handler(lines: "list[Line]", idx: int) -> str:
    """Line `idx` as it is, or, where it opens a `catch`, the whole handler on one line (comments are no code)."""
    code = lines[idx].code
    if not re.search(r"\bcatch\b", code) or "}" in code[code.index("catch"):]:
        return code
    for line in lines[idx + 1:idx + 6]:
        code += " " + line.code.strip()
        if "}" in line.code:
            break
    return code


def asking_names(bodies: "list[tuple[str, str]]", ask: "re.Pattern[str]") -> "re.Pattern[str]":
    """`ask` widened by the name of every function of `bodies` (name, code) that asks, itself or through another of them."""
    names: "set[str]" = set()
    while True:
        more = {name for name, code in bodies if name not in names and ask.search(code)}
        if not more:
            return ask
        names |= more
        ask = re.compile(ask.pattern + r"|\b(?:" + "|".join(sorted(map(re.escape, more))) + r")\s*[\[(]")


def function_bodies(lang: str, lines: "list[Line]") -> "list[tuple[str, str]]":
    return [(name, "\n".join(ln.code for ln in lines[a:b + 1]).split("{", 1)[-1]) for name, a, b in callables(lang, lines)]


@functools.lru_cache(maxsize=None)
def go_core_asks() -> "re.Pattern[str]":
    """The calls that ask Rust in Go: the loader's and every function of the Go core that reaches one."""
    bodies: "list[tuple[str, str]]" = []
    core = [ROOT / "sdks/generator/emit/go" / f"{name}.go.txt" for name in ("core", "wire")]
    for name in ("core", "wire"):  # the Go core: the loader below it asks the operating system
        core += sorted((ROOT / "sdks/go/internal" / name).glob("*.go"))
    for source in filter(Path.exists, core):
        bodies += function_bodies("go", lex("go", source.read_text(encoding="utf-8")))
    return asking_names(bodies, ASKS["go"])


def asking_callables(lang: str, lines: "list[Line]") -> "set[int]":
    """The indexes of the lines of the callables that ask Rust."""
    ask = ASKS[lang]
    if lang == "go" and not any(re.match(r"package native\b", ln.code) for ln in lines):  # the loader is below the core and calls none of it
        ask = asking_names(function_bodies(lang, lines), go_core_asks())
    asking: "set[int]" = set()
    for _, a, b in callables(lang, lines):
        if any(ask.search(ln.code) for ln in lines[a:b + 1]):
            asking.update(range(a, b + 1))
    return asking


def dropped_errors(lang: str, lines: "list[Line]") -> "list[int]":
    """The indexes of the lines that drop an error of Rust."""
    asking = asking_callables(lang, lines)
    found = []
    for i, ln in enumerate(lines):
        dropped = lang in DISCARDED and DISCARDED[lang].search(ln.code) and not HANDED_ON.search(ln.code)
        dropped = dropped or (i in asking and lang in ANSWERED_ANYWAY and ANSWERED_ANYWAY[lang].search(ln.code))
        if not dropped and lang in SWALLOWS and SWALLOWS[lang].search(handler(lines, i)) and not HANDS_BACK.search(handler(lines, i)):
            dropped = any(ASKS[lang].search(g.code) or CLOSES.search(g.code) for g in guarded(lang, lines, i))
        if dropped:
            found.append(i)
    return found


# A Go function that takes a call's value and error and hands back the value alone.
VALUE_DESPITE_ERROR = re.compile(r"^\s*func\s+\w+\[(\w+)\s+any\]\(\s*\w+\s+\1\s*,\s*\w+\s+error\s*\)\s*\(?\s*\1\b")


_HELPERS: dict = {}


def _whole_sdk(task: "tuple[str, str]"):
    """One question about all of one SDK's sources: its helpers, or its plumbing."""
    what, sdk = task
    return sdk_helpers(sdk) if what == "helpers" else plumbing_findings({sdk: _PLUMB[sdk]})


def forked(work, items: list) -> list:
    """`work` of every item, in order, in forked workers where there can be some. A worker that raises or is killed ends the check
    with an error."""
    import concurrent.futures
    import multiprocessing

    workers = min(os.cpu_count() or 1, len(items))
    if workers < 2 or "fork" not in multiprocessing.get_all_start_methods():
        return [work(i) for i in items]
    # a worker and its parent name what they hand each other by this module's name, which another load of this file may hold
    held = sys.modules.get(__name__)
    sys.modules[__name__] = types.SimpleNamespace(**globals())
    try:
        with concurrent.futures.ProcessPoolExecutor(workers, mp_context=multiprocessing.get_context("fork")) as pool:
            return list(pool.map(work, items))
    finally:
        if held is None:
            del sys.modules[__name__]
        else:
            sys.modules[__name__] = held


def sdk_helpers(lang: str):
    """The helpers the SDK's templates and generated sources define, known by what they do, wherever they are called from."""
    if lang not in _HELPERS:
        import decision_syntax

        paths = [p for sdk, p in template_files() if sdk == lang] + list(generated_files(lang))
        texts = {p: p.read_text(encoding="utf-8", errors="replace") for p in paths}
        values = frozenset(text for p, text in texts.items() if TYPE_SOURCES[lang].search(p.relative_to(ROOT).as_posix()))
        _HELPERS[lang] = decision_syntax.helpers_of(lang, list(texts.values()), ROOT, values)
    return _HELPERS[lang]


def line_findings(lang: str, lines: list[Line], origin: str, path: str, offset: int = 0, text: "str | None" = None) -> list[Finding]:
    """Every per-line rule over the lexed lines of one source, and, given the whole `text` of a source file, every syntax-tree rule."""
    out: list[Finding] = []
    in_agent_handlers = _agent_handlers_lines(lang, lines)
    in_deserialize = serde_deserialize_lines(lines) if lang == "rust" else None

    def add(rule: str, line: Line, idx: int) -> None:
        if rule == "DEFAULT" and in_agent_handlers[idx] and HANDLER_CONTAINER_DEFAULT.search(line.code):
            return
        out.append(Finding(rule, lang, origin, path, line.no + offset, line.code.strip()[:160]))

    for idx in dropped_errors(lang, lines):
        add("DROPPED", lines[idx], idx)
    for idx, line in enumerate(lines):
        if lang == "go" and VALUE_DESPITE_ERROR.match(line.code):
            add("DROPPED", line, idx)  # the zero value of a failed call would stand for its answer

    # codec scope per line (VALIDATE is only about values outside a codec function)
    scope = [""] * len(lines)
    span_at: list[tuple[int, int] | None] = [None] * len(lines)
    spans = callables(lang, lines)
    for name, a, b in sorted(spans, key=lambda s: s[2] - s[1], reverse=True):
        for k in range(a, b + 1):
            scope[k] = name
            span_at[k] = (a, b)
    codec = codec_lines(lang, lines, spans, path, origin)
    # pre-load native-library lookup (see lookup_callables): by provenance, the generated loader file or the emitted text of those callables
    lookup = [False] * len(lines)
    if lang in ("python", "typescript", "go", "csharp", "java"):
        from targets import native_library as _spec  # noqa: E402
        in_loader = own_loader_file(lang, origin, path) or origin == "emitter" and path.endswith("_tests.py")
        if in_loader:
            wanted = lookup_callables(lang)
            for name, a, b in spans:
                if name in wanted:
                    for k in range(a, b + 1):
                        lookup[k] = True
    wait_clamp_spans = _wait_clamp_scopes(lines, spans)
    json_number_in_file = any(JSON_NUMBER_CALL.search(ln.code) and "JsonNumber" in ln.lits for ln in lines)
    json_number_spans = {
        (a, b) for _, a, b in spans
        if any(JSON_NUMBER_CALL.search(ln.code) and "JsonNumber" in ln.lits for ln in lines[a:b + 1])
    }
    operations: dict = {}  # own_operation_names, per callable of these lines
    for idx, line in enumerate(lines):
        code = line.code
        if not code.strip():
            continue
        catalogue = _catalogue(line)
        # ---- ERR-TEXT / ERR-CODE
        # Two shapes carry no error text or code of the SDK's own: the call that asks Rust to word an error (the SDK reports only the host
        # fact) and the generated code -> class table. They excuse those two rules alone; every other rule reads the line.
        relayed = asks_rust(lang, code) or bool(re.search(CODE_CLASS_TABLE, code))
        observed = asks_an_observed_state(line) and stands_at_an_observed_failure(lang, lines, line)
        if (STATE_ASK.search(code) or "HostRequire" in line.lits) and HOST_STATES.intersection(line.lits) and not observed:
            relayed = False
            add("ERR-CODE", line, idx)
        if not relayed and not catalogue and re.search(ERR_CALL[lang], code):
            literal_texts = [t for t in line.lits if ERR_PLAIN_TEXT.search(t) and re.search(r"\s", t.strip())]  # message-like: words, not a key or a state name
            if literal_texts and not (lang == "rust" and "format!(" in code and "Err(" not in code and "Error::" not in code):
                add("ERR-TEXT", line, idx)
            codes = [t for t in line.lits if t in CODES]
            if codes or re.search(EMPTY_CODE_ARG[lang], code) and line.lits and (lang != "python" or "error" in line.lits):
                add("ERR-CODE", line, idx)
        if not relayed and re.search(ENVELOPE_TEXT[lang], code) and line.lits and (lang not in ENVELOPE_KEY_IN_LITS or "error" in line.lits) and not catalogue and not re.search(ERR_CALL[lang], code) and any(ERR_PLAIN_TEXT.search(t) for t in line.lits):
            add("ERR-TEXT", line, idx)
        if not relayed and not catalogue and re.search(CODE_COMPARE[lang], code):
            add("ERR-CODE", line, idx)
        # ---- DEFAULT
        if matches_any(tuple(DEFAULT[lang]), code) \
                and not zero_init_of_plain_member(lang, lines, idx) \
                and not struct_update_of_zero_safe_class(lang, lines, idx, origin) \
                and not (lang == "rust" and origin == "emitter" and re.fullmatch(r"[^\n]*Default::default\(\)[^\n]*", code.strip())
                         and not re.search(r"\b(?:let|=)\s*[^=]*\b\d", code)):  # the open-struct bag is the SDK's own member; an emitter's zero is judged in the generated code
            add("DEFAULT", line, idx)
        # ---- VALIDATE
        if not codec[idx] and not lookup[idx] and matches_any(tuple(VALIDATE[lang]), code) \
                and any(not probes_native_value(lang, code, m, lines[span_at[idx][0]:span_at[idx][1] + 1] if span_at[idx] else [])
                        for p in VALIDATE[lang] for m in re.finditer(p, code)):
            add("VALIDATE", line, idx)
        # ---- VARIANT
        if matches_any(tuple(VARIANT), code) or any(VARIANT_TEXT.search(t) for t in line.lits):
            add("VARIANT", line, idx)
        # ---- REWRITE
        wide_int_pat = WIDE_INT_CALL.get(lang)
        json_number_table_entry = json_number_in_file and (
            (lang == "typescript" and re.search(r"\b(?:Integer64|WideInteger)\s*:", code))
            or (lang == "go" and any(lit in ("Integer64", "WideInteger") for ln in lines[max(0, idx - 1):idx + 1] for lit in ln.lits))
        )
        kept_code = own_operation_names(code, lines, idx, spans, operations) if not lookup[idx] else code
        if not lookup[idx] and (
            matches_any(tuple(REWRITE[lang]), kept_code)
            or (STRING_SEARCH_CALL.search(code) and any(NUMBER_LEXEME_LIT.search(t) or ("." in t and ("e" in t or "E" in t)) for t in line.lits))
            or (wide_int_pat is not None and wide_int_pat.search(code) and span_at[idx] not in json_number_spans and not json_number_table_entry)
        ):
            add("REWRITE", line, idx)
        # writing the absent marker into a slot that holds none (`entry(k).or_insert(Json::Null)`) picks between no two sources of data
        writes_null = lang == "rust" and re.search(r"\.or_insert(?:_with)?\(\s*(?:\w+::)*Null\s*\)", code)
        if not lookup[idx] and not writes_null and (matches_any(tuple(DEDUPE_REORDER[lang]), code) or guarded_insert(lang, lines, idx)):
            add("REWRITE", line, idx)
        slot = None if lookup[idx] else slot_init_without_proof(lang, lines, idx, span_at[idx], origin)
        if slot is not None:
            out.append(Finding("REWRITE", lang, origin, path, line.no + offset, (slot + code.strip())[:160]))
        drop = None if lookup[idx] else member_drop_without_proof(lang, lines, idx, span_at[idx], origin)
        if drop is not None:
            out.append(Finding("REWRITE", lang, origin, path, line.no + offset, (drop + code.strip())[:160]))
        merge = None if lookup[idx] else merge_without_proof(lang, lines, idx, origin, in_deserialize, span_at[idx])
        if merge is not None:
            out.append(Finding("REWRITE", lang, origin, path, line.no + offset, (merge + code.strip())[:160]))
        # ---- OMIT
        if not lookup[idx] and matches_any(tuple(TRUTHY_DROP[lang]), code) and not complementary_filter(lang, lines, idx, span_at[idx]):
            add("OMIT", line, idx)
        # ---- POLICY
        in_wait = bool(CANCELLATION_WAIT_SCOPE.search(scope[idx]))
        in_wait_clamp = in_wait or (span_at[idx] in wait_clamp_spans)
        if in_wait_clamp and WAIT_CLAMP.search(code):
            add("POLICY", line, idx)
        own = own_operation_names(code, lines, idx, spans, operations)
        if matches_any(tuple(POLICY), own) and not (in_wait and WAIT_PRIMITIVE[lang].search(code)):
            add("POLICY", line, idx)
        elif re.search(NAME_CALL_POLICY, own) and not (
                any(a == idx for _, a, _ in spans)  # a callable begins on this line: this is its declaration
                and not any(decides(lines, a, b) for _, a, b in spans if a == idx)):
            add("POLICY", line, idx)  # a call of a retry/backoff helper; a declaration of one is not a decision unless its body chooses
    # ---- the same decisions by syntax tree (decision_syntax.py), whatever they are called. The pre-load library lookup respells the
    # platform's own names and waits on nothing of the SDK's choosing (see lookup_callables); nothing else is set aside.
    if text is not None:
        import decision_syntax

        index = {ln.no: i for i, ln in enumerate(lines)}
        asking_rust = asking_callables(lang, lines)
        for number in sorted(decision_syntax.forgetting_handler_lines(lang, text)):
            if number in index:
                add("DROPPED", lines[index[number]], index[number])
        flagged = {(f.rule, f.line) for f in out}
        for rule, number, what in decision_syntax.scan(lang, text, ROOT, sdk_error_types(lang), sdk_helpers(lang)):
            i = index.get(number)
            if what.startswith(decision_syntax.IN_PLACE) and i not in asking_rust:
                continue  # an error of the operating system, not of Rust
            if (i is not None and lookup[i]) or (rule, number + offset) in flagged:
                continue
            flagged.add((rule, number + offset))
            out.append(Finding(rule, lang, origin, path, number + offset, what))
    # ---- BRANCH: a callable that calls native and raises its own error
    seen: set[tuple[int, int]] = set()
    for name, a, b in spans:
        body = lines[a:b + 1]
        calls_native = any(re.search(NATIVE_CALL[lang], ln.code) for ln in body)
        own = [ln for ln in body if re.search(OWN_RAISE[lang], ln.code) and not _catalogue(ln) and not asks_rust(lang, ln.code)
               and (any(ERR_PLAIN_TEXT.search(t) and re.search(r"\s", t.strip()) for t in ln.lits)
                    or re.search(NEW_ERROR[lang], ln.code) and not RUST_ENVELOPE_ONLY.search(ln.code))]
        if calls_native and own and (a, b) not in seen:
            seen.add((a, b))
            out.append(Finding("BRANCH", lang, origin, path, own[0].no + offset, f"{name}(): native call and own error: {own[0].code.strip()[:110]}"))
    # a finding on a line (or the line below a comment) that cites `proven: <id>` is dropped while the proof still holds: the read is of a member the
    # contract defines for a message Rust sends (VALIDATE), recomputed from host-callbacks.json on every run
    number = {ln.no + offset: i for i, ln in enumerate(lines)}
    kept = []
    for f in out:
        i = number.get(f.line)
        marks = PROVEN_MARK.findall(statement_comments(lines, i)) if i is not None and f.rule in PROVABLE_RULES else []
        proofs = disjoint_proofs() if marks else {}
        if marks and all(m in proofs and proofs[m] is None for m in marks) and all(
                proof_covers(m, statement_literals(lines, i)) and receivers_bound(m, lines, i, span_at[i], origin) for m in marks):
            continue
        kept.append(f)
    out = kept
    return out


NO_GRAMMAR = (".c", ".h")  # the cgo bridge is C: none of the six grammars reads it, the line rules do


def whole_source(origin: str, path: str) -> bool:
    """Whether the syntax-tree rules read this source: a template or a generated file of the SDK's own language. An emitter's string
    is a fragment (its text is read where the generator wrote it)."""
    return origin != "emitter" and Path(path).suffix not in NO_GRAMMAR


def scan_code(lang: str, text: str, origin: str = "template", path: str = "<memory>") -> list[Finding]:
    return line_findings(lang, lex(lang, text), origin, path, text=text if whole_source(origin, path) else None)


# ----------------------------------------------------------------------------------------------------------------------
# Sources
# ----------------------------------------------------------------------------------------------------------------------

# The template set is derived from the generator, never listed by name: every SDK source file under emit/<lang>/ (the directory each emit
# target reads its templates from), by that language's source suffix. A rename or a new template can therefore not shrink the gate.
TEMPLATE_DIR_SUFFIX = {"python": ".py.txt", "typescript": ".ts", "go": ".go.txt", "csharp": ".cs", "java": ".java", "rust": ".rs"}
GENERATED = {
    "python": (("sdks/python/src/ish", "**/*.py"),),
    "typescript": (("sdks/typescript/src", "*.ts"),),
    "go": (("sdks/go/ish", "**/*.go"), ("sdks/go/internal/wire", "*.go"), ("sdks/go/internal/core", "*.go"), ("sdks/go/internal/native", "*.go"), ("sdks/go/internal/native", "*.c")),  # the cgo bridge is SDK code too
    "csharp": (("sdks/csharp/ish", "*.cs"), ("sdks/csharp/native", "*.cs")),
    "java": (("sdks/java/src/main/java", "**/*.java"),),
    "rust": (("crates/ish-harness/src", "*.rs"),),
}
EMITTER_LANG = (("python", "python"), ("typescript", "typescript"), ("go", "go"), ("csharp", "csharp"), ("java", "java"), ("rust", "rust"))


def template_files(root: Path = ROOT) -> list[tuple[str, Path]]:
    return [(sdk, path) for sdk, suffix in TEMPLATE_DIR_SUFFIX.items()
            for path in sorted((root / "sdks/generator/emit" / sdk).glob(f"*{suffix}")) if path.is_file()]


def emitter_files(root: Path = ROOT) -> list[tuple[str, Path]]:
    out = []
    for path in sorted((root / "sdks/generator/emit").glob("*.py")):
        for prefix, sdk in EMITTER_LANG:
            if path.name.startswith(prefix):
                out.append((sdk, path))
                break
    return out


def generated_files(sdk: str, root: Path = ROOT) -> list[Path]:
    out: list[Path] = []
    for directory, pattern in GENERATED[sdk]:
        base = root / directory
        if base.is_dir():
            out += [p for p in sorted(base.glob(pattern)) if p.is_file() and not (sdk == "go" and p.name.endswith("_test.go"))]
    return out


GENERATOR_MARKER = "Code generated by sdks/generator/generate.py"
SDK_ROOTS = {"python": "sdks/python", "typescript": "sdks/typescript", "go": "sdks/go", "csharp": "sdks/csharp", "java": "sdks/java",
             "rust": "crates/ish-harness"}
SOURCE_SUFFIXES = {"python": (".py",), "typescript": (".ts", ".mjs"), "go": (".go",), "csharp": (".cs",), "java": (".java",), "rust": (".rs",)}


def build_output(sdk: str, relative: Path) -> bool:
    """Whether `relative` (under the SDK's root) is build output: one of the exact build roots of generate.BUILD_ROOTS, of the SDK itself or
    of its test or runner project (`tests/obj`, `conformance/target`). A folder of such a name anywhere else is read."""
    import generate
    nested = [f"{project}/{folder}" for project in generate.TEST_ROOTS.get(sdk, ()) + generate.RUNNER_ROOTS.get(sdk, ())
              for folder in generate.BUILD_ROOTS.get(sdk, ())]
    return generate.under(relative, generate.BUILD_ROOTS.get(sdk, ()) + tuple(nested))


def test_program(sdk: str, relative: Path) -> bool:
    """Whether `relative` (under the SDK's root) is a test program: a file under one of the SDK's exact test roots (generate.TEST_ROOTS), or a
    Go `_test.go` file, which the Go compiler itself keeps out of the package. A path that merely contains the word `test` is SDK code."""
    import generate
    return generate.under(relative, generate.TEST_ROOTS.get(sdk, ())) or (sdk == "go" and relative.name.endswith("_test.go"))


# The C of the Go SDK (the cgo bridge) is SDK code too; `ish.h` is the C ABI's own header, written from the Rust source.
WRITTEN_SUFFIXES = {**SOURCE_SUFFIXES, "go": (*SOURCE_SUFFIXES["go"], ".c", ".h")}


@functools.lru_cache(maxsize=None)
def written_files(sdk: str) -> tuple:
    """Every source file the generator writes for one SDK, relative to the repository: the target's own output, so a file is read wherever
    the generator puts it and whether or not it carries the banner."""
    import check_generated

    target = check_generated.generate.TARGETS[sdk]
    out = target.OUT.relative_to(check_generated.generate.ROOT).as_posix()
    return tuple(Path(os.path.normpath(f"{out}/{name}")) for name in sorted(rendered()[sdk][1])
                 if name.endswith(WRITTEN_SUFFIXES[sdk]) and Path(name).name != "ish.h")


@functools.lru_cache(maxsize=None)
def rendered() -> dict:
    import check_generated

    return check_generated.render_all()


def generated_test_files(sdk: str, root: Path = ROOT) -> list[Path]:
    """Generated files outside the main source globs: every file the generator writes that is not already a scanned source, and every file
    under the SDK's root that carries its banner (build scripts and dispatch sources are SDK code and are scanned; generated test programs
    are listed here too and skipped by the caller). Read from the generator's output and the banner, so no file name is listed."""
    known = set(generated_files(sdk, root))
    out = {root / relative for relative in written_files(sdk) if (root / relative).is_file()} - known
    base = root / SDK_ROOTS[sdk]
    for path in sorted(base.rglob("*")):
        relative = path.relative_to(base)
        if not path.is_file() or path.suffix not in SOURCE_SUFFIXES[sdk] or build_output(sdk, relative) or path in known:
            continue
        with path.open(encoding="utf-8", errors="replace") as fh:
            head = "".join(fh.readline() for _ in range(3))
        if GENERATOR_MARKER in head:
            out.add(path)
    return sorted(out)


def handler_member_lines(tree: ast.AST) -> set[int]:
    """The first lines of the f-strings an emitter writes for ONE runtime-described Agent host member: a string inside
    `for f in <ah>["members"]` (`<ah>` read from the runtime description's `agent`) that spells the member's own name,
    `f["name"]`. Anything else an Agent emitter writes is not a member's initialiser."""

    def subscript_of(node: ast.AST, key: str) -> ast.Subscript | None:
        return next((n for n in ast.walk(node) if isinstance(n, ast.Subscript) and isinstance(n.slice, ast.Constant) and n.slice.value == key), None)

    lines: set[int] = set()
    for function in ast.walk(tree):
        if not isinstance(function, (ast.FunctionDef, ast.AsyncFunctionDef)):
            continue
        described = {target.id for assign in ast.walk(function) if isinstance(assign, ast.Assign) and subscript_of(assign.value, "agent")
                     for target in assign.targets if isinstance(target, ast.Name)}
        for loop in ast.walk(function):
            fields = loop.iter if isinstance(loop, ast.For) else None
            if not (isinstance(fields, ast.Subscript) and isinstance(fields.slice, ast.Constant) and fields.slice.value == "members"
                    and isinstance(fields.value, ast.Name) and fields.value.id in described and isinstance(loop.target, ast.Name)):
                continue
            for text in ast.walk(loop):
                if isinstance(text, ast.JoinedStr) and any(
                        isinstance(hole, ast.FormattedValue) and any(
                            isinstance(n.value, ast.Name) and n.value.id == loop.target.id
                            for n in ast.walk(hole) if isinstance(n, ast.Subscript) and isinstance(n.slice, ast.Constant) and n.slice.value == "name")
                        for hole in text.values):
                    lines.add(text.lineno)
    return lines


def runner_entries(root: Path = ROOT) -> set[tuple[str, str]]:
    """The emitter functions a conformance-runner target calls (a target whose output directory is under sdks/conformance): what they write is
    the test runner, not SDK code. Read from the targets with `ast`, and identified by more than a name: (emitter module file stem, qualified
    name), `("python_sdk", "dispatch_py")` for `module.dispatch_py(...)` and `("rust", "Emitter.dispatch_rs")` for `module.Emitter(...).dispatch_rs()`,
    where the module is the one the target imported (`import <module> as <alias>`). A function of the same name in any other emitter module, or
    in another class, is not a runner entry."""
    entries: set[tuple[str, str]] = set()
    for target in sorted((root / "sdks/generator/targets").glob("*.py")):
        text = target.read_text(encoding="utf-8")
        if not re.search(r"^OUT\s*=.*sdks/conformance", text, re.M):
            continue
        tree = ast.parse(text)
        emit_modules = {(alias.asname or alias.name): alias.name for node in ast.walk(tree) if isinstance(node, ast.Import) for alias in node.names
                        if (root / "sdks/generator/emit" / f"{alias.name}.py").is_file()}
        for call in ast.walk(tree):
            if not (isinstance(call, ast.Call) and isinstance(call.func, ast.Attribute)):
                continue
            owner = call.func.value
            if isinstance(owner, ast.Name) and owner.id in emit_modules:
                entries.add((emit_modules[owner.id], call.func.attr))
            elif (isinstance(owner, ast.Call) and isinstance(owner.func, ast.Attribute) and isinstance(owner.func.value, ast.Name)
                  and owner.func.value.id in emit_modules):
                entries.add((emit_modules[owner.func.value.id], f"{owner.func.attr}.{call.func.attr}"))
    return {entry for entry in entries if _defines(root / "sdks/generator/emit" / f"{entry[0]}.py", entry[1])}


def _defines(path: Path, qualname: str) -> bool:
    """True when the emitter module defines the function `qualname` (`name` at module level, `Class.name` as a method of that class)."""
    tree = ast.parse(path.read_text(encoding="utf-8"))
    cls, _, name = qualname.rpartition(".")
    scope = tree.body if not cls else next((n.body for n in tree.body if isinstance(n, ast.ClassDef) and n.name == cls), [])
    return any(isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef)) and n.name == name for n in scope)


def runner_function_nodes(path: Path, tree: ast.AST, root: Path = ROOT) -> list[ast.AST]:
    """The function definitions of the emitter module `path` that are runner entries: same module, same (class-qualified) name."""
    entries = {qual for module, qual in runner_entries(root) if module == path.stem}
    found: list[ast.AST] = []
    for node in getattr(tree, "body", []):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name in entries:
            found.append(node)
        elif isinstance(node, ast.ClassDef):
            found += [n for n in node.body if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef)) and f"{node.name}.{n.name}" in entries]
    return found


def emitted_strings(path: Path) -> list[tuple[int, str]]:
    """(line, text) of every string constant of an emitter that is written into SDK code."""
    tree = ast.parse(path.read_text(encoding="utf-8"))
    skip: set[int] = set()
    base = path.parents[3] if len(path.parents) > 3 and (path.parents[3] / "sdks/generator/targets").is_dir() else ROOT
    for function in runner_function_nodes(path, tree, base):
        skip.update(id(n) for n in ast.walk(function))
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef, ast.Module)) and node.body and isinstance(node.body[0], ast.Expr) \
                and isinstance(getattr(node.body[0], "value", None), ast.Constant):
            skip.add(id(node.body[0].value))
        if isinstance(node, (ast.Raise, ast.Assert)):
            skip.update(id(n) for n in ast.walk(node))
        if isinstance(node, ast.Call) and isinstance(node.func, (ast.Name, ast.Attribute)):
            name = node.func.id if isinstance(node.func, ast.Name) else node.func.attr
            if name in ("SystemExit", "print", "exit", "warn"):
                skip.update(id(n) for n in ast.walk(node))
    out: list[tuple[int, str]] = []

    def text_of(node) -> str | None:
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            return node.value
        if isinstance(node, ast.JoinedStr):
            return "".join(v.value if isinstance(v, ast.Constant) else "{}" for v in node.values)
        return None

    for node in ast.walk(tree):
        if id(node) in skip or isinstance(node, ast.FormattedValue):
            continue
        # the fragments of a JoinedStr are read as one text; a Constant inside it is not read again
        if isinstance(node, ast.JoinedStr):
            skip.update(id(v) for v in node.values)
        text = text_of(node)
        if text and ("\n" in text or "(" in text or "=" in text or "{" in text):
            out.append((node.lineno, text))
    return out


def scan_emitter(sdk: str, path: Path, root: Path = ROOT) -> list[Finding]:
    found: list[Finding] = []
    rel = path.relative_to(root).as_posix() if path.is_relative_to(root) else str(path)
    for lineno, text in emitted_strings(path):
        found += line_findings(sdk, lex(sdk, text), "emitter", rel, offset=lineno - 1)
    return found


def scan_file(sdk: str, path: Path, origin: str, root: Path = ROOT) -> list[Finding]:
    rel = path.relative_to(root).as_posix() if path.is_relative_to(root) else str(path)
    text = path.read_text(encoding="utf-8", errors="replace")
    return line_findings(sdk, lex(sdk, text), origin, rel, text=text if whole_source(origin, rel) else None)


# ----------------------------------------------------------------------------------------------------------------------
# PLUMBING: the shared host-plumbing failures
# ----------------------------------------------------------------------------------------------------------------------

PLUMBING_SITES = {
    "library_not_found": r"(?i)is not a file|library not found",
    "library_load_failed": r"(?i)could not load|cannot load|not a native library",
    "library_symbol_missing": r"(?i)missing ISH native symbol",
    "library_abi_mismatch": r"(?i)\babi\b.*(?:mismatch|incompatible|expected|version)|(?:mismatch|incompatible).*\babi\b",
    "native_null": r"(?i)returned NULL|native call returned|NULL answer|NULL_ANSWER",
    "spawn_failed": r"(?i)spawn_completion failed|spawn failed|failed with status",
    "chunk_refused": r"(?i)chunk was refused|refused the (?:stream )?chunk",
    "no_handle": r"(?i)answered no handle|returned no handle",
    "decode_failed": r"(?i)data did not match|invalid type:|expected a string|invalid json|codec failed",
    "state_unexpected": r"(?i)\bis \{?\$?\{?state|\" is \"\s*\+|unexpected state|<subject> is <state>",
}
KIND_REF = re.compile(HOST_ACCESSOR + r"[^;\n]{0,48}?(" + "|".join(k.replace("_", "_?") for k in HOST_KINDS) + ")", re.I)

# What raises or builds an error: a line that does so with a code Rust answers as its text names that code.
RAISING = re.compile(r"(?i)\b(?:throw|raise|panic)\b|raise\w*\s*[(<\[]|fail\w*\s*\(|error\w*\s*[({]|\berr\s*\(|errorf\s*\(|envelope\s*[({]")
# What compares or returns a text: a code Rust answers, written there, is the SDK deciding by it or answering with it itself.
USING = re.compile(r"""[!=]==?\s*["']…|…["']\s*(?:[!=]==?|=>|\|)|=>\s*["']…|\bcase\b|\breturn\b|\bin\s*[\[({]|matches!\(|"""
                   r"""\b(?:equals|Equals|EqualsIgnoreCase|EqualFold|includes|Contains|startsWith|StartsWith)\s*\(""")
# One whole entry of the generated code -> class table: it says which class a code Rust answered becomes, and raises nothing.
CLASS_ENTRY = re.compile(r'^\s*\["…"\]\s*=\s*\(code, message, details, cause\) => new \w+Error\(code, message, details, cause\),?\s*$')


def asking_lines(sdk: str, lines: "list[Line]", kind: str) -> "set[int]":
    """The lines that may word a kind Rust decides: for `envelope_malformed`, the handler of the parse of the normalised answer, by
    the syntax tree, since the library that was asked cannot word it. No other kind has such a place, and no callable is excused whole."""
    if kind != "envelope_malformed":
        return set()
    import decision_syntax

    code = [""] * max((ln.no for ln in lines), default=0)
    for ln in lines:
        code[ln.no - 1] = ln.code
    return decision_syntax.parse_handler_lines(sdk, "\n".join(code))


# A wording table of the loader (`"envelope_malformed": "…"`): it raises nothing and decides nothing.
def _catalogue_table(line: "Line") -> bool:
    return bool(re.match(r'^\s*(?:\[?"…"\]?\s*(?::|=>|=)\s*"…"\s*[,;]?\s*)+$', line.code))


# The native calls whose answer only Rust reads: every callable that makes one must ask the question of its kind.
NATIVE_STATUS = {"chunk_refused": "ish_ffi_callback_chunk", "spawn_failed": "ish_ffi_spawn_completion"}
# An open call names the notifier of the object it opens: every callable that makes one must ask `OpenedHandle`.
NATIVE_OPEN = {
    "rust": r"\bopen\(.*\bSome\(notify\)", "python": r"\((?:[^()]|\([^()]*\))*\b_NOTIFY\b", "typescript": r"\bthis\.native\[\w+\]!?\(",
    "go": r"\bopen\(\w+,\s*\w+,\s*0\)", "csharp": r"\bopen\(payload,\s*notify\b", "java": r"\bopen\w*\.(?:invoke|apply)\(|\binvoke\(entry\b",
}


def swallowed_answers(files, kind: str, sdk: str) -> "list[tuple[str, str, int]]":
    """(origin, path, line) of every Go or Rust statement that asks the question of `kind`, or calls a callable that asks it, and
    throws the error away: the zero value would stand for Rust's answer."""
    if sdk not in ("go", "rust"):
        return []  # elsewhere the error is thrown through the call, and DROPPED reads the handlers that catch it
    union = UNION_QUESTIONS[kind][0].rstrip(":")

    def names(ln: "Line") -> bool:
        return any(lit.startswith(union) for lit in ln.lits)

    helpers = {name for _, _, lines in files for name, a, b in callables(sdk, lines) if any(names(ln) for ln in lines[a:b + 1])}
    lost = re.compile(r"(?<![\w.])reported\s*(?:\[[^\]]*\])?\s*\(|^\s*(?:if\s+)?(?:\w+\s*,\s*)+_\s*:?=|^\s*(?:let\s+)?_\s*=")
    return [(origin, path, ln.no) for origin, path, lines in files for ln in lines
            if lost.search(ln.code) and (names(ln) or helpers.intersection(re.findall(r"(\w+)\s*[(\[]", ln.code)))]


# Rust is told of work that answers later, and its status says whether the call waits for it. Only its "await" question reads that status.
ANSWERS_LATER = "ish_ffi_callback_answers_later"


def _only_returned(text: str, call: "re.Pattern[str]") -> bool:
    """The native call is all that is returned: before it only `return` or `=>` and a conversion, behind its arguments only what closes
    them and the statement. A comparison, a negation, a choice or another call around it judges the status."""
    found = re.search(r"(?i)(?:\breturn|=>)\s*(?:\{\s*)?(?:unsafe\s*\{\s*)?(?:\(\w+\)\s*)?(?:u?int\d*\()?(?:[\w.]+(?:->|\.|::))?_?(?:" + call.pattern.removeprefix("(?i)") + ")", text)
    if not found:
        return False
    depth = 1
    for i in range(found.end(), len(text)):
        depth += {"(": 1, ")": -1}.get(text[i], 0)
        if not depth:
            return re.fullmatch(r"[\s);}]*", text[i + 1:]) is not None
    return False


def unread_waits(files, sdk: str) -> "list[tuple[str, str, int]]":
    """(origin, path, line) of every call of `ANSWERS_LATER` whose status is not handed to the "await" question on the line that makes it. The Rust SDK links
    the core and hands it to the function that answers that question (`host_completion_accepted`).
    A wrapper that only returns the status hands it to its caller, whose own call of the wrapper is read."""
    call, declared = _call_of(ANSWERS_LATER)

    def made(ln: "Line") -> bool:
        texts = [ln.code, *ln.lits]
        return any(call.search(t) and not declared.search(t) and not _only_returned(t, call) for t in texts) and call.search(ln.code) is not None

    def read(ln: "Line", before: str) -> bool:
        """`before` is the line above, which opens the call this one is an argument of when `rustfmt` has split it."""
        return "await" in ln.lits or sdk == "rust" and "host_completion_accepted(" in (before if before.rstrip().endswith("(") else "") + ln.code

    return [(origin, path, ln.no) for origin, path, lines in files for i, ln in enumerate(lines)
            if made(ln) and not read(ln, lines[i - 1].code if i else "")]


def unasked_sites(files, kind: str, sdk: str) -> "list[tuple[str, str, int, str]]":
    """(origin, path, line, callable) of every callable that makes the native call of `kind` and never asks Rust what it answered."""
    union, status = UNION_QUESTIONS[kind]
    if status:
        call, declared = _call_of(NATIVE_STATUS[kind])
        words = NATIVE_STATUS[kind].removeprefix("ish_ffi_").replace("_", "")
        makes = lambda code: bool(call.search(code)) and not declared.search(code)
    else:
        words = ""
        opens, spawns = re.compile(NATIVE_OPEN[sdk]), _call_of(NATIVE_STATUS["spawn_failed"])[0]
        makes = lambda code: bool(opens.search(code)) and not spawns.search(code)
    bodies = [(origin, path, name, lines[a:b + 1]) for origin, path, lines in files for name, a, b in callables(sdk, lines)]

    def asks(body: "list[Line]") -> bool:
        return any(UNION_CALL.search(ln.code) for ln in body) and any(lit.rstrip(":") == (union + status).rstrip(":") for ln in body for lit in ln.lits)

    helpers = {name for _, _, name, body in bodies if status and any(UNION_CALL.search(ln.code) for ln in body) and any(lit == union for ln in body for lit in ln.lits)}

    def handed(body: "list[Line]", names: "set[str]") -> bool:
        """Whether a line gives the status, or the native call's own answer, to one of the callables `names`."""
        return any((makes(ln.code) or re.search(r"(?i)\bstatus\b", ln.code)) and names.intersection(re.findall(r"(\w+)\s*[(<\[]", ln.code))
                   for ln in body[1:] or body)

    # who asks: the question itself, and (of a status) a helper of the kind called with it, or whoever hands it on to one that asks
    askers = {name for _, _, name, body in bodies
              if asks(body) or status and any(status in ln.lits and helpers.intersection(re.findall(r"(\w+)\s*[(<\[]", ln.code)) for ln in body)}
    while status:
        more = {name for _, _, name, body in bodies if name not in askers and handed(body, askers)}
        if not more:
            break
        askers |= more
    def answered_by(name: str, body: "list[Line]", made: "Line", seen: "set[str]") -> bool:
        """Whether `name` only hands back what `made` answered, and whoever it hands it to asks, or hands it on in turn."""
        if not any(re.search(r"\breturn\b|=>", ln.code) for ln in body[:body.index(made) + 1]):
            return False
        seen.add(name)
        for _, _, other, other_body in bodies:
            line = next((ln for ln in other_body if ln.no != body[0].no and re.search(rf"\b{re.escape(name)}\s*[(<\[]", ln.code)), None)
            if line is not None and other not in seen and (other in askers or answered_by(other, other_body, line, seen)):
                return True
        return False

    out = []
    for origin, path, name, body in bodies:
        made = next((ln for ln in body if makes(ln.code)), None)
        if made is None or (words and name.replace("_", "").lower().endswith(words)) or name in askers:
            continue
        if answered_by(name, body, made, set()):
            continue
        out.append((origin, path, made.no, name))
    return out


# The failures of a call's answer itself. The loader words its own only while no library is loaded: in its own file a call of its wording that
# names one, and anywhere a test or set of codes that names one (to choose who words it), is that wording with a library loaded too.
ANSWER_CODES = frozenset({"native_null", "envelope_malformed"})
# The loader's wording as the rest of an SDK calls it; inside the loader file it goes by its own name (LOADER_OWN_WORDING).
LOADER_WORDING = {"go": r"\bnative\.HostError\s*\(", "python": r"\b_loader_host_error\s*\(", "typescript": r"\bloader\.hostError\s*\("}
LOADER_OWN_WORDING = {"go": r"(?<![\w.])HostError\s*\(", "python": r"(?<![\w.])_host_error\s*\(", "typescript": r"(?<![\w.])hostError\s*\("}
CODE_CHOICE = re.compile(r'[=!]==?\s*"…"|"…"\s*[=!]==?|\bis\s+(?:not\s+)?"…"|\bmatches!\s*\(|\bin\s*[(\[{]\s*"…"')
# A set made to choose by: of those codes alone (a table of every code of a class names others too).
CODE_SET = re.compile(r"\b(?:Set\.of|new Set|frozenset)\s*[(<\[]")


# a value bound to the loader's state, and a name an assignment or a declaration (with or without a type) gives a value
BOUND_STATE = re.compile(r"\b(\w+)\s*(?::=|=)\s*(?:await\s+)?(?:\w+\.)*[Ll]oaded(?:Native)?\s*\(")
ASSIGNED = re.compile(r"(?:^|[;{])\s*(?:(?:export\s+)?(?:const|let|var)\s+)?(\w+)(?:\s*:\s*[^=;{}]+?|\s+\w+)?\s*(?::=|=)(?![=>])\s*([^;{}]*)")
# a value that is a literal, or a choice between values
LITERAL_OR_CHOICE = re.compile(r'^"…"$|\bif\b.+\belse\b|\s\?\s.+:')
# The one shape in which the rest of an SDK may call the loader's wording, whatever it gives it: where an `if` finds no library loaded, in
# its block or on the unloaded side of a conditional expression (`{}` is the loader's state: `loaded()`, or a name bound to it).
#
# The rule holds against mistakes, not against someone who hides on purpose. Not seen: a name that is the state only in another callable, or
# is set again before the test; code in the allowed block that runs with a library loaded (after a load made there, in a closure run later,
# or as a value taken there and called outside); a key that is computed, reflection, and a re-export through a third module. Flagged though
# right: the loaded case leaving first, a condition that tests more than the state, and a `switch` over it.
# Not seen either: a wrapper reached through a member, an object of the loader file, a variable that holds the wording, and a guard without
# braces with a second statement on its line.
UNLOADED = {"go": r"\bif\s+(?:[\w\s,]*:=[^;{{]*;\s*)?(?:{0})\s*==\s*nil\s*\{{", "python": r"^\s*if\s+(?:(?:{0})\s+is\s+None|not\s+(?:{0}))\s*:",
            "typescript": r"\bif\s*\(\s*(?:{0})\s*===?\s*undefined\s*\)"}
# a conditional expression: (what stands before the wording, what stands behind it) on the unloaded side
UNLOADED_SIDE = {"python": [("", r"\bif\s+(?:(?:{0})\s+is\s+None|not\s+(?:{0}))\s+else\b"),
                            (r"\bif\s+(?:(?:{0})\s+is\s+not\s+None|(?:{0}))\s+else\b", "")],
                 "typescript": [(r"(?:{0})\s*===?\s*undefined\s*\?[^:]*$", ""), (r"(?:{0})\s*!==?\s*undefined\s*\?[^?]*:[^:]*$", "")]}
# The wording's own name, as an import or a string key names it, and the lines that import it under another one
WORDING_NAME = {"go": "HostError", "python": "_host_error", "typescript": "hostError"}
RENAMED = {"go": r'^\s*(?:import\s+)?(?!(?:native|import)\b)(?:\w+|\.)\s+"…"', "python": r"\bimport\b.*(?<![\w.]){0}\b(?!\s+as\s+_loader_host_error\b)",
           "typescript": r"\bimport\s*(?:type\s*)?\{{[^}}]*\b{0}\b"}
LOADER_MODULE = {"go": r"/native$", "python": r"loader", "typescript": r"/native(?:\.js)?$"}


def renamed_or_keyed(sdk: str, line: "Line", names: "list[str]") -> bool:
    """Whether `line` imports the wording (or a wrapper of it) under another name, or reaches it by a string key."""
    wanted = "|".join(map(re.escape, names))
    if sdk == "python" and re.match(r"\s*from\s+[\w.]*loader\w*\s+import\b", line.code):
        return bool(re.search(RENAMED[sdk].format(wanted), line.code))
    if sdk != "python" and any(re.search(LOADER_MODULE[sdk], lit) for lit in line.lits):
        return bool(re.search(RENAMED[sdk].format(wanted), line.code))
    keyed = re.search(r'\[\s*"…"\s*\]|\bgetattr\s*\(', line.code)
    return sdk != "go" and bool(keyed) and any(lit in names for lit in line.lits)


def loaded_state(lines: "list[Line]", own: bool) -> str:
    """The loader's state among `lines`: a call of `loaded()`, a name bound to it, and in the loader itself the variable it keeps."""
    names = [name for line in lines for name in BOUND_STATE.findall(line.code)] + (["loaded"] if own else [])
    return "|".join([r"(?:\w+\.)*[Ll]oaded(?:Native)?\s*\(\s*\)", *(rf"\b{re.escape(name)}\b" for name in names)])


def worded_unloaded(sdk: str, lines: "list[Line]", at: int, column: int, end: int, own: bool = False) -> bool:
    """Whether the wording at `lines[at][column:end]` has the allowed shape."""
    state = loaded_state(lines[:at + 1], own)
    line, guard = lines[at], re.compile(UNLOADED[sdk].format(state))
    before, behind = line.code[:column], line.code[end:]
    if (here := guard.search(before)) and "}" not in before[here.end():]:
        return True
    if any((not first or re.search(first.format(state), before)) and (not then or re.search(then.format(state), behind))
           for first, then in UNLOADED_SIDE.get(sdk, [])):
        return True
    indent = lambda other: len(other.code) - len(other.code.lstrip())
    depth = indent(line)
    for other in reversed(lines[:at]):
        if other.code.strip() and indent(other) < depth:
            depth = indent(other)
            if guard.search(other.code):
                return True
    return False


def loader_wrappers(sdk: str, files: "list[tuple[str, str, list[Line]]]") -> "frozenset[str]":
    """The callables of the loader's own files that take a code and hand it to the wording, directly or through each other, outside the
    allowed shape: a call of one from the rest of the SDK is that wording."""
    if sdk not in LOADER_WORDING:
        return frozenset()
    bodies = [(name, lines[a:b + 1]) for origin, path, lines in files if own_loader_file(sdk, origin, path) for name, a, b in callables(sdk, lines)]
    found: "set[str]" = set()
    while True:
        wordings = [LOADER_OWN_WORDING[sdk], *(rf"(?<![\w.]){re.escape(other)}\s*\(" for other in found)]
        more = {name for name, body in bodies if name not in found and name != WORDING_NAME[sdk]
                for at, line in enumerate(body) for call in wordings for m in re.finditer(rf"(?:{call})\s*(\w+)\s*[,)]", line.code)
                if re.search(rf"\b{m.group(1)}\b", body[0].code) and not worded_unloaded(sdk, body, at, m.start(), m.end(), True)}
        if not more:
            return frozenset(found)
        found |= more


def unguarded_wordings(sdk: str, origin: str, path: str, lines: "list[Line]", wrappers: "frozenset[str]") -> "list[tuple[int, str]]":
    """(line, code) of each use of the loader's wording outside the loader that does not have the one allowed shape."""
    if sdk not in LOADER_WORDING or own_loader_file(sdk, origin, path):
        return []
    uses = [LOADER_WORDING[sdk].removesuffix(r"\s*\(") + r"\b", r"\b_?loader\._host_error\b",
            *(rf"\b(?:native|loader|_loader)\.{re.escape(name)}\b" for name in wrappers)]
    call = re.compile("|".join(uses))
    names = [WORDING_NAME[sdk], *wrappers]
    found = []
    for at, line in enumerate(lines):
        code_of = next(iter(line.lits), "a code it is given")
        if renamed_or_keyed(sdk, line, names):
            found.append((line.no, "the wording under another name"))
        elif (match := call.search(line.code)) and not re.match(r"\s*(?:from|import)\b", line.code):
            if not worded_unloaded(sdk, lines, at, match.start(), match.end()):
                found.append((line.no, code_of))
    return found


def own_loader_file(sdk: str, origin: str, path: str) -> bool:
    """Whether the file is the loader, where its wording goes by its own name: the generated file, the template it is emitted from, or
    the emitter that writes it (`go_native_loader.py`; `<sdk>_native.py` for the others)."""
    template = loader_template(sdk)  # also puts the generator's folder on the path
    from targets import native_library  # noqa: E402
    emitted = origin == "emitter" and path.endswith(f"/{sdk}_native_loader.py" if sdk == "go" else f"/{sdk}_native.py")
    return emitted or path == native_library.LOADER_FILES.get(sdk) or (origin == "template" and path == template)


def loader_wording(sdk: str, origin: str, path: str, line: "Line") -> "str | None":
    """The code `line` chooses the wording of, or in the loader's own file has its wording called with, when it is one of ANSWER_CODES."""
    kind = next((t for t in line.lits if t in ANSWER_CODES), None)
    if kind is None or DOC_ONLY.match(line.code):
        return None
    calls = [LOADER_WORDING.get(sdk), LOADER_OWN_WORDING.get(sdk)] if own_loader_file(sdk, origin, path) else []
    chosen = CODE_CHOICE.search(line.code) or CODE_SET.search(line.code) and ANSWER_CODES.issuperset(line.lits)
    return kind if chosen or any(call and re.search(call, line.code) for call in calls) else None


def bindings(codes: "frozenset[str]", lines: "list[Line]", held: "dict[str, str]") -> "Iterator[tuple[Line, dict[str, str]]]":
    """Each of `lines` with the names that hold one of `codes` there: given the code itself, a choice that has it, or another such name."""
    for ln in lines:
        for name, value in ASSIGNED.findall(ln.code):
            value = value.strip()
            kind = next((t for t in ln.lits if t in codes), None)
            if kind and LITERAL_OR_CHOICE.search(value):
                held[name] = kind
            elif value in held:
                held[name] = held[value]
        yield ln, held


def held_codes(sdk: str, origin: str, path: str, lines: "list[Line]") -> "list[tuple[int, str]]":
    """(line, code) of each call of the wording, in the loader's own file, that is given such a code through a name it was bound to."""
    if not own_loader_file(sdk, origin, path):
        return []  # outside it every call is read by its shape (`unguarded_wordings`)
    calls = [LOADER_WORDING.get(sdk), LOADER_OWN_WORDING.get(sdk)]
    found = []
    for _, a, b in callables(sdk, lines):
        for ln, held in bindings(ANSWER_CODES, lines[a:b + 1], {}):
            found += [(ln.no, kind) for name, kind in held.items() for call in calls
                      if call and re.search(rf"(?:{call})\s*{re.escape(name)}\s*[,)]", ln.code)]
    return list(dict.fromkeys(found))


ERROR_DETAILS_CALL = re.compile(r"(?i)error_?details\w*\s*\(")


def unruled_details(sdk: str, lines: "list[Line]") -> "list[Line]":
    """The lines that read, of the answer about an error's details, a member Rust does not answer: `ish_ffi_error_details` answers
    `details` alone, and one right reading elsewhere in the file excuses none."""
    return [ln for _, a, b in callables(sdk, lines) if any(ERROR_DETAILS_CALL.search(line.code) for line in lines[a:b + 1])
            for ln in lines[a:b + 1] if re.search(r"(?i)\.(?:required|members)\b|\b(?:required|members)\s*[:?]", ln.code)
            or any(re.match(r'(?i)^(?:json:")?(?:required|members)"?$', text) for text in ln.lits)]


# ----- every callable by itself (DECIDED_BY_RUST and the completion statuses): one callable that does it right excuses no other -----
# the opening of a library by its path (the system libraries a loader calls for its own work are named, not found)
OPENS_LIBRARY = re.compile(r"\b(?:CDLL|dlopen|ish_dlopen|koffi\.load|NativeLibrary\.(?:Try)?Load|libraryLookup|Library::new)\s*\(\s*\(?\s*(?:\w+\.)?\w*[Pp]ath\w*\b")
CALLEE = re.compile(r"(\w+)\s*[(<\[]")
CHECKS_ABI = re.compile(r"(?i)abi_?check\w*|check_?abi\w*|\bcheck\s*\(")
PARSES = re.compile(r"\bJSON\.parse\s*\(|\bjson\.loads\s*\(|\bUnmarshal\s*\(|\bDeserialize\s*[<(]|\breadTree\s*\(|\bfrom_str\b")


def _statement(body: "list[Line]", index: int) -> str:
    """The statement that begins on `body[index]`: the line, those that close the brackets it opens and those that go on with an operator."""
    text, depth = "", 0
    for i in range(index, len(body)):
        text += " " + body[i].code.strip()
        depth += sum(body[i].code.count(c) for c in "([") - sum(body[i].code.count(c) for c in ")]")
        after = next((ln.code.strip() for ln in body[i + 1:] if ln.code.strip()), "")
        if depth <= 0 and not re.match(r"(?:[=!<>&|?+*/^%.,-]|(?:as|is|instanceof)\b)", after):
            break
    return text


def unchecked_loads(files, sdk: str) -> "list[tuple[str, str, int, str]]":
    """Every callable that opens a library by its path and neither checks its ABI nor is reached only from callables that do."""
    bodies = [(name, origin, path, lines[a:b + 1]) for origin, path, lines in files if origin != "emitter" for name, a, b in callables(sdk, lines)]
    # a loader is one file: who calls an opener, and what it calls, is read there

    opening = [(name, origin, path, body) for name, origin, path, body in bodies if any(OPENS_LIBRARY.search(ln.code) for ln in body)]
    checking = {name for name, _, _, body in bodies if any(CHECKS_ABI.search(ln.code) for ln in body[1:] or body)}

    def checked(name: str, body: "list[Line]", where: str, seen: "set[str]") -> bool:
        if name in checking or any(re.search(r"(?i)\bunload\b|\.Free\(", ln.code) or checking.intersection(CALLEE.findall(ln.code)) for ln in body[1:]):
            return True  # it checks, calls what checks, or unloads at once: the library serves nothing unchecked
        seen.add(name)
        here, held_as = re.escape(name), re.escape(Path(where).name.split(".")[0])
        inside = re.compile(rf"\b{here}\s*[(<]")
        outside = re.compile(rf"\b{held_as}\.{here}\s*[(<]|\bnew\s+{here}\s*\(")  # by the file's type, or as a constructor
        callers = [(other, held, path) for other, _, path, held in bodies if other not in seen
                   and any((path != where or ln.no != body[0].no) and (inside if path == where else outside).search(ln.code) for ln in held)]
        return bool(callers) and all(checked(other, held, path, seen) for other, held, path in callers)

    return [(origin, path, ln.no, name) for name, origin, path, body in opening for ln in body
            if OPENS_LIBRARY.search(ln.code) and not checked(name, body, path, set())]


def unnormalised_openers(files, sdk: str) -> "list[tuple[str, str, int, str]]":
    """Every callable that parses an answer and reads its `ok` itself without Rust's normaliser."""
    out = []
    for origin, path, lines in files:
        for name, a, b in callables(sdk, lines):
            body = lines[a:b + 1]
            read = next((ln for ln in body if re.search(r"(?i)\.ok\b(?!\s*\()|\[\s*\"…\"\s*\]", ln.code) and (re.search(r"(?i)\.ok\b", ln.code) or "ok" in ln.lits)), None)
            if read and any(PARSES.search(ln.code) for ln in body) and not any(re.search(r"(?i)normali[sz]e", ln.code) for ln in body[1:]):
                out.append((origin, path, read.no, name))
    return out


def lost_statuses(files, kind: str, sdk: str) -> "list[tuple[str, str, int, str]]":
    """Every callable that makes the native call of `kind` and does not give what it answered to one that raises Rust's refusal of it."""
    union, status = UNION_QUESTIONS[kind]
    call, declared = _call_of(NATIVE_STATUS[kind])
    words = NATIVE_STATUS[kind].removeprefix("ish_ffi_").replace("_", "")
    bodies = [(origin, path, name, lines[a:b + 1]) for origin, path, lines in files for name, a, b in callables(sdk, lines)]

    def raises(body: "list[Line]") -> bool:
        return (any(re.search(r"(?i)\bfailure\b|\brefused\(", ln.code) or "failure" in ln.lits for ln in body)
                and any(re.search(r"\bthrow\b|\braise\b|\bRaise|\breturn\b|\brefused\(", ln.code) for ln in body))

    def asks(body: "list[Line]") -> bool:
        return any(UNION_CALL.search(ln.code) for ln in body) and any(lit.startswith(union) for ln in body for lit in ln.lits)

    raisers = {name for _, _, name, body in bodies if asks(body) and raises(body)}
    # who hands its status on to one that raises: the callees of each line that names a status
    handing = [(name, {callee.lower() for ln in body[1:] if re.search(r"(?i)\bstatus\b", ln.code) for callee in CALLEE.findall(ln.code)})
               for _, _, name, body in bodies]
    while more := {name for name, callees in handing if name not in raisers and callees.intersection(r.lower() for r in raisers)}:
        raisers |= more

    def given(body: "list[Line]", index: int) -> bool:
        start = index
        while start > 1 and re.search(r"(?:\(|=|=\s*unsafe\s*\{)\s*$", body[start - 1].code):
            start -= 1
        statement = " ".join(ln.code.strip() for ln in body[start:index]) + _statement(body, index)
        bound = re.search(r"(\w+)\s*(?::=|(?<![=!<>])=(?![=>]))\s*[^=]*?" + NATIVE_STATUS[kind].removeprefix("ish_ffi_").replace("_", "_?"), statement, re.I)
        value = rf"\b{bound.group(1)}\b" if bound else call.pattern.removeprefix("(?i)")
        if not bound and _only_returned(statement, call):
            return True  # handed back to the caller as it is
        rest = [statement, *(ln.code for ln in body[start + 1:])]
        if any(re.search(rf"(?i)\breturn\s+{value}\s*;?\s*$", text) for text in rest) if bound else False:
            return True
        if any(re.search(rf"(?i)\b{re.escape(name)}\s*[(<\[].*(?:{value})", text) for name in raisers for text in rest):
            return True
        return raises(body) and any(UNION_CALL.search(text) and re.search(rf"(?i){value}", text) for text in rest)

    return [(origin, path, ln.no, name) for origin, path, name, body in bodies if not name.replace("_", "").lower().endswith(words)
            for index, ln in enumerate(body) if call.search(ln.code) and not declared.search(ln.code) and not given(body, index)]


def plumbing_findings(sources: dict[str, list[tuple[str, str, list[Line]]]]) -> list[Finding]:
    """`sources[sdk]` = [(origin, path, lexed lines)] of its templates, emitters and generated files."""
    out: list[Finding] = []
    refs: dict[str, set[str]] = {sdk: set() for sdk in sources}
    for sdk, files in sources.items():
        wrappers = loader_wrappers(sdk, files)
        for origin, path, lines in files:
            out += [Finding("PLUMBING", sdk, origin, path, ln.no, "error details: only Rust's `details` is read") for ln in unruled_details(sdk, lines)]
            out += [Finding("PLUMBING", sdk, origin, path, no, f"{kind}: the loader words it with a library loaded")
                    for no, kind in held_codes(sdk, origin, path, lines) + unguarded_wordings(sdk, origin, path, lines, wrappers)]
            for ln in lines:
                if worded := loader_wording(sdk, origin, path, ln):
                    out.append(Finding("PLUMBING", sdk, origin, path, ln.no, f"{worded}: the loader words it with a library loaded"))
                named = {re.sub(r"_", "", m.group(1).lower()) for m in KIND_REF.finditer(re.sub(r"[;\n]", " ", ln.code) + " " + " ".join(ln.lits))}
                refs[sdk] |= named
                for kind in DECIDED_BY_RUST:
                    said = kind.replace("_", "") in named or (kind in ln.lits and (RAISING.search(ln.code) or USING.search(ln.code)))
                    if said and kind not in UNION_QUESTIONS:
                        # read in the file the fragments make (an emitter's string is a line of it, without its callable)
                        # (asked only of a line that says it: the question parses the whole file)
                        said = origin != "emitter" and not _catalogue_table(ln) and ln.no not in asking_lines(sdk, lines, kind)
                    if said and not DOC_ONLY.match(ln.code) and not CLASS_ENTRY.match(ln.code):
                        out.append(Finding("PLUMBING", sdk, origin, path, ln.no, f"{kind}: the SDK names a code Rust answers"))
                if _catalogue(ln):
                    continue
                for kind, pattern in PLUMBING_SITES.items():
                    hit = next((t for t in ln.lits if re.search(pattern, t)), None)
                    if hit is not None and re.search(r"\w", ln.code) and not DOC_ONLY.match(ln.code):
                        out.append(Finding("PLUMBING", sdk, origin, path, ln.no, f"{kind}: {hit[:100]}"))
    for sdk, files in sources.items():
        alone = [(found, "library_abi_mismatch: `{}` opens a library and does not check its ABI") for found in unchecked_loads(files, sdk)]
        alone += [(found, "envelope_malformed: `{}` reads an answer Rust did not normalise") for found in unnormalised_openers(files, sdk)]
        alone += [(found, kind + ": `{}` makes the native call and loses what it answered") for kind in NATIVE_STATUS for found in lost_statuses(files, kind, sdk)]
        out += [Finding("PLUMBING", sdk, origin, path, number, said.format(name)) for (origin, path, number, name), said in alone]
    for sdk in sources:
        for kind in HOST_KINDS:
            if kind in NOT_APPLICABLE.get(sdk, set()):
                continue
            if kind in UNION_QUESTIONS:
                if not relays_answer(sources[sdk], kind, sdk):
                    out.append(Finding("PLUMBING", sdk, "tree", "<catalogue>", 0, f"{kind}: the SDK does not ask Rust for it"))
                for origin, path, number in swallowed_answers(sources[sdk], kind, sdk):
                    out.append(Finding("PLUMBING", sdk, origin, path, number, f"{kind}: what Rust answered is thrown away"))
                for origin, path, number, name in unasked_sites(sources[sdk], kind, sdk):
                    out.append(Finding("PLUMBING", sdk, origin, path, number, f"{kind}: `{name}` makes the native call and does not ask Rust"))
                continue
            if kind.replace("_", "") not in refs[sdk] and not relays(sources[sdk], kind, sdk):
                out.append(Finding("PLUMBING", sdk, "tree", "<catalogue>", 0, f"{kind}: not read from the host error catalogue"))
    for sdk, files in sources.items():
        for origin, path, number in unread_waits(files, sdk):
            out.append(Finding("PLUMBING", sdk, origin, path, number, "async_handler_in_sync_call: Rust's answer whether the call waits is not read"))
    return out


# ----------------------------------------------------------------------------------------------------------------------
# Surface rules
# ----------------------------------------------------------------------------------------------------------------------

def _own_keys() -> "dict[str, set[str]]":
    """The wire keys of each generated type's own Rust schema (describe/api.json `types[T].fields[].key`, read from the operation and
    value-type schemas): a TypeScript interface member must be a key of ITS type, not a key some other schema happens to have."""
    types = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))["types"]
    return {name: {field["key"] for field in info.get("fields", [])} for name, info in types.items()}


OWN_KEYS = _own_keys()


TYPE_DECL = {
    "python": r"^class\s+{n}\b",
    "typescript": r"^export\s+(?:declare\s+)?(?:abstract\s+)?(?:class|interface|type|const|enum)\s+{n}\b",
    "go": r"^type\s+{n}\b",
    "csharp": r"\b(?:public|internal)\s+(?:(?:sealed|static|abstract|readonly|partial|unsafe)\s+)*(?:class|struct|record|interface|delegate|enum)\s+{n}\b",
    "java": r"\bpublic\s+(?:(?:final|abstract|static|sealed)\s+)*(?:class|interface|record|enum)\s+{n}\b",
    "rust": r"^\s*pub\s+(?:use\s+[\w:]*::(?:\{[^}]*\b)?{n}\b|(?:struct|enum|trait|type)\s+{n}\b)",
}
# Go has no language-native future, so its exported `Future[T]` is the async primitive of the language (as Promise, Task, CompletableFuture and
# the futures crate's BoxFuture are the other SDKs'): it is checked by name in every signature (sdk_signature_model), not as an SDK-only type.
SDK_ONLY_TYPES = ("Cancellation", "BoxFuture", "Float", "Json")
LANG_CANCEL = {
    "go": r"^func\s+(?:\([^)]*\)\s*)?[A-Z]\w*[^{]*\bcontext\.Context\b",
    "typescript": r"^\s*(?:public\s+)?(?:async\s+)?(?!private)[A-Za-z_]\w*\([^)]*\bAbortSignal\b",
    "csharp": r"\bpublic\b[^=;{]*\bCancellationToken\b",
    "rust": r"^\s*pub\s+(?:async\s+)?fn\b[^{]*\bCancellationToken\b",
}


def surface_findings(root: Path = ROOT) -> list[Finding]:
    out: list[Finding] = []
    # SURF-INTERNAL: Go: the native package is public; TypeScript: @internal exports
    native = root / "sdks/go/native"
    if native.is_dir() and any(native.glob("*.go")):
        out.append(Finding("SURF-INTERNAL", "go", "tree", "sdks/go/native", 0, "public package sdks/go/native (must be under internal/)"))
    ts_dir = root / "sdks/typescript/src"
    interface_member = re.compile(r"^\s+(?:readonly\s+)?([A-Za-z_]\w*)\??\s*:")
    if ts_dir.is_dir():
        for path in sorted(ts_dir.glob("*.ts")):
            rel = path.relative_to(root).as_posix()
            text = path.read_text(encoding="utf-8")
            raw = text.split("\n")
            for i, ln in enumerate(raw, 1):
                if "@internal" in ln:
                    nxt = raw[i].strip()[:110] if i < len(raw) else ""
                    out.append(Finding("SURF-INTERNAL", "typescript", "generated", rel, i, f"@internal {nxt}"))
                if re.search(r"\[\s*extra\s*:\s*string\s*\]", ln):
                    out.append(Finding("SURF-EXTRA", "typescript", "generated", rel, i, ln.strip()[:110]))
            depth_owner = None
            for i, ln in enumerate(raw, 1):
                m = re.match(r"^export\s+interface\s+(\w+)[^{]*\{\s*$", ln)
                if m:
                    depth_owner = m.group(1)
                    continue
                if depth_owner and ln.startswith("}"):
                    depth_owner = None
                    continue
                if depth_owner:
                    mm = interface_member.match(ln)
                    if mm and re.search(r"[a-z][A-Z]", mm.group(1)) and mm.group(1) not in OWN_KEYS.get(depth_owner, ()):
                        out.append(Finding("SURF-CASING", "typescript", "generated", rel, i, f"{depth_owner}.{mm.group(1)}"))
    # SURF-FUNC: exported package-level Go functions other than New<Type> (and New<Type>Async when the description gives <Type> an async open)
    go_dir = root / "sdks/go/ish"
    if go_dir.is_dir():
        api_path = root / "sdks/generator/describe/api.json"
        if not api_path.is_file():
            api_path = ROOT / "sdks/generator/describe/api.json"
        client_spec = json.loads(api_path.read_text(encoding="utf-8")).get("runtime", {}).get("client", {}) if api_path.is_file() else {}
        async_open_types = {client_spec["type"]} if "open" in client_spec.get("methods", ()) and client_spec.get("type") else set()
        types: set[str] = set()
        files = [p for p in sorted(go_dir.glob("*.go")) if not p.name.endswith("_test.go")]
        for p in files:
            types |= set(re.findall(r"^type\s+(\w+)\b", p.read_text(encoding="utf-8"), re.M))
        for p in files:
            for i, ln in enumerate(p.read_text(encoding="utf-8").split("\n"), 1):
                m = re.match(r"^func\s+([A-Z]\w*)\s*[\[(]", ln)
                if m:
                    name = m.group(1)
                    is_ctor = name.startswith("New") and (
                        name[3:] in types
                        or (name.endswith("Async") and name[3:-5] in async_open_types and name[3:-5] in types)
                    )
                    if not is_ctor:
                        out.append(Finding("SURF-FUNC", "go", "generated", p.relative_to(root).as_posix(), i, ln.strip()[:120]))
    # SURF-TYPE: SDK-only public types
    present: dict[str, set[str]] = {n: set() for n in SDK_ONLY_TYPES}
    for sdk in SDKS:
        for path in generated_files(sdk, root):
            text = path.read_text(encoding="utf-8", errors="replace")
            for n in SDK_ONLY_TYPES:
                if re.search(TYPE_DECL[sdk].replace("{n}", n), text, re.M):
                    present[n].add(sdk)
    for n, where in present.items():
        if where and where != set(SDKS):
            out.append(Finding("SURF-TYPE", ",".join(sorted(where)), "tree", "<public API>", 0, f"{n}: declared only in {', '.join(sorted(where))}; missing in "
                               f"{', '.join(s for s in SDKS if s not in where)}"))
    # SURF-CANCEL and SURF-MUTABLE
    for sdk, pattern in LANG_CANCEL.items():
        for path in generated_files(sdk, root):
            rel = path.relative_to(root).as_posix()
            for i, ln in enumerate(path.read_text(encoding="utf-8", errors="replace").split("\n"), 1):
                if re.search(pattern, ln):
                    out.append(Finding("SURF-CANCEL", sdk, "generated", rel, i, ln.strip()[:120]))
    for path in generated_files("csharp", root):  # one finding per immutable type
        rel = path.relative_to(root).as_posix()
        owner, flagged = "", set()
        for i, ln in enumerate(path.read_text(encoding="utf-8", errors="replace").split("\n"), 1):
            m = re.search(r"\b(?:class|record|struct)\s+(\w+)", ln)
            if m and not ln.strip().startswith("//"):
                owner = m.group(1)
            if re.search(r"\{\s*get;\s*init;\s*\}", ln) and owner not in flagged:
                flagged.add(owner)
                out.append(Finding("SURF-MUTABLE", "csharp", "generated", rel, i, f"{owner}: {ln.strip()[:100]}"))
    for path in generated_files("java", root):  # one finding per type whose `with<Field>` returns a copy
        rel = path.relative_to(root).as_posix()
        raw = path.read_text(encoding="utf-8", errors="replace").split("\n")
        for i, ln in enumerate(raw, 1):
            if not re.search(r"\bpublic\s+[\w<>\[\], ?]+\s+with[A-Z]\w*\(", ln):
                continue
            body, depth = [], 0
            for nxt in raw[i - 1:]:
                body.append(nxt)
                depth += nxt.count("{") - nxt.count("}")
                if depth <= 0 and "{" in "".join(body):
                    break
            text = "\n".join(body)
            # a mutating setter assigns this object's member and returns `this`; anything else (a new instance, a copy,
            # a builder) is an immutable value type
            if not (re.search(r"\breturn\s+this\s*;", text) and not re.search(r"\bnew\s+[A-Z]\w*\s*[(<]|\.copy\(|toBuilder", text)):
                out.append(Finding("SURF-MUTABLE", "java", "generated", rel, i, ln.strip()[:120]))
                break
    return out


# ----------------------------------------------------------------------------------------------------------------------
# Driver
# ----------------------------------------------------------------------------------------------------------------------


_JOBS: list = []


def _scan_job(index: int) -> list[Finding]:
    args, kwargs = _JOBS[index]
    return line_findings(*args, **kwargs)


def each_file(jobs: "list[tuple[tuple, dict]]") -> "list[list[Finding]]":
    """`line_findings` of every job, in order, on as many processors as there are. The workers are forked, so they read the jobs from
    this module's memory; where a process cannot fork, the files are read one after another."""
    _JOBS[:] = jobs
    try:
        # the largest sources first, one at a time, so no worker is left with a long tail
        order = sorted(range(len(jobs)), key=lambda i: -len(jobs[i][0][1]))
        done = dict(zip(order, forked(_scan_job, order)))
        return [done[i] for i in range(len(jobs))]
    finally:
        _JOBS.clear()


_PLUMB: dict = {}


def scan_tree(root: Path = ROOT, sdks=SDKS) -> tuple[list[Finding], list[str]]:
    findings: list[Finding] = []
    missing: list[str] = []
    jobs: list[tuple[tuple, dict]] = []  # the arguments of one line_findings call each: the files are independent of each other
    emitted: list[tuple[int, int]] = []  # (job, line) of the emitter strings that spell a host member
    plumb: dict[str, list[tuple[str, str, list[Line]]]] = {s: [] for s in sdks}
    for sdk, path in template_files(root):
        if sdk in sdks:
            rel = path.relative_to(root).as_posix()
            text = path.read_text(encoding="utf-8")
            lines = lex(sdk, text)
            jobs.append(((sdk, lines, "template", rel), {"text": text if whole_source("template", rel) else None}))
            plumb[sdk].append(("template", rel, lines))
    for sdk, path in emitter_files(root):
        if sdk in sdks:
            rel = path.relative_to(root).as_posix()
            handler_lines = handler_member_lines(ast.parse(path.read_text(encoding="utf-8")))
            for lineno, text in emitted_strings(path):
                lines = lex(sdk, text)
                if lineno in handler_lines:
                    emitted.append((len(jobs), lineno))
                jobs.append(((sdk, lines, "emitter", rel), {"offset": lineno - 1}))
                plumb[sdk].append(("emitter", rel, [Line(l.no + lineno - 1, l.code, l.lits, l.comment) for l in lines]))
    for sdk in sdks:
        # fail closed: a gate that found no template, no emitter or no generated source of a language checked nothing of it
        for what, found_files in (("templates", template_files(root)), ("emitters", emitter_files(root))):
            if not any(found == sdk for found, _ in found_files):
                missing.append(f"{sdk} {what}")
        files = generated_files(sdk, root)
        if not files:
            missing.append(sdk)
        for path in files:
            rel = path.relative_to(root).as_posix()
            text = path.read_text(encoding="utf-8", errors="replace")
            lines = lex(sdk, text)
            jobs.append(((sdk, lines, "generated", rel), {"text": text if whole_source("generated", rel) else None}))
            plumb[sdk].append(("generated", rel, lines))
    for sdk in sdks:
        for path in generated_test_files(sdk, root):
            rel = path.relative_to(root).as_posix()
            if test_program(sdk, path.relative_to(root / SDK_ROOTS[sdk])):
                continue  # a generated TEST program asserts codes, texts and types by design: it is not SDK logic, so none of the rules apply
            text = path.read_text(encoding="utf-8", errors="replace")
            jobs.append(((sdk, lex(sdk, text), "generated", rel), {"text": text if whole_source("generated", rel) else None}))
    import decision_syntax  # noqa: F401  (imported before the workers fork)

    # the questions about a whole SDK, side by side: one SDK has no say in another's
    global _PLUMB
    _PLUMB = plumb
    tasks = [(what, sdk) for what in ("helpers", "plumbing") for sdk in plumb]
    answers = dict(zip(tasks, forked(_whole_sdk, tasks)))
    for sdk in plumb:
        _HELPERS[sdk] = answers[("helpers", sdk)]
    scanned = each_file(jobs)
    # the Agent emitter writes each runtime-described host member's empty initialiser (see HANDLER_CONTAINER_DEFAULT): the container of
    # the user's own callbacks starts empty in every SDK. Only the string that spells one such member (handler_member_lines) is read
    # this way; every other string of that emitter is checked.
    for job, _ in emitted:
        scanned[job] = [f for f in scanned[job] if not (f.rule == "DEFAULT" and re.search(r"default_factory=(?:list|dict)\)|=\s*(?:\[\]|\{\}|new\b)", f.text))]
    findings += [f for found in scanned for f in found]
    findings += [f for sdk in plumb for f in answers[("plumbing", sdk)]]
    findings += [f for f in surface_findings(root) if f.sdk in sdks or "," in f.sdk]
    return findings, missing


def report(findings: list[Finding], examples: int) -> None:
    by_rule = collections.defaultdict(list)
    for f in findings:
        by_rule[f.rule].append(f)
    print(f"Template decision gate FAILED: {len(findings)} findings", file=sys.stderr)
    header = "  " + "rule".ljust(14) + "".join(s[:10].rjust(11) for s in SDKS) + "total".rjust(9)
    print(header, file=sys.stderr)
    for rule in RULES:
        rows = by_rule.get(rule, [])
        per = collections.Counter(f.sdk for f in rows)
        print("  " + rule.ljust(14) + "".join(str(per.get(s, 0)).rjust(11) for s in SDKS) + str(len(rows)).rjust(9), file=sys.stderr)
    for label, origins in (("templates + emitters + tree", ("template", "emitter", "tree")), ("generated sources", ("generated",))):
        print(f"  -- {label}", file=sys.stderr)
        for rule in RULES:
            per = collections.Counter(f.sdk for f in by_rule.get(rule, []) if f.origin in origins)
            if per:
                print("  " + rule.ljust(14) + "".join(str(per.get(s, 0)).rjust(11) for s in SDKS), file=sys.stderr)
    by_origin = collections.Counter(f.origin for f in findings)
    print("  by origin: " + ", ".join(f"{k}={v}" for k, v in sorted(by_origin.items())), file=sys.stderr)
    for rule in RULES:
        rows = by_rule.get(rule, [])
        if rows:
            print(f"  [{rule}] {RULES[rule]}", file=sys.stderr)
            shown = collections.OrderedDict()
            for f in rows:
                shown.setdefault((f.sdk, f.origin), f)
            for f in list(shown.values())[:examples]:
                print(f"      {f.sdk} {f.origin} {f.path}:{f.line}: {f.text}", file=sys.stderr)


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--examples", type=int, default=3, help="examples printed per rule")
    ap.add_argument("--json", type=Path, help="write every finding to this file")
    ap.add_argument("--rule", action="append", choices=list(RULES))
    ap.add_argument("--sdk", action="append", choices=list(SDKS))
    args = ap.parse_args(argv)
    findings, missing = scan_tree(ROOT, tuple(args.sdk or SDKS))
    if missing:
        print(f"sources missing for {', '.join(missing)} (generated sources: run python3 sdks/generator/generate.py first)", file=sys.stderr)
        return 2
    if args.rule:
        findings = [f for f in findings if f.rule in args.rule]
    if args.json:
        args.json.write_text(json.dumps([f.__dict__ for f in findings], indent=1) + "\n", encoding="utf-8")
    if not findings:
        print("Template decision gate passed: no SDK decides anything the Rust core owns.")
        return 0
    report(findings, args.examples)
    return 1


if __name__ == "__main__":
    try:
        import tree_sitter_language_pack  # noqa: F401  (the grammars of the syntax-tree rules; a `dev` extra of sdks/python)
    except ModuleNotFoundError:
        # a plain `python3` has no grammars: run again in the Python SDK's environment, as check_wrapper_only.py does. The gate never
        # runs without its syntax-tree rules.
        import subprocess

        raise SystemExit(subprocess.call(["uv", "run", "--directory", str(ROOT / "sdks/python"), "--extra", "dev", "python",
                                          str(Path(__file__).resolve()), *sys.argv[1:]]))
    raise SystemExit(main(sys.argv[1:]))

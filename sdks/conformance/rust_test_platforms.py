"""Which operating systems a `rust_tests` suite runs on, and how that is proved.

A suite of a `rust_tests` case may carry `platforms`, a list of `linux`, `macos` and `windows`; without it the suite runs everywhere.
The list says where the tests exist: a test the source compiles for one family of systems only (`#[cfg(unix)]`, `#[cfg(windows)]`,
`#[cfg(target_os = "linux")]`, in the function's own attributes, on an enclosing `mod` or as an inner `#![cfg(...)]` of the file) sits in
a suite that names exactly those systems. It never means "skip on this system":

* `check_conformance_coverage.py` evaluates the source's `cfg` attributes for each system and requires the suite's list to be exactly
  the systems the test is compiled for, so a test cannot be listed for fewer systems than it runs on (hiding a failure) or for more
  (which would fail on the first system without it);
* `run.py` on a listed system runs the test and fails if it does not run or does not pass;
* `run.py` on an unlisted system asks the test binary for `--list` and fails if the test is in it: the test must be truly absent.
"""

from __future__ import annotations

import re
import sys

PLATFORMS = ("linux", "macos", "windows")


def current_platform() -> str:
    """The name of this machine's system in the vocabulary of `platforms`."""
    if sys.platform.startswith("linux"):
        return "linux"
    if sys.platform == "darwin":
        return "macos"
    if sys.platform in ("win32", "cygwin", "msys"):
        return "windows"
    raise SystemExit(f"unsupported platform {sys.platform!r}: `platforms` names linux, macos and windows")


def suite_platforms(suite: dict) -> tuple[frozenset, list[str]]:
    """The systems a suite is declared for, and the problems with its declaration (none when it is well formed)."""
    problems: list[str] = []
    if "os" in suite:
        problems.append("`os` is gone: name the systems in `platforms`, a list")
    if "platforms" not in suite:
        return frozenset(PLATFORMS), problems
    raw = suite["platforms"]
    if not isinstance(raw, list) or not raw or any(item not in PLATFORMS for item in raw):
        problems.append(f"`platforms` must be a non-empty list of {list(PLATFORMS)} (is {raw!r})")
        return frozenset(PLATFORMS), problems
    if len(set(raw)) != len(raw):
        problems.append(f"`platforms` names a system twice: {raw!r}")
    if set(raw) == set(PLATFORMS):
        problems.append("`platforms` names every system: leave it out")
    return frozenset(raw), problems


# ───────────────────────────── cfg expressions ─────────────────────────────

_TOKEN = re.compile(r'\s*(?:(?P<word>[A-Za-z_][A-Za-z0-9_]*)|(?P<string>"[^"]*")|(?P<punct>[(),=]))')


def _tokens(expr: str) -> list[str]:
    out, position = [], 0
    while position < len(expr.rstrip()):
        found = _TOKEN.match(expr, position)
        if not found:
            raise ValueError(f"cannot read cfg expression {expr!r} at {expr[position:]!r}")
        out.append(found.group(0).strip())
        position = found.end()
    return out


def cfg_holds(expr: str, platform: str) -> bool:
    """Whether `cfg(expr)` is true when the test target is built for `platform`. Test builds: `test` and `debug_assertions` hold, and a
    `feature` holds (the suite names the features it builds with, and the run checks that they do). Anything else is refused."""
    tokens = _tokens(expr)
    position = 0

    def parse() -> bool:
        nonlocal position
        word = tokens[position]
        position += 1
        if position < len(tokens) and tokens[position] == "(":
            position += 1
            values = []
            while tokens[position] != ")":
                values.append(parse())
                if tokens[position] == ",":
                    position += 1
            position += 1
            if word == "not" and len(values) == 1:
                return not values[0]
            if word == "all":
                return all(values)
            if word == "any":
                return any(values)
            raise ValueError(f"unsupported cfg expression {expr!r}")
        if position < len(tokens) and tokens[position] == "=":
            value = tokens[position + 1].strip('"')
            position += 2
            if word == "target_os":
                return value == platform
            if word == "target_family":
                return value == ("windows" if platform == "windows" else "unix")
            if word == "feature":
                return True
            raise ValueError(f"unsupported cfg predicate {word} = {value!r} in {expr!r}")
        if word == "unix":
            return platform in ("linux", "macos")
        if word == "windows":
            return platform == "windows"
        if word in ("test", "debug_assertions"):
            return True
        raise ValueError(f"unsupported cfg predicate {word!r} in {expr!r}")

    value = parse()
    if position != len(tokens):
        raise ValueError(f"cannot read cfg expression {expr!r}")
    return value


def platforms_where(exprs: list[str]) -> frozenset:
    """The systems on which every one of the `cfg` expressions holds."""
    return frozenset(p for p in PLATFORMS if all(cfg_holds(expr, p) for expr in exprs))


# ───────────────────────────── reading the source ─────────────────────────────


def _blank(text: str) -> str:
    """The source with comments, string and character literals blanked (same length), so braces and attributes inside them are not read."""
    text = re.sub(r"//[^\n]*", lambda m: " " * len(m.group(0)), text)
    text = re.sub(r"/\*.*?\*/", lambda m: re.sub(r"[^\n]", " ", m.group(0)), text, flags=re.S)
    text = re.sub(r'"(?:\\.|[^"\\])*"', lambda m: '"' + "x" * (len(m.group(0)) - 2) + '"', text, flags=re.S)
    return re.sub(r"'(?:\\.|[^'\\])'", lambda m: "'" + "x" * (len(m.group(0)) - 2) + "'", text)


def _cfgs(attributes: str) -> list[str]:
    return [m.group(1) for m in re.finditer(r"#\[cfg\((.*)\)\]", attributes)]


_ATTRIBUTES = r"((?:[ \t]*#\[[^\n]*\][ \t]*\n)+)"


def gates_of_function(text: str, name: str) -> list[list[str]] | None:
    """For each definition of `fn name` in the file: the `cfg` expressions that gate it, on the function itself, on every enclosing item
    and on the file (`#![cfg(...)]`). `None` when the file defines no such function."""
    blanked = _blank(text)
    file_gates = [m.group(1) for m in re.finditer(r"#!\[cfg\((.*)\)\]", text)]
    found = []
    for m in re.finditer(_ATTRIBUTES + r"[ \t]*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+" + re.escape(name) + r"\b", text):
        own = _cfgs(m.group(1))
        stack: list[int] = []
        for brace in re.finditer(r"[{}]", blanked[: m.start()]):
            if brace.group(0) == "{":
                stack.append(brace.start())
            elif stack:
                stack.pop()
        enclosing: list[str] = []
        for opening in stack:
            header = re.search(_ATTRIBUTES + r"[ \t]*(?:pub(?:\([^)]*\))?\s+)?(?:mod|impl|fn|async\s+fn)\b[^{};]*$", text[max(0, opening - 600): opening])
            if header:
                enclosing += _cfgs(header.group(1))
        found.append(file_gates + enclosing + own)
    return found or None


def declaration_gates(path, source_root) -> list[str]:
    """The `cfg` attributes on the `mod x;` line that declares the file `path` under a crate's `src` (`[]` for the crate root, or a file
    whose declaration is not found)."""
    from pathlib import Path

    path, source_root = Path(path), Path(source_root)
    if path.parent == source_root and path.stem in ("lib", "main"):
        return []
    stem = path.parent.name if path.stem == "mod" else path.stem
    parents = [path.parent / "mod.rs", path.parent.parent / "mod.rs", path.parent.with_suffix(".rs"), path.parent / "lib.rs", path.parent / "main.rs",
               path.parent.parent / "lib.rs"]
    for parent in parents:
        if parent.is_file() and parent != path:
            found = re.search(_ATTRIBUTES + r"[ \t]*(?:pub(?:\([^)]*\))?\s+)?mod\s+" + re.escape(stem) + r"\s*;", parent.read_text(encoding="utf-8", errors="replace"))
            if found:
                return _cfgs(found.group(1))
    return []


# ───────────────────────────── the binary's own test list ─────────────────────────────


def listed_tests(list_output: str) -> set[str]:
    """The test names in the output of `<test binary> --list` (`name: test` lines)."""
    return {m.group(1) for line in list_output.splitlines() if (m := re.match(r"^(\S+): test$", line))}

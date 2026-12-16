#!/usr/bin/env python3
"""Keep every published README readable wherever a registry renders it.

The READMEs below ship to npm, PyPI, NuGet, crates.io, pkg.go.dev, Maven/GitHub and the repository root. Those
renderers differ: NuGet disallows raw HTML and relative links, npm/PyPI/crates.io resolve relative links against the
wrong base (or not at all), and none of them understand GitHub-only syntax. This gate fails on:

- relative links, images and link reference definitions (use absolute ``https://`` URLs; ``#anchor`` links are fine);
- GitHub alert blocks (``> [!NOTE]`` and friends);
- ``mermaid`` code blocks;
- raw HTML tags outside code (``<details>``, ``<img>``, ``<br>``, ...). HTML comments are allowed, except in the
  NuGet READMEs, whose renderer prints them as text;
- code fences without a language tag;
- hard line breaks (a line ending in two spaces or a backslash);
- an SDK README whose "Library lookup" section is not the one the generator renders (targets/native_library.py: the same
  order, platform table and failures in every SDK);
- prose paragraphs longer than ``MAX_PARAGRAPH`` characters of rendered text (link targets dropped). Code blocks,
  tables, lists, headings and block quotes are not paragraphs.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MAX_PARAGRAPH = 600
NUGET_READMES = {"sdks/csharp/README.md"}


def published_readmes() -> list[str]:
    paths = ["README.md", "sdks/README.md"]
    for sdk in ("c", "csharp", "go", "java", "python", "typescript"):
        paths.append(f"sdks/{sdk}/README.md")
    paths += sorted(p.relative_to(ROOT).as_posix() for p in (ROOT / "crates").glob("*/README.md"))
    return paths


FENCE = re.compile(r"^(\s{0,3})(`{3,}|~{3,})(.*)$")
ALERT = re.compile(r"^\s*>\s*\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]", re.IGNORECASE)
INLINE_CODE = re.compile(r"(`+)(?:(?!\1).)+?\1")
LINK = re.compile(r"(!?)\[((?:[^\[\]]|\[[^\]]*\])*)\]\(\s*<?([^)\s>]*)>?(?:\s+\"[^\"]*\")?\s*\)")
REF_DEF = re.compile(r"^\s{0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s|$)")
HTML_TAG = re.compile(r"</?([A-Za-z][A-Za-z0-9-]*)(?:\s[^<>]*)?/?>")
AUTOLINK = re.compile(r"<(?:https?|mailto|ftp):[^<>\s]*>|<[^<>\s@]+@[^<>\s]+>")
HTML_COMMENT = re.compile(r"<!--[\s\S]*?-->")
LIST_ITEM = re.compile(r"^\s*(?:[-*+]|\d+[.)])\s+")
ABSOLUTE = re.compile(r"^(?:https?:|mailto:|#)", re.IGNORECASE)


def split_blocks(text: str) -> tuple[list[tuple[int, str]], list[str]]:
    """Return (non-code lines with their 1-based numbers, code blocks as blank lines; fence problems)."""
    lines = text.splitlines()
    prose: list[tuple[int, str]] = []
    problems: list[str] = []
    fence: str | None = None
    for number, line in enumerate(lines, 1):
        match = FENCE.match(line)
        if fence is None:
            if match:
                fence = match.group(2)
                info = match.group(3).strip()
                if not info:
                    problems.append(f"{number}: code fence has no language tag")
                elif info.split()[0].lower() == "mermaid":
                    problems.append(f"{number}: mermaid diagrams only render on GitHub")
                prose.append((number, ""))  # a code block ends the paragraph before it
                continue
            prose.append((number, line))
        elif match and match.group(2)[0] == fence[0] and len(match.group(2)) >= len(fence) and not match.group(3).strip():
            fence = None
    if fence is not None:
        problems.append("unterminated code fence")
    return prose, problems


def rendered_text(line: str) -> str:
    line = INLINE_CODE.sub(lambda m: m.group(0).strip("`"), line)
    return LINK.sub(lambda m: m.group(2), line)


def check_text(text: str, nuget: bool = False, max_paragraph: int = MAX_PARAGRAPH) -> list[str]:
    prose, problems = split_blocks(text)
    paragraph: list[tuple[int, str]] = []
    container: str | None = None

    def flush() -> None:
        if paragraph:
            body = " ".join(rendered_text(line.strip()) for _, line in paragraph)
            if len(body) > max_paragraph:
                problems.append(f"{paragraph[0][0]}: paragraph is {len(body)} characters (limit {max_paragraph}); "
                                "split it or use a list or table")
            paragraph.clear()

    joined = "\n".join(line for _, line in prose)
    if nuget and HTML_COMMENT.search(joined):
        problems.append("HTML comment: NuGet renders it as text")
    stripped_lines = HTML_COMMENT.sub(lambda m: "\n" * m.group(0).count("\n"), joined).split("\n")
    for (number, original), line in zip(prose, stripped_lines):
        if ALERT.match(line):
            problems.append(f"{number}: GitHub alert syntax only renders on GitHub")
        if line.endswith("  ") or (line.endswith("\\") and not line.endswith("\\\\")):
            problems.append(f"{number}: hard line break; let the renderer wrap the paragraph")
        code_free = INLINE_CODE.sub("", line)
        for match in LINK.finditer(code_free):
            target = match.group(3)
            if target and not ABSOLUTE.match(target):
                kind = "image" if match.group(1) else "link"
                problems.append(f"{number}: relative {kind} `{target}`; use an absolute https:// URL")
        ref = REF_DEF.match(code_free)
        if ref and not ABSOLUTE.match(ref.group(1)):
            problems.append(f"{number}: relative link reference `{ref.group(1)}`; use an absolute https:// URL")
        for match in HTML_TAG.finditer(AUTOLINK.sub("", code_free)):
            problems.append(f"{number}: raw HTML `<{match.group(1)}>` is stripped or escaped by registry renderers")

        block = line.strip()
        if not block:
            flush()
            container = None
            continue
        if block.startswith(">"):
            flush()
            container = "quote"
            continue
        if LIST_ITEM.match(line):
            flush()
            container = "list"
            continue
        if block.startswith(("#", "|")) or REF_DEF.match(line) or re.fullmatch(r"(?:[-*_]\s*){3,}|=+", block):
            flush()
            container = None
            continue
        # Lazy continuation of a list item or quote, or an indented paragraph inside a list item: not prose.
        if not paragraph and (container is not None or line.startswith((" ", "\t"))):
            continue
        paragraph.append((number, original))
    flush()
    return problems


def library_lookup_problems(relative: str, text: str) -> list[str]:
    """The README of an SDK that loads a library carries the generator's one "Library lookup" section, verbatim."""
    sys.path.append(str(ROOT / "sdks/generator"))
    from targets import native_library

    sdk = relative.removeprefix("sdks/").removesuffix("/README.md")
    if sdk not in native_library.PACKAGE_ROOT:
        return []
    return [] if native_library.markdown(sdk) in text else ["1: the Library lookup section is not the generator's (sdks/generator/targets/native_library.py markdown())"]


def main(argv: list[str] | None = None) -> int:
    paths = (argv if argv else None) or published_readmes()
    failures = 0
    for relative in paths:
        path = ROOT / relative
        text = path.read_text(encoding="utf-8")
        problems = check_text(text, nuget=relative in NUGET_READMES) + library_lookup_problems(relative, text)
        for problem in problems:
            print(f"{relative}:{problem}")
        failures += len(problems)
    if failures:
        print(f"FAIL: {failures} README formatting problem(s)")
        return 1
    print(f"PASS: {len(paths)} published READMEs are portable and scannable (paragraph limit {MAX_PARAGRAPH} chars)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

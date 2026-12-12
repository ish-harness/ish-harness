"""Published READMEs must render on every registry (check_readme_format.py)."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import pytest

CONFORMANCE = Path(__file__).resolve().parents[1]


def load():
    spec = importlib.util.spec_from_file_location("check_readme_format", CONFORMANCE / "check_readme_format.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["check_readme_format"] = module
    spec.loader.exec_module(module)
    return module


GATE = load()
FENCE = "`" * 3


def problems(text: str, nuget: bool = False) -> list[str]:
    return GATE.check_text(text, nuget=nuget)


def test_repository_readmes_pass(capsys: pytest.CaptureFixture[str]) -> None:
    assert GATE.main([]) == 0
    assert "PASS" in capsys.readouterr().out


def test_published_readmes_cover_every_registry() -> None:
    paths = set(GATE.published_readmes())
    for required in ("README.md", "sdks/typescript/README.md", "sdks/python/README.md", "sdks/csharp/README.md",
                     "sdks/go/README.md", "sdks/java/README.md", "sdks/c/README.md",
                     "crates/ish-core/README.md", "crates/ish-harness/README.md"):
        assert required in paths
    assert all((GATE.ROOT / path).is_file() for path in paths)


def test_clean_readme_passes() -> None:
    text = (
        "# Title\n\nShort summary with [a link](https://example.com) and [an anchor](#install).\n\n"
        f"## Install\n\n{FENCE}bash\nnpm install x\n{FENCE}\n\n"
        "- a list item\n  continued on an indented line\nand lazily continued\n\n"
        "| a | b |\n| --- | --- |\n| `<T>` | <https://example.com> |\n\n"
        "Inline `<placeholder>` code is fine.\n"
    )
    assert problems(text) == []


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        ("See [the C ABI](../c/README.md).\n", "relative link `../c/README.md`"),
        ("See [the license](LICENSE).\n", "relative link `LICENSE`"),
        ("![logo](docs/logo.png)\n", "relative image `docs/logo.png`"),
        ("[![badge](https://img.shields.io/x.svg)](crates/ish-core/)\n", "relative link `crates/ish-core/`"),
        ("See [the docs][docs].\n\n[docs]: docs/index.md\n", "relative link reference `docs/index.md`"),
    ],
)
def test_relative_links_and_images_fail(text: str, expected: str) -> None:
    assert any(expected in problem for problem in problems(text))


def test_links_inside_code_are_ignored() -> None:
    assert problems(f"Use `[x](y.md)` literally.\n\n{FENCE}markdown\n[x](y.md)\n{FENCE}\n") == []


@pytest.mark.parametrize("kind", ["NOTE", "TIP", "IMPORTANT", "WARNING", "CAUTION"])
def test_github_alerts_fail(kind: str) -> None:
    assert any("GitHub alert" in p for p in problems(f"> [!{kind}]\n> Something.\n"))


def test_mermaid_fails() -> None:
    assert any("mermaid" in p for p in problems(f"{FENCE}mermaid\ngraph TD; A-->B\n{FENCE}\n"))


@pytest.mark.parametrize(
    ("text", "tag"),
    [
        ("<details>\n<summary>More</summary>\n\nText.\n</details>\n", "details"),
        ('<img src="https://example.com/x.png">\n', "img"),
        ("Line one<br>line two.\n", "br"),
        ('<div align="center">Title</div>\n', "div"),
        ("<table><tr><td>x</td></tr></table>\n", "table"),
        ("Pass --ui-dir <dir> to serve the UI.\n", "dir"),
    ],
)
def test_raw_html_fails(text: str, tag: str) -> None:
    assert any(f"raw HTML `<{tag}>`" in p for p in problems(text))


def test_html_comments_fail_only_for_nuget() -> None:
    text = "<!-- Generated; DO NOT EDIT. -->\n# Title\n"
    assert problems(text) == []
    assert any("HTML comment" in p for p in problems(text, nuget=True))


def test_untagged_code_fence_fails() -> None:
    assert any("no language tag" in p for p in problems(f"{FENCE}\nnpm install x\n{FENCE}\n"))
    assert problems(f"{FENCE}text\nplain\n{FENCE}\n") == []


@pytest.mark.parametrize("ending", ["  ", "\\"])
def test_hard_line_breaks_fail(ending: str) -> None:
    assert any("hard line break" in p for p in problems(f"First line{ending}\nsecond line.\n"))


def test_long_paragraph_fails() -> None:
    sentence = "This sentence pads a prose paragraph well past the limit. "
    long_paragraph = sentence * (GATE.MAX_PARAGRAPH // len(sentence) + 2)
    assert any("paragraph is" in p for p in problems(long_paragraph + "\n"))
    # A soft-wrapped paragraph is measured as one paragraph.
    assert any("paragraph is" in p for p in problems(long_paragraph.replace(". ", ".\n") + "\n"))


def test_link_targets_do_not_count_towards_paragraph_length() -> None:
    url = "https://github.com/ish-harness/ish-harness/blob/main/" + "x" * GATE.MAX_PARAGRAPH
    assert problems(f"See [the file]({url}).\n") == []


@pytest.mark.parametrize(
    "block",
    [
        "- " + "item text " * 100,
        "| " + "cell " * 150 + "|",
        "> " + "quoted " * 120,
        FENCE + "text\n" + "code " * 200 + "\n" + FENCE,
    ],
)
def test_lists_tables_quotes_and_code_are_not_paragraphs(block: str) -> None:
    assert not any("paragraph is" in p for p in problems(block + "\n"))


def test_code_block_separates_paragraphs() -> None:
    half = "word " * (GATE.MAX_PARAGRAPH // 8)
    assert problems(f"{half}\n{FENCE}bash\nls\n{FENCE}\n{half}\n") == []

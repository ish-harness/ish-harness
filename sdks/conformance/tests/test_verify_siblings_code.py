"""The ish-code part of the sibling-repository check: links and install text."""

import importlib.util
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
README = """# ISH Code

See the [harness](https://github.com/ish-harness/ish-harness), its
[guide](https://github.com/ish-harness/ish-harness/blob/main/guide.md#first-steps), [notes](docs/notes.md#one) and
the [site](https://ish-harness.github.io/docs/ish-code). Needs Rust 1.97 or newer.

```sh
cargo install ish-cli
curl -fsSL https://raw.githubusercontent.com/ish-harness/ish-harness/main/scripts/install_ish.sh | ISH_VERSION=1.2.3 sh
```
"""


def load():
    path = ROOT / "sdks/conformance/verify_siblings.py"
    spec = importlib.util.spec_from_file_location("verify_siblings_code", path)
    gate = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(gate)
    return gate


@pytest.fixture
def repos(tmp_path):
    tree, code, site = tmp_path / "tree", tmp_path / "code", tmp_path / "site"
    files = {
        tree / "Cargo.toml": '[workspace.package]\nversion = "1.2.3"\nrust-version = "1.97"\n',
        tree / "crates/ish-cli/Cargo.toml": '[package]\nname = "ish-cli"\n[[bin]]\nname = "ish"\npath = "src/main.rs"\n',
        tree / "crates/ish-core/Cargo.toml": '[package]\nname = "ish-core"\n',
        tree / "scripts/install_ish.sh": (ROOT / "scripts/install_ish.sh").read_text(),
        tree / "guide.md": "# Guide\n\n## First steps\n",
        code / "README.md": README,
        code / "docs/notes.md": "# One\n\n[back](../README.md#ish-code)\n",
        site / "docs/code.mdx": "---\ntitle: Code\nslug: /ish-code\n---\n# Code\n",
    }
    for path, text in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    return tree, code, site


def check(repos, tmp_path, extra="", readme=None, with_site=True):
    tree, code, site = repos
    (code / "README.md").write_text((README if readme is None else readme) + extra)
    gate = load()
    ctx = gate.Ctx(tmp_path / "work", ["rust"])
    gate.verify_code(ctx, code, tree, site if with_site else None)
    return ctx.results[("code", "-")]


def test_a_readme_that_matches_the_tree_passes(repos, tmp_path):
    assert all(ok for ok, _ in check(repos, tmp_path).values())


@pytest.mark.parametrize("link,reason", [
    ("[x](docs/gone.md)", "ish-code has no docs/gone.md"),
    ("[x](../other/README.md)", "points outside"),
    ("[x](docs/notes.md#two)", "no heading #two"),
    ("[x](#nothing)", "no heading #nothing"),
    ("[x]: docs/gone.md", "ish-code has no docs/gone.md"),
    ("[x](https://github.com/ish-harness/ish-harness/blob/main/gone.md)", "ish-harness has no gone.md"),
    ("[x](https://github.com/ish-harness/ish-harness/blob/main/guide.md#gone)", "no heading #gone"),
    ("https://raw.githubusercontent.com/ish-harness/ish-code/main/install.sh", "ish-code has no install.sh"),
    ("[x](https://github.com/ish-harness/ish-gone)", "unknown repository"),
    ("[x](https://ish-harness.github.io/docs/gone)", "no page /docs/gone"),
])
def test_a_broken_link_fails(repos, tmp_path, link, reason):
    ok, detail = check(repos, tmp_path, f"\n{link}\n")["links"]
    assert ok is False and reason in detail


def test_a_site_link_fails_without_the_site(repos, tmp_path):
    ok, detail = check(repos, tmp_path, with_site=False)["links"]
    assert ok is False and "needs --site" in detail


@pytest.mark.parametrize("command,reason", [
    ("cargo install ish-code", "no crate ish-code"),
    ("cargo install ish-core", "has no binary"),
    ("cargo install --path .", "no crate at ."),
    ("cargo install ish-cli --version 1.2.2", "version 1.2.2"),
    ("cargo build --release -p ish-gone", "no crate ish-gone"),
    ("ISH_VERSION=1.2.2 sh install_ish.sh", "version 1.2.2"),
    ("sh install_ish.sh", "needs ISH_VERSION"),
    ("ISH_VERSION=1.2.3 ISH_CODE_REF=main sh install_ish.sh", "reads no ISH_CODE_REF"),
    ("sh scripts/gone.sh", "no scripts/gone.sh"),
])
def test_wrong_install_text_fails(repos, tmp_path, command, reason):
    for text in (f"\n```sh\n{command}\n```\n", f"\nRun `{command}`.\n"):
        ok, detail = check(repos, tmp_path, text)["install"]
        assert ok is False and reason in detail


def test_another_rust_version_fails(repos, tmp_path):
    ok, detail = check(repos, tmp_path, "\nNeeds Rust 1.80.\n")["install"]
    assert ok is False and "Rust 1.80" in detail


def test_a_readme_without_install_text_or_none_at_all_fails(repos, tmp_path):
    ok, detail = check(repos, tmp_path, readme="# ISH Code\n")["install"]
    assert ok is False and "how to install" in detail
    (repos[1] / "README.md").unlink()
    gate = load()
    ctx = gate.Ctx(tmp_path / "work", ["rust"])
    gate.verify_code(ctx, repos[1], repos[0], repos[2])
    assert ctx.results[("code", "-")]["readme"][0] is False


def test_the_command_checks_ish_code_alone_without_building(repos, tmp_path, monkeypatch, capsys):
    gate = load()
    monkeypatch.setattr(gate, "verify_packages", lambda *_: pytest.fail("nothing is built for --code alone"))
    arguments = ["--code", str(repos[1]), "--tree", str(repos[0]), "--work", str(tmp_path / "work")]
    assert gate.main(arguments) == 1  # the site link needs --site
    assert "RESULT: FAIL" in capsys.readouterr().out


def test_the_ish_code_readme_of_this_tree_has_right_install_text():
    problems, installs = load().install_problems((ROOT / "crates/ish-code/README.md").read_text(), ROOT / "crates/ish-code", ROOT)
    assert problems == [] and installs

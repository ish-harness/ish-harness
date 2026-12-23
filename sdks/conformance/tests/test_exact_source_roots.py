"""What is not SDK source is a list of exact roots (generate.NOT_SDK_SOURCE): the SDK's own tests, its conformance runner and build
output. A folder that only has such a name, anywhere else in an SDK's tree, is SDK source: `generate.py --check` reports a file in it
that the generator does not write, and the wrapper-only and decision gates read it. Each test plants such a file."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import types
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[3]
GEN = REPO / "sdks/generator"
sys.path.insert(0, str(GEN))

import check_template_decisions as decisions  # noqa: E402
import generate  # noqa: E402

SPEC = importlib.util.spec_from_file_location("check_wrapper_only_roots", REPO / "sdks/conformance/check_wrapper_only.py")
wrapper = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = wrapper
SPEC.loader.exec_module(wrapper)

# Per SDK: files in folders that are named like an excluded root but are not one (SDK source), and files under the real roots (not source).
SOURCE = {
    "go": ["ish/tests/planted.go", "ish/cmd/planted.go", "internal/core/examples/planted.go", "internal/conformance/planted.go", "cmd/planted/main.go"],
    "csharp": ["ish/tests/Planted.cs", "ish/conformance/Planted.cs", "native/bin/Planted.cs", "ish/obj/Planted.cs", "examples/Planted.cs"],
    "java": ["src/main/java/io/github/ishharness/test/Planted.java", "src/main/java/io/github/ishharness/target/Planted.java",
             "src/main/java/io/github/ishharness/conformance/Planted.java", "src/main/java/examples/Planted.java"],
    "python": ["src/ish/tests/planted.py", "src/ish/examples/planted.py", "src/ish/dist/planted.py", "src/ish/conformance/planted.py"],
    "rust": ["src/bin/planted.rs", "src/examples/planted.rs", "src/target/planted.rs", "src/cmd/planted.rs", "examples/planted.rs"],
    "typescript": ["src/test/planted.ts", "src/dist/planted.ts", "src/examples/planted.ts", "src/node_modules/planted.ts", "scripts/test/planted.mjs"],
}
NOT_SOURCE = {
    "go": ["tests/planted_test.go", "cmd/conformance/planted.go"],
    "csharp": ["tests/Planted.cs", "conformance/Planted.cs", "bin/Planted.cs", "obj/Planted.cs", "tests/obj/Planted.cs"],
    "java": ["src/test/java/Planted.java", "conformance/src/Planted.java", "target/Planted.java"],
    "python": ["tests/test_planted.py", ".venv/lib/planted.py"],
    "rust": ["tests/planted.rs", "src/tests/planted.rs", "target/planted.rs"],
    "typescript": ["test/planted.mjs", "node_modules/pkg/index.js", "dist/planted.js"],
}

RUNNER = {"cmd/conformance/planted.go", "conformance/Planted.cs", "conformance/src/Planted.java"}


def _target(sdk: str, root: Path) -> types.SimpleNamespace:
    real = generate.TARGETS[sdk]
    tree = root / real.SOURCE_ROOT.relative_to(REPO)
    return types.SimpleNamespace(NAME=sdk, SOURCE_ROOT=tree, OUT=root / real.OUT.relative_to(REPO), OWNED_DIRS=(), COMMITTED=(),
                                 render=lambda spec: {})


def _plant(tree: Path, files: list[str]) -> None:
    for rel in files:
        (tree / rel).parent.mkdir(parents=True, exist_ok=True)
        (tree / rel).write_text("", encoding="utf-8")


def test_the_exact_roots_are_the_test_runner_and_build_folders_of_each_sdk() -> None:
    assert set(generate.NOT_SDK_SOURCE) == set(SOURCE) == set(NOT_SOURCE)
    for sdk, roots in generate.NOT_SDK_SOURCE.items():
        assert roots == generate.TEST_ROOTS.get(sdk, ()) + generate.RUNNER_ROOTS.get(sdk, ()) + generate.BUILD_ROOTS.get(sdk, ())
        assert all(root and not root.startswith("/") and ".." not in root for root in roots), sdk


@pytest.mark.parametrize("sdk", sorted(SOURCE))
def test_a_file_in_a_folder_that_only_has_an_excluded_name_is_not_written_by_the_generator(sdk: str, tmp_path: Path, capsys, monkeypatch) -> None:
    monkeypatch.setattr(generate, "ROOT", tmp_path)
    target = _target(sdk, tmp_path)
    _plant(target.SOURCE_ROOT, SOURCE[sdk] + NOT_SOURCE[sdk])
    assert generate.unknown_sources(target, {}) == sorted(SOURCE[sdk])
    (target.OUT).mkdir(parents=True, exist_ok=True)
    assert generate.run_target(target, None, True) == 1
    reported = capsys.readouterr().err
    for rel in SOURCE[sdk]:
        assert f"\n  {rel} (not written by the generator" in reported, rel
    for rel in NOT_SOURCE[sdk]:
        assert f"\n  {rel} (" not in reported, rel


# The wrapper-only gate reads each SDK from its source base; the files of SOURCE that lie under that base, with a callable over the branch budget.
OVER_BUDGET = {
    "go": ("ish/tests/planted.go", "package ish\n\nfunc planted(a, b, c, d, e bool) bool { return a && b || c && d || e }\n"),
    "csharp": ("ish/tests/Planted.cs", "class Planted { bool F(bool a, bool b, bool c, bool d, bool e) { return a && b || c && d || e; } }\n"),
    "java": ("src/main/java/io/github/ishharness/test/Planted.java", "class Planted { boolean f(boolean a, boolean b, boolean c, boolean d, boolean e) { return a && b || c && d || e; } }\n"),
    "python": ("src/ish/examples/planted.py", "def planted(a, b, c, d, e):\n    return a and b or c and d or e\n"),
    "rust": ("src/bin/planted.rs", "fn planted(a: bool, b: bool, c: bool, d: bool, e: bool) -> bool { a && b || c && d || e }\n"),
    "typescript": ("src/dist/planted.ts", "export function planted(a: boolean, b: boolean, c: boolean, d: boolean, e: boolean): boolean { return (a && b) || (c && d) || e; }\n"),
}


def _seeded(root: Path) -> Path:
    for base, suffix in wrapper.SOURCES.values():
        extension = suffix if isinstance(suffix, str) else suffix[0]
        if not any((root / base).rglob("*" + extension)):
            (root / base).mkdir(parents=True, exist_ok=True)
            (root / base / f"seed{extension}").write_text("", encoding="utf-8")
    return root


@pytest.mark.parametrize("sdk", sorted(OVER_BUDGET))
def test_the_wrapper_only_gate_reads_a_folder_that_only_has_an_excluded_name(sdk: str, tmp_path: Path) -> None:
    rel, source = OVER_BUDGET[sdk]
    tree = tmp_path / generate.TARGETS[sdk].SOURCE_ROOT.relative_to(REPO)
    _plant(tree, NOT_SOURCE[sdk])
    (tree / rel).parent.mkdir(parents=True, exist_ok=True)
    (tree / rel).write_text(source, encoding="utf-8")
    listed = {p.relative_to(tree).as_posix() for p in wrapper.source_files(sdk, _seeded(tmp_path))}
    assert rel in listed
    assert not listed & set(NOT_SOURCE[sdk])
    over = [c for c in wrapper.scan(tmp_path)["callables"] if c["branches"] > wrapper.MAX_BRANCHES]
    assert [(c["sdk"], c["file"]) for c in over] == [(sdk, (tree / rel).relative_to(tmp_path).as_posix())]


def test_a_rust_file_named_like_the_generated_test_module_is_read_anywhere_but_at_its_own_path(tmp_path: Path) -> None:
    src = tmp_path / "crates/ish-harness/src"
    _plant(src, ["envelope_tests.rs", "inner/envelope_tests.rs", "runtime.rs"])
    assert [p.relative_to(src).as_posix() for p in wrapper.source_files("rust", tmp_path)] == ["inner/envelope_tests.rs", "runtime.rs"]


BANNER = "Code generated by sdks/generator/generate.py; DO NOT EDIT."
# A generated file outside the main source globs whose path contains the word `test` without being under a test root: SDK code, read by
# the decision gate (here it words an error of its own).
DECISION = {
    "typescript": ("scripts/latest.mjs", f"// {BANNER}\nexport function f() {{\n  throw new Error(\"the package is not the latest one\");\n}}\n"),
    "go": ("native/attest/bundle.go", f"// {BANNER}\npackage attest\n\nfunc f() error {{\n\treturn errors.New(\"the bundle is not attested\")\n}}\n"),
    "python": ("contest_build.py", f"# {BANNER}\ndef f():\n    raise ValueError(\"the build is not a contest\")\n"),
}


@pytest.mark.parametrize("sdk", sorted(DECISION))
def test_the_decision_gate_reads_a_generated_file_whose_path_only_contains_the_word_test(sdk: str, tmp_path: Path) -> None:
    rel, source = DECISION[sdk]
    tree = tmp_path / decisions.SDK_ROOTS[sdk]
    (tree / rel).parent.mkdir(parents=True, exist_ok=True)
    (tree / rel).write_text(source, encoding="utf-8")
    for other in NOT_SOURCE[sdk]:  # the same text under a real test or build root is a test program or build output
        if other in RUNNER:
            continue  # the conformance runner's generated sources are read by this gate
        (tree / other).parent.mkdir(parents=True, exist_ok=True)
        (tree / other).write_text(source, encoding="utf-8")
    findings, _ = decisions.scan_tree(tmp_path, (sdk,))
    assert {f.path for f in findings if f.rule == "ERR-TEXT"} == {f"{decisions.SDK_ROOTS[sdk]}/{rel}"}


def test_no_rust_binary_folder_is_kept_out_of_git_ignore_for_hand_written_sources() -> None:
    """`crates/ish-harness/src/bin/` was un-ignored for hand-written `*.rs` files that no gate read. The crate has no such folder: a file
    planted there is ignored by git like any `bin/` and, if it exists on disk, is a source file the generator does not write (above)."""
    ignore = (REPO / ".gitignore").read_text(encoding="utf-8")
    assert "crates/ish-harness/src/bin" not in ignore
    ignored = subprocess.run(["git", "-C", str(REPO), "check-ignore", "-q", "crates/ish-harness/src/bin/planted.rs"], check=False)
    assert ignored.returncode == 0
    assert not generate.is_sdk_source("rust", Path("src/tests/planted.rs")) and generate.is_sdk_source("rust", Path("src/bin/planted.rs"))

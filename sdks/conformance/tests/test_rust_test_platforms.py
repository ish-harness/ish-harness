"""`platforms` of a `rust_tests` suite: how the source's `cfg` gates are read, how the coverage gate ties a suite's list to them, and how
run.py treats a listed system (the test must run and pass) and an unlisted one (the test must be absent from the binary's `--list`)."""

import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import check_conformance_coverage as cov  # noqa: E402
import rust_test_platforms as rtp  # noqa: E402
import run  # noqa: E402

UNIX = frozenset({"linux", "macos"})
EVERY = frozenset(rtp.PLATFORMS)


# ───────────────────────────── cfg expressions ─────────────────────────────


@pytest.mark.parametrize(
    "gates,expected",
    [
        ([], EVERY),
        (["unix"], UNIX),
        (["windows"], {"windows"}),
        (['target_os = "linux"'], {"linux"}),
        (['target_os = "macos"'], {"macos"}),
        (["not(windows)"], UNIX),
        (["not(unix)"], {"windows"}),
        (['all(unix, not(target_os = "macos"))'], {"linux"}),
        (['any(target_os = "linux", windows)'], {"linux", "windows"}),
        (["test"], EVERY),
        (['feature = "acp-validate"'], EVERY),
        (["unix", 'target_os = "linux"'], {"linux"}),  # every gate must hold: the function's, then each enclosing item's
        (["unix", "windows"], set()),
    ],
)
def test_the_systems_a_gate_holds_on(gates, expected):
    assert rtp.platforms_where(gates) == frozenset(expected)


@pytest.mark.parametrize("gate", ['target_pointer_width = "64"', "miri", "all(unix,"])
def test_a_gate_it_cannot_evaluate_is_refused_not_guessed(gate):
    with pytest.raises((ValueError, IndexError)):
        rtp.platforms_where([gate])


# ───────────────────────────── reading the source ─────────────────────────────

SOURCE = '''
#![cfg(any(unix, windows))]

use std::sync::Arc;

#[test]
fn everywhere() {}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn unix_only() {}

#[cfg(windows)]
#[tokio::test]
async fn windows_only() {}

// A comment with a brace { and #[cfg(windows)] must not count.
#[cfg(target_os = "linux")]
#[test]
fn linux_only() { let _ = "} unbalanced in a string {"; let _c = '{'; }

#[cfg(unix)]
mod shell {
    use super::*;

    #[tokio::test]
    async fn in_a_unix_module() {}

    #[cfg(target_os = "linux")]
    #[test]
    fn in_a_unix_module_for_linux() {}

    mod inner {
        #[test]
        fn two_levels_down() {}
    }
}

#[cfg(windows)]
mod gone_again {
    #[test]
    fn windows_module() {}
}

#[test]
fn after_the_modules() {}
'''


def where(name, text=SOURCE):
    sets = rtp.gates_of_function(text, name)
    assert sets is not None, name
    out = frozenset(rtp.PLATFORMS)
    for gates in sets:
        out &= rtp.platforms_where(gates)
    return out


@pytest.mark.parametrize(
    "name,expected",
    [
        ("everywhere", EVERY),
        ("unix_only", UNIX),
        ("windows_only", {"windows"}),
        ("linux_only", {"linux"}),
        ("in_a_unix_module", UNIX),
        ("in_a_unix_module_for_linux", {"linux"}),
        ("two_levels_down", UNIX),
        ("windows_module", {"windows"}),
        ("after_the_modules", EVERY),
    ],
)
def test_the_gates_of_a_function_include_its_modules(name, expected):
    assert where(name) == frozenset(expected)


def test_a_file_level_gate_applies_to_every_test_in_it():
    text = "#![cfg(unix)]\n\n#[test]\nfn only_here() {}\n"
    assert where("only_here", text) == UNIX


def test_a_function_the_file_does_not_define_has_no_gates():
    assert rtp.gates_of_function(SOURCE, "missing") is None


def test_a_gate_on_the_mod_declaration_reaches_the_tests_of_its_file(tmp_path):
    src = tmp_path / "src"
    src.mkdir()
    (src / "lib.rs").write_text("pub mod always;\n#[cfg(unix)]\nmod unix_only;\n", encoding="utf-8")
    (src / "always.rs").write_text("", encoding="utf-8")
    (src / "unix_only.rs").write_text("", encoding="utf-8")
    assert rtp.declaration_gates(src / "always.rs", src) == []
    assert rtp.declaration_gates(src / "unix_only.rs", src) == ["unix"]
    assert rtp.declaration_gates(src / "lib.rs", src) == []


# ───────────────────────────── the declaration of a suite ─────────────────────────────


def test_a_suite_without_platforms_is_for_every_system():
    assert rtp.suite_platforms({"package": "p", "tests": ["a"]}) == (EVERY, [])


def test_a_suite_lists_its_systems():
    assert rtp.suite_platforms({"platforms": ["linux", "macos"]}) == (UNIX, [])


@pytest.mark.parametrize(
    "suite,fragment",
    [
        ({"os": "linux"}, "`os` is gone"),
        ({"platforms": []}, "non-empty list"),
        ({"platforms": "linux"}, "non-empty list"),
        ({"platforms": ["freebsd"]}, "non-empty list"),
        ({"platforms": ["linux", "linux"]}, "twice"),
        ({"platforms": ["linux", "macos", "windows"]}, "every system"),
    ],
)
def test_a_malformed_declaration_is_a_problem(suite, fragment):
    _, problems = rtp.suite_platforms(suite)
    assert any(fragment in problem for problem in problems), problems


# ───────────────────────────── the coverage gate ─────────────────────────────

TESTS_RS = '''
#[test]
fn everywhere() {}

#[cfg(unix)]
#[test]
fn unix_only() {}

#[cfg(windows)]
#[test]
fn windows_only() {}

#[cfg(unix)]
mod shell {
    #[test]
    fn in_a_unix_module() {}
}
'''


def crate_with(root: Path):
    (root / "crates" / "pkg" / "tests").mkdir(parents=True)
    (root / "crates" / "pkg" / "Cargo.toml").write_text('[package]\nname = "pkg"\n', encoding="utf-8")
    (root / "crates" / "pkg" / "tests" / "t.rs").write_text(TESTS_RS, encoding="utf-8")


def gate(suites):
    listed = [f"pkg/t::{name}" for suite in suites for name in suite["tests"]]
    case = {"id": "c", "kind": "rust_tests", "level": "rust", "sdks": ["rust"], "suites": [{"package": "pkg", "target": "t", **s} for s in suites],
            "expected": {"passed": listed}}
    with tempfile.TemporaryDirectory() as raw:
        root = Path(raw)
        crate_with(root)
        return cov.check_rust_tests(root, case)


def test_each_suite_names_exactly_the_systems_its_tests_are_compiled_for():
    assert gate([{"tests": ["everywhere"]},
                 {"tests": ["unix_only", "shell::in_a_unix_module"], "platforms": ["linux", "macos"]},
                 {"tests": ["windows_only"], "platforms": ["windows"]}]) == []


def test_a_unix_test_in_a_suite_for_every_system_is_a_problem():
    problems = gate([{"tests": ["unix_only"]}])
    assert any("unix_only is compiled for ['linux', 'macos']" in p for p in problems), problems


def test_a_test_in_a_unix_module_is_unix_only_though_it_has_no_gate_of_its_own():
    problems = gate([{"tests": ["shell::in_a_unix_module"]}])
    assert any("is compiled for ['linux', 'macos']" in p for p in problems), problems


def test_a_suite_cannot_list_fewer_systems_than_the_test_runs_on():
    # Listing an everywhere-test for Linux alone would let macOS and Windows skip it unnoticed.
    problems = gate([{"tests": ["everywhere"], "platforms": ["linux"]}])
    assert any("everywhere is compiled for ['linux', 'macos', 'windows'] but its suite says platforms=['linux']" in p for p in problems), problems
    problems = gate([{"tests": ["unix_only"], "platforms": ["linux"]}])
    assert any("unix_only is compiled for ['linux', 'macos']" in p for p in problems), problems


def test_a_suite_cannot_list_more_systems_than_the_test_is_compiled_for():
    problems = gate([{"tests": ["windows_only"], "platforms": ["linux", "windows"]}])
    assert any("windows_only is compiled for ['windows']" in p for p in problems), problems


def test_the_old_os_member_and_bad_lists_are_reported():
    assert any("`os` is gone" in p for p in gate([{"tests": ["unix_only"], "os": "linux"}]))
    assert any("non-empty list" in p for p in gate([{"tests": ["everywhere"], "platforms": ["beos"]}]))


def test_the_committed_cases_pass_the_gate():
    assert cov.check_rust_tests  # the real tree: every committed rust_tests case
    import json

    cases = json.loads((HERE / "cases.json").read_text(encoding="utf-8"))["cases"]
    problems = [p for case in cases if case.get("kind") == "rust_tests" for p in cov.check_rust_tests(HERE.parents[1], case)]
    assert problems == []


# ───────────────────────────── run.py ─────────────────────────────

CASE = {
    "id": "case",
    "kind": "rust_tests",
    "level": "rust",
    "sdks": ["rust"],
    "suites": [
        {"package": "pkg", "target": "t", "tests": ["everywhere"]},
        {"package": "pkg", "target": "t", "tests": ["unix_only"], "platforms": ["linux", "macos"]},
        {"package": "pkg", "target": "t", "tests": ["windows_only"], "platforms": ["windows"]},
    ],
    "expected": {"passed": ["pkg/t::everywhere", "pkg/t::unix_only", "pkg/t::windows_only"]},
}


class FakeCargo:
    """Stands in for `cargo test`: `binary` is what `--list` shows; `runs` is what `--exact` finds (name -> outcome)."""

    def __init__(self, binary, runs=None):
        self.binary = binary
        self.runs = runs
        self.commands = []

    def __call__(self, command, *args, **kwargs):
        self.commands.append(list(command))
        tail = command[command.index("--") + 1:]
        if tail == ["--list"]:
            out = "".join(f"{name}: test\n" for name in self.binary) + f"\n{len(self.binary)} tests, 0 benchmarks\n"
        else:
            names = [n for n in tail if not n.startswith("--") and not n.isdigit()]
            out = "".join(f"test {n} ... {(self.runs or {}).get(n, 'ok') if n in self.binary else ''}\n" for n in names if n in self.binary)
        return subprocess.CompletedProcess(command, 0, stdout=out, stderr="")

    def exact(self):
        return [c for c in self.commands if "--exact" in c]


@pytest.fixture()
def cargo(monkeypatch):
    def install(binary, runs=None):
        fake = FakeCargo(binary, runs)
        monkeypatch.setattr(run, "_tool_run", fake)
        return fake

    return install


def test_a_unix_run_runs_the_unix_tests_and_proves_the_windows_one_absent(cargo, capsys):
    fake = cargo(["everywhere", "unix_only"])
    result = run.run_rust_tests("rust", CASE, platform="macos")
    assert result == {"passed": ["pkg/t::everywhere", "pkg/t::unix_only"], "not_applicable": ["pkg/t::windows_only"]}
    assert "NOT APPLICABLE on macos: pkg/t::windows_only" in capsys.readouterr().out
    assert [c[c.index("--exact") + 3:] for c in fake.exact()] == [["everywhere"], ["unix_only"]]  # the unlisted test is never run


def test_a_windows_run_runs_the_windows_test_and_proves_the_unix_one_absent(cargo, capsys):
    cargo(["everywhere", "windows_only"])
    result = run.run_rust_tests("rust", CASE, platform="windows")
    assert result == {"passed": ["pkg/t::everywhere", "pkg/t::windows_only"], "not_applicable": ["pkg/t::unix_only"]}
    assert "NOT APPLICABLE on windows: pkg/t::unix_only" in capsys.readouterr().out


def test_a_test_that_exists_where_the_suite_says_it_does_not_fails_the_case(cargo):
    # The suite says Windows has no `unix_only`, but the Windows binary has it: the list was wrong, not the system.
    cargo(["everywhere", "unix_only", "windows_only"])
    with pytest.raises(AssertionError, match="unix_only is in the test binary on windows"):
        run.run_rust_tests("rust", CASE, platform="windows")


def test_a_missing_test_on_a_listed_system_still_fails(cargo):
    cargo(["everywhere", "windows_only"])  # `unix_only` is not in the macOS binary
    with pytest.raises(AssertionError, match="unix_only did not pass \\(it did not run\\)"):
        run.run_rust_tests("rust", CASE, platform="macos")
    cargo(["unix_only", "windows_only"])
    with pytest.raises(AssertionError, match="everywhere did not pass \\(it did not run\\)"):
        run.run_rust_tests("rust", CASE, platform="windows")


def test_a_failing_test_on_a_listed_system_fails(cargo):
    cargo(["everywhere", "unix_only"], runs={"unix_only": "FAILED"})
    with pytest.raises(AssertionError, match="unix_only did not pass \\(FAILED\\)"):
        run.run_rust_tests("rust", CASE, platform="linux")


def test_an_unlisted_system_that_cannot_list_the_binary_fails(monkeypatch):
    monkeypatch.setattr(run, "_tool_run", lambda command, *a, **k: subprocess.CompletedProcess(command, 101, stdout="", stderr="error: could not compile"))
    only_unix = {**CASE, "suites": [CASE["suites"][1]], "expected": {"passed": ["pkg/t::unix_only"]}}
    with pytest.raises(AssertionError, match="--list of pkg/t exited 101"):
        run.run_rust_tests("rust", only_unix, platform="windows")


def test_the_observation_does_not_depend_on_the_system(cargo):
    cargo(["everywhere", "unix_only"])
    on_unix = run.platform_independent(run.run_rust_tests("rust", CASE, platform="linux"), CASE)
    cargo(["everywhere", "windows_only"])
    on_windows = run.platform_independent(run.run_rust_tests("rust", CASE, platform="windows"), CASE)
    assert on_unix == on_windows == {"passed": CASE["expected"]["passed"]}


def test_a_case_whose_tests_all_run_everywhere_is_reported_as_it_always_was(cargo):
    case = {**CASE, "suites": [CASE["suites"][0]], "expected": {"passed": ["pkg/t::everywhere"]}}
    cargo(["everywhere"])
    result = run.run_rust_tests("rust", case, platform="windows")
    assert result == {"passed": ["pkg/t::everywhere"], "not_applicable": []}
    assert run.platform_independent(result, case) == {"passed": ["pkg/t::everywhere"]}

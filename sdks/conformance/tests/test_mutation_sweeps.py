"""main() of the fault-injection and mutation sweeps, end to end on a small trace with the SDK runs stubbed: which
SDKs are swept, when a pair counts as killed, vacuous or undecided, the sample of --limit and the exit status."""

import contextlib
import io
import json
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import check_unit_test_mutation as units_sweep  # noqa: E402
import check_wrapper_fault_injection as sweep  # noqa: E402
import hooked_library  # noqa: E402
import sweep_common  # noqa: E402

FAULT = "fault injected into operation '{op}' by ISH_ABI_FAULT_INJECT"


def setup(monkeypatch, tmp_path, trace: dict, behave):
    """Points the sweep at a fabricated trace, case list and empty ledgers; ``behave(sdk, case_id, env)`` stands in
    for one SDK run: it returns the operation names Rust traced and raises to fail the case."""
    cases = sorted({key.split("|")[0] for key in trace})
    (tmp_path / "cases.json").write_text(json.dumps({"cases": [{"id": c, "kind": "plain"} for c in cases]}))
    for name in ("fault.json", "mutation.json"):
        (tmp_path / name).write_text(json.dumps({"schema_version": 1, "survivors": {}}))
    trace_file = tmp_path / "trace.json"
    trace_file.write_text(json.dumps(trace))
    monkeypatch.setattr(sweep, "CASES", tmp_path / "cases.json")
    monkeypatch.setattr(sweep, "FAULT_SURVIVORS", tmp_path / "fault.json")
    monkeypatch.setattr(sweep, "MUTATION_SURVIVORS", tmp_path / "mutation.json")
    monkeypatch.setattr(sweep.run, "_tool_run", lambda *a, **k: None)
    monkeypatch.setattr(sweep.run, "prepare_managed_runners", lambda sdks: None)
    hooked = tmp_path / "hooked" / "libish_core"
    monkeypatch.setattr(hooked_library, "build", lambda: hooked)
    for name in ("HOOKED", "SDK_LIB", "RUST_RUNNER_TARGET_DIR"):  # what use_hooked_library sets is undone after the test
        monkeypatch.setattr(sweep.run, name, getattr(sweep.run, name))
    monkeypatch.setenv("ISH_NATIVE_LIBRARY", "")
    calls = []

    def run_one(sdk, case):
        import os
        env = {k: os.environ[k] for k in ("ISH_ABI_FAULT_INJECT", "ISH_ABI_MUTATE") if k in os.environ}
        assert sweep.run.SDK_LIB == hooked, "the hooks are only in the library built for the sweeps"
        calls.append((sdk, case["id"], env))
        names = behave(sdk, case["id"], env)
        sweep.run.TRACES[(case["id"], sdk)] = [(name, "{}") for name in names]

    monkeypatch.setattr(sweep.run, "run_one", run_one)
    return str(trace_file), calls


def main(tool, argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = tool.main(argv)
    return code, out.getvalue() + err.getvalue()


def rows(*names):
    return [[name, "{}"] for name in names]


# ---- check_wrapper_fault_injection.py ----------------------------------------------------------------------------


def test_empty_trace_fails(monkeypatch, tmp_path):
    trace, calls = setup(monkeypatch, tmp_path, {}, lambda *a: [])
    code, text = main(sweep, [trace])
    assert code == 1 and "Nothing to sweep" in text and calls == []


def test_trace_without_host_rows_fails(monkeypatch, tmp_path):
    trace, _ = setup(monkeypatch, tmp_path, {"c1|go": rows("~nochange:op.a", "handle.close")}, lambda *a: [])
    code, text = main(sweep, [trace])
    assert code == 1 and "Nothing to sweep" in text


def test_rust_is_swept_like_every_other_sdk(monkeypatch, tmp_path):
    def behave(sdk, case_id, env):
        raise RuntimeError(FAULT.format(op="op.a"))

    trace, calls = setup(monkeypatch, tmp_path, {"c1|rust": rows("op.a"), "c1|go": rows("op.a")}, behave)
    code, text = main(sweep, [trace])
    assert code == 0, text
    assert sorted(sdk for sdk, _, _ in calls) == ["go", "rust"]
    assert "killed   rust op.a (c1)" in text


def test_persistence_flush_and_abi_operations_are_swept(monkeypatch, tmp_path):
    ops = ("persistence.flush", "abi.schema", "abi.validate", "handle.close")

    def behave(sdk, case_id, env):
        raise RuntimeError(FAULT.format(op=env["ISH_ABI_FAULT_INJECT"]))

    trace, calls = setup(monkeypatch, tmp_path, {"c1|python": rows(*ops)}, behave)
    code, _ = main(sweep, [trace])
    assert code == 0
    assert sorted(env["ISH_ABI_FAULT_INJECT"] for _, _, env in calls) == ["abi.schema", "abi.validate", "persistence.flush"]


def test_failure_that_does_not_name_the_fault_is_an_error_not_a_kill(monkeypatch, tmp_path):
    def behave(sdk, case_id, env):
        raise RuntimeError("python/c1 exited 139\nSTDERR:\nSegmentation fault")

    trace, _ = setup(monkeypatch, tmp_path, {"c1|python": rows("op.a")}, behave)
    code, text = main(sweep, [trace])
    assert code == 1
    assert "ERROR    python op.a" in text and "failed without naming the injected fault" in text
    assert "killed" not in text


def test_timeout_is_an_error_not_a_kill(monkeypatch, tmp_path):
    def behave(sdk, case_id, env):
        raise subprocess.TimeoutExpired(["runner"], 180)

    trace, _ = setup(monkeypatch, tmp_path, {"c1|python": rows("op.a")}, behave)
    code, text = main(sweep, [trace])
    assert code == 1 and "timed out" in text and "killed" not in text


def test_fault_named_only_in_the_runner_output_counts(monkeypatch, tmp_path):
    """A case that fails on a result comparison names only the difference; the SDK's error is in the runner output."""
    def behave(sdk, case_id, env):
        sweep.run._tool_run(["runner"], capture_output=True, text=True)
        raise AssertionError("content expected 'ok', got None")

    trace, _ = setup(monkeypatch, tmp_path, {"c1|go": rows("op.a")}, behave)
    stdout = json.dumps({"error": True, "message": FAULT.format(op="op.a")})
    monkeypatch.setattr(sweep.run, "_tool_run",
                        lambda args, *rest, **kwargs: subprocess.CompletedProcess(args, 0, stdout, ""))
    code, text = main(sweep, [trace])
    assert code == 0 and "killed   go op.a" in text


def test_case_that_passes_is_a_survivor(monkeypatch, tmp_path):
    trace, _ = setup(monkeypatch, tmp_path, {"c1|java": rows("op.a")}, lambda sdk, case_id, env: ["op.a"])
    code, text = main(sweep, [trace])
    assert code == 1 and "'op.a' survives a Rust failure in case c1" in text


def test_limit_sample_follows_the_seed(monkeypatch, tmp_path):
    monkeypatch.delenv("GITHUB_RUN_ID", raising=False)
    trace_rows = {f"c{i}|go": rows(f"op.{i:02}") for i in range(30)}

    def behave(sdk, case_id, env):
        raise RuntimeError(FAULT.format(op=env["ISH_ABI_FAULT_INJECT"]))

    def swept(argv):
        trace, calls = setup(monkeypatch, tmp_path, trace_rows, behave)
        code, text = main(sweep, [trace, "--limit", "5", *argv])
        assert code == 0, text
        return sorted(env["ISH_ABI_FAULT_INJECT"] for _, _, env in calls), text

    first, text = swept(["--seed", "1"])
    assert len(first) == 5 and "seed 1" in text
    assert swept(["--seed", "1"])[0] == first
    assert swept(["--seed", "2"])[0] != first
    monkeypatch.setenv("GITHUB_RUN_ID", "2")
    by_run_id, text = swept([])
    assert by_run_id == swept(["--seed", "2"])[0] and "seed 2" in text


def test_seed_without_flag_or_run_id_is_random(monkeypatch):
    monkeypatch.delenv("GITHUB_RUN_ID", raising=False)
    assert len({sweep_common.seed([]) for _ in range(5)}) > 1
    monkeypatch.setenv("GITHUB_RUN_ID", "123456")
    assert sweep_common.seed([]) == 123456
    assert sweep_common.seed(["--seed", "9"]) == 9


def test_mutation_run_is_vacuous_only_when_every_call_was_unchanged(monkeypatch, tmp_path):
    """One call had nothing to poison, another returned poisoned data the SDK ignored: that is a survivor."""
    trace, _ = setup(monkeypatch, tmp_path, {"c1|typescript": rows("op.a")},
                     lambda sdk, case_id, env: ["op.a", "~nochange:op.a", "op.a"])
    out = tmp_path / "out.json"
    code, text = main(sweep, [trace, "--mutate", "--out", str(out)])
    assert code == 0, text
    report = json.loads(out.read_text())
    assert report["survivors"] == {"typescript": {"op.a": "c1"}}
    assert report["vacuous"] == {}


def test_mutation_vacuous_pairs_are_written_to_the_report(monkeypatch, tmp_path):
    trace, _ = setup(monkeypatch, tmp_path, {"c1|go": rows("op.a")},
                     lambda sdk, case_id, env: ["op.a", "~nochange:op.a", "op.a", "~nochange:op.a"])
    out = tmp_path / "out.json"
    code, text = main(sweep, [trace, "--mutate", "--out", str(out), "--seed", "4"])
    assert code == 0, text
    report = json.loads(out.read_text())
    assert report == {"seed": 4, "survivors": {}, "vacuous": {"go": {"op.a": "c1"}}, "swept": [["go", "op.a"]]}
    assert "vacuous  go op.a" in text


def test_mutation_kill_needs_a_poisoned_value_or_a_passing_control_run(monkeypatch, tmp_path):
    outcomes = {}

    def behave(sdk, case_id, env):
        mode = outcomes[case_id]
        if env:
            if mode == "marked":
                raise AssertionError("content expected 'hello', got '~MUTATED'")
            raise AssertionError("count expected 3, got 7922")
        if mode == "broken":
            raise RuntimeError("the case fails anyway")
        return ["op.a"]

    for mode, expected_code, expected in (("marked", 0, "killed"), ("control", 0, "killed"),
                                          ("broken", 1, "fails without the hook too")):
        outcomes["c1"] = mode
        trace, _ = setup(monkeypatch, tmp_path, {"c1|csharp": rows("op.a")}, behave)
        code, text = main(sweep, [trace, "--mutate"])
        assert code == expected_code and expected in text, (mode, text)


def test_mutation_failure_with_nothing_poisoned_is_an_error(monkeypatch, tmp_path):
    def behave(sdk, case_id, env):
        sweep.run.TRACES[(case_id, sdk)] = [("op.a", "{}"), ("~nochange:op.a", "{}")]
        raise RuntimeError("unrelated crash")

    trace, _ = setup(monkeypatch, tmp_path, {"c1|go": rows("op.a")}, behave)
    code, text = main(sweep, [trace, "--mutate"])
    assert code == 1 and "failed with nothing poisoned" in text


def test_mutation_of_an_acknowledgement_is_vacuous_on_a_pass_and_judged_on_a_failure(monkeypatch, tmp_path):
    """An acknowledgement is flipped like any boolean: unobserved it proves nothing, and a case that records it kills it."""
    observed = []

    def behave(sdk, case_id, env):
        names = ["op.a", "~ack:op.a"] if env else ["op.a"]
        if env and observed:
            sweep.run.TRACES[(case_id, sdk)] = [(name, "{}") for name in names]
            raise AssertionError("recorded expected True, got False")
        return names

    for expected in ("vacuous  go op.a", "killed   go op.a"):
        trace, _ = setup(monkeypatch, tmp_path, {"c1|go": rows("op.a")}, behave)
        code, text = main(sweep, [trace, "--mutate"])
        assert code == 0 and expected in text, text
        observed.append(True)


def test_known_survivor_that_turns_vacuous_is_not_ratcheted_away(monkeypatch, tmp_path):
    trace, _ = setup(monkeypatch, tmp_path, {"c1|go": rows("op.a")},
                     lambda sdk, case_id, env: ["op.a", "~nochange:op.a"])
    (tmp_path / "mutation.json").write_text(json.dumps(
        {"schema_version": 1, "survivors": {"go": {"op.a": {"case": "c1", "reason": "reviewed"}}}}))
    code, text = main(sweep, [trace, "--mutate"])
    assert code == 0, text
    assert "no longer survives" not in text


# ---- check_unit_test_mutation.py ---------------------------------------------------------------------------------


def unit_setup(monkeypatch, tmp_path, report: dict, mutated):
    """A chained run over ``report`` with one go unit (and one rust unit) whose baseline reaches op.a and op.b;
    ``mutated(sdk, op)`` gives (exit code, traced names) of the unit rerun with ``op`` poisoned."""
    ledger = tmp_path / "mutation_survivors.json"
    ledger.write_text(json.dumps({"schema_version": 1, "survivors": {}}))
    source = tmp_path / "case-survivors.json"
    source.write_text(json.dumps(report))
    monkeypatch.setattr(units_sweep, "SURVIVORS", ledger)
    monkeypatch.setattr(hooked_library, "build", lambda: hooked_library.LIBRARY)
    monkeypatch.setattr(units_sweep, "units", lambda sdk: [(f"{sdk}_unit", [sdk], tmp_path)])
    asked = []

    def run_unit(sdk, command, cwd, extra):
        asked.append((sdk, extra.get("ISH_ABI_MUTATE")))
        if not extra:
            return 0, 0.1, ["op.a", "op.b"], ""
        code, names = mutated(sdk, extra["ISH_ABI_MUTATE"])
        return code, 0.1, names, "output"

    monkeypatch.setattr(units_sweep, "run_unit", run_unit)
    return ["--from", str(source)], asked


REPORT = {"survivors": {"go": {"op.a": "c1"}}, "vacuous": {"go": {"op.b": "c2"}},
          "swept": [["go", "op.a"], ["go", "op.b"]]}


def test_vacuous_unit_never_clears_a_case_survivor(monkeypatch, tmp_path):
    argv, _ = unit_setup(monkeypatch, tmp_path, REPORT, lambda sdk, op: (0, [op, f"~nochange:{op}"]))
    code, text = main(units_sweep, argv)
    assert code == 1, text
    assert "'op.a' survives a poisoned Rust answer in every case and unit test" in text
    vacuous = json.loads((tmp_path / "mutation_vacuous.json").read_text())["vacuous"]
    assert set(vacuous["go"]) == {"op.a", "op.b"}


def test_unit_with_one_poisoned_call_kills(monkeypatch, tmp_path):
    argv, _ = unit_setup(monkeypatch, tmp_path, REPORT,
                         lambda sdk, op: (1, [op, f"~nochange:{op}", op]))
    code, text = main(units_sweep, argv)
    assert code == 0, text
    assert "killed by go_unit" in text
    assert json.loads((tmp_path / "mutation_vacuous.json").read_text()) == {"vacuous": {}}


def test_unit_timeout_or_unpoisoned_failure_does_not_kill(monkeypatch, tmp_path):
    for result in ((units_sweep.TIMED_OUT, ["op.a"]), (1, ["op.a", "~nochange:op.a"]), (1, [])):
        argv, _ = unit_setup(monkeypatch, tmp_path, REPORT, lambda sdk, op, result=result: result)
        code, text = main(units_sweep, argv)
        assert code == 1 and "killed" not in text, (result, text)


def test_unit_acknowledgement_is_vacuous_on_a_pass_and_a_kill_on_a_failure(monkeypatch, tmp_path):
    argv, _ = unit_setup(monkeypatch, tmp_path, REPORT, lambda sdk, op: (0, [op, f"~ack:{op}"]))
    code, text = main(units_sweep, argv)
    assert code == 1 and "'op.a' survives a poisoned Rust answer" in text, text
    assert set(json.loads((tmp_path / "mutation_vacuous.json").read_text())["vacuous"]["go"]) == {"op.a", "op.b"}
    argv, _ = unit_setup(monkeypatch, tmp_path, REPORT, lambda sdk, op: (1, [op, f"~ack:{op}"]))
    code, text = main(units_sweep, argv)
    assert code == 0 and "killed by go_unit" in text, text


def test_case_vacuous_pair_is_tried_and_listed(monkeypatch, tmp_path):
    argv, asked = unit_setup(monkeypatch, tmp_path, REPORT,
                             lambda sdk, op: (1, [op]) if op == "op.a" else (0, [op, f"~nochange:{op}"]))
    code, text = main(units_sweep, [*argv, "--vacuous-out", str(tmp_path / "ledger.json")])
    assert code == 0, text
    assert ("go", "op.b") in asked
    assert set(json.loads((tmp_path / "ledger.json").read_text())["vacuous"]["go"]) == {"op.b"}
    assert "go op.b" in text


def test_nothing_swept_fails(monkeypatch, tmp_path):
    argv, _ = unit_setup(monkeypatch, tmp_path, {"survivors": {}, "swept": []}, lambda sdk, op: (1, [op]))
    code, text = main(units_sweep, argv)
    assert code == 1 and "Nothing to prove" in text


def test_rust_survivors_are_tried_with_rust_unit_tests(monkeypatch, tmp_path):
    report = {"survivors": {"rust": {"op.a": "c1"}}, "swept": [["rust", "op.a"]]}
    argv, asked = unit_setup(monkeypatch, tmp_path, report, lambda sdk, op: (1, [op]))
    code, text = main(units_sweep, argv)
    assert code == 0, text
    assert ("rust", "op.a") in asked


def test_rust_units_are_the_crate_test_targets():
    found = units_sweep.units("rust")
    assert found[0][0] == "lib" and "--lib" in found[0][1]
    stems = {p.stem for p in (units_sweep.ROOT / "crates/ish-harness/tests").glob("*.rs")}
    assert {unit_id for unit_id, _, _ in found[1:]} == stems
    assert all(command[:2] == ["cargo", "test"] and "ish-harness" in command for _, command, _ in found)


def test_unit_limit_sample_follows_the_seed(monkeypatch, tmp_path):
    monkeypatch.delenv("GITHUB_RUN_ID", raising=False)
    report = {"survivors": {"go": {f"op.{i:02}": "c1" for i in range(20)}}, "swept": [["go", "op.00"]]}

    def tried(argv_extra):
        argv, asked = unit_setup(monkeypatch, tmp_path, report, lambda sdk, op: (1, [op]))
        monkeypatch.setattr(units_sweep, "run_unit", wrap_reach(units_sweep.run_unit))
        main(units_sweep, [*argv, "--limit", "3", *argv_extra])
        return sorted(op for _, op in asked if op)

    def wrap_reach(inner):
        def run_unit(sdk, command, cwd, extra):
            code, seconds, names, output = inner(sdk, command, cwd, extra)
            return code, seconds, (names if extra else [f"op.{i:02}" for i in range(20)]), output
        return run_unit

    first = tried(["--seed", "1"])
    assert len(first) == 3
    assert tried(["--seed", "1"]) == first
    assert tried(["--seed", "2"]) != first


def test_update_writes_no_survivors_after_a_unit_failed_without_mutation(monkeypatch, tmp_path):
    survivors = tmp_path / "mutation_survivors.json"
    written = json.dumps({"schema_version": 1, "survivors": {"python": {"a.op": {}}}})
    survivors.write_text(written)
    monkeypatch.setattr(units_sweep, "SURVIVORS", survivors)
    monkeypatch.setattr(hooked_library, "build", lambda: tmp_path / "library")
    monkeypatch.setattr(units_sweep, "units", lambda sdk: [("one", ["one"], tmp_path), ("two", ["two"], tmp_path)])

    def run_unit(sdk, command, cwd, extra):
        if command == ["two"]:
            return 1, 0.1, [], "broken"
        return (1 if extra else 0), 0.1, ["a.op"], ""

    monkeypatch.setattr(units_sweep, "run_unit", run_unit)
    code, output = main(units_sweep, ["--update", "--sdk", "python"])
    assert code == 1, output
    assert survivors.read_text() == written

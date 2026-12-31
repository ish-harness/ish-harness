"""The pure parts of check_packaged_supervisor.py: the seccomp program, the /proc readings, and what each verdict refuses."""

import argparse
import hashlib
import importlib.util
import struct
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "check_packaged_supervisor.py"
SPEC = importlib.util.spec_from_file_location("check_packaged_supervisor", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
check = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = check
SPEC.loader.exec_module(check)

EPERM, ALLOW, KILL = 0x00050001, 0x7FFF0000, 0x80000000


def verdict(program: bytes, arch: int, number: int) -> int:
    """Runs the BPF program on one system call."""
    code = list(struct.iter_unpack("=HBBI", program))
    data, value, at = {0: number, 4: arch}, 0, 0
    while True:
        operation, yes, no, operand = code[at]
        at += 1
        if operation == 0x20:
            value = data[operand]
        elif operation == 0x15:
            at += yes if value == operand else no
        elif operation == 0x35:
            at += yes if value >= operand else no
        elif operation == 0x06:
            return operand
        else:
            raise AssertionError(f"unknown instruction {operation:#x}")


@pytest.mark.parametrize(("machine", "arch", "memfd_create"), [("x86_64", 0xC000003E, 319), ("aarch64", 0xC00000B7, 279)])
def test_the_filter_refuses_memfd_create_and_nothing_else(machine, arch, memfd_create):
    program = check.filter_program(machine)
    assert verdict(program, arch, memfd_create) == EPERM
    assert {verdict(program, arch, number) for number in range(600) if number != memfd_create} == {ALLOW}
    assert verdict(program, 0x40000003, 356) == KILL, "another architecture's numbers would go round the filter"


def test_the_filter_refuses_x32_calls_on_x86_64():
    assert verdict(check.filter_program("x86_64"), 0xC000003E, 0x40000000 | 319) == EPERM


def test_no_filter_for_another_machine():
    with pytest.raises(check.CheckError, match="riscv64"):
        check.filter_program("riscv64")


@pytest.mark.skipif(sys.platform != "linux", reason="seccomp is Linux's")
def test_the_wrapper_shows_the_refusal_and_the_command_inherits_it():
    program = "import os\ntry: os.memfd_create('x')\nexcept PermissionError: print('refused')"
    done = subprocess.run([sys.executable, str(SCRIPT), "--exec-without-memfd", sys.executable, "-c", program], capture_output=True, text=True,
                          check=True)
    assert done.stdout == "refused\n"
    assert done.stderr.rstrip().endswith("under the filter: EPERM")


@pytest.mark.parametrize("answer", ["ok", "ENOSYS"])
def test_the_wrapper_refuses_to_go_on_unless_memfd_create_fails_with_eperm(answer):
    with pytest.raises(check.CheckError, match=answer):
        check.require_refused(answer)


def test_a_stat_line_whose_command_holds_spaces_and_parentheses():
    fields = ["S", "41", *(str(n) for n in range(5, 22)), "777", "0"]
    assert check.parse_stat(f"42 (a) b (c)) {' '.join(fields)}\n") == ("S", 41, 777)


def entry(pid: int, exe: str):
    return check.Process(pid, 1, "S", 1, exe, ())


def test_the_supervisor_is_found_between_the_job_and_the_consumer():
    supervisor = entry(3, "/memfd:ish-job-supervisor (deleted)")
    assert check.supervisor_above([entry(4, "/bin/bash"), supervisor, entry(2, "/bin/node"), entry(1, "/init")], 2) is supervisor


@pytest.mark.parametrize("chain", [
    [entry(2, "/bin/node")],
    [entry(4, "/bin/bash"), entry(2, "/bin/node"), entry(3, "/x/ish-job-supervisor")],
    [entry(3, "/x/ish-job-supervisor")],
    [],
])
def test_a_job_without_a_supervisor_below_the_consumer_is_refused(chain):
    with pytest.raises(check.CheckError):
        check.supervisor_above(chain, 2)


def test_only_the_processes_of_a_run_are_ended(tmp_path):
    def belongs(exe: str, arguments: tuple[str, ...], folder: str) -> bool:
        return check.works_in(check.Process(9, 1, "S", 1, exe, arguments), folder, tmp_path)

    assert belongs("/bin/sleep", ("sleep", "600"), str(tmp_path))
    assert belongs("/bin/sleep", ("sleep", "600"), f"{tmp_path} (deleted)")
    assert belongs("/memfd:ish-job-supervisor (deleted)", ("ish-job-supervisor", "--cwd", str(tmp_path)), "/")
    assert not belongs("/memfd:ish-job-supervisor (deleted)", ("ish-job-supervisor", "--cwd", "/other"), "/")
    assert not belongs("/bin/grep", ("grep", str(tmp_path)), "/")
    assert not belongs("/bin/sleep", ("sleep", "600"), "/")


def cached(cache: Path, digest: str | None = None) -> str:
    content = b"supervisor"
    path = cache / "ish" / "1.0" / (digest or hashlib.sha256(content).hexdigest()) / "ish-job-supervisor"
    path.parent.mkdir(parents=True)
    path.write_bytes(content)
    return str(path)


def test_each_proof_accepts_only_its_own_source(tmp_path):
    memory, file = "/memfd:ish-job-supervisor (deleted)", cached(tmp_path)
    check.check_source(memory, "A", tmp_path)
    check.check_source(file, "B", tmp_path)
    with pytest.raises(check.CheckError, match="memory file"):
        check.check_source(file, "A", tmp_path)
    with pytest.raises(check.CheckError, match="must run from"):
        check.check_source(memory, "B", tmp_path)
    with pytest.raises(check.CheckError, match="must run from"):
        check.check_source(file, "B", tmp_path / "other")


def test_a_cache_file_that_is_not_what_its_folder_names_is_refused(tmp_path):
    with pytest.raises(check.CheckError, match="sha256"):
        check.check_source(cached(tmp_path, "0" * 64), "B", tmp_path)


def test_the_library_must_be_the_packages_own_copy(tmp_path):
    library = tmp_path / "site" / "libish_core.so"
    library.parent.mkdir()
    library.write_bytes(b"library")
    maps = f"7f00-7f01 r-xp 00000000 fe:00 12   {library}\n7f01-7f02 r--p 00001000 fe:00 12   {library}\n7f03-7f04 rw-p 00000000 00:00 0\n"
    mapped, digest = check.mapped_libraries(maps), hashlib.sha256(b"library").hexdigest()
    assert mapped == [str(library)]
    assert check.check_library(mapped, [tmp_path / "site"], digest) == str(library)
    assert check.check_library([], [], digest) == "linked into the consumer"
    for folders, found, wanted in (([tmp_path / "other"], mapped, digest), ([tmp_path / "site"], [], digest), ([], mapped, digest),
                                   ([tmp_path / "site"], mapped, "0" * 64)):
        with pytest.raises(check.CheckError):
            check.check_library(found, folders, wanted)


def test_a_consumers_report():
    assert check.parse_report(["CONTENT started", "JOB 12 Running subreaper"]) == ("started", [(12, "running", "subreaper")])
    with pytest.raises(check.CheckError):
        check.parse_report(["JOB 12 running subreaper"])


def test_the_scripted_model_calls_bash_once_and_repeats_its_result():
    text, calls = check.scripted_reply({"messages": [{"role": "user", "content": "x"}]})
    assert text == "" and [call["function"]["name"] for call in calls] == ["bash"]
    assert check.scripted_reply({"messages": [{"role": "tool", "content": "started"}]}) == ("started", [])


def test_sdk_selection():
    assert check.parse_sdks("go,python") == ["python", "go"]
    assert check.parse_sdks("all") == check.SDKS
    for text in ("ruby", ""):
        with pytest.raises(argparse.ArgumentTypeError):
            check.parse_sdks(text)


def test_a_missing_tool_fails_both_proofs(monkeypatch):
    class Context:
        def env(self):
            return {"PATH": "/nowhere"}

    class Builders:
        StepError = RuntimeError

    results = check.check_sdk(Builders, Context(), "go", "", None)
    assert [results[proof][0] for proof in "AB"] == [False, False]
    assert "go not found" in results["A"][1]

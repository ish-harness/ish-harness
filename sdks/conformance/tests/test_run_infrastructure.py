"""The conformance runner's own infrastructure: what makes the native library look stale, when the cached without-server library is
rebuilt, and where the Rust runner workspace builds."""

import os
import sys
import tempfile
import time
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import run  # noqa: E402


def workspace(root: Path) -> None:
    """A workspace of ish-core (depending on ish-dep) and the generated ish-harness SDK crate (depending on ish-core)."""
    (root / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/*"]\nresolver = "2"\n', encoding="utf-8")
    for name, deps in (("ish-dep", []), ("ish-core", ["ish-dep"]), ("ish-harness", ["ish-core"])):
        crate = root / "crates" / name
        (crate / "src").mkdir(parents=True)
        (crate / "src" / "lib.rs").write_text("", encoding="utf-8")
        lines = "".join(f'{dep} = {{ path = "../{dep}" }}\n' for dep in deps)
        (crate / "Cargo.toml").write_text(f'[package]\nname = "{name}"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\n{lines}', encoding="utf-8")
    (root / "crates" / "ish-core" / "schemas").mkdir()
    (root / "crates" / "ish-core" / "schemas" / "operation-schemas.json").write_text("{}", encoding="utf-8")


@pytest.fixture()
def tree(monkeypatch):
    with tempfile.TemporaryDirectory() as raw:
        root = Path(raw)
        workspace(root)
        monkeypatch.setattr(run, "ROOT", root)
        yield root


def touch(path: Path, when: float) -> None:
    os.utime(path, (when, when))


def test_the_library_inputs_are_ish_core_and_its_dependencies_only(tree):
    names = {path.name for path in run.native_library_crate_dirs()}
    assert names == {"ish-core", "ish-dep"}  # negative: the generated SDK crate that depends on ish-core is not an input


def test_a_generated_sdk_file_never_makes_the_library_look_stale(tree):
    base = time.time() - 1000
    for path in tree.rglob("*"):
        if path.is_file():
            touch(path, base)
    touch(tree / "crates" / "ish-harness" / "src" / "lib.rs", base + 500)  # generated output, rewritten by every regeneration
    assert run.newest_rust_input_mtime() == pytest.approx(base)


def test_a_real_rust_source_makes_the_library_look_stale(tree):
    base = time.time() - 1000
    for path in tree.rglob("*"):
        if path.is_file():
            touch(path, base)
    for relative in ("crates/ish-core/src/lib.rs", "crates/ish-dep/src/lib.rs", "crates/ish-core/schemas/operation-schemas.json"):
        touch(tree / relative, base + 500)
        assert run.newest_rust_input_mtime() == pytest.approx(base + 500)
        touch(tree / relative, base)


def test_a_without_server_library_older_than_the_main_one_is_rebuilt(tmp_path, monkeypatch):
    main = tmp_path / "libish_core.dylib"
    main.write_text("main", encoding="utf-8")
    cached = tmp_path / "libish_core_without_server.dylib"
    cached.write_text("old", encoding="utf-8")
    touch(cached, time.time() - 500)
    built = []
    monkeypatch.setattr(run, "SDK_LIB", main)
    monkeypatch.setattr(run, "_tool_run", lambda args, **kwargs: built.append(args))
    monkeypatch.setattr(run.shutil, "copy2", lambda source, target: Path(target).write_text("new", encoding="utf-8"))
    monkeypatch.delenv("ISH_CONFORMANCE_WITHOUT_SERVER_LIBRARY", raising=False)
    assert run.case_library({"id": "x", "library": "without_server"}) == cached
    assert built and "--no-default-features" in built[0]
    assert built[0][built[0].index("--features") + 1] == "wasm,native-tls"  # no `server`, but the TLS stack of a default build
    built.clear()
    assert run.case_library({"id": "x", "library": "without_server"}) == cached  # negative: now newer than the main library, kept
    assert built == []


def test_the_without_server_runner_keeps_the_tls_feature(monkeypatch, tmp_path):
    builds = []
    monkeypatch.setattr(run, "_tool_run", lambda args, **kwargs: builds.append(args))
    monkeypatch.setattr(run, "RUST_RUNNER_TARGET_DIR", tmp_path / "runner-target")
    monkeypatch.setattr(run.shutil, "copy2", lambda source, target: None)
    monkeypatch.setattr(Path, "unlink", lambda self, *a, **k: None)
    run.rust_runner_without_server()
    assert builds and "--no-default-features" in builds[0]
    assert builds[0][builds[0].index("--features") + 1] == "wasm,native-tls"
    # the runner's own default features carry the TLS stack (the default build), and its manifest forwards it to both crates
    manifest = (Path(run.HERE) / "rust" / "Cargo.toml").read_text(encoding="utf-8")
    assert 'default = ["server", "wasm", "native-tls"]' in manifest
    assert 'native-tls = ["ish-harness/native-tls", "ish-core/native-tls"]' in manifest


def test_the_rust_runner_builds_in_a_target_directory_of_its_own(monkeypatch):
    shared = "/somewhere/shared-target"
    monkeypatch.setenv("CARGO_TARGET_DIR", shared)
    builds = []
    monkeypatch.setattr(run, "_tool_run", lambda args, **kwargs: builds.append(args))
    monkeypatch.setattr(run, "RUST_RUNNER_TARGET_DIR", Path(tempfile.mkdtemp()) / "runner-target")
    run.command_for("rust")
    assert builds, "the runner binary does not exist, so it is built"
    target = builds[0][builds[0].index("--target-dir") + 1]
    assert target == str(run.RUST_RUNNER_TARGET_DIR)
    assert target != shared  # negative: the shared target (libish_core.rlib among others) is never the runner's

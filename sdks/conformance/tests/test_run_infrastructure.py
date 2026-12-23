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


def test_a_typescript_build_that_is_missing_or_older_than_its_sources_is_refused(tmp_path, monkeypatch):
    monkeypatch.setattr(run, "ROOT", tmp_path)
    monkeypatch.setattr(run, "SDK_LIB", tmp_path / "none")
    monkeypatch.setattr(run, "newest_rust_input_mtime", lambda: 0.0)
    monkeypatch.delenv("ISH_CONFORMANCE_ALLOW_STALE", raising=False)
    package = tmp_path / "sdks" / "typescript"
    source, built = package / "src" / "classes.ts", package / "dist" / "index.js"
    for path in (source, built, package / "tsconfig.json"):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("")
    base = time.time() - 1000
    for path, moment in ((source, base), (package / "tsconfig.json", base), (built, base + 1)):
        touch(path, moment)
    run.ensure_native_artifacts_current({"typescript"})
    touch(source, base + 2)
    with pytest.raises(SystemExit, match="npm run build"):
        run.ensure_native_artifacts_current({"typescript"})
    run.ensure_native_artifacts_current({"python"})
    touch(source, base)
    built.unlink()
    with pytest.raises(SystemExit, match="npm run build"):
        run.ensure_native_artifacts_current({"typescript"})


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
    assert built[0][built[0].index("--features") + 1] == "wasm,native-tls,node-api"  # no `server`, but the TLS stack and the Node addon of a default build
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


def test_two_prepared_runs_write_the_java_classpath_to_files_of_their_own(tree, monkeypatch):
    monkeypatch.setenv("JAVA_HOME", "/somewhere/jdk")  # set, so no JDK is looked for and PATH is left alone
    monkeypatch.setattr(run, "PREBUILT_COMMANDS", {})
    monkeypatch.setattr(run, "JAVA_CLASSPATH_FILE", None)
    at_exit = []
    monkeypatch.setattr(run.atexit, "register", lambda function, *args, **kwargs: at_exit.append(lambda: function(*args, **kwargs)))
    dependencies = ["/m2/first.jar", "/m2/second.jar"]  # what Maven resolves in the first run and in the second
    written = []

    def tool_run(args, **kwargs):
        """Stands in for Maven and javac: Maven writes this run's classpath to the file `-Dmdep.outputFile=` names."""
        for arg in args:
            if arg.startswith("-Dmdep.outputFile="):
                path = Path(arg.split("=", 1)[1])
                path.write_text(dependencies[len(written)] + "\n", encoding="utf-8")
                written.append(path)

    monkeypatch.setattr(run, "_tool_run", tool_run)
    classpaths = []
    for _ in dependencies:
        run.PREBUILT_COMMANDS.clear()  # a run starts with nothing prepared
        run.prepare_managed_runners(["java"])
        command = run.command_for("java")
        classpaths.append(command[command.index("-cp") + 1].split(os.pathsep))
    first, second = written
    assert first != second
    shared = Path(tempfile.gettempdir()) / "ish-conformance-java-classpath.txt"
    assert shared not in (first, second)  # negative: not the one name every run and every user of the machine would write
    if os.name != "nt":
        assert first.stat().st_mode & 0o077 == 0  # negative: no other user can read or replace it
    # the second run left the first run's file alone, and each run's command has the classpath its own Maven wrote
    assert first.read_text(encoding="utf-8").strip() == "/m2/first.jar"
    assert second.read_text(encoding="utf-8").strip() == "/m2/second.jar"
    assert "/m2/first.jar" in classpaths[0] and "/m2/second.jar" not in classpaths[0]
    assert "/m2/second.jar" in classpaths[1] and "/m2/first.jar" not in classpaths[1]
    # each file is removed when its run ends
    assert len(at_exit) == 2
    for end_of_run in at_exit:
        end_of_run()
    assert not first.exists() and not second.exists()


def test_the_java_command_of_a_run_that_was_not_prepared_reads_no_classpath_file(monkeypatch):
    monkeypatch.setattr(run, "PREBUILT_COMMANDS", {})
    monkeypatch.setattr(run, "JAVA_CLASSPATH_FILE", None)
    with pytest.raises(RuntimeError, match="prepare_managed_runners"):
        run.command_for("java")  # negative: it does not pick up a file an earlier run or another user left in the temp directory


def test_the_sweeps_build_the_hooks_into_folders_of_their_own(monkeypatch):
    """A library with the test hooks is never where the packaged one is (target/release), and every other build has no hook feature."""
    import hooked_library
    builds = []
    monkeypatch.setattr(run, "_tool_run", lambda args, **kwargs: builds.append(args))
    monkeypatch.setattr(hooked_library.subprocess, "run", lambda args, **kwargs: builds.append(args))
    monkeypatch.setattr(run.shutil, "copy2", lambda source, target: None)
    monkeypatch.setattr(Path, "unlink", lambda self, *a, **k: None)
    monkeypatch.setattr(Path, "exists", lambda self, **k: False)
    monkeypatch.setenv("ISH_NATIVE_LIBRARY", "")
    for name in ("HOOKED", "SDK_LIB", "RUST_RUNNER_TARGET_DIR"):
        monkeypatch.setattr(run, name, getattr(run, name))
    run.command_for("rust")
    run.rust_runner_without_server()
    assert len(builds) == 2 and not any(hooked_library.FEATURE in arg for build in builds for arg in build)
    builds.clear()

    run.use_hooked_library()
    run.command_for("rust")
    run.rust_runner_without_server()
    assert len(builds) == 3
    own = str(run.ROOT / "target" / "abi-hooks")
    for build in builds:
        assert hooked_library.FEATURE in build[build.index("--features") + 1].split(",")
        assert build[build.index("--target-dir") + 1].startswith(own)
    assert str(run.SDK_LIB).startswith(own) and os.environ["ISH_NATIVE_LIBRARY"] == str(run.SDK_LIB)

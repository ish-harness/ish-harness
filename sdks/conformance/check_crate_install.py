#!/usr/bin/env python3
"""Install `ish` and use the Rust SDK from the packed `.crate` archives, away from this checkout.

`check_rust_packages.py` builds each packed crate, but against its siblings in the checkout: a file a sibling's archive
leaves out is still found there. This check packs every crate, unpacks the archives into an empty directory and points
Cargo at those copies in place of crates.io. Then it does what a user does: `cargo install ish-cli`, let the installed
`ish` run a task with a `bash` call, and build and run a new program that depends on `ish-harness`. The model is a stub
in this process; no provider is asked and nothing is published.

The install is not `--locked`: the documentation says `cargo install ish-cli`, and Cargo then takes the newest
compatible version of every dependency, not the ones in Cargo.lock. A dependency whose new release breaks the build
fails this check, as it fails for users. The `ISH_*` variables of this environment do not reach the install: a user has
none, and CI's `ISH_PORTABLE_SUPERVISOR=1` would build another job supervisor than theirs.

    python3 sdks/conformance/check_crate_install.py [--target-dir DIR]
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import subprocess
import sys
import tarfile
import tempfile
import threading
from pathlib import Path

from check_rust_packages import ROOT, cargo_metadata

sys.path.insert(0, str(ROOT / "scripts"))
import stub_model_server

PROGRAM = """\
use ish_harness::errors::Error;
use ish_harness::types::{HostModelRequest, ModelResponse, ToolCall};
use ish_harness::{Agent, Cancellation, ModelChunks, Tool};
use serde_json::{json, Map, Value};

fn double(arguments: Map<String, Value>, _: Cancellation) -> Result<Value, Error> {
    Ok(json!(arguments["n"].as_i64().unwrap() * 2))
}

fn model(request: HostModelRequest, _: ModelChunks) -> Result<ModelResponse, Error> {
    if request.messages.iter().any(|message| message.role == "tool") {
        return Ok(ModelResponse::new().content("doubled"));
    }
    let call: ToolCall =
        serde_json::from_value(json!({"id": "call_1", "name": "double", "arguments": {"n": 21}})).unwrap();
    Ok(ModelResponse::new().tool_calls([call]))
}

fn main() -> Result<(), Error> {
    let tool = Tool::new("double", "Double a number.", "n: integer", double);
    let agent = Agent::new().model_handler(model).tools([&tool]);
    let result = agent.run("Double 21.")?;
    let answer = result.history.iter().find(|message| message.role == "tool").unwrap();
    println!("{} {}", result.content, serde_json::to_string(&answer.content).unwrap());
    Ok(())
}
"""


def run(command: list[str], **options) -> subprocess.CompletedProcess:
    print("+", " ".join(command[:6]), "..." if len(command) > 6 else "", flush=True)
    done = subprocess.run(command, text=True, **options)
    if done.returncode:
        for output in (done.stdout, done.stderr):
            if output:
                print(output, file=sys.stderr)
        raise SystemExit(f"FAIL: {' '.join(command[:4])} ended with exit status {done.returncode}")
    return done


def expect(what: str, condition: bool, seen: object) -> None:
    if not condition:
        raise SystemExit(f"FAIL: {what}: {seen}")
    print(f"ok: {what}", flush=True)


def pack(names: list[str], folder: Path) -> dict[str, Path]:
    """Pack the crates and unpack each archive below `folder`; the directory of each."""
    command = ["cargo", "package", "--quiet", "--no-verify", "--allow-dirty", "--locked"]
    command += ["--target-dir", str(folder / "packing")]
    for name in names:
        command += ["--package", name]
    run(command, cwd=ROOT)
    unpacked = folder / "unpacked"
    unpacked.mkdir()
    directories = {}
    for name in names:
        (archive,) = (folder / "packing" / "package").glob(f"{name}-[0-9]*.crate")
        with tarfile.open(archive, "r:gz") as packed:
            packed.extractall(unpacked, filter="data")
        directories[name] = unpacked / archive.name.removesuffix(".crate")
    return directories


def user_environment() -> dict[str, str]:
    """This environment without the settings of this repository, which a user does not have."""
    return {name: value for name, value in os.environ.items() if not name.upper().startswith("ISH_")}


def run_a_bash_call(ish: Path, folder: Path) -> None:
    """Let `ish` run a task in which the stub model calls `bash` once, and require what only that leaves behind."""
    home, work = folder / "home", folder / "work"
    home.mkdir()
    work.mkdir()
    token = secrets.token_hex(8)
    command = f"echo {token}-$((6 * 7)) | tee proof.txt"
    stub_model_server.SCRIPT = [
        {"tool_calls": [{"name": "bash", "arguments": {"command": command}}]},
        {"text": "stub answer"},
    ]
    server = stub_model_server.make_server("127.0.0.1", 0)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    environment = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(home),
        "ISH_CACHE_DIR": str(home / "cache"),
        "STUB_KEY": "stub-key",
    }
    if os.name == "nt":
        environment = {**user_environment(), **environment, "USERPROFILE": str(home), "APPDATA": str(home)}
    task = [str(ish), "code", "run", "Do the task.", "--workspace", str(work), "--model", "stub-model"]
    task += ["--base-url", f"http://127.0.0.1:{server.server_address[1]}/v1", "--api-key-env", "STUB_KEY"]
    task += ["--output-format", "json", "--trajectory", str(folder / "trajectory.json")]
    try:
        done = run(task, cwd=work, env=environment, capture_output=True, stdin=subprocess.DEVNULL, timeout=300)
    finally:
        server.shutdown()
        server.server_close()
        stub_model_server.SCRIPT = None
    result = json.loads(done.stdout)
    proof = work / "proof.txt"
    left = proof.read_text().strip() if proof.is_file() else "no proof.txt"
    expect("the installed ish runs the command of a bash call", left == f"{token}-42", left)
    trajectory = (folder / "trajectory.json").read_text(encoding="utf-8")
    expect("the output of the command goes back to the model", f"{token}-42" in trajectory, trajectory)
    expect("the run ends with the answer", result["answer"] == "stub answer", result)
    # Without its job supervisor `ish` still runs the command, and says so in a warning.
    expect("the call ran under the job supervisor `ish` carries", result["warnings"] == [], result["warnings"])


def check(folder: Path, target: Path) -> None:
    metadata = cargo_metadata()
    crates = {
        package["name"]: package["version"]
        for package in metadata["packages"]
        if package["id"] in metadata["workspace_members"] and package.get("publish") != []
    }
    directories = pack(sorted(crates), folder)
    patches = []
    for name, directory in directories.items():
        patches += ["--config", f"patch.crates-io.{name}.path={json.dumps(str(directory))}"]
    # Without debug information, which would take several GB here.
    environment = {**user_environment(), "CARGO_TARGET_DIR": str(target), "CARGO_PROFILE_DEV_DEBUG": "0"}

    # The binary, as `cargo install ish-cli` builds it: without `--locked`.
    prefix = folder / "prefix"
    install = ["cargo", "install", "--quiet", "--debug", "--root", str(prefix), "--path", str(directories["ish-cli"])]
    run([*install, *patches], cwd=folder, env=environment)
    ish = prefix / "bin" / ("ish.exe" if os.name == "nt" else "ish")
    version = run([str(ish), "--version"], cwd=folder, capture_output=True).stdout
    expect("the installed ish prints its version", crates["ish-cli"] in version, version)
    usage = run([str(ish), "code", "--help"], cwd=folder, capture_output=True).stdout
    expect("the installed ish has the coding agent", "--isolated" in usage, usage)
    run_a_bash_call(ish, folder)

    # A new program that depends on the SDK.
    program = folder / "program"
    (program / "src").mkdir(parents=True)
    (program / "src" / "main.rs").write_text(PROGRAM)
    (program / "Cargo.toml").write_text(
        '[package]\nname = "program"\nversion = "0.0.0"\nedition = "2021"\n\n'
        f'[dependencies]\nish-harness = "={crates["ish-harness"]}"\nserde_json = "1"\n\n[workspace]\n'
    )
    # The versions this workspace was tested with, so a new release of a dependency is not what is checked here.
    (program / "Cargo.lock").write_bytes((ROOT / "Cargo.lock").read_bytes())
    resolved = run(
        ["cargo", "metadata", "--format-version", "1", *patches], cwd=program, env=environment, capture_output=True
    )
    outside = [
        package["manifest_path"]
        for package in json.loads(resolved.stdout)["packages"]
        if package["name"] in crates and not Path(package["manifest_path"]).is_relative_to(folder)
    ]
    expect("every crate of this repository comes from its archive", not outside, outside)
    printed = run(["cargo", "run", "--quiet", *patches], cwd=program, env=environment, capture_output=True).stdout
    expect("the program runs an agent with a tool", printed.startswith("doubled ") and "42" in printed, printed)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--target-dir", type=Path, help="where Cargo builds (default: below the workspace's target)")
    options = parser.parse_args()
    target = options.target_dir or Path(cargo_metadata()["target_directory"]) / "crate-install"
    with tempfile.TemporaryDirectory(prefix="ish-crates-") as scratch:
        check(Path(scratch).resolve(), target.resolve())
    print("Installed and used the crates from their archives; nothing was published.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

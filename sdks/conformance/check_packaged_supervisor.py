#!/usr/bin/env python3
"""Prove on Linux that each SDK's installed package runs background jobs under the job supervisor it carries, with and without memfd_create.

usage: check_packaged_supervisor.py [--sdk python,go] [--library PATH] [--work DIR] [--keep] [--break supervisor|filter]

The packages are built from a snapshot of this tree as verify_siblings.py builds them, in private caches, and installed into empty consumers:
  python       the wheel, `uv pip install` into a new virtual environment
  typescript   the npm tarball, `npm install` in an empty folder
  csharp       the NuGet package, a PackageReference restored from a folder that holds only it
  java         the jar, a dependency resolved from a private Maven repository
  go           `go get` of the module from a file GOPROXY, with the released go.mod: the platform module embeds the library
  rust         the unpacked `cargo package` crates, which [patch.crates-io] puts in the place of crates.io; no shared library is involved
--library names the built libish_core the first five carry (default: build it here, in <work>/target; target/ of this tree is never written).

Each consumer is one small program over the public surface: a Sandbox, an Agent on it whose model is a scripted endpoint on 127.0.0.1, and a
session whose one turn calls the `bash` tool with a background `sleep`. After the session is closed the consumer calls Sandbox.execute with the same background `sleep`: it must run below a supervisor until the\nsandbox is closed, and end with it. ISH_NATIVE_LIBRARY
and every other ISH_ variable but ISH_CACHE_DIR, an empty folder of the run, are unset. Every consumer runs twice:
  A  as installed: the supervisor must run from its memory file.
  B  under a seccomp filter that refuses memfd_create with EPERM, installed by this script's --exec-without-memfd mode, which first shows the refusal
     and then executes the consumer: the supervisor must run from the verified file in the cache folder.
In both the call must return `started`, the public job list must show one running `subreaper` job, /proc must show the `sleep` below the supervisor
and the supervisor below the consumer, the library mapped must be the package's own copy, and closing the session and the sandbox must end the job
and the supervisor while the consumer is still alive.

--break proves the check can fail; the exit status must then be 1. `supervisor` points ISH_JOB_SUPERVISOR at a program that is no supervisor (A and B
fail); `filter` runs B without the filter (B fails). Nothing is skipped or tried again: a missing tool, a failed build and a failed run each fail their
cells. All command output is kept under <work>/logs.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import ctypes
import errno
import hashlib
import json
import os
import platform
import queue
import shutil
import signal
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib
import traceback
import zipfile
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SDKS = ["python", "typescript", "go", "csharp", "java", "rust"]
TOOLS = {"python": ["uv"], "typescript": ["npm", "node"], "go": ["go"], "csharp": ["dotnet"], "java": ["mvn", "javac", "java"], "rust": ["cargo"]}
# Long enough that the job never ends by itself while a consumer is looked at.
SLEEP = ["sleep", "600"]
COMMAND = f"{' '.join(SLEEP)} > /dev/null 2>&1 &\necho started"
SUPERVISOR = "ish-job-supervisor"
STEP_TIMEOUT = 120
END_TIMEOUT = 10
GO_MODULE = "github.com/ish-harness/ish-harness/sdks/go"


class CheckError(Exception):
    pass


# ------------------------------------------------------------------------------------------------ the seccomp wrapper (--exec-without-memfd)
# machine -> (AUDIT_ARCH, number of memfd_create)
SYSCALLS = {"x86_64": (0xC000003E, 319), "aarch64": (0xC00000B7, 279)}
PR_SET_SECCOMP, PR_SET_NO_NEW_PRIVS, SECCOMP_MODE_FILTER = 22, 38, 2
RET_ALLOW, RET_ERRNO, RET_KILL_PROCESS = 0x7FFF0000, 0x00050000, 0x80000000
LD_WORD, JEQ, JGE, RET = 0x20, 0x15, 0x35, 0x06
X32_BIT = 0x40000000


def filter_program(machine: str) -> bytes:
    """The BPF program: memfd_create fails with EPERM, everything else is allowed.

    A call through another architecture's numbers would go round it, so that ends the process, and every x32 call is refused.
    """
    if machine not in SYSCALLS:
        raise CheckError(f"no seccomp filter for {machine}: only {sorted(SYSCALLS)}")
    arch, memfd_create = SYSCALLS[machine]
    program = [
        (LD_WORD, 0, 0, 4),  # seccomp_data.arch
        (JEQ, 1, 0, arch),
        (RET, 0, 0, RET_KILL_PROCESS),
        (LD_WORD, 0, 0, 0),  # seccomp_data.nr
        (JEQ, 1, 0, memfd_create),
        (JGE, 0, 1, X32_BIT) if machine == "x86_64" else (JGE, 1, 1, 0),
        (RET, 0, 0, RET_ERRNO | errno.EPERM),
        (RET, 0, 0, RET_ALLOW),
    ]
    return b"".join(struct.pack("=HBBI", *instruction) for instruction in program)


def install_filter() -> None:
    class Program(ctypes.Structure):
        _fields_ = [("length", ctypes.c_ushort), ("filter", ctypes.c_void_p)]

    code = filter_program(platform.machine())
    buffer = ctypes.create_string_buffer(code, len(code))
    program = Program(len(code) // 8, ctypes.addressof(buffer))
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    prctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
    for name, arguments in (("PR_SET_NO_NEW_PRIVS", (PR_SET_NO_NEW_PRIVS, 1, 0)),
                            ("PR_SET_SECCOMP", (PR_SET_SECCOMP, SECCOMP_MODE_FILTER, ctypes.addressof(program)))):
        if prctl(*arguments, 0, 0) != 0:
            raise CheckError(f"prctl({name}) failed: {os.strerror(ctypes.get_errno())}")


def memfd_answer() -> str:
    """What memfd_create answers in this process: `ok`, or the name of its error."""
    try:
        os.close(os.memfd_create("probe"))
    except OSError as error:
        return errno.errorcode.get(error.errno or 0, str(error.errno))
    return "ok"


def require_refused(answer: str) -> None:
    if answer != "EPERM":
        raise CheckError(f"memfd_create must fail with EPERM under the filter; it answered {answer}")


def exec_without_memfd(command: list[str]) -> int:
    """Install the filter, show that memfd_create is refused, and become `command`."""
    if not command:
        raise CheckError("--exec-without-memfd needs a command")
    before = memfd_answer()
    install_filter()
    after = memfd_answer()
    print(f"memfd_create before the filter: {before}; under the filter: {after}", file=sys.stderr, flush=True)
    require_refused(after)
    os.execvp(command[0], command)


# ------------------------------------------------------------------------------------------------ /proc
@dataclass(frozen=True)
class Process:
    pid: int
    parent: int
    state: str
    start: int
    exe: str
    arguments: tuple[str, ...]


def parse_stat(text: str) -> tuple[str, int, int]:
    """(state, parent pid, start time) of a /proc/<pid>/stat line, whose command name may hold spaces and parentheses."""
    fields = text.rpartition(")")[2].split()
    return fields[0], int(fields[1]), int(fields[19])


def process(pid: int) -> Process | None:
    """The process `pid`; None when there is none, or only its zombie."""
    folder = Path("/proc") / str(pid)
    try:
        state, parent, start = parse_stat((folder / "stat").read_text())
        if state in "ZX":
            return None
        arguments = tuple((folder / "cmdline").read_bytes().decode(errors="replace").split("\0")[:-1])
        return Process(pid, parent, state, start, os.readlink(folder / "exe"), arguments)
    except (FileNotFoundError, ProcessLookupError):
        return None


def alive(known: Process) -> bool:
    now = process(known.pid)
    return now is not None and now.start == known.start


def ancestors(pid: int) -> list[Process]:
    """The processes above `pid`, its parent first."""
    found: list[Process] = []
    current = process(pid)
    while current is not None and current.parent > 1:
        current = process(current.parent)
        if current is not None:
            found.append(current)
    return found


def works_in(entry: Process, folder: str, workspace: Path) -> bool:
    """Whether a process belongs to the run in `workspace`: it stands there, or is the supervisor of a call there (`--cwd <workspace>`)."""
    return folder.removesuffix(" (deleted)") == str(workspace) or (SUPERVISOR in entry.exe and str(workspace) in entry.arguments)


def end_left_behind(workspace: Path) -> None:
    """End what a failed run left: every process of the run in `workspace`, a folder no other run has."""
    for folder in Path("/proc").glob("[0-9]*"):
        try:
            entry, stands_in = process(int(folder.name)), os.readlink(folder / "cwd")
            if entry is not None and works_in(entry, stands_in, workspace):
                os.kill(entry.pid, signal.SIGKILL)
        except OSError:
            continue


def supervisor_above(chain: list[Process], consumer: int) -> Process:
    """The supervisor in the ancestors of a job, which must itself be below the consumer."""
    pids = [entry.pid for entry in chain]
    if consumer not in pids:
        raise CheckError(f"the job does not run below the consumer {consumer}: its ancestors are {[(p.pid, p.exe) for p in chain]}")
    below = chain[:pids.index(consumer)]
    found = [entry for entry in below if SUPERVISOR in entry.exe]
    if len(found) != 1:
        raise CheckError(f"expected one {SUPERVISOR} between the job and the consumer, found {[(p.pid, p.exe) for p in below]}")
    return found[0]


def check_source(exe: str, proof: str, cache: Path) -> None:
    """The supervisor's executable is the memory file (A) or the verified file of the run's cache folder (B)."""
    if proof == "A":
        if not exe.startswith(f"/memfd:{SUPERVISOR}"):
            raise CheckError(f"the supervisor must run from its memory file, it runs from {exe}")
        return
    path = Path(exe)
    parts = path.relative_to(cache).parts if path.is_relative_to(cache) else ()
    if len(parts) != 4 or parts[0] != "ish" or parts[3] != SUPERVISOR:
        raise CheckError(f"the supervisor must run from {cache}/ish/<version>/<sha256>/{SUPERVISOR}, it runs from {exe}")
    digest = sha256(path)
    if digest != parts[2]:
        raise CheckError(f"{exe} has the sha256 {digest}, not the one its folder is named for")


def mapped_libraries(maps: str) -> list[str]:
    """The libish_core files in a /proc/<pid>/maps text."""
    paths = {line.split(maxsplit=5)[5] for line in maps.splitlines() if len(line.split(maxsplit=5)) == 6}
    return sorted(path for path in paths if "ish_core" in Path(path).name)


def check_library(mapped: list[str], folders: list[Path], digest: str) -> str:
    """The one library mapped is the package's copy: below one of `folders`, byte for byte. No folder: no library at all (Rust)."""
    if not folders:
        if mapped:
            raise CheckError(f"the crate links the runtime, yet the consumer loaded {mapped}")
        return "linked into the consumer"
    if len(mapped) != 1 or not any(Path(mapped[0]).is_relative_to(folder) for folder in folders):
        raise CheckError(f"expected one libish_core from {[str(f) for f in folders]}, the consumer mapped {mapped}")
    if sha256(Path(mapped[0])) != digest:
        raise CheckError(f"{mapped[0]} is not the library that was packaged")
    return mapped[0]


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


# ------------------------------------------------------------------------------------------------ the consumer programs
# One program in six languages: <program> <base url> <workspace>. It prints CONTENT <the turn's text>, one JOB <pid> <state> <tracking> per job
# and READY; a line on stdin makes it close the session and the sandbox and print CLOSED; the next line lets it end.
PYTHON = '''
import sys
from ish import Agent, ModelConfig, Sandbox

sandbox = Sandbox(root_dir=sys.argv[2])
model = ModelConfig(provider="openai_chat", name="scripted", base_url=sys.argv[1], api_key="none")
session = Agent(model_config=model, sandbox=sandbox).start_session()
turn = session.prompt("start a job")
for _ in turn:
    pass
print("CONTENT", " ".join(turn.result().content.split()), flush=True)
for job in session.jobs():
    print("JOB", job.pid, job.state, job.tracking, flush=True)
print("READY", flush=True)
sys.stdin.readline()
session.close()
print("SHELL", " ".join(sandbox.execute(sys.argv[3]).split()), flush=True)
print("EXECUTED", flush=True)
sys.stdin.readline()
sandbox.close()
print("CLOSED", flush=True)
sys.stdin.readline()
'''

TYPESCRIPT = '''
import { createInterface } from "node:readline";
import { Agent, Sandbox } from "ish-harness";

const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const sandbox = new Sandbox({ root_dir: process.argv[3] });
const model = { provider: "openai_chat", name: "scripted", base_url: process.argv[2], api_key: "none" };
const session = new Agent({ model_config: model, sandbox }).startSession();
const turn = session.prompt("start a job");
while (turn.next() !== undefined);
console.log("CONTENT", turn.result().content.trim().replace(/\\s+/g, " "));
for (const job of session.jobs()) console.log("JOB", String(job.pid), job.state, job.tracking);
console.log("READY");
await lines.next();
session.close();
console.log("SHELL", sandbox.execute(process.argv[4]).trim().replace(/\\s+/g, " "));
console.log("EXECUTED");
await lines.next();
sandbox.close();
console.log("CLOSED");
await lines.next();
process.exit(0);
'''

GO = '''
package main

import (
	"bufio"
	"fmt"
	"os"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

func main() {
	input := bufio.NewReader(os.Stdin)
	sandbox := must(ish.NewSandbox(ish.SandboxOptions{RootDir: &os.Args[2]}))
	model := map[string]any{"provider": "openai_chat", "name": "scripted", "base_url": os.Args[1], "api_key": "none"}
	session := must(ish.Agent{ModelConfig: model, Sandbox: sandbox}.StartSession())
	turn := must(session.Prompt("start a job"))
	for must(turn.Next()) != nil {
	}
	fmt.Println("CONTENT", strings.Join(strings.Fields(must(turn.Result()).Content), " "))
	for _, job := range must(session.Jobs()) {
		fmt.Println("JOB", job.Pid, job.State, *job.Tracking)
	}
	fmt.Println("READY")
	must(input.ReadString('\\n'))
	if err := session.Close(); err != nil {
		panic(err)
	}
	fmt.Println("SHELL", strings.Join(strings.Fields(must(sandbox.Execute(os.Args[3]))), " "))
	fmt.Println("EXECUTED")
	must(input.ReadString('\\n'))
	if err := sandbox.Close(); err != nil {
		panic(err)
	}
	fmt.Println("CLOSED")
	must(input.ReadString('\\n'))
}
'''

CSHARP = '''
using Ish.Harness;

var sandbox = new Sandbox(rootDir: args[1]);
var model = new Dictionary<string, object> { ["provider"] = "openai_chat", ["name"] = "scripted", ["base_url"] = args[0], ["api_key"] = "none" };
var session = new Agent(modelConfig: model, sandbox: sandbox).StartSession();
var turn = session.Prompt("start a job");
while (turn.Next() is not null) { }
Console.WriteLine("CONTENT " + string.Join(" ", turn.Result().Content.Split((char[]?)null, StringSplitOptions.RemoveEmptyEntries)));
foreach (var job in session.Jobs()) Console.WriteLine($"JOB {job.Pid} {job.State} {job.Tracking}");
Console.WriteLine("READY");
Console.ReadLine();
session.Close();
Console.WriteLine("SHELL " + string.Join(" ", sandbox.Execute(args[2]).Split((char[]?)null, StringSplitOptions.RemoveEmptyEntries)));
Console.WriteLine("EXECUTED");
Console.ReadLine();
sandbox.Close();
Console.WriteLine("CLOSED");
Console.ReadLine();
'''

JAVA = '''
import io.github.ishharness.Agent;
import io.github.ishharness.Sandbox;
import io.github.ishharness.SandboxOptions;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.util.Map;

public final class Consumer {
  public static void main(String[] args) throws Exception {
    var input = new BufferedReader(new InputStreamReader(System.in));
    var sandbox = new Sandbox(new SandboxOptions().withRootDir(args[1]));
    var model = Map.of("provider", "openai_chat", "name", "scripted", "base_url", args[0], "api_key", "none");
    var session = new Agent().withModelConfig(model).withSandbox(sandbox).startSession();
    var turn = session.prompt("start a job");
    while (turn.next().isPresent()) {}
    System.out.println("CONTENT " + turn.result().getContent().strip().replaceAll("\\\\s+", " "));
    for (var job : session.jobs()) System.out.println("JOB " + job.getPid() + " " + job.getState().value() + " " + job.getTracking().value());
    System.out.println("READY");
    input.readLine();
    session.close();
    System.out.println("SHELL " + sandbox.execute(args[2]).strip().replaceAll("\\\\s+", " "));
    System.out.println("EXECUTED");
    input.readLine();
    sandbox.close();
    System.out.println("CLOSED");
    input.readLine();
  }
}
'''

RUST = '''
use ish_harness::errors::Error;
use ish_harness::{Agent, Sandbox, SandboxOptions};
use serde_json::json;

fn wait() {
    std::io::stdin().read_line(&mut String::new()).unwrap();
}

fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().collect();
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir(args[2].as_str()))?;
    let model = json!({"provider": "openai_chat", "name": "scripted", "base_url": args[1], "api_key": "none"});
    let session = Agent::new().model_config(model).sandbox(&sandbox).start_session()?;
    let turn = session.prompt("start a job")?;
    while turn.next()?.is_some() {}
    println!("CONTENT {}", turn.result()?.content.split_whitespace().collect::<Vec<_>>().join(" "));
    for job in session.jobs()? {
        println!("JOB {} {} {}", job.pid, job.state.as_str(), job.tracking.expect("a tracking").as_str());
    }
    println!("READY");
    wait();
    session.close()?;
    println!("SHELL {}", sandbox.execute(args[3].as_str())?.split_whitespace().collect::<Vec<_>>().join(" "));
    println!("EXECUTED");
    wait();
    sandbox.close()?;
    println!("CLOSED");
    wait();
    Ok(())
}
'''


@dataclass
class Consumer:
    """An installed consumer: how it is started, and where the library it must load lies ({cache} is the run's cache folder)."""

    command: list[str]
    library: list[str]


# ------------------------------------------------------------------------------------------------ packages and installs
def load_builders():
    """verify_siblings.py, whose package builds are the ones checked here."""
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import verify_siblings

    return verify_siblings


def snapshot(vs, ctx, library: Path | None) -> None:
    """The tree and the generated SDKs in <work>/ish-harness, and a private copy of the library."""
    if ctx.snap.exists():
        shutil.rmtree(ctx.snap)
    vs.copy_tree(ROOT, ctx.snap, exclude=("dist", "bin", "obj"))
    ctx.version = tomllib.loads((ctx.snap / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    vs.must(ctx, "generate", [sys.executable, "sdks/generator/generate.py"], ctx.snap)
    if library is None:
        vs.must(ctx, "cargo-build-ish-core", ["cargo", "build", "-p", "ish-core", "--release", "--locked"], ctx.snap)
        library = Path(ctx.target) / "release" / ctx.lib_name
    if not library.is_file():
        raise CheckError(f"no library at {library}")
    ctx.lib = ctx.work / "native" / ctx.lib_name
    ctx.lib.parent.mkdir(exist_ok=True)
    shutil.copy2(library, ctx.lib)


def empty(ctx, sdk: str) -> Path:
    folder = ctx.work / "consumers" / sdk
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir(parents=True)
    return folder


def install_python(vs, ctx) -> Consumer:
    vs.build_python(ctx)
    folder = empty(ctx, "python")
    python = folder / "venv/bin/python"
    vs.must(ctx, "python-venv", ["uv", "venv", "--python", sys.executable, str(folder / "venv")], folder)
    vs.must(ctx, "python-install", ["uv", "pip", "install", "--python", str(python), "--no-cache", str(ctx.wheel)], folder)
    (folder / "consumer.py").write_text(PYTHON)
    return Consumer([str(python), "-I", str(folder / "consumer.py")], [str(folder / "venv")])


def install_typescript(vs, ctx) -> Consumer:
    vs.build_npm(ctx)
    folder = empty(ctx, "typescript")
    (folder / "package.json").write_text('{"private": true, "type": "module"}')
    vs.must(ctx, "npm-install", ["npm", "install", "--no-audit", "--no-fund", str(ctx.tgz)], folder)
    (folder / "consumer.mjs").write_text(TYPESCRIPT)
    return Consumer(["node", str(folder / "consumer.mjs")], [str(folder / "node_modules/ish-harness")])


def install_csharp(vs, ctx) -> Consumer:
    vs.build_nuget(ctx)
    folder = empty(ctx, "csharp")
    (folder / "NuGet.config").write_text(vs.nuget_config(ctx))
    (folder / "consumer.csproj").write_text(
        '<Project Sdk="Microsoft.NET.Sdk">\n  <PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net10.0</TargetFramework>'
        "<Nullable>enable</Nullable><ImplicitUsings>enable</ImplicitUsings></PropertyGroup>\n"
        f'  <ItemGroup><PackageReference Include="Ish.Harness" Version="{ctx.version}" /></ItemGroup>\n</Project>\n')
    (folder / "Program.cs").write_text(CSHARP)
    vs.must(ctx, "dotnet-build", ["dotnet", "build", "consumer.csproj", "-c", "Release", "-v", "q", "-o", str(folder / "out")], folder)
    return Consumer(["dotnet", str(folder / "out/consumer.dll")], [str(folder / "out"), str(ctx.cache / "nuget")])


def install_java(vs, ctx) -> Consumer:
    vs.build_maven(ctx)
    folder = empty(ctx, "java")
    (folder / "pom.xml").write_text(
        '<project xmlns="http://maven.apache.org/POM/4.0.0"><modelVersion>4.0.0</modelVersion>'
        "<groupId>consumer</groupId><artifactId>consumer</artifactId><version>1</version><dependencies><dependency>"
        f"<groupId>io.github.ish-harness</groupId><artifactId>ish-harness</artifactId><version>{ctx.version}</version>"
        "</dependency></dependencies></project>\n")
    vs.must(ctx, "java-classpath", ["mvn", "-B", "-q", f"-Dmaven.repo.local={ctx.m2}", f"{vs.DEPENDENCY_PLUGIN}:build-classpath",
                                    f"-Dmdep.outputFile={folder / 'cp.txt'}"], folder)
    classpath = f"{folder}:{(folder / 'cp.txt').read_text().strip()}"
    (folder / "Consumer.java").write_text(JAVA)
    vs.must(ctx, "javac", ["javac", "--release", "25", "-proc:none", "-cp", classpath, "-d", str(folder), "Consumer.java"], folder)
    return Consumer([f"{ctx.java_home}/bin/java", "--enable-native-access=ALL-UNNAMED", "-cp", classpath, "Consumer"], ["{cache}/ish"])


def publish_go_module(proxy: Path, module: str, version: str, source: Path) -> None:
    """One module version in a file GOPROXY: its go.mod, and a zip without the modules nested in it, as a tag of the repository gives."""
    folder = proxy / module / "@v"
    folder.mkdir(parents=True)
    (folder / "list").write_text(f"{version}\n")
    (folder / f"{version}.info").write_text(json.dumps({"Version": version}))
    shutil.copyfile(source / "go.mod", folder / f"{version}.mod")
    nested = [path.parent for path in source.rglob("go.mod") if path.parent != source]
    with zipfile.ZipFile(folder / f"{version}.zip", "w", zipfile.ZIP_DEFLATED, compresslevel=1) as archive:
        for path in sorted(source.rglob("*")):
            if path.is_file() and not any(path.is_relative_to(module_folder) for module_folder in nested):
                archive.write(path, f"{module}@{version}/{path.relative_to(source).as_posix()}")


def install_go(vs, ctx) -> Consumer:
    vs.build_go(ctx)
    sdk, version, proxy = ctx.snap / "sdks/go", f"v{ctx.version}", ctx.packages / "goproxy"
    env = ctx.env({"GOPROXY": f"file://{proxy}", "GONOSUMDB": "*", "GOSUMDB": "off"})
    natives = sorted(path.parent for path in (sdk / "native").glob("*/go.mod"))
    # the released go.mod (release-all.yml): the platform modules at this version, no replace directive
    for native in natives:
        name = f"{GO_MODULE}/native/{native.name}"
        vs.must(ctx, f"go-mod-edit-{native.name}", ["go", "mod", "edit", f"-dropreplace={name}", f"-require={name}@{version}"], sdk, env)
        publish_go_module(proxy, name, version, native)
    publish_go_module(proxy, GO_MODULE, version, sdk)
    folder = empty(ctx, "go")
    # the module cache is content of an earlier run with the same version: a clean install has none
    if (ctx.cache / "gomod").exists():
        vs.must(ctx, "go-clean", ["go", "clean", "-modcache"], folder, env)
    (folder / "main.go").write_text(GO)
    vs.must(ctx, "go-mod-init", ["go", "mod", "init", "consumer"], folder, env)
    vs.must(ctx, "go-get", ["go", "get", f"{GO_MODULE}@{version}"], folder, env)
    vs.must(ctx, "go-build", ["go", "build", "-o", "consumer", "."], folder, env)
    return Consumer([str(folder / "consumer")], ["{cache}/ish"])


def install_rust(vs, ctx) -> Consumer:
    crates = ctx.packages / "crates"
    metadata = json.loads(vs.must(ctx, "cargo-metadata", ["cargo", "metadata", "--no-deps", "--format-version", "1"], ctx.snap))
    private = [package["name"] for package in metadata["packages"] if package["publish"] == []]
    names = [package["name"] for package in metadata["packages"] if package["publish"] != []]
    target = ctx.work / "crate-target"
    shutil.rmtree(target / "package", ignore_errors=True)
    # --no-verify: the consumer builds every one of the crates
    vs.must(ctx, "cargo-package", ["cargo", "package", "--workspace", *(f"--exclude={name}" for name in private), "--no-verify", "--allow-dirty",
                                   "--locked", "--target-dir", str(target)], ctx.snap)
    patches = []
    for name in names:
        with tarfile.open(target / "package" / f"{name}-{ctx.version}.crate") as archive:
            archive.extractall(crates, filter="data")
        patches.append(f'{name} = {{ path = "{crates / f"{name}-{ctx.version}"}" }}\n')
    folder = empty(ctx, "rust")
    (folder / "src").mkdir()
    (folder / "src/main.rs").write_text(RUST)
    (folder / "Cargo.toml").write_text('[package]\nname = "consumer"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n'
                                       f'ish-harness = "={ctx.version}"\nserde_json = "1"\n\n[patch.crates-io]\n' + "".join(patches))
    vs.must(ctx, "cargo-build-consumer", ["cargo", "build"], folder)
    return Consumer([str(Path(ctx.target) / "debug/consumer")], [])


INSTALLERS = {"python": install_python, "typescript": install_typescript, "go": install_go, "csharp": install_csharp, "java": install_java,
              "rust": install_rust}


# ------------------------------------------------------------------------------------------------ the scripted model
def scripted_reply(request: dict) -> tuple[str, list[dict]]:
    """The model's part of the turn: call bash once, then answer with what the tool returned."""
    results = [message for message in request.get("messages", []) if message.get("role") == "tool"]
    if results:
        content = results[-1].get("content")
        return content if isinstance(content, str) else json.dumps(content), []
    return "", [{"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": json.dumps({"command": COMMAND})}}]


def start_model():
    """scripts/stub_model_server.py with the replies above, on a free port of 127.0.0.1."""
    sys.path.insert(0, str(ROOT / "scripts"))
    import stub_model_server

    stub_model_server.reply_for = scripted_reply
    stub_model_server.Handler.log_message = lambda *_: None
    server = stub_model_server.make_server("127.0.0.1", 0)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


# ------------------------------------------------------------------------------------------------ one run
class Conversation:
    """A running consumer, read line by line."""

    def __init__(self, command: list[str], cwd: Path, env: dict[str, str], log: Path):
        self.log = log
        self.errors = log.with_suffix(".stderr")
        with self.errors.open("wb") as stderr:
            self.child = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr, text=True,
                                          start_new_session=True)
        self.lines: queue.Queue[str | None] = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        with self.log.open("w") as log:
            for line in self.child.stdout:
                log.write(line)
                log.flush()
                self.lines.put(line.rstrip("\n"))
        self.lines.put(None)

    def until(self, last: str) -> list[str]:
        """The lines before the line `last`."""
        found: list[str] = []
        deadline = time.monotonic() + STEP_TIMEOUT
        while True:
            try:
                line = self.lines.get(timeout=max(0.0, deadline - time.monotonic()))
            except queue.Empty:
                raise CheckError(f"the consumer did not print {last} within {STEP_TIMEOUT} s, only {found}; {self.stderr()}") from None
            if line is None:
                raise CheckError(f"the consumer ended (exit {self.child.wait()}) before it printed {last}, after {found}; {self.stderr()}")
            if line == last:
                return found
            found.append(line)

    def go_on(self) -> None:
        self.child.stdin.write("\n")
        self.child.stdin.flush()

    def stderr(self) -> str:
        return "stderr: " + self.errors.read_text(errors="replace")[-1500:]


def parse_report(lines: list[str]) -> tuple[str, list[tuple[int, str, str]]]:
    """(the turn's text, [(pid, state, tracking)]) of what a consumer printed before READY."""
    contents = [line.removeprefix("CONTENT ") for line in lines if line.startswith("CONTENT ")]
    if len(contents) != 1:
        raise CheckError(f"the consumer printed no single CONTENT line: {lines}")
    jobs = []
    for line in lines:
        if line.startswith("JOB "):
            _, pid, state, tracking = line.split()
            jobs.append((int(pid), state.lower(), tracking.lower()))
    return contents[0], jobs


def consumer_env(ctx, cache: Path, broken: str | None) -> dict[str, str]:
    """The environment of a consumer: no ISH_ variable but the cache folder (Ctx.env drops them)."""
    env = {key: value for key, value in ctx.env().items() if not key.startswith("ISH_")}
    # with a user's folder of its own, where the sessions it starts go
    env.update(HOME=f"{cache}-home", XDG_DATA_HOME=f"{cache}-home", ISH_CACHE_DIR=str(cache), NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
    if broken == "supervisor":
        env["ISH_JOB_SUPERVISOR"] = shutil.which("true") or "/bin/true"
    return env


def seccomp_mode(pid: int) -> str:
    status = Path(f"/proc/{pid}/status").read_text()
    return next(line.split()[1] for line in status.splitlines() if line.startswith("Seccomp:"))


def wait_until_ended(entries: list[Process], after: str) -> None:
    deadline = time.monotonic() + END_TIMEOUT
    while left := [entry for entry in entries if alive(entry)]:
        if time.monotonic() > deadline:
            raise CheckError(f"still running {END_TIMEOUT} s after {after}: {[(p.pid, p.exe) for p in left]}")
        time.sleep(0.05)


def sleeping_below(consumer: int) -> list[Process]:
    """The processes of the job's command that the consumer is an ancestor of."""
    wanted = "".join(f"{word}\0" for word in SLEEP).encode()
    found = []
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:  # the command line first: the program of another user's process cannot be read
            if (Path("/proc") / name / "cmdline").read_bytes() != wanted:
                continue
        except (FileNotFoundError, ProcessLookupError):
            continue
        entry = process(int(name))
        if entry is not None and any(above.pid == consumer for above in ancestors(entry.pid)):
            found.append(entry)
    return found


def prove(ctx, sdk: str, proof: str, consumer: Consumer, base_url: str, broken: str | None) -> str:
    """Run one consumer and check it; returns the evidence. Raises CheckError with the first thing that is wrong."""
    run = ctx.work / "runs" / f"{sdk}-{proof}"
    shutil.rmtree(run, ignore_errors=True)
    workspace, cache = run / "workspace", run / "cache"
    workspace.mkdir(parents=True)
    cache.mkdir()
    command = [*consumer.command, base_url, str(workspace), COMMAND]
    filtered = proof == "B" and broken != "filter"
    if filtered:
        command = [sys.executable, str(Path(__file__).resolve()), "--exec-without-memfd", *command]
    talk = Conversation(command, run, consumer_env(ctx, cache, broken), ctx.logs / f"run-{sdk}-{proof}.log")
    try:
        content, jobs = parse_report(talk.until("READY"))
        if content != "started":
            raise CheckError(f"the shell call returned {content!r}, not 'started'")
        if len(jobs) != 1 or jobs[0][1:] != ("running", "subreaper"):
            raise CheckError(f"expected one running job tracked by the supervisor (subreaper), the SDK lists {jobs}")
        job = process(jobs[0][0])
        if job is None:
            raise CheckError(f"the job {jobs[0][0]} is not running")
        if list(job.arguments) != SLEEP:
            raise CheckError(f"the job {job.pid} is {job.arguments}, not {SLEEP}")
        supervisor = supervisor_above(ancestors(job.pid), talk.child.pid)
        started = [job, supervisor]
        check_source(supervisor.exe, proof, cache)
        if filtered and (seccomp_mode(talk.child.pid), seccomp_mode(supervisor.pid)) != ("2", "2"):
            raise CheckError("the consumer or its supervisor does not run under the seccomp filter")
        library = check_library(mapped_libraries(Path(f"/proc/{talk.child.pid}/maps").read_text()),
                                [Path(folder.format(cache=cache)) for folder in consumer.library], sha256(ctx.lib))
        talk.go_on()
        output = talk.until("EXECUTED")
        if output != ["SHELL started [exit_code: 0]"]:
            raise CheckError(f"Sandbox.execute gave {output}, not 'started' with exit code 0")
        wait_until_ended(started, "the session's close")
        executed = [entry for entry in sleeping_below(talk.child.pid) if entry.pid != job.pid]
        if len(executed) != 1:
            raise CheckError(f"expected the one job Sandbox.execute left running, found {[p.pid for p in executed]}")
        second = supervisor_above(ancestors(executed[0].pid), talk.child.pid)
        check_source(second.exe, proof, cache)
        talk.go_on()
        talk.until("CLOSED")
        wait_until_ended([executed[0], second], "the sandbox's close")
        if talk.child.poll() is not None:
            raise CheckError("the consumer ended before the job was seen to end, so the close proves nothing")
        talk.go_on()
        try:
            code = talk.child.wait(STEP_TIMEOUT)
        except subprocess.TimeoutExpired:
            raise CheckError(f"the consumer did not end within {STEP_TIMEOUT} s of its last line") from None
        if code != 0:
            raise CheckError(f"the consumer ended with exit {code}; {talk.stderr()}")
        evidence = [f"supervisor {supervisor.exe}", f"library {library}"]
        if filtered:
            evidence.append(talk.errors.read_text(errors="replace").splitlines()[0])
        return "\n".join(evidence)
    finally:
        if talk.child.poll() is None:
            talk.child.kill()
            talk.child.wait()
        end_left_behind(workspace)


# ------------------------------------------------------------------------------------------------ the check
def parse_sdks(text: str) -> list[str]:
    names = [name.strip() for name in text.split(",") if name.strip()]
    if names == ["all"]:
        return list(SDKS)
    unknown = sorted(set(names) - set(SDKS))
    if unknown or not names:
        raise argparse.ArgumentTypeError(f"unknown SDK {unknown}: choose from {SDKS}" if unknown else "name at least one SDK")
    return [sdk for sdk in SDKS if sdk in names]


def check_sdk(vs, ctx, sdk: str, base_url: str, broken: str | None) -> dict[str, tuple[bool, str]]:
    """Both proofs of one SDK: (passed, evidence or reason) per proof."""
    try:
        path = ctx.env()["PATH"]
        missing = [tool for tool in TOOLS[sdk] if shutil.which(tool, path=path) is None]
        if missing:
            raise CheckError(f"{', '.join(missing)} not found on PATH")
        consumer = INSTALLERS[sdk](vs, ctx)
    except (CheckError, vs.StepError) as error:
        return {proof: (False, f"package or install failed: {error}") for proof in "AB"}
    except Exception:  # noqa: BLE001
        return {proof: (False, f"package or install failed: {traceback.format_exc()[-1500:]}") for proof in "AB"}
    results = {}
    for proof in "AB":
        try:
            results[proof] = (True, prove(ctx, sdk, proof, consumer, base_url, broken))
        except CheckError as error:
            results[proof] = (False, str(error))
        except Exception:  # noqa: BLE001
            results[proof] = (False, traceback.format_exc()[-1500:])
        print(f"  {sdk} {proof}: {'PASS' if results[proof][0] else 'FAIL'}", flush=True)
    return results


def table(results: dict[str, dict[str, tuple[bool, str]]]) -> str:
    lines = [f"{'SDK':<12} {'A: as installed':<17} B: memfd_create refused"]
    for sdk, cells in results.items():
        lines.append(f"{sdk:<12} {'PASS' if cells['A'][0] else 'FAIL':<17} {'PASS' if cells['B'][0] else 'FAIL'}")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    if argv[:1] == ["--exec-without-memfd"]:
        try:
            return exec_without_memfd(argv[1:])
        except CheckError as error:
            raise SystemExit(str(error)) from None
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--sdk", type=parse_sdks, default=list(SDKS), help="comma-separated SDKs, or all (default)")
    parser.add_argument("--library", type=Path, help="built libish_core.so to package (default: build it)")
    parser.add_argument("--work", type=Path, help="scratch directory, kept (default: a temporary one, removed when everything passed)")
    parser.add_argument("--keep", action="store_true", help="keep the temporary scratch directory")
    parser.add_argument("--break", dest="broken", choices=["supervisor", "filter"], help="run with this fault: the check must fail")
    args = parser.parse_args(argv)
    if sys.platform != "linux":
        raise SystemExit("memfd_create and seccomp exist on Linux only")
    vs = load_builders()

    class Packages(vs.Ctx):
        """The build context, whose npm build takes the library built already instead of building it again."""

        def env(self, extra: dict[str, str] | None = None) -> dict[str, str]:
            return super().env({"ISH_PREBUILT_LIBRARY": str(self.lib), **(extra or {})})

    work = (args.work or Path(tempfile.mkdtemp(prefix="packaged-supervisor-"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    ctx = Packages(work, args.sdk)
    ctx.target = str(work / "target")
    print(f"work directory: {work}", flush=True)
    try:
        snapshot(vs, ctx, args.library.resolve() if args.library else None)
    except (CheckError, vs.StepError) as error:
        raise SystemExit(f"FAIL: {error}") from None
    vs.forget_local_packages(ctx)
    server = start_model()
    base_url = f"http://127.0.0.1:{server.server_address[1]}/v1"
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(args.sdk)) as pool:
        futures = {sdk: pool.submit(check_sdk, vs, ctx, sdk, base_url, args.broken) for sdk in args.sdk}
        results = {sdk: future.result() for sdk, future in futures.items()}
    server.shutdown()
    for sdk, cells in results.items():
        for proof, (ok, text) in cells.items():
            print(f"\n[{sdk} {proof}] {'PASS' if ok else 'FAIL'}\n{vs.indent(text)}")
    print("\n" + table(results))
    ok = all(passed for cells in results.values() for passed, _ in cells.values())
    print(f"RESULT: {'PASS' if ok else 'FAIL'}", flush=True)
    if args.work is None and ok and not args.keep:
        subprocess.run(["chmod", "-R", "u+w", str(work)], check=False)  # the Go module cache is read-only
        shutil.rmtree(work, ignore_errors=True)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())

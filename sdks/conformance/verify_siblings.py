#!/usr/bin/env python3
"""Pre-release gate: type-check and run the sibling repositories against local packages of THIS tree.

usage: verify_siblings.py [--examples PATH] [--site PATH] [--code PATH] [--work DIR] [--keep]
                          [--langs python,typescript,go,csharp,java,rust] [--tools DIR]

PATH is a checkout of ish-examples, ish-harness.github.io or ish-code; only the repositories given are checked (a release
passes all three). The checkouts are only read: ish-examples and the site are copied to a
scratch directory and every dependency on ish-harness in the copy is pointed at the packages built from this tree. ish-code
is read in place, and with --code alone no package is built.

Steps:
  1. Snapshot this tree to <work>/ish-harness (a sibling-friendly layout), run the generator and build
     libish_core, exactly as CI does.
  2. Build the six local packages the way the release does (python: build_wheel.py; npm: npm pack; NuGet: dotnet pack; Maven:
     mvn install into a private repository; Go: replace directives onto the generated modules with the library staged in the
     per-platform module; Rust: [patch.crates-io] onto the snapshot's crates). Every package manager uses a private cache under
     <work>/cache (NUGET_PACKAGES, -Dmaven.repo.local, npm cache, GOMODCACHE, uv cache) and the NuGet source is cleared down to the
     local packages, so a stale package in ~/.nuget/packages or ~/.m2 cannot decide a result. Cargo keeps CARGO_HOME for the
     immutable crates.io downloads only; the ish crates always come from the snapshot through [patch.crates-io].
  3. ish-examples: static checks (pyright, tsc --checkJs, go vet, dotnet build -warnaserror, javac -Xlint:all -Werror, cargo
     clippy -D warnings), then every example in every language with ISH_NATIVE_LIBRARY unset; stdout must equal Python's byte for
     byte, the exit status 0 and stderr empty.
  4. docs site: every fenced block of docs/ (not versioned_docs/) in the six languages gets the same static checks and, unless
     the line before the fence is `{/* ish:no-run: reason */}`, runs against a scripted OpenAI-compatible endpoint. Then
     `npm ci`, `npm run typecheck` and `npm run build` (broken links fail the build).
  5. ish-code: README.md and every other Markdown file. A relative link must name a file (and heading) of the checkout; a link
     into ish-harness or ish-code on GitHub must name one of this tree or the checkout; a link to the docs site must name a page
     of --site, and fails without --site. `cargo install` and `cargo build -p` must name a crate of this tree, a script named as
     scripts/... must be in it, ISH_VERSION and the Rust version must be this tree's, and install_ish.sh must read every ISH_*
     variable set for it. The README must say how to install `ish`. Links to other hosts are counted, not fetched.
A per-repository, per-language PASS/FAIL table is printed; the exit status is non-zero if any cell failed. All command output is
kept under <work>/logs.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import difflib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
import own_home  # noqa: E402

LANGS = ["python", "typescript", "go", "csharp", "java", "rust"]
# what go and cargo call a program they build
EXE = ".exe" if sys.platform == "win32" else ""
PYRIGHT_VERSION = "1.1.409"
TYPESCRIPT_VERSION = "5.9.3"
NODE_TYPES_VERSION = "22.20.5"
DEPENDENCY_PLUGIN = "org.apache.maven.plugins:maven-dependency-plugin:3.8.1"
RUN_TIMEOUT = 120
BIG = 3600

ALIASES = {"py": "python", "python": "python", "ts": "typescript", "typescript": "typescript", "rust": "rust",
           "go": "go", "csharp": "csharp", "cs": "csharp", "java": "java"}


# ------------------------------------------------------------------------------------------------ context
class Ctx:
    def __init__(self, work: Path, langs: list[str]):
        self.work = work
        self.langs = langs
        self.logs = work / "logs"
        self.cache = work / "cache"
        self.packages = work / "packages"
        self.env_dir = work / "env"
        self.snap = work / "ish-harness"
        self.tools = work / "tools"
        for directory in (self.logs, self.cache, self.packages, self.env_dir):
            directory.mkdir(parents=True, exist_ok=True)
        self.counter = 0
        self.lock = threading.Lock()
        self.cargo_lock = threading.Lock()  # one cargo at a time: they share one target directory
        self.results: dict[tuple[str, str], dict[str, tuple[bool, str]]] = {}
        self.details: list[str] = []
        self.version = ""
        homebrew = "/opt/homebrew/opt/openjdk@25"
        self.java_home = os.environ.get("JAVA_HOME") or (homebrew if os.path.isdir(homebrew) else "")
        self.target = os.environ.get("CARGO_TARGET_DIR") or str(ROOT / "target")
        self.lib = Path()
        self.tgz = Path()
        self.wheel = Path()
        self.sys_name, self.arch, self.lib_name, self.go_dir = native_platform()

    # -- results
    def record(self, repo: str, lang: str, step: str, ok: bool, detail: str = "") -> bool:
        with self.lock:
            self.results.setdefault((repo, lang), {})[step] = (ok, detail)
            if not ok and detail:
                self.details.append(f"[{repo}/{lang}] {step}\n{indent(detail)}")
        return ok

    def log_path(self, name: str) -> Path:
        with self.lock:
            self.counter += 1
            number = self.counter
        return self.logs / f"{number:03d}-{re.sub(r'[^A-Za-z0-9_.-]+', '_', name)}.log"

    def env(self, extra: dict[str, str] | None = None) -> dict[str, str]:
        env = {key: value for key, value in os.environ.items() if not key.startswith("ISH_")}
        env.update(
            PYTHONUTF8="1",
            CARGO_TARGET_DIR=self.target,
            CARGO_PROFILE_DEV_DEBUG="0",
            CARGO_TERM_COLOR="never",
            NO_COLOR="1",
            # private caches: nothing below may read or write ~/.nuget, ~/.m2 or the global npm/go/uv caches
            NUGET_PACKAGES=str(self.cache / "nuget"),
            NUGET_HTTP_CACHE_PATH=str(self.cache / "nuget-http"),
            NUGET_PLUGINS_CACHE_PATH=str(self.cache / "nuget-plugins"),
            DOTNET_CLI_HOME=str(self.cache / "dotnet-home"),
            DOTNET_NOLOGO="1",
            DOTNET_CLI_TELEMETRY_OPTOUT="1",
            DOTNET_SKIP_FIRST_TIME_EXPERIENCE="1",
            npm_config_cache=str(self.cache / "npm"),
            npm_config_update_notifier="false",
            GOMODCACHE=str(self.cache / "gomod"),
            GOFLAGS="-mod=mod",
            GOPROXY="off",
            GONOSUMDB="*",
            GOTOOLCHAIN="local",
            GOWORK="off",
            UV_CACHE_DIR=str(self.cache / "uv"),
            MAVEN_OPTS=(env.get("MAVEN_OPTS", "") + " --enable-native-access=ALL-UNNAMED").strip(),
            PYTHONDONTWRITEBYTECODE="1",
        )
        if self.java_home:
            env["JAVA_HOME"] = self.java_home
            env["PATH"] = os.path.join(self.java_home, "bin") + os.pathsep + env.get("PATH", "")
        env.update(extra or {})
        return env

    @property
    def m2(self) -> Path:
        return self.cache / "m2"


def indent(text: str, prefix: str = "    ") -> str:
    return "\n".join(prefix + line for line in text.rstrip().splitlines())


def native_platform() -> tuple[str, str, str, str]:
    system = {"darwin": "macos", "linux": "linux", "win32": "windows"}[sys.platform]
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64", "amd64": "x86_64"}[platform.machine().lower()]
    lib = {"macos": "libish_core.dylib", "linux": "libish_core.so", "windows": "ish_core.dll"}[system]
    go_os = {"macos": "darwin", "linux": "linux", "windows": "windows"}[system]
    go_arch = "arm64" if arch == "aarch64" else "amd64"
    return system, arch, lib, f"{go_os}-{go_arch}"


def program(name: str, path: str | None = None) -> str:
    """The file that runs `name`: Windows finds npm, mvn and npm's tools (.cmd files) only with their ending."""
    return shutil.which(name, path=path) or name


def venv_python(venv: Path) -> str:
    return str(venv / ("Scripts/python.exe" if sys.platform == "win32" else "bin/python"))


def classpath(*entries: object) -> str:
    return os.pathsep.join(map(str, entries))


def link_directory(link: Path, target: Path) -> None:
    try:
        link.symlink_to(target, target_is_directory=True)
    except OSError:  # Windows lets only some users make links
        shutil.copytree(target, link)


def run(ctx: Ctx, name: str, cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: int = BIG,
        stdin: str | None = None) -> tuple[int, str, str]:
    """Run a command; the full output goes to a log file. Returns (exit status, stdout, stderr)."""
    log = ctx.log_path(name)
    try:
        is_cargo = bool(cmd) and cmd[0] == "cargo"
        if is_cargo:
            ctx.cargo_lock.acquire()
        try:
            environment = env or ctx.env()
            # every program has a user's folder of its own: none may read or write the caller's
            with own_home.fresh(environment) as isolated:
                process = subprocess.run([program(str(cmd[0]), isolated.get("PATH")), *cmd[1:]], cwd=cwd, env=isolated,
                                         text=True, encoding="utf-8", errors="replace", capture_output=True, timeout=timeout, input=stdin)
        finally:
            if is_cargo:
                ctx.cargo_lock.release()
        code, out, err = process.returncode, process.stdout, process.stderr
    except subprocess.TimeoutExpired as exc:
        code, out, err = 124, exc.stdout.decode() if isinstance(exc.stdout, bytes) else (exc.stdout or ""), f"timeout after {timeout}s"
    except FileNotFoundError as exc:
        code, out, err = 127, "", f"command not found: {exc}"
    log.write_text(f"$ {' '.join(map(str, cmd))}\n(cwd {cwd})\nexit {code}\n--- stdout\n{out}\n--- stderr\n{err}\n", encoding="utf-8")
    print(f"  [{code:3}] {name}", flush=True)
    return code, out, err


def tail(text: str, lines: int = 25) -> str:
    return "\n".join(text.rstrip().splitlines()[-lines:])


def must(ctx: Ctx, name: str, cmd: list[str], cwd: Path, env: dict[str, str] | None = None, timeout: int = BIG) -> str:
    code, out, err = run(ctx, name, cmd, cwd, env, timeout)
    if code:
        raise StepError(f"{name} failed (exit {code})\n" + tail(out + "\n" + err))
    return out


class StepError(Exception):
    pass


def copy_tree(source: Path, destination: Path, exclude: tuple[str, ...] = ()) -> None:
    ignore = shutil.ignore_patterns(".git", "node_modules", "target", "__pycache__", ".venv", "build", ".docusaurus", *exclude)
    shutil.copytree(source, destination, ignore=ignore, symlinks=True)


# ------------------------------------------------------------------------------------------------ step 1: snapshot and core
def snapshot(ctx: Ctx, tree: Path) -> None:
    print("== snapshot of this tree, generator, libish_core", flush=True)
    if ctx.snap.exists():
        shutil.rmtree(ctx.snap)
    copy_tree(tree, ctx.snap, exclude=("dist",))
    manifest = tomllib.loads((ctx.snap / "Cargo.toml").read_text(encoding="utf-8"))
    ctx.version = manifest["workspace"]["package"]["version"]
    must(ctx, "generate", [sys.executable, "sdks/generator/generate.py"], ctx.snap)
    must(ctx, "cargo-build-ish-core", ["cargo", "build", "-p", "ish-core", "--release", "--locked"], ctx.snap)
    ctx.lib = Path(ctx.target) / "release" / ctx.lib_name
    if not ctx.lib.is_file():
        raise StepError(f"{ctx.lib} was not built")
    # a private copy: later steps stage and sign copies, never the shared build output
    private = ctx.work / "native" / ctx.lib_name
    private.parent.mkdir(exist_ok=True)
    shutil.copy2(ctx.lib, private)
    ctx.lib = private


# ------------------------------------------------------------------------------------------------ step 2: packages
def stage(ctx: Ctx, destination: Path) -> None:
    destination.mkdir(parents=True, exist_ok=True)
    shutil.copy2(ctx.lib, destination / ctx.lib_name)


def build_python(ctx: Ctx) -> None:
    out = ctx.packages / "python"
    must(ctx, "build-wheel", [sys.executable, "build_wheel.py", "--library", str(ctx.lib), "--out-dir", str(out)], ctx.snap)
    wheels = list(out.glob("*.whl"))
    if len(wheels) != 1:
        raise StepError(f"expected one wheel in {out}, found {wheels}")
    ctx.wheel = wheels[0]


def build_npm(ctx: Ctx) -> None:
    ts = ctx.snap / "sdks" / "typescript"
    must(ctx, "npm-ci-sdk", ["npm", "ci", "--no-audit", "--no-fund"], ts)
    must(ctx, "npm-build-native", ["npm", "run", "build:native"], ts)
    must(ctx, "npm-build", ["npm", "run", "build"], ts)
    out = ctx.packages / "npm"
    out.mkdir(exist_ok=True)
    must(ctx, "npm-pack", ["npm", "pack", "--pack-destination", str(out)], ts)
    tarballs = list(out.glob("*.tgz"))
    if len(tarballs) != 1:
        raise StepError(f"expected one npm tarball in {out}, found {tarballs}")
    ctx.tgz = tarballs[0]


def build_nuget(ctx: Ctx) -> None:
    stage(ctx, ctx.snap / "sdks/csharp/native-bundle" / f"{ctx.sys_name}-{ctx.arch}")
    out = ctx.packages / "nuget"
    must(ctx, "dotnet-pack", ["dotnet", "pack", "sdks/csharp/Ish.Harness.csproj", "--configuration", "Release", "--output", str(out)], ctx.snap)
    if not (out / f"Ish.Harness.{ctx.version}.nupkg").is_file():
        raise StepError(f"Ish.Harness.{ctx.version}.nupkg was not packed into {out}: {list(out.iterdir())}")


def build_maven(ctx: Ctx) -> None:
    stage(ctx, ctx.snap / "sdks/java/src/main/resources/native" / f"{ctx.sys_name}-{ctx.arch}")
    must(ctx, "mvn-install", ["mvn", "-B", "-q", "-f", "sdks/java/pom.xml", "-DskipTests", "-Dgpg.skip=true",
                              f"-Dmaven.repo.local={ctx.m2}", "install"], ctx.snap)


def build_go(ctx: Ctx) -> None:
    # the per-platform module embeds native/<os>-<arch>/<file> from its own directory (see its bundle.go)
    stage(ctx, ctx.snap / "sdks/go/native" / ctx.go_dir / "native" / f"{ctx.sys_name}-{ctx.arch}")


def forget_local_packages(ctx: Ctx) -> None:
    """Drop the ish packages that an earlier run left in the private caches: NuGet and Maven would reuse them by id and version."""
    for path in (ctx.cache / "nuget" / "ish.harness", ctx.m2 / "io/github/ish-harness", ctx.packages):
        shutil.rmtree(path, ignore_errors=True)
    ctx.packages.mkdir(parents=True, exist_ok=True)


def build_packages(ctx: Ctx) -> None:
    print("== local packages", flush=True)
    forget_local_packages(ctx)
    jobs = {"python": build_python, "typescript": build_npm, "csharp": build_nuget, "java": build_maven, "go": build_go}
    with concurrent.futures.ThreadPoolExecutor(max_workers=5) as pool:
        futures = {lang: pool.submit(fn, ctx) for lang, fn in jobs.items() if lang in ctx.langs}
        failed = []
        for lang, future in futures.items():
            try:
                future.result()
            except Exception as exc:  # noqa: BLE001
                failed.append(lang)
                ctx.record("packages", lang, "build", False, str(exc))
                continue
            ctx.record("packages", lang, "build", True)
    if "rust" in ctx.langs:
        ctx.record("packages", "rust", "build", True)
    # the Rust SDK is the crate in the snapshot: nothing to package
    if failed:
        raise StepError("package build failed for: " + ", ".join(failed))


# ------------------------------------------------------------------------------------------------ consumer manifests
def go_mod(ctx: Ctx, module: str) -> str:
    sdk = (ctx.snap / "sdks/go").as_posix()
    natives = ["darwin-arm64", "linux-amd64", "linux-arm64", "windows-amd64"]
    prefix = "github.com/ish-harness/ish-harness/sdks/go"
    requires = "".join(f"\t{prefix}/native/{n} v0.0.0\n" for n in natives)
    replaces = "".join(f"\t{prefix}/native/{n} => {sdk}/native/{n}\n" for n in natives)
    return (f"module {module}\n\ngo 1.26\n\nrequire (\n\t{prefix} v0.0.0\n{requires})\n\n"
            f"replace (\n\t{prefix} => {sdk}\n{replaces})\n")


def nuget_config(ctx: Ctx) -> str:
    return ('<?xml version="1.0" encoding="utf-8"?>\n<configuration>\n  <packageSources>\n    <clear />\n'
            f'    <add key="local" value="{ctx.packages / "nuget"}" />\n  </packageSources>\n</configuration>\n')


def cargo_patch(ctx: Ctx) -> str:
    lines = ["", "[patch.crates-io]"]
    for manifest in sorted((ctx.snap / "crates").glob("*/Cargo.toml")):
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        package = data.get("package", {})
        if package.get("publish") is False or not (manifest.parent / "src/lib.rs").is_file():
            continue
        lines.append(f'{package["name"]} = {{ path = "{manifest.parent.as_posix()}" }}')
    return "\n".join(lines) + "\n"


def sub_once(path: Path, pattern: str, replacement: str) -> None:
    text = path.read_text(encoding="utf-8")
    new, count = re.subn(pattern, replacement, text, count=1, flags=re.S)
    if count != 1:
        raise StepError(f"{path}: no match for {pattern!r}")
    path.write_text(new, encoding="utf-8")


def build_envs(ctx: Ctx) -> None:
    """Consumer environments shared by the docs snippet checks: one per language, built from the local packages only."""
    print("== consumer environments", flush=True)
    env_dir = ctx.env_dir
    errors = []

    def python_env() -> None:
        must(ctx, "env-py-venv", ["uv", "venv", "--python", sys.executable, str(env_dir / "py")], ctx.work)
        must(ctx, "env-py-install", ["uv", "pip", "install", "--python", venv_python(env_dir / "py"), "--no-cache", str(ctx.wheel), "httpx"], ctx.work)

    def ts_env() -> None:
        target = env_dir / "ts"
        target.mkdir(exist_ok=True)
        (target / "package.json").write_text(json.dumps({"private": True, "type": "module", "dependencies": {"ish-harness": f"file:{ctx.tgz.as_posix()}"}}), encoding="utf-8")
        must(ctx, "env-ts-install", ["npm", "install", "--no-audit", "--no-fund", "--no-package-lock"], target)

    def go_env() -> None:
        target = env_dir / "go"
        target.mkdir(exist_ok=True)
        (target / "go.mod").write_text(go_mod(ctx, "snip"), encoding="utf-8")

    def cs_env() -> None:
        target = env_dir / "cs"
        target.mkdir(exist_ok=True)
        (target / "NuGet.config").write_text(nuget_config(ctx), encoding="utf-8")
        (target / "snip.csproj").write_text(
            '<Project Sdk="Microsoft.NET.Sdk">\n  <PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net10.0</TargetFramework>'
            '<Nullable>enable</Nullable><ImplicitUsings>enable</ImplicitUsings></PropertyGroup>\n'
            f'  <ItemGroup><PackageReference Include="Ish.Harness" Version="{ctx.version}" /></ItemGroup>\n</Project>\n')

    def java_env() -> None:
        target = env_dir / "java"
        target.mkdir(exist_ok=True)
        (target / "pom.xml").write_text(
            '<project xmlns="http://maven.apache.org/POM/4.0.0"><modelVersion>4.0.0</modelVersion>'
            '<groupId>snip</groupId><artifactId>snip</artifactId><version>1</version>'
            f'<dependencies><dependency><groupId>io.github.ish-harness</groupId><artifactId>ish-harness</artifactId><version>{ctx.version}</version></dependency></dependencies></project>\n')
        must(ctx, "env-java-classpath", ["mvn", "-B", "-q", f"-Dmaven.repo.local={ctx.m2}", f"{DEPENDENCY_PLUGIN}:build-classpath", f"-Dmdep.outputFile={target / 'cp.txt'}"], target)

    def rust_env() -> None:
        target = env_dir / "rust"
        (target / "src").mkdir(parents=True, exist_ok=True)
        (target / "Cargo.toml").write_text(
            '[package]\nname = "snip"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n'
            f'ish-harness = "={ctx.version}"\ntokio = {{ version = "1", features = ["full"] }}\nserde_json = "1"\nfutures = "0.3"\n'
            + cargo_patch(ctx))
        (target / "src/main.rs").write_text("fn main() {}\n", encoding="utf-8")

    builders = {"python": python_env, "typescript": ts_env, "go": go_env, "csharp": cs_env, "java": java_env, "rust": rust_env}
    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
        futures = {lang: pool.submit(fn) for lang, fn in builders.items() if lang in ctx.langs}
        for lang, future in futures.items():
            try:
                future.result()
            except Exception as exc:  # noqa: BLE001
                errors.append(lang)
                ctx.record("packages", lang, "env", False, str(exc))
    if errors:
        raise StepError("consumer environment failed for: " + ", ".join(errors))


def install_tools(ctx: Ctx) -> None:
    """pyright, tsc and @types/node from the registry, pinned; reused when --tools already holds them."""
    print("== tools (pyright, tsc)", flush=True)
    ctx.tools.mkdir(parents=True, exist_ok=True)
    if os.path.exists(pyright_cmd(ctx)) and os.path.exists(tsc_cmd(ctx)):
        return
    (ctx.tools / "package.json").write_text("{}", encoding="utf-8")
    must(ctx, "tools-install", ["npm", "install", "--no-audit", "--no-fund", "--no-package-lock",
                                f"pyright@{PYRIGHT_VERSION}", f"typescript@{TYPESCRIPT_VERSION}", f"@types/node@{NODE_TYPES_VERSION}"], ctx.tools)


def pyright_cmd(ctx: Ctx) -> str:
    directory = ctx.tools / "node_modules/.bin"
    return program("pyright", str(directory)) if (directory / "pyright").exists() else str(directory / "pyright")


def tsc_cmd(ctx: Ctx) -> str:
    directory = ctx.tools / "node_modules/.bin"
    return program("tsc", str(directory)) if (directory / "tsc").exists() else str(directory / "tsc")


# ------------------------------------------------------------------------------------------------ pyright / tsc helpers
def pyright(ctx: Ctx, directory: Path, venv: Path, include: list[str], label: str) -> tuple[bool, dict[str, list[str]], str]:
    """Run pyright (standard mode) in `directory`; returns (ok, diagnostics per file, raw text). Errors and warnings fail."""
    (directory / "pyrightconfig.json").write_text(json.dumps({
        "typeCheckingMode": "standard", "include": include, "venvPath": str(venv.parent), "venv": venv.name,
        "reportMissingModuleSource": "error"}))
    code, out, err = run(ctx, f"pyright-{label}", [pyright_cmd(ctx), "--outputjson", "-p", str(directory)], directory)
    try:
        data = json.loads(out[out.index("{"):])
    except ValueError:
        return False, {"": [f"pyright produced no report: {tail(out + err, 8)}"]}, out + err
    bad: dict[str, list[str]] = {}
    for diag in data.get("generalDiagnostics", []):
        if diag.get("severity") not in ("error", "warning"):
            continue
        line = diag.get("range", {}).get("start", {}).get("line", 0) + 1
        bad.setdefault(diag.get("file", ""), []).append(f"line {line}: {diag['severity']}: {diag['message'].splitlines()[0]}")
    return not bad and code == 0, bad, out


def tsconfig(ctx: Ctx, include: list[str], allow_js: bool) -> dict:
    options = {"target": "ES2022", "lib": ["ES2022", "ESNext.Disposable"], "module": "NodeNext", "moduleResolution": "NodeNext",
               "strict": True, "noEmit": True, "skipLibCheck": True, "types": ["node"],
               "typeRoots": [str(ctx.tools / "node_modules/@types")]}
    if allow_js:
        # plain JavaScript carries no annotations, so noImplicitAny would only flag every untyped parameter; every other strict check stays on
        options.update(allowJs=True, checkJs=True, noImplicitAny=False)
    return {"compilerOptions": options, "include": include}


# ------------------------------------------------------------------------------------------------ step 3: ish-examples
def example_names(root: Path) -> list[str]:
    return sorted(path.stem for path in (root / "python").glob("[0-9][0-9]_*.py"))


class Examples:
    def __init__(self, ctx: Ctx, source: Path):
        self.ctx = ctx
        self.root = ctx.work / "ish-examples"
        if self.root.exists():
            shutil.rmtree(self.root)
        copy_tree(source, self.root)
        self.names = example_names(self.root)
        self.runners: dict[str, list[list[str]]] = {}
        self.run_dir = self.root

    def retarget(self) -> None:
        ctx, root = self.ctx, self.root
        version = ctx.version
        if (root / "go/go.mod").exists():
            module = re.search(r"^module\s+(\S+)", (root / "go/go.mod").read_text(encoding="utf-8"), re.M).group(1)
            (root / "go/go.mod").write_text(go_mod(ctx, module), encoding="utf-8")
            (root / "go/go.sum").unlink(missing_ok=True)
        if (root / "csharp/IshExamples.csproj").exists():
            sub_once(root / "csharp/IshExamples.csproj", r'(<PackageReference Include="Ish\.Harness" Version=")[^"]+', rf"\g<1>{version}")
            (root / "csharp/NuGet.config").write_text(nuget_config(ctx), encoding="utf-8")
        if (root / "java/pom.xml").exists():
            sub_once(root / "java/pom.xml", r"(<artifactId>ish-harness</artifactId>\s*<version>)[^<]+", rf"\g<1>{version}")
        if (root / "rust/Cargo.toml").exists():
            sub_once(root / "rust/Cargo.toml", r'(?m)^ish-harness\s*=\s*"[^"]+"', f'ish-harness = "={version}"')
            with (root / "rust/Cargo.toml").open("a") as handle:
                handle.write(cargo_patch(ctx))
        if (root / "typescript/package.json").exists():
            package = json.loads((root / "typescript/package.json").read_text(encoding="utf-8"))
            package["dependencies"]["ish-harness"] = f"file:{ctx.tgz.as_posix()}"
            (root / "typescript/package.json").write_text(json.dumps(package, indent=2), encoding="utf-8")
            (root / "typescript/package-lock.json").unlink(missing_ok=True)

    # -- per language: static check, build, command list -------------------------------------------------------------
    def python(self) -> list[list[str]]:
        ctx, root = self.ctx, self.root
        ok, bad, _ = pyright(ctx, root / "python", ctx.env_dir / "py", ["."], "examples")
        report(ctx, "examples", "python", "static", ok, bad)
        return [[venv_python(ctx.env_dir / "py"), f"python/{name}.py"] for name in self.names]

    def typescript(self) -> list[list[str]]:
        ctx, root = self.ctx, self.root
        directory = root / "typescript"
        must(ctx, "examples-npm-install", ["npm", "install", "--no-audit", "--no-fund", "--no-package-lock"], directory)
        (directory / "tsconfig.json").write_text(json.dumps(tsconfig(ctx, ["*.mjs"], True)), encoding="utf-8")
        code, out, err = run(ctx, "examples-tsc", [tsc_cmd(ctx), "-p", str(directory / "tsconfig.json")], directory)
        ctx.record("examples", "typescript", "static", code == 0, tail(out + err, 30))
        return [["node", f"typescript/{name}.mjs"] for name in self.names]

    def go(self) -> list[list[str]]:
        ctx, directory = self.ctx, self.root / "go"
        code, out, err = run(ctx, "examples-go-vet", ["go", "vet", "./..."], directory)
        ctx.record("examples", "go", "static", code == 0, tail(out + err, 30))
        binary = ctx.work / "bin" / f"examples-go{EXE}"
        must(ctx, "examples-go-build", ["go", "build", "-o", str(binary), "."], directory)
        return [[str(binary), name] for name in self.names]

    def csharp(self) -> list[list[str]]:
        ctx, directory = self.ctx, self.root / "csharp"
        out_dir = ctx.work / "bin" / "examples-cs"
        code, out, err = run(ctx, "examples-dotnet-build", ["dotnet", "build", "IshExamples.csproj", "-c", "Release", "-warnaserror", "-v", "q", "-clp:NoSummary", "-o", str(out_dir)], directory)
        ctx.record("examples", "csharp", "static", code == 0, tail(out + err, 30))
        if code:  # no assembly is written after a failed build: build again without the warning gate so the examples can still run
            must(ctx, "examples-dotnet-build-lenient", ["dotnet", "build", "IshExamples.csproj", "-c", "Release", "-v", "q", "-clp:NoSummary", "-o", str(out_dir)], directory)
        return [["dotnet", str(out_dir / "IshExamples.dll"), name] for name in self.names]

    def java(self) -> list[list[str]]:
        ctx, directory = self.ctx, self.root / "java"
        cp_file = ctx.work / "examples-java-cp.txt"
        must(ctx, "examples-java-classpath", ["mvn", "-B", "-q", f"-Dmaven.repo.local={ctx.m2}", f"{DEPENDENCY_PLUGIN}:build-classpath", f"-Dmdep.outputFile={cp_file}"], directory)
        cp = cp_file.read_text(encoding="utf-8").strip()
        classes = ctx.work / "bin" / "examples-java"
        shutil.rmtree(classes, ignore_errors=True)
        classes.mkdir(parents=True)
        sources = sorted(str(p) for p in (directory / "src/main/java").rglob("*.java"))
        code, out, err = run(ctx, "examples-javac", ["javac", "-Xlint:all", "-Werror", "-proc:none", "--release", "25", "-cp", cp, "-d", str(classes), *sources], directory)
        ctx.record("examples", "java", "static", code == 0, tail(out + err, 30))
        if code:  # the same, without -Werror, so the examples can still run
            must(ctx, "examples-javac-lenient", ["javac", "-Xlint:all", "-proc:none", "--release", "25", "-cp", cp, "-d", str(classes), *sources], directory)
        commands = []
        for name in self.names:
            number = name.split("_", 1)[0]
            main = next((Path(s).stem for s in sources if Path(s).stem.startswith(f"Example{number}_")), None)
            commands.append(["java", "--enable-native-access=ALL-UNNAMED", "-cp", classpath(classes, cp), f"io.github.ishharness.examples.{main}"])
        return commands

    def rust(self) -> list[list[str]]:
        ctx, directory = self.ctx, self.root / "rust"
        code, out, err = run(ctx, "examples-clippy", ["cargo", "clippy", "--all-targets", "--color=never", "--", "-D", "warnings"], directory)
        ctx.record("examples", "rust", "static", code == 0, tail(out + err, 30))
        must(ctx, "examples-cargo-build", ["cargo", "build", "--color=never"], directory)
        binary = Path(ctx.target) / "debug" / f"ish-examples-rust{EXE}"
        return [[str(binary), name] for name in self.names]

    def prepare(self, lang: str) -> None:
        try:
            self.runners[lang] = getattr(self, lang)()
        except Exception as exc:  # noqa: BLE001
            self.ctx.record("examples", lang, "static", False, f"could not prepare: {exc}")
            self.ctx.record("examples", lang, "run", False, "not run: the examples did not build")

    def run_all(self) -> None:
        ctx = self.ctx
        outputs: dict[str, dict[str, tuple[int, str, str]]] = {}
        for lang in ctx.langs:
            if lang not in self.runners:
                continue
            env = ctx.env()
            env.pop("ISH_NATIVE_LIBRARY", None)
            outputs[lang] = {}
            for name, command in zip(self.names, self.runners[lang]):
                outputs[lang][name] = run(ctx, f"example-{lang}-{name}", command, self.root, env, RUN_TIMEOUT)
        reference = outputs.get("python", {})
        for lang, results in outputs.items():
            problems = []
            for name, (code, out, err) in results.items():
                if code != 0:
                    problems.append(f"{name}: exit {code}: {tail(err or out, 6)}")
                elif err.strip():
                    problems.append(f"{name}: stderr not empty: {tail(err, 4)}")
                elif lang != "python":
                    if name not in reference:
                        problems.append(f"{name}: no Python reference output")
                    elif out.encode() != reference[name][1].encode():
                        diff = list(difflib.unified_diff(reference[name][1].splitlines(), out.splitlines(), "python", lang, n=1, lineterm=""))
                        problems.append(f"{name}: stdout differs from Python:\n" + "\n".join(diff[:14]))
            if not results:
                problems.append("no examples found: nothing was run")
            ok = not problems
            ctx.record("examples", lang, "run", ok, f"{len(problems)} of {len(results)} examples failed\n" + "\n".join(problems[:8]) if problems else "")
            ctx.results[("examples", lang)]["run"] = (ok, f"{len(results) - len(problems)}/{len(results)} match" if ok else f"{len(problems)}/{len(results)} fail")


def report(ctx: Ctx, repo: str, lang: str, step: str, ok: bool, bad: dict[str, list[str]]) -> None:
    text = "\n".join(f"{Path(f).name or f}: {m}" for f, messages in sorted(bad.items()) for m in messages[:6])
    ctx.record(repo, lang, step, ok, text)


def verify_examples(ctx: Ctx, source: Path) -> None:
    print("== ish-examples", flush=True)
    examples = Examples(ctx, source)
    examples.retarget()
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(examples.prepare, [lang for lang in ctx.langs]))
    examples.run_all()


# ------------------------------------------------------------------------------------------------ step 4/5: docs snippets
class Block:
    def __init__(self, file: Path, line: int, lang: str, code: str, mode: str):
        self.file, self.line, self.lang, self.code, self.mode = file, line, lang, code, mode
        self.id = 0
        self.status = ""  # ok | compile | run | skipped
        self.note = ""

    @property
    def where(self) -> str:
        return f"{self.file}:{self.line}"


def extract(path: Path, base: Path) -> list[Block]:
    lines = path.read_text(encoding="utf-8").splitlines()
    blocks, i = [], 0
    while i < len(lines):
        match = re.match(r"^(\s*)```([\w+-]*)\s*$", lines[i])
        if not match:
            i += 1
            continue
        width, lang, start, j, body = len(match.group(1)), match.group(2).lower(), i, i + 1, []
        while j < len(lines) and not re.match(r"^\s*```\s*$", lines[j]):
            body.append(lines[j][width:] if lines[j][:width].strip() == "" else lines[j].lstrip())
            j += 1
        if lang in ALIASES:
            mode, k = "run", start - 1
            while k >= 0 and not lines[k].strip():
                k -= 1
            if k >= 0:
                found = re.search(r"ish:(no-run|no-check)", lines[k])
                if found:
                    mode = found.group(1)
            blocks.append(Block(path.relative_to(base), start + 2, ALIASES[lang], "\n".join(body), mode))
        i = j + 1
    return blocks


class Scripted(BaseHTTPRequestHandler):
    """A scripted OpenAI-compatible endpoint: the first reply calls the first tool with dummy arguments, then answers `ok`."""

    def log_message(self, *args):  # noqa: D401
        pass

    @staticmethod
    def dummy(schema: dict) -> dict:
        values = {"string": "x", "integer": 1, "number": 1.0, "boolean": True, "array": [], "object": {}}
        props = schema.get("properties", {})
        return {n: values.get(props.get(n, {}).get("type"), "x") for n in schema.get("required", [])}

    def do_POST(self):  # noqa: N802
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self.send_error(404)
            return
        tools = body.get("tools") or []
        called = any(m.get("role") == "tool" for m in body.get("messages", []))
        call = None
        if tools and not called:
            function = tools[0]["function"]
            call = {"id": "call_1", "type": "function",
                    "function": {"name": function["name"], "arguments": json.dumps(self.dummy(function.get("parameters", {})))}}
        usage = {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        if body.get("stream"):
            delta = {"tool_calls": [{"index": 0, **call}]} if call else {"content": "ok"}
            events = [{"choices": [{"index": 0, "delta": delta}]},
                      {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if call else "stop"}], "usage": usage}]
            data = "".join(f"data: {json.dumps(e)}\n\n" for e in events) + "data: [DONE]\n\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
        else:
            message = {"role": "assistant", "content": None if call else "ok"}
            if call:
                message["tool_calls"] = [call]
            data = json.dumps({"id": "x", "object": "chat.completion", "model": body.get("model", "m"),
                               "choices": [{"index": 0, "message": message, "finish_reason": "tool_calls" if call else "stop"}], "usage": usage})
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
        raw = data.encode()
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def start_model_server() -> ThreadingHTTPServer:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Scripted)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def finish(b: Block, ok: bool, kind: str, note: str, compile_only: bool = False) -> None:
    b.status, b.note = ("ok", "") if ok else (kind, note)


def run_blocks(ctx: Ctx, blocks: list[Block], work: Path, env: dict[str, str], runner) -> None:
    """Run every compiled block that is runnable; `runner(block) -> command`."""
    for b in blocks:
        if b.status:
            continue
        if b.mode != "run":
            b.status = "skipped"
            continue
        code, out, err = run(ctx, f"docs-run-{b.lang}-{b.id}", runner(b), work, env, RUN_TIMEOUT)
        b.status, b.note = ("ok", "") if code == 0 else ("run", tail(out + "\n" + err, 12))


def docs_python(ctx: Ctx, repo: str, blocks: list[Block], work: Path, env: dict[str, str]) -> None:
    for b in blocks:
        (work / f"block{b.id}.py").write_text(b.code + "\n", encoding="utf-8")
    ok, bad, _ = pyright(ctx, work, ctx.env_dir / "py", ["block*.py"], f"docs-{repo}")
    for b in blocks:
        messages = next((found for file, found in bad.items() if Path(file).name == f"block{b.id}.py"), [])
        if messages:
            b.status, b.note = "compile", "pyright: " + "\n".join(messages[:6])
        elif "" in bad:
            b.status, b.note = "compile", "pyright: " + bad[""][0]
    python = venv_python(ctx.env_dir / "py")
    run_blocks(ctx, blocks, work, env, lambda b: [python, "-I", str(work / f"block{b.id}.py")])


def docs_typescript(ctx: Ctx, repo: str, blocks: list[Block], work: Path, env: dict[str, str]) -> None:
    (work / "src").mkdir()
    (work / "package.json").write_text('{"type":"module"}', encoding="utf-8")
    link_directory(work / "node_modules", ctx.env_dir / "ts/node_modules")
    (work / "tsconfig.json").write_text(json.dumps(tsconfig(ctx, ["src/*.ts"], False)), encoding="utf-8")
    for b in blocks:
        module = "import " in b.code or "export " in b.code
        (work / "src" / f"block{b.id}.ts").write_text(b.code + ("\n" if module else "\nexport {};\n"), encoding="utf-8")
    code, out, err = run(ctx, f"docs-tsc-{repo}", [tsc_cmd(ctx), "-p", str(work / "tsconfig.json")], work)
    bad: dict[int, list[str]] = {}
    for line in (out + err).splitlines():
        match = re.match(r"src/block(\d+)\.ts\((\d+),", line)
        if match:
            bad.setdefault(int(match.group(1)), []).append(line)
    for b in blocks:
        if b.id in bad:
            b.status, b.note = "compile", "\n".join(bad[b.id][:6])
    if code and not bad:
        for b in blocks:
            b.status, b.note = "compile", tail(out + err, 12)
        return
    run_blocks(ctx, blocks, work, env, lambda b: ["node", "--experimental-strip-types", "--no-warnings", str(work / "src" / f"block{b.id}.ts")])


GO_STD = {"context": "context", "errors": "errors", "fmt": "fmt", "log": "log", "os": "os", "time": "time", "strings": "strings",
          "json": "encoding/json", "sync": "sync", "io": "io", "bytes": "bytes", "http": "net/http", "filepath": "path/filepath",
          "slices": "slices", "sort": "sort", "strconv": "strconv"}
GO_SDK = "github.com/ish-harness/ish-harness/sdks/go/ish"


def go_source(code: str) -> str:
    if re.search(r"^package\s+main\b", code, re.M):
        return code
    group = re.search(r"(?ms)^import\s*\(.*?^\)|^import\s+\"[^\"]+\"\s*$", code)
    body = code[:group.start()] + code[group.end():] if group else code
    if group:
        imports = group.group(0)
    else:
        names = [p for n, p in GO_STD.items() if re.search(rf"\b{n}\.", body)]
        if re.search(r"\bish\.", body):
            names.append(GO_SDK)
        imports = "import (\n" + "".join(f'\t"{n}"\n' for n in names) + ")"
    decl, stmts, cur = [], [], None
    for line in body.splitlines():
        if cur is None and re.match(r"(func|type|var|const)\b", line) and not re.match(r"var\s+client\b", line):
            cur = [line]
            if line.count("{") == line.count("}") and not line.rstrip().endswith(("(", "{")):
                decl.append("\n".join(cur))
                cur = None
        elif cur is not None:
            cur.append(line)
            if line.startswith("}") or line.startswith(")"):
                decl.append("\n".join(cur))
                cur = None
        else:
            stmts.append(line)
    return "package main\n\n" + imports + "\n\n" + "\n".join(decl) + "\n\nfunc main() {\n" + "\n".join(stmts) + "\n}\n"


def docs_go(ctx: Ctx, repo: str, blocks: list[Block], work: Path, env: dict[str, str]) -> None:
    (work / "go.mod").write_text(go_mod(ctx, "snip"), encoding="utf-8")
    for b in blocks:
        directory = work / f"b{b.id}"
        directory.mkdir()
        (directory / "main.go").write_text(go_source(b.code), encoding="utf-8")
    binaries = work / "bin"
    binaries.mkdir()
    code, out, err = run(ctx, f"docs-go-build-{repo}", ["go", "build", "-o", str(binaries) + "/", "./..."], work)
    vcode, vout, verr = run(ctx, f"docs-go-vet-{repo}", ["go", "vet", "./..."], work)
    text = "\n".join([out, err, vout, verr])
    bad: dict[int, list[str]] = {}
    for line in text.splitlines():
        match = re.match(r"(?:\.[\\/])?b(\d+)[\\/]main\.go:(\d+):(\d+): (.*)", line)
        if match:
            bad.setdefault(int(match.group(1)), []).append(line)
    for b in blocks:
        if b.id in bad:
            b.status, b.note = "compile", "\n".join(dict.fromkeys(bad[b.id]))[:1500]
    if (code or vcode) and not bad:
        for b in blocks:
            b.status, b.note = "compile", tail(text, 12)
        return
    run_blocks(ctx, blocks, work, env, lambda b: [str(binaries / f"b{b.id}{EXE}")])


def split_decls(body: str, keywords: str) -> tuple[str, str]:
    """Hoist column-0 type declarations out of a statement list."""
    stmts, decls, cur, depth = [], [], None, 0
    for line in body.splitlines():
        if cur is None and re.match(keywords, line):
            cur, depth = [line], line.count("{") - line.count("}")
            if depth == 0 and line.rstrip().endswith((";", "}")):
                decls.append("\n".join(cur))
                cur = None
        elif cur is not None:
            cur.append(line)
            depth += line.count("{") - line.count("}")
            if depth <= 0 and (line.strip() in ("}", "};", ");") or line.rstrip().endswith("}")):
                decls.append("\n".join(cur))
                cur = None
        else:
            stmts.append(line)
    if cur:
        decls.append("\n".join(cur))
    return "\n".join(stmts), "\n".join(decls)


def cs_source(b: Block) -> str | None:
    lines = b.code.splitlines()
    usings = []
    while lines and (re.match(r"^\s*using\s+[\w.= ]+;\s*$", lines[0]) or not lines[0].strip()):
        if lines[0].strip():
            usings.append(lines[0])
        lines.pop(0)
    body = "\n".join(lines)
    if re.search(r"static\s+(async\s+)?(Task|void|int)\s+Main\b", body):
        return None
    stmts, decls = split_decls(body, r"(public |internal |sealed |static |abstract |partial )*(class|record|struct|enum|interface)\b")
    return ("\n".join(usings) + f"\n\npublic static class Block{b.id}\n{{\n    public static async System.Threading.Tasks.Task Run()\n    {{\n"
            + "\n".join("        " + line for line in stmts.splitlines())
            + "\n        await System.Threading.Tasks.Task.CompletedTask;\n    }\n}\n\n" + decls + "\n")


def docs_csharp(ctx: Ctx, repo: str, blocks: list[Block], work: Path, env: dict[str, str]) -> None:
    shutil.copy(ctx.env_dir / "cs/snip.csproj", work / "snip.csproj")
    shutil.copy(ctx.env_dir / "cs/NuGet.config", work / "NuGet.config")
    for b in blocks:
        source = cs_source(b)
        if source is None:
            b.status, b.note = "compile", "a C# block with its own Main is not supported; write statements"
            continue
        (work / f"Block{b.id}.cs").write_text(source, encoding="utf-8")
    # a build with errors writes no assembly: build everything once to find the failing blocks, then only the good ones to run them
    for attempt in (1, 2):
        live = [b for b in blocks if not b.status]
        if not live:
            return
        cases = [f'        case "{b.id}": await Block{b.id}.Run(); break;' for b in live]
        (work / "Program.cs").write_text("public static class Entry { public static async System.Threading.Tasks.Task<int> Main(string[] a) {\n"
                                         '    switch (a.Length > 0 ? a[0] : "") {\n' + "\n".join(cases) + "\n    }\n    return 0; } }\n")
        code, out, err = run(ctx, f"docs-dotnet-build-{repo}-{attempt}", ["dotnet", "build", "--nologo", "-warnaserror", "-v", "q", "-clp:NoSummary", "-o", str(work / "out")], work, timeout=BIG)
        bad: dict[int, list[str]] = {}
        for line in (out + err).splitlines():
            match = re.search(r"Block(\d+)\.cs\((\d+),(\d+)\): (?:error|warning) (.*?) \[", line)
            if match:
                bad.setdefault(int(match.group(1)), []).append(f"line {match.group(2)}: {match.group(4)}")
        if code == 0:
            break
        for b in live:
            if b.id in bad:
                b.status, b.note = "compile", "\n".join(sorted(set(bad[b.id]))[:6])
                (work / f"Block{b.id}.cs").unlink()
        if not bad:
            for b in live:
                b.status, b.note = "compile", tail(out + err, 12)
            return
    else:
        for b in blocks:
            if not b.status:
                b.status, b.note = "compile", "does not build together with the others"
        return
    run_blocks(ctx, blocks, work, env, lambda b: ["dotnet", str(work / "out/snip.dll"), str(b.id)])


def java_source(b: Block) -> str:
    lines = b.code.splitlines()
    imports = [line for line in lines if line.startswith("import ")]
    body = "\n".join(line for line in lines if not line.startswith("import ")).strip()
    if re.search(r"static\s+void\s+main\b", body):
        return "PROGRAM" + "\n".join(lines).replace("\r", "")
    stmts, decls = split_decls(body, r"((public|final|sealed|abstract|static) )*(class|record|interface|enum)\b")
    return ("\n".join(dict.fromkeys(imports)) + f"\n\nfinal class Block{b.id} {{\n  static void run() throws Exception {{\n"
            + "\n".join("    " + line for line in stmts.splitlines()) + "\n  }\n}\n\n" + decls + "\n")


JAVA_TOKENS = re.compile(
    r'"""(?:\\[\s\S]|(?!""")[\s\S])*"""'
    r'|"(?:\\[\s\S]|[^"\\])*"'
    r"|'(?:\\[\s\S]|[^'\\])*'"
    r"|//[^\r\n]*|/\*[\s\S]*?\*/"
    r"|[\w$]+|[\s\S]"
)


def rename_java_program(source: str, name: str) -> str:
    """Rename the program class and its identifier references, preserving literals and comments."""
    tokens = JAVA_TOKENS.findall(source)
    significant = [i for i, token in enumerate(tokens)
                   if not token.isspace() and not token.startswith(("//", "/*"))]
    declarations = []
    for pos, index in enumerate(significant[:-1]):
        if tokens[index] == "class":
            following = significant[pos + 1]
            if re.fullmatch(r"[\w$]+", tokens[following]):
                modifiers = [tokens[i] for i in significant[max(0, pos - 2):pos]]
                declarations.append((("public" in modifiers), tokens[following]))
    if not declarations:
        return source
    original = next((cls for public, cls in declarations if public), declarations[0][1])
    return "".join(name if token == original else token for token in tokens)


def docs_java(ctx: Ctx, repo: str, blocks: list[Block], work: Path, env: dict[str, str]) -> None:
    cp = (ctx.env_dir / "java/cp.txt").read_text(encoding="utf-8").strip()
    src, out_dir = work / "src", work / "out"
    src.mkdir()
    out_dir.mkdir()
    programs, paths = set(), {}
    for b in blocks:
        source = java_source(b)
        if source.startswith("PROGRAM"):
            program = rename_java_program(source[7:], f"Prog{b.id}")
            paths[b.id] = src / f"Prog{b.id}.java"
            paths[b.id].write_text(program, encoding="utf-8")
            programs.add(b.id)
            continue
        paths[b.id] = src / f"Block{b.id}.java"
        paths[b.id].write_text(source, encoding="utf-8")
    # javac may leave no classes behind when any file fails: find the failing blocks first, then compile only the good ones to run them
    for attempt in (1, 2):
        live = [b for b in blocks if not b.status]
        if not live:
            return
        (src / "Entry.java").write_text("public class Entry { public static void main(String[] a) throws Exception {\n"
                                        + "\n".join(f'    if (a[0].equals("{b.id}")) Block{b.id}.run();' for b in live if b.id not in programs) + "\n  }\n}\n")
        files = [str(paths[b.id]) for b in live] + [str(src / "Entry.java")]
        code, out, err = run(ctx, f"docs-javac-{repo}-{attempt}", ["javac", "-Xlint:all", "-Werror", "-Xmaxerrs", "1000", "-proc:none", "--release", "25", "-cp", cp, "-d", str(out_dir), *files], work, timeout=900)
        bad: dict[int, list[str]] = {}
        current = None
        for line in (out + err).splitlines():
            match = re.match(r".*(?:Block|Prog)(\d+)\.java:(\d+): (?:error|warning): (.*)", line)
            if match:
                current = int(match.group(1))
                bad.setdefault(current, []).append(f"line {match.group(2)}: {match.group(3)}")
            elif current is not None and re.match(r"\s+(symbol|location|required|found|reason):", line):
                bad[current][-1] += " | " + line.strip()
        if code == 0:
            break
        for b in live:
            if b.id in bad:
                b.status, b.note = "compile", "\n".join(bad[b.id][:6])
        if not bad:
            for b in live:
                b.status, b.note = "compile", tail(out + err, 12)
            return
    else:
        for b in blocks:
            if not b.status:
                b.status, b.note = "compile", "does not compile together with the others"
        return
    run_blocks(ctx, blocks, work, env, lambda b: ["java", "--enable-native-access=ALL-UNNAMED", "-cp", classpath(out_dir, cp),
                                                    *([f"Prog{b.id}"] if b.id in programs else ["Entry", str(b.id)])])


def docs_rust(ctx: Ctx, repo: str, blocks: list[Block], work: Path, env: dict[str, str]) -> None:
    name = f"snip_{repo.replace('-', '_').replace('.', '_')}"
    (work / "src/bin").mkdir(parents=True)
    manifest = (ctx.env_dir / "rust/Cargo.toml").read_text(encoding="utf-8").replace('name = "snip"', f'name = "{name}"')
    (work / "Cargo.toml").write_text(manifest, encoding="utf-8")
    (work / "src/main.rs").write_text("fn main() {}\n", encoding="utf-8")
    for b in blocks:
        code = b.code
        if re.search(r"\bfn main\b", code):
            source = code
        else:
            uses_src = re.findall(r"(?ms)^\s*(?:pub\s+)?use\s[^;]*;", code)
            rest = code
            for use in uses_src:
                rest = rest.replace(use, "", 1)
            attribute = "#[tokio::main]\nasync " if ".await" in rest else ""
            source = ("\n".join(u.strip() for u in uses_src) + "\n" + attribute + "fn main() -> Result<(), Box<dyn std::error::Error>> {\n"
                      + rest + "\n    Ok(())\n}\n")
        (work / f"src/bin/{name}_b{b.id}.rs").write_text(source, encoding="utf-8")
    bad: dict[int, list[str]] = {}
    code, out, err = run(ctx, f"docs-clippy-{repo}", ["cargo", "clippy", "--bins", "--message-format=short", "--color=never", "-j4", "--keep-going", "--", "-D", "warnings"], work, env, BIG)
    for line in (out + err).splitlines():
        match = re.match(r"src[\\/]bin[\\/]\w+_b(\d+)\.rs:(\d+):(\d+): (error|warning).*", line)
        if match:
            bad.setdefault(int(match.group(1)), []).append(line)
    for b in blocks:
        if b.id in bad:
            b.status, b.note = "compile", "clippy: " + "\n".join(bad[b.id][:6])
    if code and not bad:
        for b in blocks:
            if not b.status:
                b.status, b.note = "compile", tail(out + err, 12)
        return
    code, out, err = run(ctx, f"docs-cargo-build-{repo}", ["cargo", "build", "--bins", "--message-format=short", "--color=never", "-j4", "--keep-going"], work, env, BIG)
    for line in (out + err).splitlines():
        match = re.match(r"src[\\/]bin[\\/]\w+_b(\d+)\.rs:(\d+):(\d+): (error.*)", line)
        if match:
            bad.setdefault(int(match.group(1)), []).append(line)
    for b in blocks:
        if b.id in bad and not b.status:
            b.status, b.note = "compile", "\n".join(bad[b.id][:6])
    if code and not bad:
        for b in blocks:
            if not b.status:
                b.status, b.note = "compile", tail(out + err, 12)
        return
    exe = Path(ctx.target) / "debug"
    try:
        run_blocks(ctx, blocks, work, env, lambda b: [str(exe / f"{name}_b{b.id}{EXE}")])
    finally:
        for pattern in (f"{name}_b*",):
            for base in (exe, exe / "deps", exe / "incremental"):
                for path in base.glob(pattern):
                    shutil.rmtree(path, ignore_errors=True) if path.is_dir() else path.unlink()


DOCS = {"python": docs_python, "typescript": docs_typescript, "go": docs_go, "csharp": docs_csharp, "java": docs_java, "rust": docs_rust}


def check_docs(ctx: Ctx, repo: str, directory: Path, base: Path, server: ThreadingHTTPServer) -> None:
    """Extract the blocks of the markdown under `directory` and check each language; one result cell per language."""
    files = sorted([*directory.rglob("*.md"), *directory.rglob("*.mdx")])
    blocks = [b for f in files for b in extract(f, base)]
    env = ctx.env({"OPENAI_BASE_URL": f"http://127.0.0.1:{server.server_address[1]}/v1", "OPENAI_API_KEY": "test-key"})
    root = Path(tempfile.mkdtemp(prefix=f"blocks-{repo}-", dir=ctx.work))

    def one(lang: str) -> None:
        mine = [b for b in blocks if b.lang == lang and b.mode != "no-check"]
        for index, b in enumerate(mine):
            b.id = index
        if not mine:
            # the docs cover all six SDKs: no block of a language means the extraction found nothing to check, not that all passed
            ctx.record(repo, lang, "blocks", False, f"0 blocks: no checked {lang} block in the markdown under {directory}")
            return
        work = root / lang
        work.mkdir()
        try:
            DOCS[lang](ctx, repo, mine, work, env)
        except Exception as exc:  # noqa: BLE001
            ctx.record(repo, lang, "blocks", False, f"checker crashed: {exc}\n{traceback.format_exc()[-800:]}")
            return
        failed = [b for b in mine if b.status in ("compile", "run")]
        ran = sum(b.status == "ok" for b in mine)
        skipped = sum(b.status == "skipped" for b in mine)
        summary = f"{len(mine)} blocks: {ran} ok, {skipped} compile-only, {len(failed)} failed"
        detail = summary + "".join(f"\n{b.status.upper():7} {b.where}\n{indent(b.note, '        ')}" for b in failed[:12])
        ctx.record(repo, lang, "blocks", not failed, detail if failed else summary)
        ctx.results[(repo, lang)]["blocks"] = (not failed, summary)

    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(one, [lang for lang in ctx.langs if lang in DOCS]))
    shutil.rmtree(root, ignore_errors=True)


def verify_site(ctx: Ctx, source: Path, server: ThreadingHTTPServer) -> None:
    print("== docs site", flush=True)
    root = ctx.work / "ish-harness.github.io"
    if root.exists():
        shutil.rmtree(root)
    copy_tree(source, root)
    check_docs(ctx, "site", root / "docs", root, server)
    env = ctx.env()
    try:
        must(ctx, "site-npm-ci", ["npm", "ci", "--no-audit", "--no-fund"], root, env)
        for step, command in (("typecheck", ["npm", "run", "typecheck"]), ("build", ["npm", "run", "build"])):
            code, out, err = run(ctx, f"site-{step}", command, root, env)
            text = out + err
            broken = [line for line in text.splitlines() if re.search(r"broken (link|anchor|markdown)", line, re.I)]
            ok = code == 0 and not broken
            ctx.record("site", "build", step, ok, tail(text, 25) if code else "\n".join(broken[:10]))
    except Exception as exc:  # noqa: BLE001
        ctx.record("site", "build", "build", False, str(exc))


# ------------------------------------------------------------------------------------------------ ish-code
ORG = "ish-harness"
ORG_REPOS = {"ish-harness", "ish-code", "ish-examples", "ish-benchmarks", "ish-harness.github.io"}
SHELL_FENCES = {"sh", "bash", "shell", "console", "zsh"}


def markdown_files(root: Path) -> list[Path]:
    return sorted(path for path in root.rglob("*.md") if not {".git", "target", "node_modules"} & set(path.relative_to(root).parts))


def without_fences(text: str) -> str:
    return re.sub(r"^ {0,3}(```+|~~~+).*?^ {0,3}\1[^\n]*$", "", text, flags=re.M | re.S)


def heading_anchors(text: str) -> set[str]:
    """The anchors GitHub gives the headings of a Markdown text."""
    seen: dict[str, int] = {}
    anchors = set(re.findall(r"""<a\s+(?:id|name)=["']([^"']+)["']""", text))
    for title in re.findall(r"^#{1,6}\s+(.+?)\s*#*$", without_fences(text), flags=re.M):
        title = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", title)
        slug = re.sub(r"[^\w\- ]", "", title.lower()).replace(" ", "-")
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        anchors.add(f"{slug}-{count}" if count else slug)
    return anchors


def file_problem(root: Path, relative: str, anchor: str, where: str) -> str | None:
    path = (root / relative).resolve()
    if not path.is_relative_to(root.resolve()):
        return f"points outside {where}"
    if not path.exists():
        return f"{where} has no {relative}"
    if anchor and path.suffix == ".md" and anchor not in heading_anchors(path.read_text(encoding="utf-8")):
        return f"{relative} in {where} has no heading #{anchor}"
    return None


def site_page_problem(site: Path | None, route: str) -> str | None:
    route = route.strip("/")
    if not route:
        return None
    if site is None:
        return "a docs site link needs --site to be checked"
    if route != "docs" and not route.startswith("docs/"):
        return None if (site / "static" / route).exists() or any((site / "src/pages").glob(f"{route}.*")) else f"the site has no {route}"
    page = route.removeprefix("docs").strip("/")
    slugs = set()
    for path in (site / "docs").rglob("*.md*"):
        relative = path.relative_to(site / "docs").with_suffix("").as_posix()
        front = re.match(r"---\n(.*?)\n---", path.read_text(encoding="utf-8"), flags=re.S)
        slug = re.search(r"^slug:\s*[\"']?([^\"'\s]+)", front.group(1), flags=re.M) if front else None
        if slug:
            value = slug.group(1)
            relative = value if value.startswith("/") else f"{Path(relative).parent.as_posix()}/{value}"
        slugs.add(re.sub(r"(^|/)(index|README)$", "", relative).removeprefix("./").strip("/"))
    return None if page in slugs else f"the docs site has no page /{route}"


def link_problem(target: str, source: Path, code: Path, tree: Path, site: Path | None) -> str | None:
    """Why a link of the ish-code checkout is broken, or None. A link to another host is not looked at."""
    url, _, anchor = target.partition("#")
    if not re.match(r"[a-zA-Z][a-zA-Z0-9+.-]*:", target):
        if not url:
            return None if anchor in heading_anchors(source.read_text(encoding="utf-8")) else f"no heading #{anchor}"
        base = code if url.startswith("/") else source.parent
        return file_problem(code, os.path.relpath(base / url.lstrip("/"), code), anchor, "ish-code")
    roots = {"ish-harness": tree, "ish-code": code}
    url = url.partition("?")[0].rstrip("/")
    if match := re.fullmatch(rf"https?://{ORG}\.github\.io(/.*)?", url):
        return site_page_problem(site, match.group(1) or "")
    if match := re.fullmatch(rf"https?://raw\.githubusercontent\.com/{ORG}/([^/]+)/[^/]+/(.+)", url):
        repo, path = match.groups()
    elif match := re.fullmatch(rf"https?://github\.com/{ORG}/([^/]+?)(?:\.git)?(?:/(?:blob|tree)/[^/]+(?:/(.+))?|/.*)?", url):
        repo, path = match.group(1), match.group(2)
    else:
        return None
    if repo not in ORG_REPOS:
        return f"unknown repository {ORG}/{repo}"
    return file_problem(roots[repo], path, anchor, repo) if path and repo in roots else None


def is_foreign(target: str) -> bool:
    return bool(re.match(r"https?://", target)) and ORG not in target


def shell_commands(text: str) -> list[str]:
    """The command lines of the shell fences and of inline code, continuation lines joined."""
    blocks = [body for lang, body in re.findall(r"^ {0,3}```+[ ]*(\w+)[^\n]*\n(.*?)^ {0,3}```", text, flags=re.M | re.S)
              if lang in SHELL_FENCES]
    lines = [line.strip() for block in blocks for line in block.replace("\\\n", " ").splitlines()]
    inline = [re.sub(r"\s+", " ", code) for code in re.findall(r"`([^`]+)`", without_fences(text))]
    return [line.removeprefix("$ ") for line in lines + inline if line and not line.startswith("#")]


def tree_binaries(tree: Path) -> dict[str, set[str]]:
    """Every crate of the tree and the names of the binaries it installs."""
    crates = {}
    for manifest in sorted((tree / "crates").glob("*/Cargo.toml")):
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        name = data["package"]["name"]
        binaries = {binary["name"] for binary in data.get("bin", [])}
        if not binaries and (manifest.parent / "src/main.rs").is_file():
            binaries = {name}
        crates[name] = binaries
    return crates


def install_problems(text: str, code: Path, tree: Path) -> tuple[list[str], bool]:
    """The wrong install instructions of a Markdown text, and whether it says how to install `ish`."""
    package = tomllib.loads((tree / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]
    crates = tree_binaries(tree)
    script = (tree / "scripts/install_ish.sh").read_text(encoding="utf-8")
    problems, installs = [], False
    for command in shell_commands(text):
        for verb, rest in re.findall(r"\bcargo (install|build|run)\b([^|;&]*)", command):
            words = rest.split()
            path = re.search(r"--path[= ](\S+)", rest)
            names = re.findall(r"(?:-p|--package)[= ](\S+)", rest)
            if path:
                manifests = [root / path.group(1) / "Cargo.toml" for root in (tree, code)]
                packages = [tomllib.loads(m.read_text(encoding="utf-8")).get("package") for m in manifests if m.is_file()]
                names += [found["name"] for found in packages if found][:1]
                if not any(packages):
                    problems.append(f"`{command}`: no crate at {path.group(1)}")
            elif verb == "install":
                names += [word.partition("@")[0] for word in words if re.fullmatch(r"[a-z][\w-]*(@\S+)?", word)][:1]
            for name in names:
                if name not in crates:
                    problems.append(f"`{command}`: this tree has no crate {name}")
                elif verb == "install" and not crates[name]:
                    problems.append(f"`{command}`: crate {name} has no binary")
                installs |= verb == "install" and "ish" in crates.get(name, set())
            pinned = re.search(r"(?:--version[= ]|@)=?(\d[\w.]*)", rest)
            if verb == "install" and pinned and pinned.group(1) != package["version"]:
                problems.append(f"`{command}`: version {pinned.group(1)}, this tree is {package['version']}")
        if "install_ish.sh" in command:
            settings = dict(re.findall(r"\b(ISH_\w+)=(\S+)", command))
            runs = bool(re.search(r"(?:^|\s)(?:ba)?sh(?:\s|$)", command))
            installs |= runs and "ISH_VERSION" in settings
            if runs and "ISH_VERSION" not in settings:
                problems.append(f"`{command}`: install_ish.sh needs ISH_VERSION")
            problems += [f"`{command}`: install_ish.sh reads no {name}" for name in settings if f"${{{name}:-" not in script]
        for version in re.findall(r"\bISH_VERSION=[\"']?v?(\d[\w.]*)", command):
            if version != package["version"]:
                problems.append(f"`{command}`: version {version}, this tree is {package['version']}")
        problems += [f"`{command}`: this tree has no {name}" for name in re.findall(r"(?<![\w/.-])scripts/[\w./-]+", command)
                     if not (tree / name).is_file() and not (code / name).is_file()]
    for version in re.findall(r"\bRust\s+(\d+\.\d+(?:\.\d+)?)", text):
        if version != package["rust-version"]:
            problems.append(f"Rust {version}, this tree needs {package['rust-version']}")
    return problems, installs


def verify_code(ctx: Ctx, code: Path, tree: Path, site: Path | None) -> None:
    print("== ish-code", flush=True)
    readme = code / "README.md"
    if not readme.is_file():
        ctx.record("code", "-", "readme", False, f"{code} has no README.md")
        return
    links, installs, foreign = [], [], 0
    for path in markdown_files(code):
        name, text = path.relative_to(code), path.read_text(encoding="utf-8")
        targets = re.findall(r"\]\(<?([^)\s>]+)", without_fences(text))
        targets += re.findall(r"^ {0,3}\[[^\]]+\]:\s+<?([^\s>]+)", without_fences(text), flags=re.M)
        targets += [url.rstrip(".,;:") for url in re.findall(r"https?://[^\s)>\"'`\]|]+", text)]
        for target in dict.fromkeys(targets):
            foreign += is_foreign(target)
            if problem := link_problem(target, path, code, tree, site):
                links.append(f"{name}: {target}: {problem}")
        problems, says_how = install_problems(text, code, tree)
        installs += [f"{name}: {problem}" for problem in problems]
        if path == readme and not says_how:
            installs.append("README.md: does not say how to install `ish` (cargo install ish-cli, or install_ish.sh)")
    ctx.record("code", "-", "readme", True)
    ctx.record("code", "-", "links", not links, "\n".join(links))
    ctx.record("code", "-", "install", not installs, "\n".join(installs))
    print(f"  ish-code: {foreign} links to other hosts were not fetched", flush=True)


# ------------------------------------------------------------------------------------------------ table
def print_table(ctx: Ctx) -> bool:
    rows = []
    failed = False
    for (repo, lang), steps in sorted(ctx.results.items(), key=lambda item: (item[0][0] != "packages", item[0])):
        status = "PASS" if all(ok for ok, _ in steps.values() if ok is not None) else "FAIL"
        failed |= status == "FAIL"
        cells = "  ".join(f"{step}={'ok' if ok else 'FAIL'}" + (f" ({detail.splitlines()[0]})" if ok and detail and step in ("run", "blocks") else "")
                          for step, (ok, detail) in steps.items())
        rows.append((repo, lang, status, cells))
    print("\n" + "=" * 100)
    print(f"{'repo':<11}{'language':<12}{'result':<8}steps")
    print("-" * 100)
    for repo, lang, status, cells in rows:
        print(f"{repo:<11}{lang:<12}{status:<8}{cells}")
    print("=" * 100)
    if ctx.details:
        print("\nFAILURE DETAILS")
        for detail in ctx.details:
            print(detail)
    print(f"\nlogs: {ctx.logs}")
    print("RESULT: " + ("FAIL" if failed else "PASS"))
    return not failed


# ------------------------------------------------------------------------------------------------ main
def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--examples", type=Path, help="checkout of ish-examples")
    parser.add_argument("--site", type=Path, help="checkout of ish-harness.github.io")
    parser.add_argument("--code", type=Path, help="checkout of ish-code")
    parser.add_argument("--tree", type=Path, default=ROOT, help="the ish-harness tree to build the packages from (default: this one)")
    parser.add_argument("--work", type=Path, help="scratch directory (default: a new temporary directory)")
    parser.add_argument("--tools", type=Path, help="directory holding pyright/tsc from an earlier run (default: <work>/tools)")
    parser.add_argument("--langs", default=",".join(LANGS), help="comma separated subset of languages")
    parser.add_argument("--keep", action="store_true", help="keep the scratch directory when everything passed")
    args = parser.parse_args(argv)

    repos = {"examples": args.examples, "site": args.site, "code": args.code}
    if not any(repos.values()):
        parser.error("give at least one of --examples, --site, --code")
    for name, path in repos.items():
        if path is not None and not path.is_dir():
            parser.error(f"--{name}: {path} is not a directory")
    langs = [lang for lang in args.langs.split(",") if lang]
    unknown = sorted(set(langs) - set(LANGS))
    if unknown:
        parser.error(f"unknown languages: {unknown}")

    created = args.work is None
    work = (args.work or Path(tempfile.mkdtemp(prefix="verify-siblings-"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    ctx = Ctx(work, langs)
    if args.tools:
        ctx.tools = args.tools.resolve()
    print(f"work directory: {work}", flush=True)
    if args.code:
        try:
            verify_code(ctx, args.code.resolve(), args.tree.resolve(), args.site.resolve() if args.site else None)
        except Exception as exc:  # noqa: BLE001
            ctx.record("gate", "-", "crash", False, f"{exc}\n{traceback.format_exc()[-1200:]}")
    if args.examples or args.site:
        verify_packages(ctx, args)
    ok = print_table(ctx)
    if created and ok and not args.keep:
        shutil.rmtree(work, ignore_errors=True)
    return 0 if ok else 1


def verify_packages(ctx: Ctx, args: argparse.Namespace) -> None:
    """Build the local packages, then check the repositories that use them."""
    server = start_model_server()
    try:
        snapshot(ctx, args.tree.resolve())
        install_tools(ctx)
        build_packages(ctx)
        build_envs(ctx)
        jobs = []
        if args.examples:
            jobs.append(lambda: verify_examples(ctx, args.examples.resolve()))
        if args.site:
            jobs.append(lambda: verify_site(ctx, args.site.resolve(), server))
        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            for future in [pool.submit(job) for job in jobs]:
                try:
                    future.result()
                except Exception as exc:  # noqa: BLE001
                    ctx.record("gate", "-", "crash", False, f"{exc}\n{traceback.format_exc()[-1200:]}")
    except StepError as exc:
        ctx.record("gate", "-", "setup", False, str(exc))
    except Exception as exc:  # noqa: BLE001
        ctx.record("gate", "-", "setup", False, f"{exc}\n{traceback.format_exc()[-1500:]}")


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Build and run the six tour programs and require one output.

`docs/design/simple-api-tour.md` is the single source: the first fenced block under each language heading is the program.
The files in this directory (`python/tour.py`, `typescript/tour.ts`, `go/main.go`, `csharp/Program.cs`, `java/Tour.java`,
`rust/src/main.rs`) are those blocks, verbatim; `run_tour.py` fails when one differs from the document, and
`run_tour.py --extract` rewrites them. The build files beside them (`package.json`, `tsconfig.json`, `go.mod.in` (copied as `go.mod`), `Tour.csproj`,
`Cargo.toml`) point at the SDKs generated in this tree through `@ROOT@`, the repository root.

Nothing external is touched, and nothing in an SDK knows it is under test. Everything the programs name that lives outside
the process is replaced by a local stand-in, by rewriting the extracted source or by the environment:

  * a model: `openai:gpt-4o` resolves through `OPENAI_BASE_URL` to the scripted chat-completions server of
    `check_readme_quickstarts.py` (the first tool offered is called once with placeholder arguments, then "ok");
  * `npx -y mcp-server-time`: a shim named `npx` (POSIX script; `npx.cmd` on Windows) first on `PATH` starts
    `fixtures/mcp_stdio_server.py`, the stdio MCP peer of the conformance suite;
  * `https://example.com` and `https://agents.example.com/a2a`: rewritten to a local HTTP server (`SUBSTITUTIONS`);
  * ports: the control plane's `8787` is rewritten to `0`, and `HttpServer` is given port `0` (`SUBSTITUTIONS`);
  * paths: every program runs in a fresh temporary directory that holds the files the tour reads (`skills/data-analyst`,
    `docs/guide.md`, `AGENTS.md`); `./work`, `ish.db` and `./mailbox.db` are created there.

Output: every program prints each value through one canonical rendering (`render` at the top of each program): a string
prints as is, anything else as compact JSON with sorted keys, no absent (null) members, integral numbers without a fraction.
The six outputs must be byte-identical after the volatile parts are masked (temporary paths, local addresses and ports,
UUIDs, timestamps). There is no looser comparison.

Usage: run_tour.py [--langs python,typescript,go,csharp,java,rust] [--extract] [--keep] [--work DIR]
Environment: ISH_NATIVE_LIBRARY (else the newest local cargo build of ish-core), CARGO_TARGET_DIR, MAVEN_REPO_LOCAL.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import socket
import threading
from dataclasses import dataclass
from http.server import ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
import own_home  # noqa: E402

DOC = ROOT / "docs/design/simple-api-tour.md"
FIXTURE = ROOT / "sdks/conformance/fixtures/mcp_stdio_server.py"
LANGS = ("python", "typescript", "go", "csharp", "java", "rust")
BUILD_TIMEOUT = 3600
RUN_TIMEOUT = 180
TRIPWIRE: "Tripwire | None" = None

# language -> (heading in the document, fence info string, source file under tour/<language>/)
SOURCES = {
    "python": ("Python", "python", "tour.py"),
    "typescript": ("TypeScript", "ts", "tour.ts"),
    "go": ("Go", "go", "main.go"),
    "csharp": ("C#", "csharp", "Program.cs"),
    "java": ("Java", "java", "Tour.java"),
    "rust": ("Rust", "rust", "src/main.rs"),
}

# What the tour names outside the process. (pattern, replacement, matches required). `{example}` and `{a2a}` are the local
# server's URLs. Order matters: the A2A URL contains the example host. A count that is not met is an error, so a change of the
# document cannot silently leave a literal behind.
COMMON_SUBSTITUTIONS = [
    (r"https://agents\.example\.com/a2a", "{a2a}", None),
    (r"https://example\.com", "{example}", None),
    (r"\b8787\b", "0", 1),  # ControlPlaneServer port
]
SUBSTITUTIONS: dict[str, list[tuple[str, str, int | None]]] = {
    "python": [(r"HttpServer\(\[serve\]\)", "HttpServer([serve], port=0)", 1)],
    "typescript": [(r"new HttpServer\(\[serve\]\)", "new HttpServer([serve], { port: 0 })", 1)],
    "go": [(r"ish\.NewHttpServer\(\[\]ish\.Tool\{serve\}, ish\.HttpServerOptionsInit\{\}\)", "ish.NewHttpServer([]ish.Tool{serve}, ish.HttpServerOptionsInit{Port: new(0)})", 1)],
    "csharp": [(r"new HttpServer\(\[serve\]\)", "new HttpServer([serve], port: 0)", 1)],
    "java": [(r"new HttpServer\(List\.of\(serve\), new HttpServerOptionsInit\(\)\)", "new HttpServer(List.of(serve), new HttpServerOptionsInit().withPort(0))", 1)],
    "rust": [(r"HttpServer::new\(\[&serve\], HttpServerOptionsInit::new\(\)\)", "HttpServer::new([&serve], HttpServerOptionsInit::new().port(0))", 1)],
}

SKILL = "---\nname: data-analyst\ndescription: Analyse tabular data\n---\n# Data analyst\nInspect the columns first.\n"
GUIDE = "# Guide\n\n## Install\n\nRun the installer, then restart the shell.\n"
AGENTS_MD = "# Agents\n\n## Pitfalls\n\n- Check the plan before editing.\n"


# ----------------------------------------------------------------------------------------------------------------------
# Extraction and substitution
# ----------------------------------------------------------------------------------------------------------------------


def extract_blocks(text: str) -> dict[str, str]:
    """The first fenced block under each language heading of the tour document, verbatim, with a final newline."""
    blocks: dict[str, str] = {}
    heading: str | None = None
    fence: str | None = None
    body: list[str] = []
    for line in text.split("\n"):
        if fence is None:
            m = re.match(r"^## (.+)$", line)
            if m:
                heading = m.group(1).strip()
                continue
            m = re.match(r"^```(\S*)\s*$", line)
            if m and heading is not None:
                fence, body = m.group(1), []
            continue
        if line.startswith("```"):
            for language, (name, info, _file) in SOURCES.items():
                if name == heading and info == fence and language not in blocks:
                    blocks[language] = "\n".join(body) + "\n"
            fence = None
            continue
        body.append(line)
    return blocks


def substitute(language: str, source: str, urls: dict[str, str]) -> str:
    """Rewrite the extracted program for the local stand-ins; every pattern with a required count must match exactly so often."""
    for pattern, replacement, count in [*COMMON_SUBSTITUTIONS, *SUBSTITUTIONS[language]]:
        for name, url in urls.items():
            replacement = replacement.replace("{" + name + "}", url)
        source, found = re.subn(pattern, lambda _m, r=replacement: r, source)
        if count is not None and found != count:
            raise SystemExit(f"run_tour.py: {language}: substitution {pattern!r} matched {found} times, expected {count} (the tour changed; update SUBSTITUTIONS)")
    return source


def source_path(language: str) -> Path:
    return HERE / language / SOURCES[language][2]


def check_sources(blocks: dict[str, str], extract: bool) -> list[str]:
    problems = []
    for language in LANGS:
        path = source_path(language)
        if language not in blocks:
            problems.append(f"{language}: the document has no program under '## {SOURCES[language][0]}'")
        elif extract:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(blocks[language], encoding="utf-8", newline="\n")
        elif not path.is_file() or path.read_text(encoding="utf-8") != blocks[language]:
            problems.append(f"{path.relative_to(ROOT)} differs from {DOC.relative_to(ROOT)} (run `run_tour.py --extract`)")
    return problems


# ----------------------------------------------------------------------------------------------------------------------
# Local stand-ins
# ----------------------------------------------------------------------------------------------------------------------


def stand_in_server() -> tuple[ThreadingHTTPServer, str]:
    """One loopback server for the scripted model, the page behind the example URL and the A2A agent."""
    sys.path.insert(0, str(ROOT / "sdks/conformance"))
    import check_readme_quickstarts as quick  # noqa: PLC0415

    class Handler(quick.ScriptedModel):
        def do_GET(self) -> None:  # noqa: N802
            self._reply(200, "text/html", b"<html><head><title>Example Domain</title></head><body><p>Example Domain</p></body></html>")

        def do_POST(self) -> None:  # noqa: N802
            if self.path.rstrip("/").endswith("/chat/completions"):
                super().do_POST()
                return
            length = int(self.headers.get("Content-Length", 0))
            body = json.loads(self.rfile.read(length) or b"{}")
            if self.path.rstrip("/").endswith("/decisions"):
                # Decisions.decide: the first choice of every choice question (a probability of 0.9 for any other kind).
                answers = []
                for question in body.get("questions", []):
                    choices = question.get("choices") or []
                    first = choices[0].get("value") if choices and isinstance(choices[0], dict) else (choices[0] if choices else None)
                    answers.append({"name": question.get("name"), "choice": first, "confidence": 0.9} if choices
                                   else {"name": question.get("name"), "probability": 0.9, "confidence": 0.9})
                self._reply(200, "application/json", json.dumps({"answers": answers, "usage": {"input_tokens": 5, "output_tokens": 2}}).encode())
            elif self.path.startswith("/a2a"):
                self._reply(200, "application/json", json.dumps({"output": f"Summary of: {body.get('prompt', '')}"}).encode())
            else:
                self._reply(404, "text/plain", b"not found")

        def _reply(self, status: int, content_type: str, data: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f"http://127.0.0.1:{server.server_address[1]}"


class Tripwire:
    """A loopback listener that stands in for every proxy: the programs run with HTTP(S)_PROXY and ALL_PROXY pointing here and
    NO_PROXY naming the loopback addresses, so a connection to anything else lands here instead of leaving the machine. Each
    connection is recorded (with its first request line); a language whose run recorded one fails."""

    def __init__(self) -> None:
        self.hits: list[str] = []
        self.socket = socket.socket()
        self.socket.bind(("127.0.0.1", 0))
        self.socket.listen(16)
        self.url = f"http://127.0.0.1:{self.socket.getsockname()[1]}"
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self) -> None:
        while True:
            try:
                connection, _ = self.socket.accept()
            except OSError:
                return
            with connection:
                connection.settimeout(2)
                try:
                    line = connection.recv(512).split(b"\r\n", 1)[0].decode("latin-1")
                except OSError:
                    line = ""
                self.hits.append(line or "(connection without a request line)")

    def environment(self) -> dict[str, str]:
        proxies = {name: self.url for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy")}
        return {**proxies, "NO_PROXY": "127.0.0.1,localhost,::1", "no_proxy": "127.0.0.1,localhost,::1"}


def write_npx_shim(directory: Path) -> None:
    """`npx <anything>` starts the conformance MCP stdio peer. The arguments are dropped: the peer reads its first argument as a
    marker file. A POSIX script, and `npx.cmd` for Windows runners."""
    directory.mkdir(parents=True, exist_ok=True)
    python = sys.executable
    posix = directory / "npx"
    posix.write_text(f'#!/bin/sh\nexec "{python}" "{FIXTURE}"\n', encoding="utf-8", newline="\n")
    posix.chmod(posix.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    (directory / "npx.cmd").write_text(f'@echo off\r\n"{python}" "{FIXTURE}"\r\n', encoding="utf-8", newline="")


def write_fixtures(cwd: Path) -> None:
    """The files the tour reads from its working directory."""
    (cwd / "skills/data-analyst").mkdir(parents=True)
    (cwd / "skills/data-analyst/SKILL.md").write_text(SKILL, encoding="utf-8")
    (cwd / "docs").mkdir()
    (cwd / "docs/guide.md").write_text(GUIDE, encoding="utf-8")
    (cwd / "AGENTS.md").write_text(AGENTS_MD, encoding="utf-8")


# ----------------------------------------------------------------------------------------------------------------------
# Building and running
# ----------------------------------------------------------------------------------------------------------------------


@dataclass
class Result:
    language: str
    ok: bool
    stdout: str = ""
    detail: str = ""


def locate_java(env: dict[str, str]) -> None:
    """The JDK the conformance runner (`run.py`) uses: JAVA_HOME when set, else the Homebrew openjdk (the `java` on a stock macOS
    PATH is a stub that only prints 'Unable to locate a Java Runtime')."""
    if env.get("JAVA_HOME"):
        return
    homes = [Path("/opt/homebrew/opt/openjdk/libexec/openjdk.jdk/Contents/Home"), Path("/opt/homebrew/opt/openjdk@25/libexec/openjdk.jdk/Contents/Home"),
             Path("/usr/local/opt/openjdk/libexec/openjdk.jdk/Contents/Home"), Path("/usr/local/opt/openjdk@25/libexec/openjdk.jdk/Contents/Home")]
    home = next((path for path in homes if (path / "bin" / "java").is_file()), None)
    if home is not None:
        env["JAVA_HOME"] = str(home)
        env["PATH"] = str(home / "bin") + os.pathsep + env.get("PATH", "")


def tool(name: str, path: str | None = None) -> str:
    return shutil.which(name, path=path) or name


def sh(command: list[str], cwd: Path, env: dict[str, str], timeout: int = BUILD_TIMEOUT) -> subprocess.CompletedProcess:
    try:
        with own_home.fresh(env) as isolated:  # never the caller's user folder, for a build or a program
            # no input: a program that serves stdin (the tour's MCP server) reads its end, not the caller's terminal or pipe
            return subprocess.run([tool(command[0], isolated.get("PATH")), *command[1:]], cwd=cwd, env=isolated, text=True,
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        return subprocess.CompletedProcess(command, 124, "", f"timeout after {timeout}s: {exc}")
    except FileNotFoundError as exc:
        return subprocess.CompletedProcess(command, 127, "", f"command not found: {exc}")


def tail(text: str, lines: int = 30) -> str:
    return "\n".join(text.strip().splitlines()[-lines:])


def fill_root(directory: Path) -> None:
    """Point every `@ROOT@` of the copied build files at this tree (forward slashes: valid in every build file)."""
    for path in directory.rglob("*"):
        if path.is_file() and path.suffix in {".json", ".mod", ".csproj", ".toml"}:
            text = path.read_text(encoding="utf-8")
            if "@ROOT@" in text:
                path.write_text(text.replace("@ROOT@", ROOT.as_posix()), encoding="utf-8", newline="\n")


def go_mod_with_natives(directory: Path) -> None:
    """Append the requires and replaces of the per-platform library modules of sdks/go/go.mod, re-pointed at their directories."""
    sdk_mod = ROOT / "sdks/go/go.mod"
    requires, replaces = [], []
    for line in sdk_mod.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^\s*(\S+)\s+=>\s+\./(\S+)\s*$", line)
        if m:
            requires.append(f"\trequire {m.group(1)} v0.0.0")
            replaces.append(f"\treplace {m.group(1)} => {(ROOT / 'sdks/go' / m.group(2)).as_posix()}")
    mod = directory / "go.mod"
    text = mod.read_text(encoding="utf-8")
    block = "\n".join(line.strip() for line in requires + replaces) + "\n"
    mod.write_text(re.sub(r"^// @NATIVE@.*$", lambda _m: block, text, flags=re.M), encoding="utf-8")


def java_classpath(env: dict[str, str]) -> tuple[list[str], str | None]:
    """Compile the SDK with Maven and return its dependency classpath, or the failure."""
    pom = ROOT / "sdks/java/pom.xml"
    repo = [f"-Dmaven.repo.local={env['MAVEN_REPO_LOCAL']}"] if env.get("MAVEN_REPO_LOCAL") else []
    done = sh(["mvn", "-B", "-q", *repo, "-f", str(pom), "-DskipTests", "compile"], ROOT, env)
    if done.returncode:
        return [], "mvn compile failed:\n" + tail(done.stdout + done.stderr)
    out = Path(tempfile.mkdtemp(prefix="ish-tour-cp-")) / "cp.txt"
    done = sh(["mvn", "-B", "-q", *repo, "-f", str(pom), "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:build-classpath",
               f"-Dmdep.outputFile={out}"], ROOT, env)
    if done.returncode:
        return [], "mvn build-classpath failed:\n" + tail(done.stdout + done.stderr)
    return [str(ROOT / "sdks/java/target/classes"), *out.read_text(encoding="utf-8").strip().split(os.pathsep)], None


def build_and_run(language: str, work: Path, urls: dict[str, str], env: dict[str, str], block: str) -> Result:
    directory = work / language
    shutil.copytree(HERE / language, directory)
    # Go's build file is kept as go.mod.in: with `@ROOT@` in it, it is not a valid go.mod, and tools that scan the
    # repository for go.mod files (dependency scanners) must not read it.
    if (directory / "go.mod.in").is_file():
        (directory / "go.mod.in").rename(directory / "go.mod")
    fill_root(directory)
    (directory / SOURCES[language][2]).write_text(substitute(language, block, urls), encoding="utf-8", newline="\n")
    cwd = work / f"cwd-{language}"
    cwd.mkdir()
    write_fixtures(cwd)

    def fail(step: str, done: subprocess.CompletedProcess | None = None, text: str = "") -> Result:
        return Result(language, False, detail=f"{step} failed" + (f" (exit {done.returncode})" if done else "") + ":\n" + tail(text or (done.stdout + done.stderr if done else "")))

    if language == "python":
        command = [sys.executable, str(directory / "tour.py")]
        env["PYTHONPATH"] = str(ROOT / "sdks/python/src")
    elif language == "typescript":
        sdk = ROOT / "sdks/typescript"
        if not (sdk / "node_modules").is_dir():
            done = sh(["npm", "ci", "--no-audit", "--no-fund"], sdk, env)
            if done.returncode:
                return fail("npm ci (sdks/typescript)", done)
        done = sh(["npm", "run", "build"], sdk, env)
        if done.returncode:
            return fail("npm run build (sdks/typescript)", done)
        done = sh(["npm", "install", "--no-audit", "--no-fund", "--no-package-lock"], directory, env)
        if done.returncode:
            return fail("npm install", done)
        done = sh([str(sdk / "node_modules/.bin/tsc"), "-p", "."], directory, env)
        if done.returncode:
            return fail("tsc", done)
        command = ["node", str(directory / "out/tour.js")]
    elif language == "go":
        go_mod_with_natives(directory)
        env.update(GOWORK="off", GOFLAGS="-mod=mod")
        done = sh(["go", "build", "-o", "tour" + (".exe" if sys.platform == "win32" else ""), "."], directory, env)
        if done.returncode:
            return fail("go build", done)
        command = [str(directory / ("tour.exe" if sys.platform == "win32" else "tour"))]
    elif language == "csharp":
        done = sh(["dotnet", "build", "Tour.csproj", "-c", "Release", "-o", "out", "--nologo", "-v", "q"], directory, env)
        if done.returncode:
            return fail("dotnet build", done)
        command = ["dotnet", str(directory / "out/Tour.dll")]
    elif language == "java":
        classpath, error = java_classpath(env)
        if error:
            return fail("SDK build", text=error)
        classes = directory / "classes"
        done = sh(["javac", "-d", str(classes), "-cp", os.pathsep.join(classpath), str(directory / "Tour.java")], directory, env)
        if done.returncode:
            return fail("javac", done)
        command = ["java", "--enable-native-access=ALL-UNNAMED", "-cp", os.pathsep.join([str(classes), *classpath]), "Tour"]
    else:
        env.setdefault("CARGO_TARGET_DIR", str(work / "cargo-target"))
        done = sh(["cargo", "build", "--quiet", "--manifest-path", str(directory / "Cargo.toml")], directory, env)
        if done.returncode:
            return fail("cargo build", done)
        command = [str(Path(env["CARGO_TARGET_DIR"]) / "debug" / ("ish-tour.exe" if sys.platform == "win32" else "ish-tour"))]

    # the program alone has a user's folder of its own: the tools that built it have their caches in the one of this process
    done = sh(command, cwd, {**env, **TRIPWIRE.environment()} if TRIPWIRE else env, RUN_TIMEOUT)
    external = [TRIPWIRE.hits.pop() for _ in range(len(TRIPWIRE.hits))] if TRIPWIRE else []
    if external:
        return Result(language, False, done.stdout, "the program connected to a non-loopback address (the tour must use local stand-ins only): "
                      + "; ".join(sorted(set(external))) + "\nlast output lines:\n" + tail(done.stdout, 8))
    if done.returncode == 124 and done.stderr.startswith("timeout after"):
        return Result(language, False, done.stdout, f"run timed out after {RUN_TIMEOUT}s (a program waiting on an external process or address?); "
                      f"last output:\n" + tail(done.stdout, 8))
    if done.returncode:
        return Result(language, False, done.stdout, f"run failed (exit {done.returncode}); last output lines:\n" + tail(done.stdout, 8)
                      + "\nstderr:\n" + tail(done.stderr, 20))
    return Result(language, True, done.stdout)


# ----------------------------------------------------------------------------------------------------------------------
# Comparing
# ----------------------------------------------------------------------------------------------------------------------

VOLATILE = [
    (re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"), "<uuid>"),
    (re.compile(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?"), "<time>"),
    (re.compile(r"\b1[5-9]\d{8}(?:\.\d+)?\b"), "<epoch>"),
    (re.compile(r'("(?:uptime_seconds)"\s*:\s*)-?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?'), r"\1<duration>"),
    # By key (a number measured or chosen per run):
    (re.compile(r'("(?:latency_ms|port)"\s*:\s*)\d+(?:\.\d+)?(?:[eE][-+]?\d+)?'), r"\1<n>"),
    # A duration Rust measured (a fractional number); the constant integer 0 of an evaluation is not hidden:
    (re.compile(r'("duration_ms"\s*:\s*)-?\d+\.\d+(?:[eE][-+]?\d+)?'), r"\1<n>"),
    # By exact id format (random per run): plan handles and control-plane handles (32 hex), job ids (8 hex), secret tokens (6 hex).
    (re.compile(r"\bplan_[0-9a-f]{32}\b"), "plan_<id>"),
    (re.compile(r"\bjob_[0-9a-f]{8}\b"), "job_<id>"),
    (re.compile(r"\bcp_[0-9a-f]{32}\b"), "cp_<id>"),
    (re.compile(r"\[SECRET:[0-9a-f]{6}\]"), "[SECRET:<id>]"),
    (re.compile(r"(?:127\.0\.0\.1|localhost|\[::1\]|0\.0\.0\.0):\d+"), "<addr>"),
]


def mask(text: str, directories: list[Path]) -> str:
    """Hide what differs between runs and between languages for no reason of the SDKs: temporary paths, ports, ids, times."""
    for directory in directories:
        for form in {str(directory), directory.as_posix(), str(directory.resolve()), directory.resolve().as_posix()}:
            text = text.replace(form, "<tmp>")
    text = re.sub(r"<tmp>[^\s\"')\]}]*", "<tmp>", text)
    for pattern, replacement in VOLATILE:
        text = pattern.sub(replacement, text)
    return text.replace("\r\n", "\n")


def compare(outputs: dict[str, str], directories: list[Path]) -> list[str]:
    """Byte-identical comparison of the masked outputs; returns one entry per difference."""
    if not outputs:
        raise ValueError("no output to compare: no language ran")
    masked = {language: mask(text, directories).rstrip("\n").split("\n") for language, text in outputs.items()}
    reference_language = "python" if "python" in masked else next(iter(masked))
    reference = masked[reference_language]
    problems = []
    for language, lines in masked.items():
        if language == reference_language:
            continue
        if len(lines) != len(reference):
            problems.append(f"{language}: {len(lines)} lines, {reference_language}: {len(reference)} lines")
        for number, (want, got) in enumerate(zip(reference, lines), 1):
            if want != got:
                problems.append(f"{language} line {number}:\n    {reference_language}: {want}\n    {language}: {got}")
                if len(problems) > 40:
                    return problems
    return problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--langs", default=",".join(LANGS))
    parser.add_argument("--extract", action="store_true", help="rewrite the program files from the document and stop")
    parser.add_argument("--keep", action="store_true", help="keep the work directory")
    parser.add_argument("--dump", type=Path, help="write each language's raw (unmasked) stdout to DIR/<language>.out")
    parser.add_argument("--work", type=Path, help="work directory (default: a new temporary one)")
    args = parser.parse_args(argv)
    languages = [name.strip() for name in args.langs.split(",") if name.strip()]
    unknown = sorted(set(languages) - set(LANGS))
    if unknown:
        parser.error(f"unknown languages: {', '.join(unknown)}")
    if not languages:
        parser.error("no language to run: --langs names none")

    blocks = extract_blocks(DOC.read_text(encoding="utf-8"))
    problems = check_sources(blocks, args.extract)
    if args.extract:
        print("\n".join(problems) or f"extracted {len(blocks)} programs into {HERE.relative_to(ROOT)}")
        return 1 if problems else 0
    if problems:
        print("\n".join(problems), file=sys.stderr)
        return 1

    from_env = os.environ.get("ISH_NATIVE_LIBRARY", "").strip()
    sys.path.insert(0, str(ROOT / "sdks/conformance"))
    import check_readme_quickstarts as quick  # noqa: PLC0415

    try:
        library = Path(from_env) if from_env else quick.native_library()
    except ValueError as error:
        raise SystemExit(f"run_tour.py: {error}") from None
    work = args.work or Path(tempfile.mkdtemp(prefix="ish-tour-"))
    work.mkdir(parents=True, exist_ok=True)
    global TRIPWIRE
    TRIPWIRE = Tripwire()
    server, base = stand_in_server()
    urls = {"example": base + "/example", "a2a": base + "/a2a"}
    shim = work / "bin"
    write_npx_shim(shim)
    env = {**os.environ, "ISH_NATIVE_LIBRARY": str(library), "OPENAI_BASE_URL": base + "/v1", "OPENAI_API_KEY": "tour",
           "PATH": str(shim) + os.pathsep + os.environ.get("PATH", "")}
    if "java" in languages:
        locate_java(env)
    results: list[Result] = []
    try:
        for language in languages:
            print(f"== {language}", flush=True)
            result = build_and_run(language, work, urls, dict(env), blocks[language])
            results.append(result)
            if args.dump:
                args.dump.mkdir(parents=True, exist_ok=True)
                (args.dump / f"{language}.out").write_text(result.stdout, encoding="utf-8", newline="")
            print("   " + ("ran" if result.ok else result.detail.replace("\n", "\n   ")), flush=True)
    finally:
        server.shutdown()
    failed = [r for r in results if not r.ok]
    differences: list[str] = []
    if not failed:
        directories = [work, Path(tempfile.gettempdir())]
        differences = compare({r.language: r.stdout for r in results}, directories)
        for line in differences:
            print(line)
    if not (args.keep or args.work):
        shutil.rmtree(work, ignore_errors=True)
    else:
        print(f"work directory: {work}")
    status = "FAIL" if failed or differences else "PASS"
    print(f"tour: {status} ({len(results) - len(failed)}/{len(results)} languages ran, {len(differences)} differences)")
    return 1 if failed or differences else 0


if __name__ == "__main__":
    sys.exit(main())

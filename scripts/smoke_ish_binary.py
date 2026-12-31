#!/usr/bin/env python3
"""Start a released `ish` binary on the system it was built for (standard library and the openssl command).

    python3 scripts/smoke_ish_binary.py PATH_TO_ISH --version 0.2.1

With no model key in the environment and a fresh home folder, it requires that
  * `ish --version` prints `ish <version>`,
  * `ish code --help` exits 0 and names `serve-acp`,
  * `ish code serve-acp` answers an ACP `initialize` over stdio and exits 0 when its input ends (on Linux with a named pipe
    in the temporary folder that nobody writes to: looking at what the sandbox can do must not wait for it),
  * one `ish code run` against the scripted stub model on the loopback address runs the `bash` tool through the job
    supervisor the binary carries (on Windows the shell is Git Bash, as for any user),
  * the same run with `--sandbox workspace` writes nothing beside the workspace, or its result warns that nothing confines
    commands here (always on Windows, never on macOS),
  * a model on the loopback address whose HTTPS certificate a throwaway root signed is refused, and answers when
    SSL_CERT_FILE or SSL_CERT_DIR names that root; roots that cannot be read do not stop a run.
No step needs the network. Exit status 0 only when all hold.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

SCRIPTS = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
import smoke_tls_model_call as tls  # noqa: E402
SECRET_NAMES = re.compile(r"KEY|TOKEN|SECRET|PASSWORD|CERTIFICATE|ENDPOINT|BASE_URL|PROXY|^ISH_|^OPENAI_|^ANTHROPIC_|^AZURE_", re.IGNORECASE)


def clean_environment(home: pathlib.Path) -> dict[str, str]:
    env = {name: value for name, value in os.environ.items() if not SECRET_NAMES.search(name)}
    env.update(HOME=str(home), USERPROFILE=str(home), APPDATA=str(home / "appdata"), LOCALAPPDATA=str(home / "localappdata"),
               ISH_CACHE_DIR=str(home / "cache"), NO_PROXY="127.0.0.1,localhost", ISH_CREDENTIAL_STORE="file")
    return env


def run(command: list[str], env: dict[str, str], cwd: pathlib.Path, stdin: str = "") -> subprocess.CompletedProcess:
    print("$ " + " ".join(command), flush=True)
    done = subprocess.run(command, env=env, cwd=cwd, input=stdin, capture_output=True, text=True, encoding="utf-8",
                          errors="replace", timeout=180)
    if done.returncode != 0:
        raise SystemExit(f"exit status {done.returncode} from {command}\n{done.stdout}\n{done.stderr}")
    return done


def smoke(ish: pathlib.Path, version: str, root: pathlib.Path) -> None:
    home, work = root / "home", root / "work"
    for folder in (home, work, root / "config", root / "logs"):
        folder.mkdir()
    env = clean_environment(home)
    if sys.platform == "linux":
        env["TMPDIR"] = str(root / "tmp")
        (root / "tmp").mkdir()
        os.mkfifo(root / "tmp" / "pipe")

    out = run([str(ish), "--version"], env, work).stdout.strip()
    if out != f"ish {version}":
        raise SystemExit(f"--version printed {out!r}, expected 'ish {version}'")
    if "serve-acp" not in run([str(ish), "code", "--help"], env, work).stdout:
        raise SystemExit("`ish code --help` does not name serve-acp")

    request = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1, "clientCapabilities": {}}}
    out = run([str(ish), "code", "serve-acp", "--config-dir", str(root / "config")], env, work, json.dumps(request) + "\n").stdout
    replies = [json.loads(line) for line in out.splitlines() if line.strip()]
    result = next((reply.get("result") for reply in replies if reply.get("id") == 1), None)
    if not result or result.get("protocolVersion") != 1 or "agentCapabilities" not in result:
        raise SystemExit(f"no ACP initialize result in {out!r}")
    print("ACP initialize: " + json.dumps(result)[:300])

    done = stub_run(ish, root, env, work, SCRIPTS / "headless_stub_script.json", "logs")
    (root / "stdout.json").write_text(done.stdout, encoding="utf-8")
    run([sys.executable, str(SCRIPTS / "check_headless_run.py"), "--stdout", str(root / "stdout.json"),
         "--log-dir", str(root / "logs"), "--trajectory", str(root / "logs/trajectory.json"), "--answer", "stub answer",
         "--tool", "bash", "--tool-output", "ish-headless-7f3a9c-ran", "--exit-code", "0"], env, work)
    # Without a supervisor that starts, the call runs under plain process control: it prints its line all the same, and the result
    # carries a warning that says so. The supervisor's file in the cache folder proves nothing: it is written before any start.
    warnings = json.loads(done.stdout).get("warnings")
    if warnings != []:
        raise SystemExit(f"the run has warnings, so the embedded job supervisor may not have run the call: {warnings!r}")
    print("the bash call ran under the embedded job supervisor: the result has no fallback warning")
    smoke_sandbox(ish, root, env, work)
    smoke_roots(ish, root, env, work)


def stub_run(ish: pathlib.Path, root: pathlib.Path, env: dict[str, str], work: pathlib.Path, script: pathlib.Path, logs: str,
             *options: str) -> subprocess.CompletedProcess:
    """One `ish code run` against the stub model with the replies of `script`."""
    server = subprocess.Popen([sys.executable, str(SCRIPTS / "stub_model_server.py"), "--port", "0", "--script", str(script)],
                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    try:
        line = server.stderr.readline()
        match = re.search(r"listening on 127\.0\.0\.1:(\d+)", line)
        if not match:
            raise SystemExit(f"the stub model did not start: {line!r}")
        return run([str(ish), "code", "run", "--task-file", "-", "--workspace", str(work), "--model", "stub-model",
                    "--base-url", f"http://127.0.0.1:{match.group(1)}/v1", "--api-key-env", "SMOKE_STUB_KEY",
                    "--provider-api", "chat-completions", "--output-format", "json", "--config-dir", str(root / "config"),
                    "--log-dir", str(root / logs), "--trajectory", str(root / logs / "trajectory.json"), "--mode", "auto", *options],
                   dict(env, SMOKE_STUB_KEY="stub-key"), work, "Run the command, then report.\n")
    finally:
        server.kill()
        server.wait()


def smoke_sandbox(ish: pathlib.Path, root: pathlib.Path, env: dict[str, str], work: pathlib.Path) -> None:
    """What the binary says of its sandbox is what a command meets."""
    beside, inside, script = root / "beside", work / "inside", root / "sandbox-script.json"
    (root / "sandbox-logs").mkdir()
    command = f"echo x > '{beside.as_posix()}'; echo x > '{inside.as_posix()}'; true"
    script.write_text(json.dumps([{"text": "", "tool_calls": [{"name": "bash", "arguments": {"command": command}}]},
                                  {"text": "stub answer"}]), encoding="utf-8")
    done = stub_run(ish, root, env, work, script, "sandbox-logs", "--sandbox", "workspace")
    warnings = json.loads(done.stdout).get("warnings")
    says_open = "not_enforced" in json.dumps(warnings)
    print(f"sandbox: {warnings if says_open else 'enforced'}")
    if not inside.exists():
        raise SystemExit("the command with --sandbox workspace wrote nothing in the workspace")
    if beside.exists() != says_open or (not says_open and warnings != []):
        raise SystemExit(f"a command wrote beside the workspace: {beside.exists()}; the result says: {warnings!r}")
    if says_open != (os.name == "nt") and (os.name == "nt" or sys.platform == "darwin"):
        raise SystemExit(f"not what this system has: {warnings!r}")


def smoke_roots(ish: pathlib.Path, root: pathlib.Path, env: dict[str, str], work: pathlib.Path) -> None:
    """Which root certificates the binary trusts, against the stub model over HTTPS."""
    env = {name: value for name, value in env.items() if name not in ("SSL_CERT_FILE", "SSL_CERT_DIR")}
    git = shutil.which("git")
    if shutil.which("openssl") is None and git:
        # Git for Windows has one, in a folder that is not on PATH
        os.environ["PATH"] += os.pathsep + str(pathlib.Path(git).resolve().parents[1] / "usr" / "bin")
    folder, by_hash = root / "tls", root / "tls-roots"
    folder.mkdir()
    by_hash.mkdir()
    ca, certificate, key = tls.make_certificates(folder)
    # the name OpenSSL looks a root up by in a folder
    name = subprocess.run(["openssl", "x509", "-hash", "-noout", "-in", str(ca)], capture_output=True, text=True, check=True)
    shutil.copy(ca, by_hash / f"{name.stdout.strip()}.0")

    def call(url: str, roots: dict[str, str]) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(ish), "code", "run", "Answer.", "--workspace", str(work), "--model", "stub-model", "--base-url", url,
             "--api-key-env", "SMOKE_STUB_KEY", "--provider-api", "chat-completions", "--config-dir", str(root / "config")],
            env=dict(env, SMOKE_STUB_KEY="stub-key", **roots), cwd=work, stdin=subprocess.DEVNULL, capture_output=True, text=True,
            encoding="utf-8", errors="replace", timeout=180)

    def require_answer(what: str, done: subprocess.CompletedProcess) -> None:
        if done.returncode != 0 or tls.stub_model_server.STUB_TEXT not in done.stdout:
            raise SystemExit(f"{what}: exit status {done.returncode}\n{done.stdout}\n{done.stderr}")

    server = tls.start_https_server(certificate, key)
    try:
        url = f"https://localhost:{server.server_address[1]}/v1"
        refused = call(url, {})
        said = refused.stdout + refused.stderr
        if refused.returncode == 0 or tls.Counting.posts != 0 or not tls.TLS_FAILURE.search(said):
            raise SystemExit(f"a certificate of an unknown root was not refused: exit status {refused.returncode}\n{said}")
        require_answer("with the root in SSL_CERT_FILE", call(url, {"SSL_CERT_FILE": str(ca)}))
        require_answer("with the root in SSL_CERT_DIR", call(url, {"SSL_CERT_DIR": str(by_hash)}))
    finally:
        server.shutdown()
        server.server_close()
    plain = tls.stub_model_server.make_server("127.0.0.1", 0)
    tls.threading.Thread(target=plain.serve_forever, daemon=True).start()
    try:
        url = f"http://127.0.0.1:{plain.server_address[1]}/v1"
        missing = call(url, {"SSL_CERT_FILE": str(root / "missing.pem")})
        require_answer("with roots that cannot be read", missing)
        told = [line for line in missing.stderr.splitlines() if "SSL_CERT_FILE" in line]
        if len(told) != 1 or "gives no root certificate" not in told[0]:
            raise SystemExit(f"roots that cannot be read were not told in one line:\n{missing.stderr}")
        # a certificate that cannot be parsed: the call says which variable to look at, and nothing panics
        broken = root / "broken.pem"
        broken.write_text("-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n", encoding="ascii")
        failed = call(url, {"SSL_CERT_FILE": str(broken)})
        said = failed.stdout + failed.stderr
        if failed.returncode == 0 or "panicked" in said or "SSL_CERT_FILE" not in said:
            raise SystemExit(f"broken roots gave no error that names SSL_CERT_FILE: exit status {failed.returncode}\n{said}")
    finally:
        plain.shutdown()
        plain.server_close()
    print("HTTPS: a private root is refused, and trusted when SSL_CERT_FILE or SSL_CERT_DIR names it")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("ish", type=pathlib.Path)
    parser.add_argument("--version", required=True)
    args = parser.parse_args()
    # A supervisor of the run may still hold a file for a moment on Windows.
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as root:
        smoke(args.ish.resolve(), args.version, pathlib.Path(root).resolve())
    print(f"{args.ish}: started, answered ACP initialize and ran a tool")
    return 0


if __name__ == "__main__":
    sys.exit(main())

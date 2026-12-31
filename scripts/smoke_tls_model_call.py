#!/usr/bin/env python3
"""Prove that the bundled Linux libish_core makes a verified TLS model call (standard library plus the openssl CLI).

    cd sdks/python && uv run --no-sync --python 3.12 python ../../scripts/smoke_tls_model_call.py

Every other test reaches its model over plain HTTP. This one, run with the freshly built platform wheel installed and
ISH_NATIVE_LIBRARY unset (so the library the wheel bundles is the one loaded):

1. creates a throwaway CA and a server certificate for localhost / 127.0.0.1 in a temporary folder (openssl CLI);
2. serves the OpenAI-compatible stub model (scripts/stub_model_server.py) over HTTPS on 127.0.0.1 from a thread, and checks
   the server itself with Python's ssl module: trusted with the CA, refused without it;
3. in a child process with SSL_CERT_FILE=<the CA> runs a Python SDK Agent against https://localhost:<port>/v1 with a fake key
   and requires the stub's answer (the bundled Linux library uses rustls with the system roots, read by rustls-native-certs,
   which honours SSL_CERT_FILE);
4. in a second child process without that CA (SSL_CERT_FILE and SSL_CERT_DIR unset, so only the system roots are trusted)
   requires the call to fail with an error that names a certificate or TLS problem, and the server to have received no
   request: verification happens, the first call did not pass by skipping it.

Any other outcome, or a child that does not finish within --timeout seconds, fails with a message. On macOS and Windows the
library uses the platform TLS stack, to which ish adds the roots SSL_CERT_FILE names (scripts/smoke_ish_binary.py proves it there).
--library PATH runs the children with ISH_NATIVE_LIBRARY=PATH instead of the bundled library (for a local try of a build).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import stub_model_server  # noqa: E402

FAKE_KEY = "sk-fake-tls-smoke-0000"
# What a refused certificate must be called: rustls (UnknownIssuer, "invalid peer certificate"), OpenSSL and the platform stacks.
TLS_FAILURE = re.compile(r"certificate|unknownissuer|invalid peer|\btls\b|\bssl\b|handshake", re.IGNORECASE)

CA_CONFIG = """[req]
distinguished_name = dn
prompt = no
[dn]
CN = ish TLS smoke throwaway CA
[ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
"""

SERVER_CONFIG = """[req]
distinguished_name = dn
prompt = no
[dn]
CN = localhost
[server]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost, IP:127.0.0.1
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
"""

CHILD = r"""
import json, os, sys
out = {}
try:
    import ish
    from ish import Agent, _kernel
    out["ish"] = ish.__file__
    out["library"] = _kernel.load_native()._name
    agent = Agent(name="tls_smoke", model_config={
        "provider": "openai_chat", "name": "stub-model", "base_url": sys.argv[1], "api_key": sys.argv[2], "retry_attempts": 0})
    out["content"] = agent.run("Reply with the stub answer.").content
    out["ok"] = True
except BaseException as error:  # reported to the parent, which decides
    out.update(ok=False, error_type=type(error).__name__, code=getattr(error, "code", None), message=str(error))
print("TLS-SMOKE-RESULT " + json.dumps(out))
"""


class Fail(Exception):
    pass


def openssl(*args: str, cwd: Path) -> None:
    done = subprocess.run(["openssl", *args], cwd=cwd, capture_output=True, text=True, check=False)
    if done.returncode != 0:
        raise Fail(f"openssl {' '.join(args)} failed ({done.returncode}): {done.stderr.strip()}")


def make_certificates(folder: Path) -> tuple[Path, Path, Path]:
    """A throwaway CA and a localhost / 127.0.0.1 server certificate it signed: (ca.pem, server.pem, server.key)."""
    if shutil.which("openssl") is None:
        raise Fail("the openssl command is not on PATH")
    (folder / "ca.cnf").write_text(CA_CONFIG)
    (folder / "server.cnf").write_text(SERVER_CONFIG)
    openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", "ca.key", cwd=folder)
    openssl("req", "-new", "-x509", "-key", "ca.key", "-sha256", "-days", "2", "-config", "ca.cnf", "-extensions", "ca",
            "-out", "ca.pem", cwd=folder)
    openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", "server.key", cwd=folder)
    openssl("req", "-new", "-key", "server.key", "-config", "server.cnf", "-out", "server.csr", cwd=folder)
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-sha256", "-days", "2",
            "-extfile", "server.cnf", "-extensions", "server", "-out", "server.pem", cwd=folder)
    return folder / "ca.pem", folder / "server.pem", folder / "server.key"


class Counting(stub_model_server.Handler):
    """The stub's handler, counting the model calls that got past the TLS handshake."""

    posts = 0
    lock = threading.Lock()

    def do_POST(self):
        with Counting.lock:
            Counting.posts += 1
        super().do_POST()

    def log_message(self, *_):
        pass


def start_https_server(certificate: Path, key: Path):
    server = stub_model_server.ThreadingHTTPServer(("127.0.0.1", 0), Counting)
    server.daemon_threads = True
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(certificate, key)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server


def check_server(port: int, ca: Path, timeout: float) -> None:
    """The server answers over TLS to a client that trusts the CA and is refused by one that does not."""
    url = f"https://localhost:{port}/health"
    trusted = ssl.create_default_context(cafile=str(ca))
    with urllib.request.urlopen(url, context=trusted, timeout=timeout) as response:
        if response.status != 200 or json.load(response).get("status") != "ok":
            raise Fail(f"{url} with the CA trusted: unexpected answer")
    try:
        urllib.request.urlopen(url, context=ssl.create_default_context(), timeout=timeout).close()
    except urllib.error.URLError as error:
        if not isinstance(error.reason, ssl.SSLCertVerificationError):
            raise Fail(f"{url} without the CA failed, but not on the certificate: {error.reason!r}") from error
    else:
        raise Fail(f"{url} without the CA succeeded: the test certificate is trusted by default, the check would prove nothing")


def run_child(base_url: str, env: dict[str, str], timeout: float) -> dict:
    try:
        done = subprocess.run([sys.executable, "-c", CHILD, base_url, FAKE_KEY], env=env, capture_output=True, text=True, check=False,
                              timeout=timeout)
    except subprocess.TimeoutExpired as error:
        raise Fail(f"the SDK call did not finish within {timeout:.0f} s") from error
    lines = [line for line in done.stdout.splitlines() if line.startswith("TLS-SMOKE-RESULT ")]
    if done.returncode != 0 or len(lines) != 1:
        raise Fail(f"the child exited {done.returncode} without a result.\nstdout:\n{done.stdout}\nstderr:\n{done.stderr}")
    result = json.loads(lines[0].split(" ", 1)[1])
    if FAKE_KEY in done.stdout + done.stderr:
        raise Fail("the child's output contains the API key")
    return result


def child_env(library: Path | None, ca: Path | None) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if k not in ("SSL_CERT_FILE", "SSL_CERT_DIR", "ISH_NATIVE_LIBRARY")}
    for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"):
        env.pop(name, None)
    env["NO_PROXY"] = env["no_proxy"] = "localhost,127.0.0.1"
    if library is not None:
        env["ISH_NATIVE_LIBRARY"] = str(library)
    if ca is not None:
        env["SSL_CERT_FILE"] = str(ca)
    return env


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--timeout", type=float, default=90.0, help="seconds each SDK call may take (default 90)")
    parser.add_argument("--server-only", action="store_true", help="only make the certificates and check the HTTPS server")
    parser.add_argument("--library", type=Path, help="run the SDK with ISH_NATIVE_LIBRARY=PATH instead of the bundled library")
    args = parser.parse_args(argv)
    try:
        if not args.server_only:
            if not sys.platform.startswith("linux"):
                raise Fail("the SDK part needs Linux (the bundled macOS and Windows libraries use the platform TLS stack, "
                           "which does not read SSL_CERT_FILE); use --server-only here")
            if os.environ.get("ISH_NATIVE_LIBRARY") and args.library is None:
                raise Fail("unset ISH_NATIVE_LIBRARY: the smoke test proves the bundled library (or pass --library)")
        with tempfile.TemporaryDirectory(prefix="ish-tls-smoke-") as tmp:
            ca, certificate, key = make_certificates(Path(tmp))
            server = start_https_server(certificate, key)
            port = server.server_address[1]
            try:
                check_server(port, ca, args.timeout)
                print(f"PROVED: the stub model answers over HTTPS on 127.0.0.1:{port} with a throwaway CA's localhost certificate; "
                      "a client without that CA is refused (certificate verify failed)")
                if args.server_only:
                    return 0
                base_url = f"https://localhost:{port}/v1"
                library = args.library.resolve() if args.library else None

                trusted = run_child(base_url, child_env(library, ca), args.timeout)
                if not trusted.get("ok"):
                    raise Fail(f"with SSL_CERT_FILE=<the CA> the SDK call failed: {trusted}")
                if trusted.get("content") != stub_model_server.STUB_TEXT:
                    raise Fail(f"with the CA trusted the answer is {trusted.get('content')!r}, expected {stub_model_server.STUB_TEXT!r}")
                package = Path(trusted.get("ish") or "").resolve().parent
                loaded = Path(trusted.get("library") or "").resolve()
                if library is None and package not in loaded.parents:
                    raise Fail(f"libish_core was loaded from {loaded}, not the copy bundled with the package at {package}")
                if library is not None and loaded != library:
                    raise Fail(f"libish_core was loaded from {loaded}, not --library {library}")
                if Counting.posts < 1:
                    raise Fail("the SDK answered but the HTTPS server received no model call")
                print(f"PROVED: libish_core {trusted.get('library')} called {base_url} over verified TLS with the CA from "
                      f"SSL_CERT_FILE and returned {trusted['content']!r}")

                before = Counting.posts
                untrusted = run_child(base_url, child_env(library, None), args.timeout)
                if untrusted.get("ok"):
                    raise Fail(f"without the CA the SDK call succeeded ({untrusted.get('content')!r}): the certificate is not verified")
                if Counting.posts != before:
                    raise Fail("without the CA the server still received a model call: the failure was not the TLS handshake")
                if not TLS_FAILURE.search(untrusted.get("message") or ""):
                    raise Fail(f"without the CA the SDK call failed, but the error names no certificate or TLS problem (the server received no request, so the handshake was refused, but the message hides why): "
                               f"{untrusted.get('error_type')} {untrusted.get('code')}: {untrusted.get('message')}")
                print(f"PROVED: without the CA (SSL_CERT_FILE and SSL_CERT_DIR unset) the call is refused before any request: "
                      f"{untrusted.get('error_type')} {untrusted.get('code')}: {untrusted.get('message')}")
            finally:
                server.shutdown()
                server.server_close()
    except Fail as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    print("TLS smoke passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())

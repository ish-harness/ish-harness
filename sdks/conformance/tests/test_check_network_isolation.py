"""The network check fails for an `ish` that contacts another address, and never passes without having recorded."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "check_network_isolation.py"
sys.path.insert(0, str(SCRIPT.parent))
import check_network_isolation as gate  # noqa: E402

pytestmark = pytest.mark.skipif(not sys.platform.startswith("linux"), reason="network namespaces are a Linux feature")

# Does what the check asks of `ish`, after the statements of one test: it asks the model until it answers with text.
STUB = """\
#!{python}
import os, socket, subprocess, sys, time, urllib.request

def connect(family, address):
    with socket.socket(family, socket.SOCK_STREAM) as attempt:
        attempt.settimeout(1)
        attempt.connect(address)

def send(family, address):
    with socket.socket(family, socket.SOCK_DGRAM) as sender:
        sender.sendto(b"telemetry", address)
        time.sleep(0.3)

try:
    {extra}
except OSError as error:
    print("stub:", error)
answer = b"tool_calls"
while b"tool_calls" in answer:
    url = os.environ["OPENAI_BASE_URL"] + "/chat/completions"
    answer = urllib.request.urlopen(urllib.request.Request(url, data=b"{{}}")).read()
"""


def check(folder: Path, extra: str = "pass", **environment: str) -> subprocess.CompletedProcess:
    stub = folder / "ish"
    stub.write_text(STUB.format(python=sys.executable, extra=extra))
    stub.chmod(0o755)
    return subprocess.run(
        [sys.executable, str(SCRIPT), "--ish", str(stub)],
        env={**os.environ, **environment},
        capture_output=True,
        text=True,
        timeout=300,
    )


def test_a_program_that_contacts_only_the_model_passes(tmp_path: Path) -> None:
    done = check(tmp_path)
    assert done.returncode == 0, done.stdout + done.stderr
    assert "ish contacts only its model address" in done.stdout


@pytest.mark.parametrize(
    ("extra", "contact"),
    [
        ('connect(socket.AF_INET, ("203.0.113.5", 443))', "tcp 203.0.113.5 port 443"),
        ('send(socket.AF_INET, ("203.0.113.5", 4318))', "udp 203.0.113.5 port 4318"),
        ('connect(socket.AF_INET, ("127.0.0.1", 9))', "tcp 127.0.0.1 port 9"),
    ],
)
def test_another_ipv4_address_fails(tmp_path: Path, extra: str, contact: str) -> None:
    done = check(tmp_path, extra)
    assert done.returncode == 1, done.stdout + done.stderr
    assert f"ish run: contacted {contact}, which is not its model address" in done.stderr
    assert f"{tmp_path}/ish run --task" in done.stderr


@pytest.mark.parametrize(
    ("extra", "contact"),
    [
        ('connect(socket.AF_INET6, ("2001:db8:5::5", 443))', "tcp 2001:db8:5::5 port 443"),
        ('send(socket.AF_INET6, ("2001:db8:5::5", 4318))', "udp 2001:db8:5::5 port 4318"),
    ],
)
def test_another_ipv6_address_fails_or_cannot_be_reached(tmp_path: Path, extra: str, contact: str) -> None:
    done = check(tmp_path, f"{extra}; print('stub: sent')")
    if "no IPv6 connection can be opened here" in done.stdout:
        # The check itself has tried to connect; the program could not either, and nothing else is wrong with it.
        assert done.returncode == 0, done.stdout + done.stderr
        return
    assert done.returncode == 1, done.stdout + done.stderr
    assert f"ish run: contacted {contact}, which is not its model address" in done.stderr
    assert f"{tmp_path}/ish run --task" in done.stderr


def test_the_failure_names_the_process_that_connected_and_its_parents(tmp_path: Path) -> None:
    child = "import socket; s = socket.socket(); s.settimeout(1); s.connect_ex(('203.0.113.6', 80))"
    done = check(tmp_path, f'subprocess.run([sys.executable, "-c", "{child}"])')
    assert done.returncode == 1, done.stdout + done.stderr
    (line, *_) = [line for line in done.stderr.splitlines() if line.startswith("  by process ")]
    assert "203.0.113.6" in line and ", started by ish" in line


def test_a_process_that_outlives_the_program_is_waited_for(tmp_path: Path) -> None:
    child = "import socket, time; time.sleep(1.5); socket.socket(2, 2).sendto(b'x', ('203.0.113.7', 53))"
    done = check(tmp_path, f'subprocess.Popen([sys.executable, "-c", "{child}"], start_new_session=True)')
    assert done.returncode == 1, done.stdout + done.stderr
    assert "contacted udp 203.0.113.7 port 53" in done.stderr


def lame_unshare(folder: Path, first: str) -> str:
    """A PATH whose `unshare`, if its first option is `first`, gives a namespace without packet sockets."""
    tool = folder / "tools" / "unshare"
    tool.parent.mkdir()
    real = shutil.which("unshare")
    tool.write_text(
        f'#!/bin/sh\ncase "$1" in {first}) ;; *) exec {real} "$@" ;; esac\n'
        'while [ "${1#--}" != "$1" ]; do options="$options $1"; shift; done\n'
        f'exec {real} $options setpriv --bounding-set -net_raw --inh-caps -net_raw "$@"\n'
    )
    tool.chmod(0o755)
    return f"{tool.parent}{os.pathsep}{os.environ['PATH']}"


def test_a_namespace_without_a_packet_socket_leads_to_the_next_way(tmp_path: Path) -> None:
    first, second = gate.ways_into_a_namespace(os.geteuid())
    done = check(tmp_path, PATH=lame_unshare(tmp_path, first[1]))  # sudo has a PATH of its own
    assert done.returncode == 0, done.stdout + done.stderr
    assert f"namespace: {' '.join(second)}\n" in done.stdout


def test_no_usable_namespace_is_never_a_pass(tmp_path: Path) -> None:
    path = lame_unshare(tmp_path, "--*")
    (tmp_path / "tools" / "sudo").write_text("#!/bin/sh\necho 'a password is required' >&2\nexit 1\n")
    (tmp_path / "tools" / "sudo").chmod(0o755)
    done = check(tmp_path, PATH=path)
    assert done.returncode == gate.CANNOT_RUN, done.stdout + done.stderr
    assert "NOT CHECKED" in done.stderr and "Operation not permitted" in done.stderr
    assert "Traceback" not in done.stderr


def test_an_ipv6_connection_without_a_route_is_refused(monkeypatch: pytest.MonkeyPatch) -> None:
    class Socket:
        def __init__(self, *_: object) -> None: ...
        def __exit__(self, *_: object) -> None: ...
        def setblocking(self, _: bool) -> None: ...

        def __enter__(self) -> Socket:
            return self

        def connect_ex(self, _: object) -> int:
            return self.answer

    monkeypatch.setattr(gate.socket, "socket", Socket)
    Socket.answer = gate.errno.ENETUNREACH
    gate.require_no_ipv6()
    for Socket.answer in (0, gate.errno.EINPROGRESS):
        with pytest.raises(gate.CannotRecord, match="IPv6 has no route"):
            gate.require_no_ipv6()

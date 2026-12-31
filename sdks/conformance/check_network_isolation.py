#!/usr/bin/env python3
"""Check that the `ish` binary opens connections to its model address and to nothing else (Linux).

The check starts itself again in a new network namespace. There, every IPv4 and IPv6 address has a route that ends in
the namespace and a packet socket records every packet, so a connection attempt to any host, a DNS query or a telemetry
datagram is seen although nothing answers it. A stub model server listens on the model address; `ish` then runs whole
tasks with tool calls (`ish run` and `ish code run`). Before that, the recorder must catch a TCP and a UDP packet that
the check itself sends to foreign addresses, over IPv4 and over IPv6, and name this process as their sender: a recorder
that sees nothing would pass anything. Where the system has no IPv6, connecting over it must fail; such an attempt
reaches nobody and is not recorded, and the last line of the output says so.

A namespace is used only after this whole set-up worked in it; otherwise the next way to get one is tried.

    cargo build -p ish-cli
    python3 sdks/conformance/check_network_isolation.py --ish target/debug/ish

What it does not cover is listed in sdks/conformance/README.md.

Exit status: 0 only the model address was contacted; 1 another address was, or a run failed; 3 the check could not run
because no way gives a network namespace it can record in (the reasons are printed). It never passes without having
looked.
"""

from __future__ import annotations

import argparse
import contextlib
import errno
import json
import os
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socketserver import TCPServer

INSIDE = "--inside-namespace"
ONLY_SET_UP = "--only-set-up"
CANNOT_RUN = 3
MODEL_HOST = "192.0.2.10"  # TEST-NET-1: an address no machine has
MODEL_PORT = 8123
IPV6_SOURCE = "2001:db8::1"  # the documentation prefix: an address no machine has
RUN_SECONDS = 300


class CannotRecord(Exception):
    """This namespace does not let the check see what is sent in it."""


# --- the namespace ------------------------------------------------------------------------------------


def ways_into_a_namespace(user: int) -> list[list[str]]:
    """The commands that start a program in a network namespace of its own, the preferred one first."""
    as_root, as_user = ["unshare", "--net"], ["unshare", "--user", "--map-root-user", "--net"]
    return [as_root, as_user] if user == 0 else [as_user, ["sudo", "-n", *as_root]]


def enter_namespace(arguments: list[str]) -> int:
    """Run this script again in a network namespace, by the first way in which the whole set-up works.

    A namespace alone is not enough: a system can grant one and still refuse the routes or the packet socket in it.
    """
    script = [sys.executable, str(Path(__file__).resolve()), INSIDE, *arguments]
    refusals = []
    for way in ways_into_a_namespace(os.geteuid()):
        if shutil.which(way[0]) is None:
            refusals.append(f"{way[0]}: not installed")
            continue
        probe = subprocess.run([*way, *script, ONLY_SET_UP], capture_output=True, text=True)
        if probe.returncode == 0:
            print(f"namespace: {' '.join(way)}", flush=True)
            return subprocess.run([*way, *script]).returncode
        refusals.append(f"{' '.join(way)}: {probe.stderr.strip() or f'exit status {probe.returncode}'}")
    print("NOT CHECKED: no way gives a network namespace to record in, so nothing was verified:", file=sys.stderr)
    for refusal in refusals:
        print(f"  {refusal}", file=sys.stderr)
    return CANNOT_RUN


def netlink(kind: int, flags: int, body: bytes) -> None:
    """One rtnetlink request and its acknowledgement."""
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE) as link:
        link.send(struct.pack("=IHHII", 16 + len(body), kind, flags | 0x5, 1, 0) + body)
        _, answer, _, _, _, error = struct.unpack("=IHHIIi", link.recv(65536)[:20])
        if answer != 2 or error:
            raise OSError(-error, f"rtnetlink request {kind}: {os.strerror(-error)}")


def attribute(kind: int, value: bytes) -> bytes:
    data = struct.pack("=HH", 4 + len(value), kind) + value
    return data + b"\0" * (-len(data) % 4)


def add_route(family: int, device: int, *, to: str | None = None, source: str | None = None, local: bool) -> None:
    """Route the address `to`, or every address, to `device`; `local` makes it an address of this namespace."""
    body = attribute(4, struct.pack("=I", device))  # RTA_OIF
    if to:
        body += attribute(1, socket.inet_pton(family, to))  # RTA_DST
    if source:
        body += attribute(7, socket.inet_pton(family, source))  # RTA_PREFSRC
    bits = 0 if to is None else 32 if family == socket.AF_INET else 128
    scope, kind = (254, 2) if local else (253, 1)  # host and RTN_LOCAL, or link and RTN_UNICAST
    # RTM_NEWROUTE, NLM_F_CREATE, in the main table.
    netlink(24, 0x400, struct.pack("=BBBBBBBBI", family, bits, 0, 0, 254, 3, scope, kind, 0) + body)


def bring_up(device: int) -> None:
    netlink(16, 0, struct.pack("=BxHiII", socket.AF_UNSPEC, 0, device, 1, 1))  # RTM_NEWLINK, IFF_UP


def add_sink() -> int:
    """A `dummy` network device, which drops what is sent to it, with an IPv6 address to send from."""
    kind = attribute(18, attribute(1, b"dummy"))  # IFLA_LINKINFO, IFLA_INFO_KIND
    name = attribute(3, b"sink\0")  # IFLA_IFNAME
    netlink(16, 0x600, struct.pack("=BxHiII", socket.AF_UNSPEC, 0, 0, 0, 0) + name + kind)
    sink = socket.if_nametoindex("sink")
    bring_up(sink)
    address = attribute(1, socket.inet_pton(socket.AF_INET6, IPV6_SOURCE))
    # RTM_NEWADDR, IFA_F_NODAD: usable at once.
    netlink(20, 0x600, struct.pack("=BBBBI", socket.AF_INET6, 128, 2, 0, sink) + address)
    return sink


def route_everything_here() -> tuple[bool, bool]:
    """Give every address a route that ends in this namespace: whether IPv6 has one, and whether it is a silent one.

    Where nothing answers, not even with a refusal, the socket of a connection attempt stays open long enough to look
    up its process. Loopback does that for IPv4. For IPv6 it takes a device of its own; without one, every IPv6 address
    is made a local one: an attempt is refused at once, but still recorded.
    """
    for name in ("all", "default", "lo"):
        with contextlib.suppress(OSError):  # no IPv6, or already on: the routes below tell
            Path(f"/proc/sys/net/ipv6/conf/{name}/disable_ipv6").write_text("0")
    with contextlib.suppress(OSError):  # only makes a failing run end sooner
        Path("/proc/sys/net/ipv4/tcp_syn_retries").write_text("1")
    loopback = socket.if_nametoindex("lo")
    bring_up(loopback)
    add_route(socket.AF_INET, loopback, to=MODEL_HOST, local=True)
    add_route(socket.AF_INET, loopback, source=MODEL_HOST, local=False)
    with contextlib.suppress(OSError):
        add_route(socket.AF_INET6, add_sink(), local=False)
        return True, True
    with contextlib.suppress(OSError):
        add_route(socket.AF_INET6, loopback, local=True)
        return True, False
    return False, False


# --- the processes ------------------------------------------------------------------------------------


def describe(pid: int) -> str:
    """The process and the ones that started it, up to this script."""
    text = f"process {pid}"
    with contextlib.suppress(OSError):  # it, or one that started it, has ended
        command = Path(f"/proc/{pid}/cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace").strip()
        text += f" `{command[:200]}`"
        while True:
            # "pid (name) state parent ...": the name can hold spaces and parentheses.
            pid = int(Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[1])
            if pid in (0, 1, os.getpid()):
                break
            text += f", started by {Path(f'/proc/{pid}/comm').read_text().strip()}"
    return text


def process_numbers() -> list[int]:
    return [int(entry.name) for entry in Path("/proc").iterdir() if entry.name.isdigit()]


def others_here() -> list[int]:
    """The other processes in this network namespace."""
    here, others = os.readlink("/proc/self/ns/net"), []
    for pid in process_numbers():
        with contextlib.suppress(OSError):  # ended, or of another user and so not from here
            if pid != os.getpid() and os.readlink(f"/proc/{pid}/ns/net") == here:
                others.append(pid)
    return others


def owners(protocol: str, port: int, target_port: int) -> list[int]:
    """The processes that hold the socket which sends from `port`."""
    sockets = set()
    for table in (protocol, f"{protocol}6"):
        with contextlib.suppress(OSError):  # no IPv6
            for line in Path(f"/proc/net/{table}").read_text().splitlines()[1:]:
                fields = line.split()
                source, target = (int(fields[column].rpartition(":")[2], 16) for column in (1, 2))
                if source == port and (protocol == "udp" or target == target_port):
                    sockets.add(f"socket:[{fields[9]}]")
    found = []
    for pid in process_numbers() if sockets else []:
        with contextlib.suppress(OSError):
            for descriptor in Path(f"/proc/{pid}/fd").iterdir():
                with contextlib.suppress(OSError):
                    if os.readlink(descriptor) in sockets:
                        found.append(pid)
                        break
    return found


# --- the recorder -------------------------------------------------------------------------------------

Contact = tuple[str, str, int]  # protocol, address, port


class Recorder(threading.Thread):
    """Every address and port that something in the namespace sent a first TCP packet or a datagram to, and who did."""

    SENTINEL = ("198.51.100.99", 9)

    def __init__(self) -> None:
        super().__init__(daemon=True)
        self.contacted: dict[Contact, set[str]] = {}
        self.sentinel, self.sentinel_seen = b"", threading.Event()
        self.socket = socket.socket(socket.AF_PACKET, socket.SOCK_DGRAM, socket.htons(3))
        self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)

    def run(self) -> None:
        while True:
            packet, address = self.socket.recvfrom(65536)
            if address[2] != 4:  # PACKET_OUTGOING: each packet on `lo` is also seen coming back in
                continue
            if self.sentinel and packet.endswith(self.sentinel):
                self.sentinel_seen.set()
                continue
            found = self.first_packet(packet, address[1])
            if found:
                contact, port = found
                who = self.contacted.setdefault(contact, set())
                if contact != ("tcp", MODEL_HOST, MODEL_PORT):
                    who.add(self.sender(contact, port))

    @staticmethod
    def sender(contact: Contact, port: int) -> str:
        holders = owners(contact[0], port, contact[2]) if contact[0] in ("tcp", "udp") else []
        if holders:
            return " and ".join(describe(pid) for pid in holders)
        running = "; ".join(describe(pid) for pid in others_here()) or "none"
        return f"a process that closed the socket at once (running at that moment: {running})"

    @staticmethod
    def first_packet(packet: bytes, ethertype: int) -> tuple[Contact, int] | None:
        """Whom the packet contacts and the port it comes from; None for a packet that starts nothing."""
        if ethertype == 0x0800:
            header, protocol = (packet[0] & 15) * 4, packet[9]
            target = socket.inet_ntop(socket.AF_INET, packet[16:20])
        elif ethertype == 0x86DD:
            header, protocol = 40, packet[6]
            target = socket.inet_ntop(socket.AF_INET6, packet[24:40])
            while protocol in (0, 43, 60):  # hop-by-hop, routing and destination options come before the content
                protocol, header = packet[header], header + 8 + packet[header + 1] * 8
        else:
            return None
        if protocol in (1, 58):  # ICMP: a ping; the rest reports on other packets or is the kernel's own
            return (("ping", target, 0), 0) if packet[header] == (8 if protocol == 1 else 128) else None
        if protocol not in (6, 17):
            return (f"protocol {protocol}", target, 0), 0
        source, port = struct.unpack("!HH", packet[header : header + 4])
        if protocol == 17:
            return ("udp", target, port), source
        return (("tcp", target, port), source) if packet[header + 13] & 0x12 == 0x02 else None  # SYN without ACK

    def take(self) -> dict[Contact, set[str]]:
        """What was recorded up to now. A packet sent now is waited for: the ones before it are then recorded too."""
        self.sentinel_seen.clear()
        self.sentinel = secrets.token_bytes(16)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
            sender.sendto(self.sentinel, self.SENTINEL)
        if not self.sentinel_seen.wait(30):
            raise CannotRecord("the recorder did not see the packet that marks the end of a run")
        # SOL_PACKET, PACKET_STATISTICS: the packets that found the recorder's queue full since the last call.
        lost = struct.unpack("=II", self.socket.getsockopt(263, 6, 8))[1]
        if lost:
            raise CannotRecord(f"the recorder lost {lost} packets")
        taken, self.contacted = self.contacted, {}
        return taken


def prove_the_recorder(recorder: Recorder, families: list[tuple[int, str, str, bool]]) -> None:
    """Send one TCP and one UDP packet per family (family, TCP target, UDP target, silent) and require their record."""
    wanted: dict[Contact, bool] = {}
    with contextlib.ExitStack() as probes:
        for family, tcp_target, udp_target, silent in families:
            attempt = probes.enter_context(socket.socket(family, socket.SOCK_STREAM))
            attempt.setblocking(False)
            attempt.connect_ex((tcp_target, 443))
            datagram = probes.enter_context(socket.socket(family, socket.SOCK_DGRAM))
            datagram.sendto(b"x", (udp_target, 53))
            wanted |= {("tcp", tcp_target, 443): silent, ("udp", udp_target, 53): True}
        seen = recorder.take()
    if set(seen) != set(wanted):
        raise CannotRecord(f"the recorder does not see foreign packets: sent {set(wanted)}, recorded {set(seen)}")
    for contact, silent in wanted.items():
        if silent and not any(who.startswith(f"process {os.getpid()} ") for who in seen[contact]):
            raise CannotRecord(f"the recorder does not find who sent {contact}: {seen[contact]}")


def require_no_ipv6() -> None:
    """Without a route, an IPv6 attempt sends no packet to record: it must then be impossible to connect."""
    try:
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as attempt:
            attempt.setblocking(False)
            refused = attempt.connect_ex(("2001:db8::7", 443))
    except OSError as error:  # the system knows no such socket
        refused = error.errno
    if refused in (0, errno.EINPROGRESS):
        raise CannotRecord("IPv6 has no route of this check, and still a connection over it can be opened")


def set_up() -> tuple[Recorder, bool]:
    """The routes and a recorder that is proved to work, and whether it sees IPv6."""
    ipv6, silent = route_everything_here()
    recorder = Recorder()
    recorder.start()
    families = [(socket.AF_INET, "198.51.100.7", "198.51.100.8", True)]
    if ipv6:
        families.append((socket.AF_INET6, "2001:db8::7", "2001:db8::8", silent))
    else:
        require_no_ipv6()
    prove_the_recorder(recorder, families)
    return recorder, ipv6


# --- the stub model and the runs ------------------------------------------------------------------------


class Model(ThreadingHTTPServer):
    address_family = socket.AF_INET
    daemon_threads = True

    def __init__(self) -> None:
        super().__init__((MODEL_HOST, MODEL_PORT), Answer)
        self.script: list[dict] = []
        self.requests = 0

    def server_bind(self) -> None:
        # Not HTTPServer's own, which asks a DNS server for the name of the address.
        TCPServer.server_bind(self)


class Answer(BaseHTTPRequestHandler):
    server: Model

    def do_POST(self) -> None:  # noqa: N802 (the name http.server calls)
        self.rfile.read(int(self.headers.get("content-length", 0)))
        self.server.requests += 1
        delta = self.server.script.pop(0) if self.server.script else {"content": "done"}
        finish = "tool_calls" if "tool_calls" in delta else "stop"
        chunks = [
            {"choices": [{"index": 0, "delta": delta}]},
            {
                "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
                "usage": {"prompt_tokens": 9, "completion_tokens": 2, "total_tokens": 11},
            },
        ]
        body = "".join(f"data: {json.dumps(chunk)}\n\n" for chunk in chunks) + "data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *_: object) -> None:
        pass


def call(name: str, arguments: dict) -> dict:
    function = {"name": name, "arguments": json.dumps(arguments)}
    return {"tool_calls": [{"index": 0, "id": f"call_{name}", "type": "function", "function": function}]}


def runs(ish: Path, folder: Path) -> list[tuple[str, list[str], list[dict]]]:
    endpoint = f"http://{MODEL_HOST}:{MODEL_PORT}/v1"
    edits = [
        call("write", {"path": "a.txt", "content": "one\n"}),
        call("bash", {"command": "cat a.txt"}),
        call("read", {"path": "a.txt"}),
    ]
    code = [str(ish), "code", "run", "do the task", "--workspace", str(folder), "--model", "stub-model"]
    code += ["--base-url", endpoint, "--api-key-env", "STUB_KEY", "--output-format", "json"]
    return [
        ("ish run", [str(ish), "run", "--task", "do it", "--workspace", str(folder), "--model", "m"], edits[2:]),
        ("ish code run", code, edits),
        (
            "ish code run with every optional tool",
            [*code, "--subagents", "--planner", "--skills", "--context-tools", "--trajectory", str(folder / "t.json")],
            edits,
        ),
    ]


def run_to_the_end(command: list[str], folder: Path, environment: dict[str, str], output: Path) -> list[str]:
    """Run the command and wait for every process it started; what went wrong."""
    problems = []
    with output.open("wb") as log:
        try:
            done = subprocess.run(
                command,
                cwd=folder,
                env=environment,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
                timeout=RUN_SECONDS,
            )
            if done.returncode:
                problems.append(f"exit status {done.returncode}")
        except subprocess.TimeoutExpired:
            problems.append(f"still running after {RUN_SECONDS} seconds")
    # A process that outlives `ish` could send something after the check has looked.
    deadline = time.monotonic() + 10
    while (left := others_here()) and time.monotonic() < deadline:
        time.sleep(0.02)
    for pid in left:
        problems.append(f"left {describe(pid)} running")
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGKILL)
    return problems


def inside(ish: Path) -> int:
    recorder, ipv6 = set_up()
    model = Model()
    threading.Thread(target=model.serve_forever, daemon=True).start()
    failures = []
    with tempfile.TemporaryDirectory(prefix="ish-network-") as scratch, tempfile.TemporaryDirectory() as logs:
        folder, output = Path(scratch), Path(logs) / "output"
        environment = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": scratch,
            "STUB_KEY": "stub-key",
            "OPENAI_API_KEY": "stub-key",
            "OPENAI_BASE_URL": f"http://{MODEL_HOST}:{MODEL_PORT}/v1",
        }
        for name, command, script in runs(ish, folder):
            model.script, model.requests = list(script), 0
            problems = run_to_the_end(command, folder, environment, output)
            contacted = recorder.take()
            wanted = len(script) + 1
            if model.requests != wanted:
                problems.append(f"{model.requests} of {wanted} model requests")
            if problems:
                failures.append(f"{name}: {', '.join(problems)}\n{output.read_text(errors='replace')[-2000:]}")
            foreign = sorted(set(contacted) - {("tcp", MODEL_HOST, MODEL_PORT)})
            for contact in foreign:
                protocol, host, port = contact
                failures.append(f"{name}: contacted {protocol} {host} port {port}, which is not its model address")
                failures[-1] += "".join(f"\n  by {who}" for who in sorted(contacted[contact]))
            print(f"{name}: {model.requests} model requests, {len(foreign)} foreign addresses", flush=True)
    for failure in failures:
        print(f"FAIL: {failure}", file=sys.stderr)
    seen = "IPv4 and IPv6 were recorded" if ipv6 else "IPv4 was recorded; no IPv6 connection can be opened here"
    print(f"{'FAILED' if failures else f'ish contacts only its model address ({MODEL_HOST}:{MODEL_PORT})'}; {seen}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--ish", type=Path, required=True, help="the ish binary to check")
    parser.add_argument(INSIDE, action="store_true", help=argparse.SUPPRESS)
    parser.add_argument(ONLY_SET_UP, action="store_true", help=argparse.SUPPRESS)
    options = parser.parse_args()
    if not sys.platform.startswith("linux"):
        print("NOT CHECKED: network namespaces are a Linux feature", file=sys.stderr)
        return CANNOT_RUN
    ish = options.ish.resolve()
    if not os.access(ish, os.X_OK):
        parser.error(f"{ish} is not an executable file")
    if options.inside_namespace:
        try:
            if options.only_set_up:
                set_up()
                return 0
            return inside(ish)
        except (CannotRecord, OSError) as error:
            print(f"FAIL: {error}" if not options.only_set_up else error, file=sys.stderr)
            return 1
    return enter_namespace(["--ish", str(ish)])


if __name__ == "__main__":
    sys.exit(main())

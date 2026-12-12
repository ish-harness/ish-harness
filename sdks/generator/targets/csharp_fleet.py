"""C# emitter for the host classes of two Rust-owned services: AsyncDelegationFleet (ish_ffi_async_jobs_open_fleet_completion)
and AgentHttpServer (ish_ffi_http_server_open_completion).

The C# sources are templates in csharp_templates/; the reserved and fixed handler names come from Spec.fleet and Spec.server
(crates/ish-core/schemas/host-callbacks.json), never from the templates. No protocol behaviour lives here or in the
templates: Rust owns the socket, validates, routes, frames and delivers the webhook; the host keeps only the callbacks.
"""

from __future__ import annotations

from pathlib import Path

from spec import BANNER

TEMPLATES = Path(__file__).resolve().parent / "csharp_templates"

# Public types of these files; the typed-record emitter must not reuse the names.
HOST_NAMES = ["AsyncDelegationFleet", "ApprovalRequiredException", "HttpAgentAdapter", "AgentHttpServer"]


def _read(name: str) -> str:
    return (TEMPLATES / name).read_text(encoding="utf-8").replace("@@BANNER@@", BANNER)


def render(spec):
    """Return {relative path: text}: Fleet.g.cs and Server.g.cs in the core library."""
    fleet = _read("fleet.cs.tmpl")
    srv = spec.server
    server = _read("server.cs.tmpl").replace("@@APPROVAL_KEY@@", srv["approval_key"])
    for role, name in srv["roles"].items():
        server = server.replace("@@" + role.upper() + "@@", name)
    if "@@" in server or "@@" in fleet:
        raise SystemExit("csharp_templates: unresolved @@ placeholder")
    return {"ish/Fleet.g.cs": fleet, "ish/Server.g.cs": server}

#!/usr/bin/env python3
"""Write ``docs/ui-contract.md``: every operation and event of a session a user interface can use, in its SDK, HTTP and
ACP form.

What exists is read from the core, so a new operation, route, method, event kind or error code that the page lacks is an
error, not a gap in the page:

    operations        sdks/conformance/operation-conformance.json (the ``session.*`` names)
    SDK names         sdks/generator/describe/api.json, looked up in the six locks of sdks/generator/api
    HTTP routes       crates/ish-engine/src/http_api/{mod,routes}.rs
    ACP methods       crates/ish-data-plane/src/acp/mod.rs, crates/ish-engine/src/acp/ext.rs; those that are not
                      extensions must be in the vendored list of ACP's own (acp/vendored/meta.json)
    ACP capabilities  crates/ish-data-plane/src/acp/client.rs, crates/ish-engine/src/acp/mod.rs
    events, errors    crates/ish-data-plane/src/acp/contract.json, which a test of the crate keeps equal to the code
    event payloads    crates/ish-core/schemas/operation-schemas.json (``events``)

The order, the groups, the standard ACP method of an operation and the text about a client are below.

    ui_contract.py            write the page
    ui_contract.py --check    write nothing; exit 1 if the page differs from what the core has
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PAGE = ROOT / "docs/ui-contract.md"
SDKS = ("python", "typescript", "go", "csharp", "java", "rust")
SESSION = "/api/sessions/{id}"

# The operations in the order of the page. `close` is not an operation of the operation list: every SDK ends a handle
# the same way.
GROUPS: dict[str, tuple[str, ...]] = {
    "Sessions": (
        "session.start",
        "session.load",
        "session.list",
        "session.search",
        "session.info",
        "session.history",
        "session.set_title",
        "session.fork",
        "session.trajectory",
        "close",
        "session.delete",
    ),
    "Turns": (
        "session.prompt",
        "session.prompt_parts",
        "session.events",
        "session.cancel",
        "session.compact",
    ),
    "Messages that wait": (
        "session.enqueue",
        "session.queue",
        "session.update_queued",
        "session.remove_queued",
        "session.resume_queue",
    ),
    "Answers to what a session asks": (
        "session.answer_permission",
        "session.answer_question",
        "session.answer_plan",
    ),
    "Mode, options, rules, trust and folders": (
        "session.set_mode",
        "session.config",
        "session.set_config",
        "session.rules",
        "session.remove_rule",
        "session.trust",
        "session.set_trust",
        "session.add_folder",
        "session.remove_folder",
    ),
    "Checkpoints and changed files": (
        "session.checkpoints",
        "session.preview_checkpoint",
        "session.restore_checkpoint",
        "session.clear_checkpoint_files",
        "session.changes",
    ),
    "Background jobs": ("session.jobs", "session.job_output", "session.end_job"),
    "Serving": ("session.serve_acp", "session.serve_http"),
}

# Operations that are a part of another one's handle in the SDKs: a client never names them.
PARTS_OF_A_HANDLE = {
    "session.events.advance": "the next event of the stream `events` opens",
    "session.http.address": "the address of the server `serve_http` started",
}

CLOSE = "Close the session: its turn is cancelled, its jobs end. What it stored stays, and it can be loaded again."

# Routes the server answers outside its table of one-operation routes.
CORE_ROUTES = {
    "session.start": ("POST", "/api/sessions"),
    "session.list": ("GET", "/api/sessions"),
    "session.search": ("POST", "/api/sessions/search"),
    "session.prompt": ("POST", f"{SESSION}/prompt"),
    "session.load": ("POST", f"{SESSION}/load"),
    "session.events": ("GET", f"{SESSION}/events"),
    "session.cancel": ("POST", f"{SESSION}/cancel"),
    "session.answer_permission": ("POST", f"{SESSION}/permissions/{{request_id}}"),
    "session.set_mode": ("PUT", f"{SESSION}/mode"),
    "session.config": ("GET", f"{SESSION}/config"),
    "session.set_config": ("PATCH", f"{SESSION}/config"),
    "close": ("DELETE", SESSION),
}
SAME_ROUTE = {
    "session.prompt_parts": f"`POST {SESSION}/prompt`",
    "session.delete": f"`DELETE {SESSION}?stored=true`",
    "session.trajectory": "none",
    "session.serve_acp": "none",
    "session.serve_http": "serves these routes",
}

# The standard ACP method of an operation, by the name of its constant, and what else is to say about the ACP form.
STANDARD = {
    "session.start": (("SESSION_NEW",), ""),
    "session.load": (("SESSION_LOAD", "SESSION_RESUME"), "{0} (replays the history), {1} (does not)"),
    "session.list": (("SESSION_LIST",), ""),
    "session.prompt": (("SESSION_PROMPT",), ""),
    "session.prompt_parts": (("SESSION_PROMPT",), ""),
    "session.events": (("SESSION_UPDATE",), "{0} notifications, and `_ish/session_event`"),
    "session.cancel": (("SESSION_CANCEL",), "{0} (a notification)"),
    "session.answer_permission": (("SESSION_REQUEST_PERMISSION",), "the answer to {0}"),
    "session.answer_question": (("ELICITATION_CREATE",), "the answer to {0}"),
    "session.answer_plan": (("SESSION_REQUEST_PERMISSION",), "the answer to {0}"),
    "session.set_mode": (("SESSION_SET_MODE",), ""),
    "session.config": (
        ("SESSION_NEW", "SESSION_LOAD", "SESSION_RESUME"),
        "`configOptions` in the answer of {0}, {1} and {2}",
    ),
    "session.set_config": (("SESSION_SET_CONFIG_OPTION",), ""),
    "close": (("SESSION_CLOSE",), ""),
    "session.delete": (("SESSION_DELETE",), ""),
}
NO_ACP_FORM = {
    "session.trajectory": "none",
    "session.serve_acp": "serves these methods",
    "session.serve_http": "none",
}

# ACP methods that belong to the connection and not to an operation of a session.
CONNECTION = {
    "INITIALIZE": ("client", "Says what the client can do. The answer names the sign-in methods and, in `_meta.ish`, the extensions."),
    "AUTHENTICATE": ("client", "Checks that the chosen sign-in method has a key."),
    "AUTH_STATUS": ("client", "Whether a key is there and where it comes from. Served by `ish code serve-acp`."),
    "LOGOUT": ("client", "Removes the stored key. Served by `ish code serve-acp`."),
    "AUTH_STATUS_UPDATE": ("ish", "The sign-in state changed. Sent by `ish code serve-acp`."),
    "CANCEL_REQUEST": ("ish", "Takes back a request to the client that was answered elsewhere or ended."),
    "ISH_SESSION_EVENT": ("ish", "One event that has no standard message; see [Events](#events)."),
    "FS_READ_TEXT_FILE": ("ish", "Reads a file through the client, if it can."),
    "FS_WRITE_TEXT_FILE": ("ish", "Writes a file through the client, if it can."),
    "TERMINAL_CREATE": ("ish", "Runs a command in a terminal of the client, if it has them."),
    "TERMINAL_OUTPUT": ("ish", "Reads that terminal."),
    "TERMINAL_WAIT_FOR_EXIT": ("ish", "Waits for its command."),
    "TERMINAL_KILL": ("ish", "Stops its command."),
    "TERMINAL_RELEASE": ("ish", "Gives the terminal back."),
}

# What a client starts a session with: how an ACP client says it.
ACP_START = {
    "mode": "`session/set_mode` after it",
    "cwd": "`cwd`",
    "mcp_servers": "`mcpServers`",
    "interactive": "always on",
    "answer_timeout_seconds": "none",
    "commands": "always on",
    "settings_files": "the server's: `settings_files` of `serve_acp`; `ish code serve-acp` always",
    "additional_folders": "`additionalDirectories`",
    "sandbox": "`session/set_config_option` after it",
}
# The keys of a session's config options: their values, and what else is to say.
CONFIG = {
    "model": ("a name, or one of a list", "The model of the next turn. A list the server or a settings file gives is the choice; else any name."),
    "effort": (
        "one of a list",
        "How much the model reasons. The list has what the current model takes, and all efforts where ish does not know that; "
        "it changes with `model`. An effort that a newly chosen model does not take is replaced, in the same `config_changed`, by "
        "that of the settings files, else the agent's, else `default`.",
    ),
    "planner": ("on or off", "The planning tools. Listed where the agent has them; so are the next two."),
    "subagents": ("on or off", "The tool that gives a task to a subagent."),
    "skills": ("on or off", "The workspace's skills, as commands and for the model."),
    "sandbox": ("one of a list", "What confines the commands of the session, as at the start."),
}

# The members of `clientCapabilities` ish reads: with it, and without it.
CAPABILITIES = {
    "/elicitation/form": (
        "`ask_user` is offered to the model and a question is an `elicitation/create` request.",
        "While only such clients are attached, the model is not offered `ask_user`. A question that is open anyway is an "
        "extension event, and HTTP or an SDK can answer it.",
    ),
    "/plan": (
        "The text of a presented plan is also a `plan_update`.",
        "The text of the plan is in its `session/request_permission` request only.",
    ),
    "/session/compaction": ("A compaction is a `compaction_update`.", "It is an extension event."),
    "/session/notices": (
        "A warning, a wait before a model call is tried again, commands that run without a sandbox, and files of the "
        "workspace that the sandbox cannot keep (Linux without a mount namespace; the text says what helps) are a `notice`.",
        "They are extension events.",
    ),
    "/subagents": (
        "A subagent is a session of its own with `subagent_update`s.",
        "What a subagent says is content of the tool call that runs it.",
    ),
    "/session/configOptions/boolean": (
        "An option that is on or off is a boolean option.",
        "It is a choice of two values.",
    ),
    "/fs/readTextFile": (
        "With `writeTextFile`: files are read and written through the client.",
        "ish reads and writes the files itself.",
    ),
    "/fs/writeTextFile": ("See `readTextFile`; ish wants both.", "ish reads and writes the files itself."),
    "/terminal": (
        "Commands run in terminals of the client.",
        "ish runs them itself and sends their output while they run.",
    ),
    "/auth/terminal": (
        "`initialize` offers a sign-in that runs in a terminal (`ish code serve-acp`).",
        "Only the methods that name a key variable are offered.",
    ),
}

# What the mapping table cannot say: the message belongs to the turn and not to the event.
EVENT_NOTES = {
    "turn_start": "a turn this client did not start with `session/prompt`: `user_message_chunk`",
    "stream_retry": "with the next update when it does not wait (`delay_ms` 0)",
    "turn_end": "the answer of `session/prompt`, for the client that sent it",
    "permission_resolved": "`$/cancel_request` when it was answered elsewhere",
    "question_resolved": "`$/cancel_request` when it was answered elsewhere",
    "plan_resolved": "`$/cancel_request` when it was answered elsewhere",
}

INTRO = """\
<!-- Written by sdks/conformance/ui_contract.py. Do not edit: change the script or the core, and run it. -->

# UI contract

What a user interface can do with a session of ish, and what it is told. There is one core: an SDK, the HTTP routes and
the Agent Client Protocol (ACP) are three ways to the same operations and the same events. This page is written from the
core, and a check fails when it lacks an operation, a route, a method, an event or an error code.

The [turns](session-turns.md), the [stored sessions](session-manage.md) and the [checkpoints](session-checkpoints.md)
have pages with examples.

- **SDK**: the names are Python's. The other five SDKs have the same methods in their own spelling (`set_title`,
  `setTitle`, `SetTitle`), each also as an async call.
- **HTTP**: the routes of `Agent.serve_http` and of `ish-server`, with JSON bodies. A server decides what its clients may
  do: deleting a session, for example, is refused (`forbidden`) unless the server allows it.
- **ACP**: protocol version 1, as `Agent.serve_acp` and `ish code serve-acp` speak it on standard input and output.

## What is standard and what is an extension

A name that begins with `_ish/` is an extension of ish; every other ACP method and update on this page is ACP's own.
**ext** marks the extensions in the tables. `initialize` lists those a server has in `_meta.ish.methods` and
`_meta.ish.notifications`: ask there and not by the version. The members of an extension request are `sessionId` (all
but `_ish/session/search`, which is not about one session) and those of the HTTP path, query and body, and its answer is the body of the HTTP answer.

ACP's own messages carry the whole event in `_meta.ish.event`: its `sequence`, its `kind` and the members ACP has no
place for. A client that ignores `_meta` loses only that.

A member of a request that nothing declares is refused over HTTP, and in an `_ish/...` request, with
`invalid_argument` (`unknown option '<name>'; options are [...]`). ACP's own messages ignore a member they do not
know, as the protocol is extended through `_meta`.
"""

CLIENT = """\
## What a client must handle

**A session that asks.** Three events stop a turn until someone answers: `permission_requested`, `question_requested`
and `plan_presented`. Each has a `request_id`. `permission_resolved`, `question_resolved` and `plan_resolved` say that it
is settled, by whoever it was: another client, the time limit (`answer_timeout_seconds`) or a cancel. Take the request off the
screen then; an answer that comes later changes nothing (HTTP and SDK: `item_not_found`). Over ACP ish sends `$/cancel_request` for a request that was
settled elsewhere. Only a session that is `interactive` asks (every session of an ACP client is); there a request
waits for its answer, so show it also when the session is not in front. The change a request shows for `edit` or `write`
is made against the file on disk, or against the text an ACP client holds where the call is delegated to it: of a new
file where the client's read fails and there is none on disk, and not at all where the read fails for a file on disk or
is not answered within 5 seconds.

**A reload.** A client that comes back needs three things: the events it missed, the state, and what is still open.

- HTTP: `GET /api/sessions/{id}/events` with `Last-Event-ID` or `?after=` goes on after that `sequence`. Sequences have
  no gaps and go on after a restart. A session that is not open is opened by `POST /api/sessions/{id}/load`,
  also a new copy made by a fork.
- SDK: `load_session`, then `events(after_sequence=)`.
- ACP: `session/load` sends the history as updates before it answers; `session/resume` sends none of it, and
  `_ish/session/history` reads it a page at a time. A `session/resume` without `mcpServers` keeps the session's MCP
  servers; an empty list leaves it none.
- `info()` has the state and the open requests; of a session that is not open it has the same folder trust, excluded
  files and command rules, and no open request. An ACP client is asked them again after the answer of the load or the
  resume; after a resume it is also sent the commands, the title, the usage and the task list as they are.
- A turn that ran when the process ended is closed with `turn_end` and the `stop_reason` `interrupted`, and messages
  that waited are held (`reloaded`) until `resume_queue`.

**A cancel.** `cancel` returns at once; the turn is over with its `turn_end` and the `stop_reason` `cancelled` (ACP: the
answer of `session/prompt`). Open requests are settled as cancelled, and messages that wait are held (`cancelled`)
until `resume_queue`. A cancel without a turn does nothing. It also ends a compaction.

**A restore.** After `checkpoint_restored` with a conversation, some earlier events no longer count. `info()` names their
sequences in `hidden`; the history and a load leave them out.

**Events it does not know.** Ignore a `kind`, a member or an ACP `_meta` you do not know: later versions add some.
"""


class ContractError(Exception):
    """The page and the core disagree in a way only a person can settle."""


def read(path: str) -> str:
    return (ROOT / path).read_text(encoding="utf-8")


def between(text: str, start: str, end: str) -> str:
    """The text from `start` to the next `end`; an error when either is gone."""
    begin = text.find(start)
    stop = text.find(end, begin + len(start))
    if begin < 0 or stop < 0:
        raise ContractError(f"the source has no {start!r} .. {end!r} any more: adapt ui_contract.py")
    return text[begin:stop]


def same(what: str, page: set[str], core: set[str]) -> None:
    if page != core:
        raise ContractError(
            f"{what}: the core has {sorted(core - page)} that the page lacks, the page has {sorted(page - core)} "
            "that the core lacks"
        )


def acp_methods() -> dict[str, str]:
    """The name of each constant of the methods, and its method."""
    source = read("crates/ish-data-plane/src/acp/mod.rs")
    methods = dict(re.findall(r'pub const (\w+): &str\s*=\s*"([^"]+)";', source))
    listed = json.loads(read("crates/ish-data-plane/src/acp/vendored/meta.json"))
    acp = {method for part in ("agentMethods", "clientMethods", "protocolMethods") for method in listed[part].values()}
    if unknown := sorted(name for name in methods.values() if not name.startswith("_ish/") and name not in acp):
        raise ContractError(f"neither methods of ACP nor extensions of ish: {unknown}")
    return methods


def extension_requests(methods: dict[str, str]) -> dict[str, str]:
    """Operation -> the ACP request of the table of extension requests."""
    table = between(read("crates/ish-engine/src/acp/ext.rs"), "fn operation(", "_ => return None")
    return {operation: methods[name] for name, operation in re.findall(r'method::(\w+) => "([\w.]+)"', table)}


def http_routes() -> dict[str, tuple[str, str]]:
    """Operation -> (method, path), the fixed routes and those of the table."""
    table = between(read("crates/ish-engine/src/http_api/routes.rs"), "const ROUTES", "\n];")
    found = re.findall(r'route\(\s*"(\w+)",\s*&\[([^\]]*)\],\s*"([\w.]+)"', table)
    if len(found) != len(re.findall(r"\broute\(", table)):
        raise ContractError("a route of routes.rs is written in a form ui_contract.py does not read")
    routes = {
        operation: (method, "/".join([SESSION, *re.findall(r'"([^"]+)"', path)])) for method, path, operation in found
    }
    fixed = between(
        read("crates/ish-engine/src/http_api/mod.rs"), "match (parts.as_slice(), method)", "match routes::find"
    )
    core = set()
    for path, method in re.findall(r'\(\[([^\]]*)\], "(\w+)"\) =>', fixed):
        segments = []
        for segment in filter(None, (part.strip() for part in path.split(","))):
            segments.append(segment.strip('"') if segment.startswith('"') else f"{{{segment}}}")
        core.add(" ".join([method, "/".join(["/api/sessions", *segments])]))
    same("fixed HTTP routes", {" ".join(route) for route in CORE_ROUTES.values()}, core)
    return CORE_ROUTES | routes


def spelled(name: str, sdk: str) -> str:
    words = name.split("_")
    if sdk in ("python", "rust"):
        return name
    capitals = "".join(word[:1].upper() + word[1:] for word in words)
    return capitals if sdk in ("go", "csharp") else words[0] + capitals[len(words[0]) :]


def sdk_name(home: dict[str, str], locks: dict[str, str]) -> str:
    """`Class.method`, after a look for it in the lock of each SDK."""
    owner, method = home["class"], home["method"]
    for sdk, lock in locks.items():
        name = spelled(method, sdk)
        lines = (line for line in lock.splitlines() if re.search(rf"\b{owner}\b", line))
        if not any(re.search(rf"\b{name}\(", line) for line in lines):
            raise ContractError(f"{sdk} has no {owner}.{name}")
    return f"{owner}.{method}"


def row(cells: list[str]) -> str:
    return "| " + " | ".join(cell.replace("|", "\\|") for cell in cells) + " |"


def table(head: list[str], rows: list[list[str]]) -> str:
    return "\n".join([row(head), row(["---"] * len(head)), *map(row, rows)]) + "\n"


def first_sentence(text: str) -> str:
    return re.split(r"(?<=\.)\s", text.strip(), maxsplit=1)[0]


def acp_form(operation: str, methods: dict[str, str], extensions: dict[str, str]) -> str:
    if operation in NO_ACP_FORM:
        return NO_ACP_FORM[operation]
    forms = []
    if operation in STANDARD:
        names, text = STANDARD[operation]
        forms.append((text or "{0}").format(*(f"`{methods[name]}`" for name in names)))
    if operation in extensions:
        method = extensions[operation]
        forms.append(f"`{method}`" + (" **ext**" if method.startswith("_") else ""))
    if not forms:
        raise ContractError(f"{operation} has no ACP form on the page")
    return ", or ".join(forms).replace("`_ish/session_event`", "`_ish/session_event` **ext**")


def operations(methods: dict[str, str]) -> str:
    known = {name for name in json.loads(read("sdks/conformance/operation-conformance.json"))["operations"]}
    listed = {name for names in GROUPS.values() for name in names} - {"close"}
    same("operations", listed | set(PARTS_OF_A_HANDLE), {name for name in known if name.startswith("session.")})
    described = json.loads(read("sdks/generator/describe/api.json"))["operations"]
    locks = {sdk: read(f"sdks/generator/api/{sdk}.txt") for sdk in SDKS}
    extensions, routes = extension_requests(methods), http_routes()
    same("extension requests", set(extensions) & listed, set(extensions))
    same("HTTP routes", set(routes) & (listed | {"close"}), set(routes))

    out = ["## Operations\n"]
    for group, names in GROUPS.items():
        rows = []
        for name in names:
            if name == "close":
                home, what = {"class": "AgentSession", "method": "close"}, CLOSE
            else:
                home, what = described[name]["home"], first_sentence(described[name]["doc"])
            route = routes.get(name)
            http = f"`{' '.join(route)}`" if route else SAME_ROUTE[name]
            rows.append([what, f"`{sdk_name(home, locks)}`", http, acp_form(name, methods, extensions)])
        out += [f"### {group}\n", table(["What it does", "SDK", "HTTP", "ACP"], rows)]
    return "\n".join(out)


def connection(methods: dict[str, str], page: str) -> str:
    rows = []
    for name, (sender, what) in CONNECTION.items():
        method = methods[name]
        rows.append([f"`{method}`" + (" **ext**" if method.startswith("_") else ""), sender, what])
    text = (
        "### The ACP connection\n\n"
        "Signing in has no HTTP or SDK form: a server and a program have their keys from whoever starts them.\n\n"
        + table(["Method", "Sent by", "What it does"], rows)
    )
    missing = {method for method in methods.values() if f"`{method}`" not in page + text}
    if missing:
        raise ContractError(f"ACP methods without a line on the page: {sorted(missing)}")
    return text


def event_form(row_of: dict[str, list[str]], kind: str) -> tuple[str, str]:
    """The ACP form of a kind for any client, and for one that has every capability where it differs."""

    def names(forms: list[str]) -> str:
        shown = " and ".join(name if name == "not sent" else f"`{name}`" for name in forms) or "**ext**"
        return shown.replace("`_ish/session_event`", "`_ish/session_event` **ext**")

    plain, every = names(row_of["live"]), names(row_of["live_with_every_capability"])
    if note := EVENT_NOTES.get(kind):
        plain = f"{plain}; {note}"
    return plain, "" if row_of["live"] == row_of["live_with_every_capability"] else every


def events(contract: dict) -> str:
    schemas = json.loads(read("crates/ish-core/schemas/operation-schemas.json"))["events"]
    names = between(read("crates/ish-data-plane/src/events.rs"), "pub mod kind {", "\n}")
    kinds = re.findall(r'pub const \w+: &str = "(\w+)";', names)
    same("event kinds", set(contract["events"]), set(kinds))
    same("event payloads", set(schemas), set(kinds))
    rows = []
    for kind in kinds:
        schema = schemas[kind]
        required = schema.get("required", [])
        members = ", ".join(
            f"`{name}`" + ("" if name in required else "?") for name in schema.get("properties", {})
        )
        plain, every = event_form(contract["events"][kind], kind)
        # `token` and `thought` have one payload type, which describes the first.
        what = "A piece of the model's reasoning." if kind == "thought" else first_sentence(schema["description"])
        rows.append([f"`{kind}`", what, members or "none", plain, every])
    return (
        "## Events\n\n"
        "An event has `event_id`, `session_id`, `sequence`, `kind`, `payload` and `time_ms`; one of a subagent also has\n"
        "`parent_tool_call_id`. HTTP sends it as a Server-Sent Event with `kind` as its name and `sequence` as its id, an "
        "SDK\ngives it as `CoreEvent`. A member with `?` can be missing.\n\n"
        "A prompt is a list of `PromptPart`, told apart by `type`: `text`, `image` (with an optional `uri`), `resource_link`\n"
        "and `resource`. A session takes the parts it tells (in `turn_start`, `queue_changed` and `checkpoint_restored`) and\n"
        "refuses another kind with `invalid_request`, and a member a kind does not have with `invalid_argument`. A later\n"
        "version may tell kinds of its own.\n\n"
        "The ACP columns name the update of `session/update`, or the request to the client. **ext** is an event without a\n"
        "standard message: during a turn it comes with the next update, in `_meta.ish.ext`, and else as a\n"
        "`_ish/session_event` notification. In the history a request is shown as a `tool_call_update`.\n\n"
        + table(["Event", "What happened", "Payload", "ACP", "ACP, client with the capability"], rows)
        + "\n"
        + sandbox_values(schemas["sandbox_state"])
    )


def sandbox_values(schema: dict) -> str:
    """The values of `sandbox_state`, which a client shows in words of its own."""
    rows = []
    for name, member in schema["properties"].items():
        if values := member.get("enum"):
            rows.append([f"`{name}`", ", ".join(f"`{value}`" for value in values), member["description"]])
    return (
        "### What confines the commands\n\n"
        "`sandbox_state` says it for the session, with the values below. The option `sandbox` of a session has the value of\n"
        "`mode`. An agent whose Sandbox is a container or the application's own has that one value only, and its commands\n"
        "and file tools never go through the client.\n\n"
        + table(["Member", "Values", "What they mean"], rows)
    )


def capabilities() -> str:
    source = between(read("crates/ish-data-plane/src/acp/client.rs"), "fn from_acp", "\n    }\n")
    handshake = between(read("crates/ish-engine/src/acp/mod.rs"), "fn initialize(", "Ok(mapping::initialize_result")
    core = set(re.findall(r'(?:flag|has)\("(/[\w/]+)"\)', source + handshake))
    same("client capabilities", set(CAPABILITIES), core)
    rows = [[f"`{name[1:].replace('/', '.')}`", *texts] for name, texts in CAPABILITIES.items()]
    return (
        "### A client without a capability\n\n"
        "A client can have none of these: ish sends it no request or update that belongs to a capability it did not name.\n"
        "They are members of `clientCapabilities` in `initialize`.\n\n" + table(["Capability", "With it", "Without it"], rows)
    )


def options() -> str:
    schemas = json.loads(read("crates/ish-core/schemas/operation-schemas.json"))["operations"]
    start = schemas["session.start"]["request_schema"]["properties"]["options"]["properties"]
    load = schemas["session.load"]["request_schema"]["properties"]
    same("start options", set(ACP_START), set(start))
    if missing := sorted(set(start) - set(load) - {"mode"}):
        raise ContractError(f"a load does not take the start options {missing}")
    rows = [[f"`{name}`", first_sentence(start[name]["description"]), acp] for name, acp in ACP_START.items()]
    keys = between(read("crates/ish-engine/src/session/in_force.rs"), "const OF_SETTINGS", "];")
    same("config options", set(CONFIG), set(re.findall(r'"(\w+)"', keys)))
    return (
        "## Start options\n\n"
        "`Agent.start_session` takes them by name, `POST /api/sessions` as members of `options`, and an ACP client in\n"
        "`session/new`. A load takes all but `mode`; what it leaves out stays as it was stored. Over HTTP a server refuses\n"
        "what it does not allow its clients (`forbidden`), such as a folder without `allow_session_cwd`.\n\n"
        + table(["Option", "What it does", "ACP"], rows)
        + "\n## Config options\n\n"
        "`config` lists those a session has, each with its value and the allowed ones, and `set_config` changes one for the\n"
        "next turn. `config_changed` has the whole list again: read it there, since one option can change another's values.\n\n"
        + table(["Key", "Values", "What it does"], [[f"`{key}`", *texts] for key, texts in CONFIG.items()])
    )


def errors(contract: dict) -> str:
    rows = [[f"`{error['code']}`", str(error["http"]), str(error["json_rpc"])] for error in contract["errors"]]
    return (
        "## Errors\n\n"
        "An operation that is refused has one of these codes: in the error of the SDK, in the `code` of the HTTP\n"
        "answer and in the `data` of the JSON-RPC error. Go by the code and not by the number or the text.\n\n"
        + table(["Code", "HTTP status", "JSON-RPC code"], rows)
    )


def page() -> str:
    methods = acp_methods()
    contract = json.loads(read("crates/ish-data-plane/src/acp/contract.json"))
    body = "\n".join([INTRO, operations(methods)])
    return "\n".join(
        [body, connection(methods, body), options(), events(contract), CLIENT, capabilities(), errors(contract)]
    )


def main() -> int:
    try:
        text = page()
    except ContractError as error:
        print(f"ui_contract.py: {error}", file=sys.stderr)
        return 1
    if "--check" in sys.argv[1:]:
        if not PAGE.exists() or PAGE.read_text(encoding="utf-8") != text:
            print("docs/ui-contract.md is not what the core has: run sdks/conformance/ui_contract.py", file=sys.stderr)
            return 1
        print("docs/ui-contract.md is up to date")
        return 0
    PAGE.write_text(text, encoding="utf-8")
    print("wrote docs/ui-contract.md")
    return 0


if __name__ == "__main__":
    sys.exit(main())

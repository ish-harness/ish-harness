"""TypeScript emitter: the native binding module (sdks/typescript/src/generated/native.ts), the public SDK module
(sdks/typescript/src/index.ts) and its glue modules (sdks/typescript/src/glue/); the last two are rendered by
targets/typescript_sdk.py from the operation schemas, targets/typescript_spec/ and targets/typescript_templates/.

It replaces the former napi addon (crates/ish-node). Every export only marshals to a libish_core C ABI entry point
through the hand-written koffi kernel (sdks/typescript/src/kernel.ts); portable behaviour stays in Rust. The entry
points, their parameter roles and the ABI minor come from sdks/c/include/ish.h and sdks/c/abi/operations.json (the
generator fails when an entry point is missing from ish.h or its parameter count differs).
"""

from __future__ import annotations

import re

from spec import BANNER, ROOT

from . import native_library, typescript_sdk

NAME = "typescript"
OUT = ROOT / "sdks/typescript/src"
OWNED_DIRS = ["generated", "glue"]

C_DECL = {"payload": "const char *p", "notify": "IshNotify *n",
          "user": "intptr_t u", "token": "intptr_t t", "timeout": "uint32_t d", "mask": "uint32_t m"}
# C parameters each role stands for (the header spells a callback and its release function separately).
ENTRIES = {
    "run": ("ish_ffi_agent_run_completion_v2", ["payload", "notify", "user", "token", "timeout", "mask"]),
    "graph": ("ish_ffi_workflow_graph_run_completion", ["payload", "notify", "user", "token", "timeout"]),
    "sequence": ("ish_ffi_workflow_sequence_run_completion", ["payload", "notify", "user", "token", "timeout"]),
    "step": ("ish_ffi_workflow_callback_step_run_completion", ["payload", "notify", "user", "token", "timeout"]),
    "effect": ("ish_ffi_transactional_side_effect_run_completion", ["payload", "notify", "user", "token", "timeout"]),
    "open": ("ish_ffi_persistence_open_connector_completion", ["payload", "notify", "user", "timeout"]),
    "fleet": ("ish_ffi_async_jobs_open_fleet_completion", ["payload", "notify", "user", "timeout"]),
    "http": ("ish_ffi_http_server_open_completion", ["payload", "notify", "user", "timeout"]),
    "callback": ("ish_ffi_host_callback_open_completion", ["payload", "notify", "user", "timeout"]),
    "handlers": ("ish_ffi_call_with_completion_handlers", ["payload", "notify", "user", "token"]),
}

# Entries whose export returns the response envelope itself (the SDK parses it), as the napi addon did.
RAW: set[str] = set()

TEXT = "string | Promise<string>"
# role -> (parameter name, TypeScript type, handler key)
ROLES = {
    "request": ("requestJson", "string", None),
    "tool": ("toolCallback", f"(invocationJson: string) => {TEXT}", "tool"),
    "model": ("modelCallback", f"(requestJson: string) => {TEXT}", "model"),
    "policy": ("policyCallback", f"(requestJson: string) => {TEXT}", "policy_async"),
    "lifecycle": ("lifecycleCallback", f"(requestJson: string) => {TEXT}", "lifecycle"),
    "signal": ("signal", "AbortSignal", None),
}
# (exported name, parameter roles; a trailing ? is `T | undefined` (signal: optional parameter)). A streamed run is one
# of these runs with `stream_handle` in its request (Rust's pull stream, agent.stream.*); see the bridged functions for
# the synchronous one.
AGENT_FUNCTIONS = [
    ("runAgentJson", ["request", "tool", "signal?"]),
    ("runAgentJsonWithLifecycle", ["request", "tool", "lifecycle", "signal?"]),
    ("runAgentJsonWithCallbacks", ["request", "tool", "policy?", "lifecycle?", "signal?"]),
    ("runAgentJsonWithModelCallback", ["request", "model", "tool?", "policy?", "lifecycle?", "signal?"]),
]


def check_header(header_text: str) -> None:
    text = re.sub(r"/\*.*?\*/", "", header_text, flags=re.S)
    for key, (name, roles) in ENTRIES.items():
        m = re.search(rf"\b{name}\s*\((.*?)\)\s*;", text, flags=re.S)
        if not m:
            raise SystemExit(f"typescript target: {name} is not declared in ish.h")
        declared = len([p for p in m.group(1).split(",") if p.strip()])
        if declared != len(roles):
            raise SystemExit(f"typescript target: {name} has {declared} C parameters, the target binds {len(roles)} ({key})")


def proto(name: str, roles: list[str]) -> str:
    return f"void *{name}({', '.join(C_DECL[r] for r in roles)})"


def agent_function(name, roles) -> tuple[str, str, str]:
    """(interface member, implementation, ...) for one agent run function."""
    params, handlers = [], []
    signal = False
    for role in roles:
        optional = role.endswith("?")
        role = role.rstrip("?")
        pname, ptype, key = ROLES[role]
        if role == "signal":
            params.append((f"{pname}?", ptype))
            signal = True
        else:
            params.append((pname, f"({ptype}) | undefined" if optional else ptype))
            if key:
                handlers.append(f"{key}: {pname}")
    sig = ", ".join(f"{n}: {t}" for n, t in params)
    handler_obj = "{ " + ", ".join(handlers) + " }" if handlers else "{}"
    body = f"kernel().runAsync(ENTRIES.run, requestJson, {handler_obj}{', signal' if signal else ''})"
    return f"  {name}({sig}): Promise<string>;", f"  {name}: ({sig}) => {body},", name


def render(spec) -> dict[str, str]:
    check_header(spec.header_text)
    minor = spec.ops_doc["abi_version"]["minor"]
    members, impls = [], []

    def add(member, impl):
        members.append(member)
        impls.append(impl)

    add("  abiVersion(): number;", "  abiVersion: () => kernel().version,")
    add("  invokeJson(operation: string, payloadJson: string): string;",
        "  invokeJson: (operation, payloadJson) => kernel().call(operation, payloadJson),")
    add("  createCancellationToken(): bigint;", "  createCancellationToken: () => kernel().newToken(),")
    # A call under a fresh cancellation token id that the AbortSignal cancels (an operation's `cancellation_token`).
    add("  withCancellation<T>(signal: AbortSignal | undefined, call: (token: bigint) => Promise<T>): Promise<T>;",
        "  withCancellation: (signal, call) => kernel().guarded(signal, call),")
    add("  cancelCancellationToken(token: bigint): void;", "  cancelCancellationToken: (token) => kernel().cancelToken(token),")
    add("  freeCancellationToken(token: bigint): void;", "  freeCancellationToken: (token) => kernel().freeToken(token),")
    add(f"  invokeJsonWithStorageCallback(operation: string, payloadJson: string, storageHandle: string,\n"
        f"    syncCallback: (requestJson: string) => string | Promise<string>): string;",
        "  invokeJsonWithStorageCallback: (operation, payloadJson, storageHandle, syncCallback) =>\n"
        "    kernel().callWithStorage(operation, payloadJson, storageHandle, syncCallback),")
    add(f"  createStorageConnector(optionsJson: string, asyncCallback: (requestJson: string) => Promise<string>): string;",
        "  createStorageConnector: (optionsJson, asyncCallback) => kernel().openStorage(ENTRIES.open, optionsJson, asyncCallback),")
    # Workflow and side-effect entry points.
    add("  runWorkflowGraphJson(requestJson: string, callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>,\n"
        "    signal?: AbortSignal): Promise<string>;",
        "  runWorkflowGraphJson: (requestJson, callback, signal) =>\n"
        "    kernel().runAsync(ENTRIES.graph, requestJson, { tool: callback }, signal),")
    # The async fleet: its job handler outlives the call and runs on this thread's event loop; operations that wait for
    # jobs (drain, close) run off this thread so the handlers can settle.
    add("  openAsyncFleet(optionsJson: string,\n"
        "    callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>): string;",
        "  openAsyncFleet: (optionsJson, callback) => kernel().openRetained(ENTRIES.fleet, optionsJson, { tool: callback }),")
    add("  invokeJsonAsync(operation: string, payloadJson: string): Promise<string>;",
        "  invokeJsonAsync: (operation, payloadJson) => kernel().callAsync(operation, payloadJson),")
    add("  runWorkflowCallbackStepJson(requestJson: string, callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>,\n"
        "    signal?: AbortSignal): Promise<string>;",
        "  runWorkflowCallbackStepJson: (requestJson, callback, signal) =>\n"
        "    kernel().runAsync(ENTRIES.step, requestJson, { tool: callback }, signal),")
    add("  runTransactionalSideEffectJson(requestJson: string, callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>,\n"
        "    signal?: AbortSignal): Promise<string>;",
        "  runTransactionalSideEffectJson: (requestJson, callback, signal) =>\n"
        "    kernel().runAsync(ENTRIES.effect, requestJson, { tool: callback }, signal),")
    # A host-handler operation (mcp.server.handle, a2a.message.send, acp.serve_rpc): every named handler is requested as
    # {"name", "arguments"}.
    add("  callWithHandlersJson(requestJson: string, callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>,\n"
        "    signal?: AbortSignal): Promise<string>;",
        "  callWithHandlersJson: (requestJson, callback, signal) =>\n"
        "    kernel().runAsync(ENTRIES.handlers, requestJson, { tool: callback }, signal),")
    # The blocking form of each tool-shaped completion entry point: a Rust pump runs it and serves its handler requests
    # on this thread (a pending promise is rejected: async_handler_in_sync_call). `token` cancels it.
    # `connector` routes the requests of a host storage connector (its handle and handler) to the same thread.
    tool_sync = "callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>, token?: bigint, connector?: Handlers"
    for member, entry in (("runWorkflowGraphSync", "graph"), ("runWorkflowSequenceSync", "sequence"),
                          ("runWorkflowCallbackStepSync", "step"), ("runTransactionalSideEffectSync", "effect"),
                          ("callWithHandlersSync", "handlers")):
        add(f"  {member}(requestJson: string, {tool_sync}): string;",
            f"  {member}: (requestJson, callback, token, connector) =>\n"
            f"    kernel().runBridged(ENTRIES.{entry}, requestJson, {{ ...connector, tool: callback }}, token),")
    add("  runWorkflowSequenceJson(requestJson: string, callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>,\n"
        "    signal?: AbortSignal): Promise<string>;",
        "  runWorkflowSequenceJson: (requestJson, callback, signal) =>\n"
        "    kernel().runAsync(ENTRIES.sequence, requestJson, { tool: callback }, signal),")
    # One agent run with every host handler of the run (tool, model, draft model, policy, lifecycle), asynchronously.
    add("  runAgentAsync(requestJson: string, handlers: Handlers, signal?: AbortSignal): Promise<string>;",
        "  runAgentAsync: (requestJson, handlers, signal) => kernel().runAsync(ENTRIES.run, requestJson, handlers, signal),")
    # The agent HTTP server: Rust owns the socket and calls the adapter's handlers ({"name", "arguments"}) on this thread's
    # event loop from http_server.start until its "__ish_http_server_closed" notice.
    add("  openHttpServer(optionsJson: string,\n"
        "    callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>): string;",
        "  openHttpServer: (optionsJson, callback) => kernel().openRetained(ENTRIES.http, optionsJson, { tool: callback }),")
    # A host callback a Rust handle keeps (ish_ffi_host_callback_open): its requests ({"name", "arguments"}) are served on
    # this thread's event loop, and on the blocked thread of a blocking call on the owner handle (the pump routes them).
    add("  openHostCallback(optionsJson: string,\n"
        "    callback: (invocationJson: string, signal?: AbortSignal) => string | Promise<string>, owner: string): string;",
        "  openHostCallback: (optionsJson, callback, owner) => kernel().openRetained(ENTRIES.callback, optionsJson, { tool: callback, handle: owner }),")
    for name, roles in AGENT_FUNCTIONS:
        member, impl, _ = agent_function(name, roles)
        add(member, impl)
    # A blocking run (Agent.run, IshClient.runWithPolicy) and the events of a blocking stream (Agent.stream), each through a
    # Rust pump that serves the run's tool, model, policy and lifecycle callbacks on the blocked thread.
    add("  runAgentSync(requestJson: string, handlers: Handlers, token: bigint | undefined): string;",
        "  runAgentSync: (requestJson, handlers, token) => kernel().runBridged(ENTRIES.run, requestJson, handlers, token),")
    add("  streamAgentEvents(requestJson: string, handlers: Handlers, token: bigint | undefined): Generator<string, string>;",
        "  streamAgentEvents: (requestJson, handlers, token) => kernel().bridged(ENTRIES.run, requestJson, handlers, token),")
    # The partial output of a streaming host-model request (ModelChunks.send): one chunk to ish_ffi_callback_chunk.
    add("  callbackChunk(request: bigint | number | string, text: string): void;",
        "  callbackChunk: (request, text) => kernel().chunk(request, text),")

    entries = ",\n".join(f'  {k}: {{ proto: "{proto(n, r)}", args: {r!r}{", raw: true" if k in RAW else ""} }}'
                         .replace("'", '"') for k, (n, r) in ENTRIES.items())
    text = f"""{BANNER}
// Marshals every export to a libish_core C ABI entry point through the koffi kernel. Portable behaviour is Rust's.
import {{ kernel, type Entry, type Handlers }} from "../kernel.js";

export {{ ABI_MINOR }} from "./library.js";

const ENTRIES = {{
{entries},
}} as const satisfies Record<string, Entry>;

/** The native binding the TypeScript SDK uses; every member forwards to the C ABI. */
export interface NativeAgentAddon {{
{chr(10).join(members)}
}}

export const nativeAddon: NativeAgentAddon = {{
{chr(10).join(impls)}
}};
"""
    return {"generated/native.ts": text, "generated/library.ts": native_library.typescript(BANNER, spec.abi_major, minor),
            "generated/ffi.ts": native_library.typescript_ffi(BANNER, spec.header_text), **typescript_sdk.render(spec)}

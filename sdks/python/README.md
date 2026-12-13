# ish-harness: Python SDK for the Isolated State Harness

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/LICENSE)
[![Python](https://img.shields.io/badge/Python-3.11%2B-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/pyproject.toml)
[![Core](https://img.shields.io/badge/Core-Rust%20C%20ABI-blue.svg)](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-core)
[![Status](https://img.shields.io/badge/Status-Beta-green.svg)](https://github.com/ish-harness/ish-harness)

Idiomatic Python APIs for agents, durable workflows, context, persistence, and protocol integrations. Everything runs on the shared ISH Rust core, which the SDK calls through its C ABI with ctypes.

## Contents

- [Install](#install)
- [Quick start](#quick-start)
- [Why ISH?](#why-ish)
- [Features](#features)
- [Optional control plane](#optional-control-plane)
- [Low-level core APIs](#low-level-core-apis)
- [Reference](#reference)
- [Upgrading from 0.1.2: renamed and removed names](https://ish-harness.github.io/docs/changelog)
- [Documentation and links](#documentation-and-links)

## Install

```bash
pip install ish-harness
# or with uv
uv add ish-harness
```

These registry commands work once a release is published to PyPI. Until then, install from a source checkout (see [Building from source](#building-from-source)).

Requirements:

- Python 3.11 or newer.
- No third-party runtime dependencies and no compiled extension module.
- Platform wheels bundle the Rust core library (`libish_core`).

## Quick start

A plain function or an `@tool` function becomes a tool; the agent runs the model/tool loop in Rust.

```python
import asyncio
from ish import Agent, AgentRequest, tool


def get_weather(city: str, days: int = 3) -> str:
    """Get weather for a city."""
    return f"{city}: sunny for {days} days"


@tool
async def calculate_discount(price: float, discount_percent: float) -> float:
    """Calculate discounted total price."""
    return price * (1.0 - (discount_percent / 100.0))


agent = Agent(request=AgentRequest(
    agent_name="pricing_assistant",
    model="gpt-4o-mini",
    instructions="You are a pricing assistant that computes accurate figures.",
    tools=[calculate_discount, get_weather],
))


async def main():
    result = await agent.run_async("What is the final price for a $240 item at 15% off?")
    print(result.content)


asyncio.run(main())
```

`Agent` and `IshClient` have the same calls, each with a blocking form (the bare name) and an asynchronous form
(`_async`), as in every SDK: `run`; `stream` (an `AgentStream`) and `stream_async` (an `AsyncAgentStream`) and `stream_to(on_event)` (a callback, returning
the result); the same two as server-sent-event frames, `stream_sse` (an `SseStream`) and `stream_sse_to`; and
`run_with_policy` / `stream_with_policy`. An `Agent` call takes a prompt; an `IshClient` call takes an
`AgentRequest`. Every call takes `cancellation=`.

A policy callback returns `True`/`False`, a `PolicyDecision` or an awaitable of either.

A blocking call needs synchronous host handlers: tools, workflows, subagents, models, policy, lifecycle and persistence
hooks. A handler that answers with an awaitable ends the call with `AsyncHandlerInSyncCallError` (code
`async_handler_in_sync_call`); use the `_async` form for `async def` handlers. A blocking call made on a thread
running an asyncio event loop raises `BlockingCallInAsyncContextError` (code `blocking_call_in_async_context`).

```python
from ish import Agent, AgentRequest

agent = Agent(request=AgentRequest(model="gpt-4o-mini"))
result = agent.run("What is 15% off $240?")  # blocking, from synchronous code
for event in agent.stream("Explain event loops"):
    print(event.event_type)
```

Tools, workflows and subagents register as constructor lists, one at a time or as lists, on an `Agent` and on an
`AgentRequest` alike: `add_tool`, `add_tools`, `add_workflow`, `add_workflows`, `add_subagent` and `add_subagents`
each return the object they were called on.

```python
from ish import AgentRequest, IshClient, tool


@tool
def lookup_price(item: str) -> float:
    """Look up an item's list price."""
    return 240.0


request = AgentRequest(user_prompt="What is 15% off the lamp?", model="gpt-4o-mini").add_tools([lookup_price])
result = IshClient().stream_to(request, lambda event: print(event.event_type))
```

For an OpenAI-compatible model endpoint, configure the model in your application and pass credentials through the environment.

## Why ISH?

ISH separates autonomous agents from deterministic application workflows. Agents choose tool calls from model output; `DurableWorkflow` provides Rust-evaluated routing when an application needs explicit control flow.

| Capability | Traditional frameworks | ISH Harness |
| :--- | :--- | :--- |
| Execution loop | — | Rust-owned model/tool loop; agents are not forced into workflow graphs. |
| Subagent context | — | Isolated by default, with explicit context forwarding and shared-context tools when requested. |
| Telemetry | Heavy external SaaS dependencies (e.g. LangSmith). | Embedded SQLite WAL (`traces`, `spans`, `snapshots`, `memories`) out of the box. |
| Approval gates | Complex external state serializers. | Native state snapshots (`requires_approval=True`). |
| Web server | Heavy third-party frameworks (FastAPI, Starlette). | Zero-dependency native HTTP and SSE server on `asyncio.start_server`. |
| Runtime dependencies | — | No third-party Python packages; platform wheels bundle `libish_core`, loaded with ctypes, which provides shared agent behavior. |

## Features

### Tools and schema inference

A plain function, `tool(fn)`, or a bare `@tool` infers the tool from the function:

- **Name**: the function name.
- **Description**: the docstring, else `tool: <name>`.
- **Parameters schema**: from the signature (see the table below).
- **Required**: parameters without a default; non-`None` defaults become `default`.
- **Secrets**: a parameter whose name contains `token`, `secret`, `key`, `password`, `auth` or `credential` is marked `x-ish-secret-input`.

| Python annotation | Supported |
| :--- | :--- |
| `str`, `int`, `float`, `bool` | yes |
| `Literal[...]` | yes |
| `Optional` / unions | yes |
| `list[...]`, `dict` | yes |
| no annotation | treated as a string |

Python only reads these facts off the function. The rules are Rust's `tool.schema_from_signature` operation, shared by every SDK. Explicit `name=`, `description=` and `parameters=` always win.

```python
from ish import tool


def get_weather(city: str, days: int = 3) -> str:
    """Get weather for a city."""
    return f"{city}: sunny for {days} days"


weather = tool(get_weather)
print(weather.name)               # get_weather
print(weather.description)        # Get weather for a city.
print(weather.parameters)
# {'properties': {'city': {'type': 'string'}, 'days': {'default': 3, 'type': 'integer'}},
#  'required': ['city'], 'type': 'object'}
```

### Sandboxed filesystem and execution

`filesystem_tools(root_dir=...)` returns the 8 built-in filesystem tools, bounded to a root directory:

- `read_file`, `write_file`, `edit_file`, `delete`
- `ls`, `glob`, `grep`
- `execute`

Their names, schemas, descriptions, and operation mappings come from the shared Rust catalog used by the other SDKs. `WebTools().agent_tools()` (the `fetch_page` tool) and `CodeEvaluator().agent_tools()` (the `eval_code` tool) are the same Rust-run tools in every SDK.

```python
from ish import Agent, AgentRequest, CodeEvaluator, filesystem_tools

workspace = filesystem_tools(root_dir=".")  # a SandboxToolSet: its `.tools` are the filesystem tools
agent = Agent(request=AgentRequest(
    agent_name="developer",
    model="gpt-4o-mini",
    tools=[
        *workspace.tools,
        *CodeEvaluator().agent_tools(),  # Rust-run deterministic evaluator for quick calculations and data transforms
    ],
))
```

How execution is bounded:

- File operations enforce the root boundary.
- `execute` uses the root as the command's working directory and applies the shared Rust timeout/resource-limit runner.
- `ProcessSandbox` uses Rust-owned best-effort defaults of 15 CPU seconds and 512 MiB. Explicit limits fail closed if unsupported; zero disables a limit.
- Working-directory selection alone is not OS-level filesystem or network isolation.

For kernel isolation, use `KernelSandbox` when the host supports it:

- Rust detects the host `sandbox-exec` or `bwrap` backend and builds the restricted command invocation.
- It refuses unrestricted fallback when isolation is unavailable.
- The `network` option controls network access; when omitted, kernel-isolated execution disables network access.

Shell processes do not directly inherit arbitrary application variables. ISH preserves only ordinary process lookup, locale, and temporary-directory settings. This reduces ambient credential exposure but does not isolate shell access to host files or other resources.

Do not run untrusted model-generated commands on a credentialed host.

### Context-window limits and offloading

Pass `context_window_tokens` to `Agent` when the model endpoint has a known context limit. ISH calibrates a conservative estimate of the serialized conversation from provider-reported prompt usage. It archives older history before the next model request when the remaining budget is low.

Completion budget reserved:

- the model wrapper's `max_output_tokens`, if it exposes one;
- otherwise 20% of the context window plus a safety margin.

The default `None` leaves current compaction behavior unchanged.

```python
from ish import Agent, AgentRequest

agent = Agent(request=AgentRequest(
    model="gpt-4o-mini",
    context_window_tokens=32_000,
    context_offload=True,
))
```

`context_offload` is applied by the shared Rust runner and is available across all six SDKs:

| Value | Effect |
| :--- | :--- |
| `True` | shared defaults |
| integer | byte threshold |
| dict with `max_bytes`, `offload_dir`, `preview_chars` | customized shared policy |

For direct use of the Rust artifact operation exposed by the other SDKs, call `ContextOffloader().offload(output, max_bytes=..., directory=..., entity_name=..., span_id=..., preview_chars=...)`. It returns `None` when the output fits, and a bounded preview with a file reference when the output is offloaded.

### Lifecycle callbacks

Pass `lifecycle` to `Agent` to use the shared Rust lifecycle contract:

- The callback receives a dictionary with `event`, `context`, and optional `chunk`.
- Return an updated context dictionary to apply mutations.
- Awaitable callbacks run on the agent's captured event loop.
- `model_chunk` is best effort: its return value and callback errors are ignored. Awaitable callbacks are scheduled without waiting when the agent has a captured event loop.

This is the shared lifecycle callback API. Python does not add a separate interceptor registry or agent-level permission interceptor.

```python
from ish import Agent, AgentRequest, tool


@tool
def my_tool(value: str) -> str:
    """Echo a value."""
    return value


async def lifecycle(request):
    if request["event"] == "before_tool":
        context = request["context"]
        context["metadata"]["reviewed"] = True
        return context


agent = Agent(request=AgentRequest(model="gpt-4o-mini", tools=[my_tool], lifecycle=lifecycle))
```

### Dialogue, context, and memory

These stores serve different lifetimes:

| Store | Holds | Persisted when |
| :--- | :--- | :--- |
| Agent conversation | dialogue messages | you configure a `PersistenceStore` (or one from `open_storage_connector`) and pass the same stable `session_id` on later runs |
| `ContextStore` | task working state | persistence and a non-empty namespace are supplied (otherwise in-memory) |
| `MemoryStore` | searchable information shared across sessions | persistence and a non-empty namespace are supplied (otherwise in-memory) |

```python
from ish import ContextStore, MemoryStore, PersistenceStore

store = PersistenceStore(path="agent-state.db")
context = ContextStore(persistence=store, namespace="tenant-42")
memory = MemoryStore(persistence=store, namespace="user-17", default_scope="profile")
context.set("current_task", {"status": "reviewing"})
memory.store("preferred_style", "concise", scope="profile")
```

Recreate either store with the same persistence backend and namespace to load its portable JSON context entries or scoped memories. Opaque non-JSON values held by Python `ContextStore` are host-local and are not restored across processes.

### Scoped memory and skills

Keep scoped memories available during the current process and load domain skills on demand:

```python
from ish import Agent, AgentRequest, MemoryStore, SkillCatalog

# In-memory scoped memory backed by Rust
memory = MemoryStore()

# Progressive disclosure skills (agentskills.io standard)
skills = SkillCatalog()
skills.add_search_path(path="./skills")

agent = Agent(request=AgentRequest(
    agent_name="lead_engineer",
    model="gpt-4o-mini",
    instructions=memory.get_system_prompt_block(),
    tools=[*memory.agent_tools(), *skills.agent_tools()],
    skill_catalog_handle=skills.handle,
))
```

`MemoryStore.recall_formatted()` and `get_system_prompt_block()` use the same Rust recall formatting and compact memory index exposed by the other SDKs.

### Permission decisions

The shared Rust permission manager evaluates a request. It is not automatically attached to an `Agent`; the host callback or orchestration must apply the returned decision.

```python
from ish import PermissionRule, PermissionsManager

rules = [
    # Protect sensitive configuration files
    PermissionRule(paths=[".env*", "secrets/**"], operations=["*"], mode="deny"),
    # Allow workspace reads and writes
    PermissionRule(paths=["workspace/**"], operations=["read", "write"], mode="allow"),
]

permissions = PermissionsManager(rules=rules)
try:
    decision = permissions.explain(operation="read", path="workspace/README.md")
    if not decision["allowed"]:
        raise PermissionError(decision["reason"])
finally:
    permissions.close()
```

### Argument sanitization and source data

Two `Agent` options control how tool arguments and data handles are handled:

- `sanitize_literal_arguments=True` (default `False`): for custom policy callbacks, the shared Rust runner recursively passes ordinary string leaves in model-supplied tool arguments through the callback's `action="sanitize"` decision. Data handles stay on their existing resolution and sanitization path.
- `resolve_source_data_in_rust=False`: opts out of Rust resolution. By default, when native blob/object tables or native policy are attached, source-register references are resolved in Rust before a host tool callback.

With the opt-out, `$REF`/`$BLOB` handles still cross the callback boundary for Python object and byte conversion. `DataPlanePolicy(mask_pii=True)` and `mask_secrets=True` remain available without changing call sites.

### Approval gates and resumption

Pause destructive or sensitive actions for human approval:

```python
import asyncio
from ish import Agent, AgentRequest, tool
from ish.errors import ApprovalRequiredError


@tool(
    name="drop_database",
    description="Drop a database after human approval.",
    requires_approval=True,
    parameters={
        "type": "object",
        "properties": {"db_name": {"type": "string"}},
        "required": ["db_name"],
        "additionalProperties": False,
    },
)
async def drop_database(db_name: str) -> str:
    """Dangerous operation requiring human sign-off."""
    return f"Database '{db_name}' dropped."


agent = Agent(request=AgentRequest(agent_name="dba", model="gpt-4o-mini", tools=[drop_database]))


async def main():
    try:
        await agent.run_async("Please drop the analytics database.")
    except ApprovalRequiredError as signal:
        print(f"Paused for approval! Snapshot ID: {signal.snapshot_id}")


asyncio.run(main())
```

To resume over HTTP, see [Approval endpoints](#approval-endpoints).

### Plan state

`Plan` is a Rust-backed state container for structured plan steps. It does not automatically mount an `update_plan` tool on `Agent`; pass a shared tool descriptor from your application if the model should update a plan.

### Isolated subagents

```python
from ish import Agent, AgentRequest, SubagentDefinition

portable_manager = Agent(request=AgentRequest(
    agent_name="portable-manager",
    model="gpt-4o-mini",
    subagents=[
        SubagentDefinition(
            name="analyst",
            description="Analyze financial data",
            instructions="Analyze the supplied data and report findings.",
            tools=[],
            max_turns=6,
            return_direct=True,
            model={"provider": "anthropic", "model": "claude-sonnet"},
        )
    ],
))
```

A delegation that would re-enter an agent already in the chain, or go deeper than an agent's `max_depth`, is refused
before the child runs: the delegating model sees a `CircularDelegationError` or `RecursionDepthExceededError` tool error. `with ish.with_delegation(delegation):` and `ish.delegation_from_context()` set and read the delegation that nested runs forward.

MCP server tools load as ordinary tools: `tool_set = McpToolSet(command=[...])` (or `url=`) starts the transport and
`tool_set.tools()` lists the server's tools through Rust; each call runs over the Rust MCP transport and
`tool_set.close()` stops the server. `McpClient` (same constructor) reaches every transport action: `list_tools`,
`call_tool`, `list_resources`, `read_resource`, `list_prompts`, `get_prompt`, `request` and `notify`.

To serve MCP, A2A or ACP, use `ish.McpServer`, `ish.A2ARouter` and `ish.ACPServer`:

- Every handler (plain or coroutine function) receives the JSON object Rust passes: a tool, template or prompt its
  arguments, a resource `{"uri"}`, the completion handler `{"reference", "argument", "context"}`, an A2A endpoint the
  message.
- `server.serve_stdio()` runs Rust's stdio loop and returns the number of messages handled.
- `A2ARouter.send` / `request` return `{"status", "result"}`; the `ACPServer().set_runner(runner)` runner `(prompt, session_id)`
  returns the answer text.
- `handle_request`, `serve_stdio`, `send`, `request` and `handle_rpc` block; each has an `_async` form.
- `ish.IshClient` has one typed method per Rust operation plus `call_with_handlers`; `ish.CancellationToken` cancels a call.
- A host-handler call blocks under its bare name and has an `_async` form. This covers the handler-table operations,
  `call_with_handlers`, `workflow_graph_run`, `workflow_sequence_run`, `workflow_callback_step_run`,
  `transactional_side_effect_run`, `DurableWorkflow.run`, `run_host_step`, `TransactionalSideEffect.execute` and the
  `*_with_engine` calls.

Cancelling a run (cancelling the `agent.run_async(...)` task, or an `ish.CancellationToken`) also cancels the host
callbacks Rust abandons: an awaiting async model or read-only tool sees `asyncio.CancelledError`.

### Streaming and the native HTTP/SSE server

Stream tokens and tool events with Python async iterators, or deploy an HTTP/SSE API with no web framework dependency.
`AgentHttpServer` is a handle over the Rust agent HTTP server, the same server every SDK uses: Rust binds the socket,
reads, authenticates, routes, frames responses and event streams, keeps connections alive, times requests out and
cancels the handler of a client that leaves. Python supplies the callbacks in an `HttpAgentAdapter`:

```python
import asyncio
from ish import Agent, AgentHttpServer, AgentRequest, HttpAgentAdapter, IshClient

agent = Agent(request=AgentRequest(agent_name="api_agent", model="gpt-4o-mini"))


async def main():
    # 1. In-process token streaming
    async for event in agent.stream_async("Explain event loops"):
        if event.event_type == "token":
            print(event.data, end="", flush=True)

    # 2. The Rust HTTP & SSE server; options are Rust's (unset: 127.0.0.1, port 8000, ...; `0` picks a free port)
    server = AgentHttpServer(
        IshClient(),
        HttpAgentAdapter(run=agent.run_async, stream=agent.stream_async),
        {"port": 0, "stream_events": True},
    )
    print(server.start()["url"])  # GET /health, POST /run, GET|POST /stream (SSE), GET /events, approvals
    try:
        await asyncio.sleep(3600)
    finally:
        await server.stop_async()  # off the event loop; stopping again is a no-op


asyncio.run(main())
```

`HttpAgentAdapter` callbacks may be sync or async and run as tasks on the event loop that created the server:
`run(prompt)` (required; raising `ApprovalRequired` asks for approval), `stream(prompt)` and `events(topic)` (async
iterators, pulled one event at a time), `lookup_approval(snapshot_id)`, `resume(snapshot_id, approved, feedback)` and
the `on_approval_required(ApprovalRequired)` notification.

Rust cancels a running callback (`asyncio.CancelledError`)
when its client leaves, its deadline or the hard handler timeout passes, or the server stops. `server.settings` holds
the settings Rust resolved and `server.address()` the bound address.

An `AGUIStream` queues AG-UI events for a consumer: `stream.receive(timeout_ms=500)` waits up to that many
milliseconds (0 to 60000) for the next event and otherwise returns `{"status": "empty"}` (or `"closed"`).

#### Approval endpoints

| Request | Result |
| :--- | :--- |
| `POST /resume/{snapshot_id}` or `POST /v1/approvals/{snapshot_id}` with body `{"approved": bool, "feedback": ...}` | calls the adapter's `resume(snapshot_id, approved, feedback)` and returns its result (202 when it needs approval again) |
| same, when `resume` fails | HTTP 500 with its message |
| same, without a `resume` callback | HTTP 501 `Approval resume is not configured` |
| `GET` on the same paths | the adapter's `lookup_approval(snapshot_id)` (501 without it) |

#### Server policy and limits

- Bind-address, bearer-token, and request-size checks are shared Rust policy operations, also exposed as `HttpServerPolicy` in every SDK.
- `request_timeout_seconds` (default 15) bounds a silent connection and a request still arriving (HTTP 408). A missing or wrong token (401), a declared body over `max_body_bytes` (413) or an unknown path (404) is refused from the request head, before any body byte is read.
- `run`, approval lookup and resume get the default handler deadline (the request timeout): a handler that fails after it is answered 500 `{"error":"context deadline exceeded"}`. `handler_timeout_ms` is a hard bound instead, answered 504 (`0` turns both off). `keepalive_seconds` sets the idle interval after which Rust writes `: keepalive` on `/events` (default 15 s).
- `webhook_url` makes Rust post each approval request (with its `resume_url` under `public_base_url`).

### Durable workflows

`DurableWorkflow` is the single workflow primitive. Rust owns graph validation, progression, retries, and persistence; Python passes callbacks requested by a Rust graph run.

```python
import asyncio
from ish import DurableWorkflow

async def fetch_user(state: dict) -> dict:
    return {**state, "user": {"id": state["user_id"], "status": "active"}}

async def process_account(state: dict) -> dict:
    return {**state, "result": f"Processed {state['user']['id']}"}

onboarding = DurableWorkflow("wf_123", path="traces.db").entry("fetch_user")
onboarding.add_step("fetch_user", fetch_user).add_step("process_account", process_account)
onboarding.add_edge("fetch_user", "process_account").add_edge("process_account", "END")

result = asyncio.run(onboarding.run_async({"user_id": "usr_123"}))
# {'executed_steps': 2, 'state': {...}, 'status': 'completed'}
```

Every step needs an outgoing edge; route the last step to `"END"`.

Supported features:

- operation-backed and host-callback steps;
- declarative fan-out/join and bounded `map` concurrency;
- JSON `Condition` routing and loops;
- approval gates, compensations, and replay.

Conditions, reducers, scheduling, limits, and WAL replay are evaluated by Rust; callbacks supply named step work only.

Persistence notes:

- Pass an existing persistence handle to reuse caller-owned storage. Closing the workflow does not close a caller-owned store.
- For connector-backed storage, use `store = open_storage_connector(connector)` and `DurableWorkflow.with_persistence_store(store, "review-42").entry("load")`. The `connector` implements the `StorageConnector` protocol (`get`, `put`, `put_if`, `delete`, plus `query` for host-side filtering or `scan` to let Rust filter; sync or async).
- `RunnerCheckpointStore` inspects and explicitly reconciles durable checkpoints from the same Rust SQLite logger used by `Runner` and `Agent`; `flush()` drains pending writes.

Cancelling the task that awaits `run()` cancels a graph run as it does a step-list run: Rust stops before the next step and `asyncio.CancelledError` propagates. A step that needs approval returns the `pending_approval` status (with Rust's `approval` request), in step-list and graph runs alike. With `workflow.raise_on_pending_approval(True)` Rust raises `ApprovalRequiredError` instead. The SDK passes the setting to Rust as given and has no default of its own.

`AsyncDelegationFleet` runs background subagent jobs: Rust owns the job threads, job state, cancellation and drain, and your callbacks run as tasks on the event loop that created the fleet. `launch`, `cancel`, `get`, `list`, `drain` and `close` (and `drain_async` and `close_async`) call Rust directly, `get_tools()` returns the delegation tools for an `Agent`, and cancelling a job cancels its callback's task.

`ish.Workflow` and the `@workflow` decorator are different: they wrap a function as an agent-callable primitive.

## Optional control plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.

The same control plane also runs inside your application through `libish_core` (the default-on `server` feature). `ish.ControlPlaneServer` wraps the `control_plane.start`, `control_plane.status` and `control_plane.stop` operations.

```python
import ish

with ish.ControlPlaneServer(port=0, database_path="control.sqlite3") as server:
    print(server.url, server.status()["running"])
```

- Methods: `status()`, `stop(timeout_ms=None)`, and context-manager use.
- Admin API key (at least 32 characters): pass `admin_api_key` or set `ISH_ADMIN_API_KEY`. With neither, Rust generates a random 64-character key for this server and returns it as `server.admin_api_key` (None when you supplied the key).
- Port 0 binds a free port; the facade reports the bound `url` and `address`.
- A library built without the `server` feature fails these operations with code `feature_disabled`.

## Low-level core APIs

Prefer typed helpers for ordinary application code. These expose the core directly:

| API | Purpose |
| :--- | :--- |
| `ish.sha256(text)`, `ish.crypto_info()` | shared Rust SHA-256 and crypto-backend information |
| `ish.abi_invoke(operation, payload)` | invoke any shared Rust ABI operation; returns its decoded data value |
| `ish.abi_schema()`, `ish.abi_validate(operation, payload)` | ABI schema catalog and Rust request validator |
| `PromptAssembler().assemble(...)` | Rust-backed prompt composer: appends ordered subagent descriptions, context projections, and an optional context block, in the same format as the other SDKs |
| `ContextStore.set(..., expected_rev=...)`, `ContextStore.delete(..., expected_rev=...)` | atomic optimistic-concurrency checks in the Rust context store; omit the revision for unconditional operations |
| `EventBus.subscribe(pattern=...)`, `EventBus.poll(subscription, wait_ms=...)` | Rust-backed subscription and pending-message reads |

The other SDKs expose the same optimistic-concurrency behavior through typed context methods. `EventBus` methods are direct Rust operations, generated identically in every SDK.

## Reference

### Native library and ABI

The package is pure Python over the `libish_core` C ABI (no PyO3):

- `ish/_kernel.py` is the only hand-written native glue: a ctypes kernel that carries JSON across the ABI and serves host callbacks. Finding, loading and ABI-checking the library, and its ctypes prototypes, are generated into `ish/_native.py`.
- The rest of the public API, including the `ish._ish_core` layer, is generated by [sdks/generator/generate.py](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/generate.py).
- The core exposes ABI 2.0 with 467 registered operations.

The library is located in this order:

1. `ISH_NATIVE_LIBRARY`, if set. It must name an existing file.
2. The copy bundled in `ish/_native/` (present in platform wheels).
3. The bare file name (`libish_core.so`, `libish_core.dylib` or `ish_core.dll`) for the system loader.

This is the lookup of every ISH SDK; the other SDKs also take an explicit path first, which Python has no place for
because `import ish` loads the library. `import ish` fails if the library cannot be loaded, or if its ABI version is
incompatible (major must be 1, minor at least the version the SDK was generated for).

### Errors

Every error is generated from Rust's error-code catalogue (`crates/ish-core/schemas/error-codes.json`) into
`ish.errors`. A failed Rust call raises the class of its envelope's `code`: `<Type>Error` (for example
`ApprovalRequiredError`, `BudgetExceededError`, `BlobNotFoundError`, `CancelledError`, `HostCallbackFailedError`).
Each class subclasses `ish.errors.IshError` (a `RuntimeError`) and, where the catalogue says so, a builtin
(`InvalidArgumentError` is also a `ValueError`, `PermissionDeniedError` a `PermissionError`, and so on). An envelope
without a code raises `IshError` itself. The message is Rust's text, verbatim.

Every error has `.code` and `.details` (Rust's JSON), plus a typed accessor per details member, such as
`ApprovalRequiredError.reason`, `.snapshot_id`, `.action` (a dict) and `.history` (a list of dicts). Names exported
elsewhere, such as `ish.BudgetExceededError` and `ish.GuardrailViolationError`, are these generated classes.

When one of your callbacks raises (a tool, model, workflow step, lifecycle hook, policy or storage method), the SDK
reports it to Rust as `{type, message, code?, details?}`. You get the typed error of Rust's answer, and its
`__cause__` is your exception object. Rust names the callback in `details["callback_id"]`, with `callback_kind` and
`callback_name`. A callback may raise a catalogue error itself; for example, a tool raising `ApprovalRequiredError`
pauses the run.

Tool errors (`Agent(..., tool_errors="raise")`, the same setting in every SDK): by default (`"report"`) a failed
host tool is shown to the model as `Error executing tool '<name>': <message>`, and the run continues. With `"raise"`,
the first failed host tool ends the run with `HostCallbackFailedError`. In both modes Rust ends the run for a fatal
failure, such as a policy, approval, budget or delegation error.

Streams and cancellation:

- An `AgentStream` is also an iterator: `next()` advances (`False` at the end), `event()` is the current event, `err()` the run's failure, `result()` the run's result, `close()` stops it and `fail(cause)` ends it with `stream_handler_failed`. An `AsyncAgentStream` has the same with `await next()`, `await result()` and `await close()`; an `SseStream` has `frame()` in place of `event()`.
- `Agent.stream` and `Runner.stream` read Rust's pull stream. The run starts at the first iteration and the events
  are Rust's, unchanged. The stream applies everything `run` applies, including host persistence hooks.
- Stopping a stream early closes it and waits for the run to stop. A run failure is raised after the events before
  it. If a push consumer (`NativeRunner.stream_sync`) raises, the stream closes with that failure and you get
  `StreamHandlerFailedError`, whose `__cause__` is the consumer's exception.
- Cancelling the task awaiting `run` returns once Rust has stopped. The `asyncio.CancelledError`'s `__cause__` is
  Rust's `CancelledError` (code `stream_cancelled`), the one code for every cancellation, including a pre-cancelled
  token.
- JSON numbers cross exactly, including integers beyond 2^53. `NaN` and `Infinity` are sent as written, and Rust
  rejects them with `InvalidArgumentError`.

### Platform wheels

CI builds platform wheels for:

- Linux x86-64
- Linux ARM64 (AArch64)
- macOS ARM64
- Windows x86-64

Each wheel bundles the `libish_core` built for its platform and works on every supported Python version.

### Building from source

From the `ish-harness` repository root:

1. Build the Rust core with Cargo.
2. Point `ISH_NATIVE_LIBRARY` at the built library (`libish_core.so` on Linux, `ish_core.dll` on Windows).
3. Install the checkout with uv. The only extra is `dev` (test dependencies).
4. Smoke-test that `libish_core` loads.

```bash
cargo build -p ish-core --release                                     # 1
export ISH_NATIVE_LIBRARY=$PWD/target/release/libish_core.dylib       # 2
cd sdks/python
uv sync --python 3.12 --all-extras                                    # 3
uv run python -c "import ish; print(ish.crypto_info())"               # 4
```

To build a wheel that bundles the library, run `python3 build_wheel.py` from the repository root.

### Testing

With `ISH_NATIVE_LIBRARY` set and the `dev` extra installed, run the test suite from `sdks/python`:

```bash
uv run pytest
```

### Package layout

```text
sdks/python/
├── pyproject.toml         # Python package and wheel configuration
├── hatch_build.py         # Tags the wheel per platform when ish/_native/ holds libish_core
├── src/ish/               # Python API (generated by sdks/generator; ctypes kernel in _kernel.py)
├── tests/                 # Python SDK tests
├── uv.lock                # Locked development and test dependencies
├── LICENSE                # Apache 2.0
└── README.md
```

## Documentation and links

- [Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart): installation, model setup, and a first agent.
- [Agent API](https://ish-harness.github.io/docs/api-reference/agent): agent options, tools, lifecycle hooks, and execution.
- [Model providers](https://ish-harness.github.io/docs/integrations/models): provider configuration and model options.
- [Persistence](https://ish-harness.github.io/docs/persistence): SQLite WAL, state snapshots, and persistence configuration.
- [Runnable examples](https://github.com/ish-harness/ish-examples/tree/main/python): current Python examples, maintained in a separate repository.
- [Benchmarks](https://github.com/ish-harness/ish-benchmarks): runners, raw traces, and result reports. Refer to each suite's current report for its methodology, sample size, metrics, and limitations.
- [Source repository](https://github.com/ish-harness/ish-harness) and [issue tracker](https://github.com/ish-harness/ish-harness/issues).

## License

Licensed under the [Apache License, Version 2.0](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/LICENSE).

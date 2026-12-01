# `ish-python`: Python Reference SDK for the Isolated State Harness

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Python](https://img.shields.io/badge/Python-3.11%2B-blue.svg)](pyproject.toml)
[![Core](https://img.shields.io/badge/Core-Rust%20%2B%20PyO3-blue.svg)](../../crates/ish-core/)
[![Status](https://img.shields.io/badge/Status-Beta-green.svg)](#)

Python bindings for the ISH Rust runtime, built with PyO3. The SDK provides
idiomatic Python APIs for agents, durable workflows, context, persistence, and
protocol integrations backed by the shared Rust core.

---

## Documentation

- **[Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)**: Installation, model setup, and a first agent.
- **[Agent API](https://ish-harness.github.io/docs/api-reference/agent)**: Agent options, tools, lifecycle hooks, and execution.
- **[Model providers](https://ish-harness.github.io/docs/integrations/models)**: Provider configuration and model options.
- **[Persistence](https://ish-harness.github.io/docs/persistence)**: SQLite WAL, state snapshots, and persistence configuration.
- **[Runnable examples](https://github.com/ish-harness/ish-examples/tree/main/python)**: Current Python examples maintained in the separate examples repository.

---

## Installation

```bash
# For a release published to PyPI:
pip install ish-harness
# or with uv
uv add ish-harness
```

These registry commands become available when the package is published. Until
then, from the `ish-harness` repository root, install the source checkout with:

```bash
uv sync --locked --directory sdks/python --extra all --extra dev
```

This builds the local PyO3 extension as part of the Python package install.

CI is configured to build native wheels for Linux x86-64, Linux ARM64
(AArch64), macOS ARM64, and Windows x86-64. Each wheel contains the Rust
extension built for its platform; source installs compile for the active host
target. The Python SDK provides the reusable runtime API.

For an OpenAI-compatible model endpoint, configure the model in your application and pass credentials through the environment.

---

## Why ISH?

ISH separates autonomous agents from deterministic application workflows: agents choose tool calls from model output, while `DurableWorkflow` provides Rust-evaluated routing when an application needs explicit control flow.

ISH is designed from systems principles:

| Capability | Traditional Frameworks | ISH Harness |
| :--- | :--- | :--- |
| **Execution Loop** | — | **Rust-owned model/tool loop**; agents are not forced into workflow graphs. |
| **Subagent Context** | — | **Isolated by default**, with explicit context forwarding and shared-context tools when requested. |
| **Telemetry** | Heavy external SaaS dependencies (e.g. LangSmith). | **Embedded SQLite WAL** (`traces`, `spans`, `snapshots`, `memories`) out of the box. |
| **Approval Gates** | Complex external state serializers and graph rewinding. | **Native State Snapshots** (`requires_approval=True`, `agent.resume(snapshot_id=...)`). |
| **Web Server** | Heavy third-party frameworks (FastAPI, Starlette). | **Zero-Dependency Native HTTP & SSE Server** on `asyncio.start_server`. |
| **Optional integrations** | Install only the integrations your application needs. | The Maturin wheel includes the native Rust extension; extras are available as `ish-harness[pydantic]`, `ish-harness[fast-http]`, `ish-harness[yaml]`, or `ish-harness[all]`. |

---

## Core capabilities

`ish.sha256(text)` and `ish.crypto_info()` expose the shared Rust SHA-256 and
crypto-backend information operations.
`ish.abi_invoke(operation, payload)` invokes any shared Rust ABI operation and
returns its decoded data value. `ish.abi_schema()` and
`ish.abi_validate(operation, payload)` expose the ABI schema catalog and Rust
request validator. Prefer typed helpers for ordinary application code.

`assemble_system_prompt()` is the Rust-backed shared prompt composer. It appends
ordered subagent descriptions, context projections, and an optional context
block using the same format as the other language SDKs.

`Context.set(..., expected_rev=...)` and `Context.delete_entry(...,
expected_rev=...)` use the Rust context store's atomic optimistic-concurrency
checks. The other SDKs expose the same behavior through typed context methods;
omitting the revision preserves unconditional operations.

### Context-window limits

Pass `context_window_tokens` to `Agent` when the model endpoint has a known context limit. ISH then uses provider-reported prompt usage to calibrate a conservative estimate of the serialized conversation, and archives older history before the next model request when the remaining context budget is low. If the model wrapper exposes `max_output_tokens`, ISH reserves that completion budget; otherwise it reserves 20% of the context window plus a safety margin. The default `None` leaves current compaction behavior unchanged.

```python
agent = Agent(
    model=my_model,
    context_window_tokens=32_000,
    context_offload=True,
)
```

`context_offload` is applied by the shared Rust runner and is available across
all six SDKs. Pass `True` for the shared defaults, an integer byte threshold, or a
`ContextOffloadInterceptor` to customize the byte limit, output directory, and
preview length. The existing interceptor class remains available for direct
use with Python lifecycle hooks.

For direct use of the Rust artifact operation exposed by the other SDKs, call
`ContextOffloader.offload(output, max_bytes=..., directory=..., entity_name=...,
span_id=..., preview_chars=...)`. It returns `None` when output fits and a
bounded preview with a file reference when output is offloaded.

To use the shared Rust lifecycle contract, pass `native_lifecycle` to `Agent`.
It receives a dictionary with `event`, `context`, and optional `chunk`; return
an updated context dictionary to apply mutations. Awaitable callbacks run on
the agent's captured event loop. `model_chunk` is best effort: its return value
and callback errors are ignored, and awaitable callbacks are scheduled without
waiting when the agent has a captured event loop. This API is additive; Python's
`InterceptorRegistry` and `BaseInterceptor` retain their existing behavior.

```python
async def lifecycle(request):
    if request["event"] == "before_tool":
        context = request["context"]
        context["metadata"]["reviewed"] = True
        return context


agent = Agent(tools=[my_tool], native_lifecycle=lifecycle)
```

### 1. Basic Agent with Custom Tools

```python
import asyncio
from ish import Agent, tool


@tool
async def calculate_discount(price: float, discount_percent: float) -> float:
    """Calculate discounted total price."""
    return price * (1.0 - (discount_percent / 100.0))


agent = Agent(
    name="pricing_assistant",
    model="gemini-2.5-flash",
    instructions="You are a pricing assistant that computes accurate figures.",
    tools=[calculate_discount],
)


async def main():
    result = await agent.run("What is the final price for a $240 item at 15% off?")
    print(result.content)


asyncio.run(main())
```

---

### 2. Sandboxed filesystem, in-process evaluation

The harness includes 8 built-in filesystem tools (`read_file`, `write_file`, `edit_file`, `delete`, `ls`, `glob`, `grep`, `execute`). Their names, schemas, descriptions, and operation mappings come from the shared Rust catalog used by the other SDKs. Python's existing `filesystem_tools()` convenience API remains available. `fetch_page` also uses the shared Rust implementation exposed through all language SDKs. File operations are bounded to a configured root directory:

File operations enforce the root boundary. `execute` uses that root as the
command's working directory and applies the shared Rust timeout/resource-limit
runner. `ProcessSandbox` uses Rust-owned best-effort defaults of 15 CPU seconds
and 512 MiB; explicit limits fail closed if unsupported, and zero disables a
limit. Working-directory selection alone is not OS-level filesystem or network
isolation. Use `KernelSandbox` when the host has a supported kernel sandbox.
Rust detects the host `sandbox-exec` or `bwrap` backend, builds the restricted
command invocation, and refuses unrestricted fallback when isolation is
unavailable. The `network` option controls network access for that invocation.

```python
from ish import Agent, eval_code, filesystem_tools

agent = Agent(
    name="developer",
    model="gpt-4o-mini",
    tools=[
        *filesystem_tools(root_dir="./workspace"),
        eval_code,  # Rust-backed deterministic evaluator for quick calculations and data transforms
    ],
)
```

`MemoryStore.recall_formatted()` and `get_system_prompt_block()` use the same
Rust recall formatting and compact memory index exposed by the other SDKs.

### Dialogue, context, memory

These stores serve different lifetimes. Agent conversation messages are
persisted when you configure `SQLiteLogger` or `ConnectorPersistence` and pass
the same stable `session_id` on subsequent runs. `Context` is task working
state, while `MemoryStore` is searchable information shared across sessions;
both remain in-memory unless persistence and a non-empty namespace are supplied.

```python
from ish import Context, MemoryStore, SQLiteLogger

store = SQLiteLogger(db_path="agent-state.db")
context = Context(persistence=store, namespace="tenant-42")
memory = MemoryStore(persistence=store, namespace="user-17", scope="profile")
context.set("current_task", {"status": "reviewing"})
memory.store("preferred_style", "concise", scope="profile")
```

Recreate either store with the same persistence backend and namespace to load
its portable JSON context entries or scoped memories. Opaque non-JSON values
held by Python `Context` are host-local and are not restored across processes.

---

### 3. Declarative Filesystem Permissions

Apply fine-grained, top-to-bottom security rules using glob patterns:

```python
from ish import Agent, PermissionRule, filesystem_tools

rules = [
    # Protect sensitive configuration files
    PermissionRule(paths=[".env*", "secrets/**"], operations=["*"], mode="deny"),
    # Allow workspace reads and writes
    PermissionRule(paths=["workspace/**"], operations=["read", "write"], mode="allow"),
]

agent = Agent(
    name="sandboxed_bot",
    tools=filesystem_tools(root_dir="."),
    permissions=rules,
)
```

For custom policy callbacks, set `sanitize_literal_arguments=True` to have the
shared Rust runner recursively pass ordinary string leaves in model-supplied
tool arguments through the callback's `action="sanitize"` decision. Data
handles remain on their existing resolution and sanitization path. The option
defaults to `False`; Python's existing `DataPlanePolicy(mask_pii=True)` and
`mask_secrets=True` behavior remains available without changing call sites.

---

### 4. Approval gates, resumption

Pause destructive or sensitive actions for human approval:

```python
from ish import Agent, tool, ApprovalRequired


@tool(requires_approval=True)
async def drop_database(db_name: str) -> str:
    """Dangerous operation requiring human sign-off."""
    return f"Database '{db_name}' dropped."


agent = Agent(name="dba", tools=[drop_database])

try:
    await agent.run("Please drop the analytics database.")
except ApprovalRequired as signal:
    print(f"Paused for approval! Snapshot ID: {signal.snapshot_id}")
    # Resume with approval
    result = await agent.resume(snapshot_id=signal.snapshot_id, approved=True)
```

---

### 5. Structured Task Planning

Equip agents with an explicit execution plan:

```python
from ish import Agent

agent = Agent(
    name="planner",
    planner=True,  # Injects update_plan tool and tracks step status (pending, in_progress, completed)
)
```

The `update_plan` input schema is defined in Rust and shared with the other
SDKs' `Plan.agentTools()` / `Plan.AgentTools()` descriptors. Python keeps its
async callable adapter while plan state, normalization, and Markdown rendering
remain in Rust.

---

### 6. Scoped memory, skills

Keep scoped memories available during the current process and load domain skills on demand:

```python
from ish import Agent, MemoryStore, SkillRegistry

# In-memory scoped memory backed by Rust
memory = MemoryStore()

# Progressive disclosure skills (agentskills.io standard)
skills = SkillRegistry()
skills.add_search_path("./skills")

agent = Agent(
    name="lead_engineer",
    memory=memory,
    skills=skills,
)
```

---

### 7. Isolated subagents, parallel fleet

```python
from ish import Agent, AsyncDelegationFleet

# Isolated synchronous subagent (single handoff, zero context bloat)
analyst = Agent(name="analyst", instructions="Analyze financial data.")
supervisor = Agent(name="manager", subagents=[analyst])

# Declarative portable child definition; Rust runs the same dispatcher used by
# TypeScript, C#, and Java. Child tool names must be registered by the parent.
from ish import SubagentDefinition

portable_manager = Agent(
    name="portable-manager",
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
)

# Non-blocking parallel background subagent fleet with mid-flight steering
fleet = AsyncDelegationFleet(subagents=[analyst])
lead = Agent(
    name="fleet_commander",
    tools=fleet.get_tools(),  # launch_subagent, check_subagent, update_subagent, cancel_subagent, list_subagents
)
```

---

### 8. Real-time streaming, native HTTP/SSE server

Stream tokens and tool events via Python async iterators or deploy an instant HTTP / SSE API:

```python
from ish import Agent, serve

agent = Agent(name="api_agent")

# 1. In-process token streaming
async for event in agent.stream("Explain event loops"):
    if event.event_type == "token":
        print(event.data, end="", flush=True)

# 2. Zero-dependency native HTTP & SSE server (no FastAPI/Starlette needed!)
server = serve(agent, host="127.0.0.1", port=8000)
# Endpoints: GET /health, POST /run, GET|POST /stream (SSE), POST /resume/{snapshot_id}
await server.start()
```

The server's bind-address, bearer-token, and request-size checks are shared
Rust policy operations, also exposed as `HTTPServerPolicy` in every SDK.
Set `HTTPServer(request_timeout=15.0)` to configure the request-read timeout;
Python returns HTTP 408 when request parsing or fixed-length or chunked body
reading times out. Chunked bodies are decoded before route handling and are
subject to the same `max_body_bytes` limit as fixed-length bodies.

---

### 9. Durable Workflows

Crash-resilient workflows with automatic step memoization and exponential backoff retries:

The Python `@step` and `run_durable_step` interfaces remain available. They use
the shared Rust workflow engine for replay, approval decisions, execution
claims, retry policy, and durable result persistence; other language SDKs can
run host callbacks through their corresponding `DurableWorkflow` APIs.
Cancellation is recorded as a failed step with an uncertain execution claim;
inspect it with `execution_claims(workflow_id)` and reconcile any external
side effects before retrying.

`RunnerCheckpointStore` inspects and explicitly reconciles durable checkpoints
from the same Rust SQLite logger used by `Runner` and `Agent`; `flush()` drains
pending writes.

```python
from ish import workflow, step


@step(retries=3, backoff_seconds=1.0)
async def fetch_user(user_id: str) -> dict:
    return {"id": user_id, "status": "active"}


@step
async def process_account(user: dict) -> str:
    return f"Processed {user['id']}"


@workflow(name="onboarding_pipeline")
async def onboarding_workflow(user_id: str) -> str:
    user = await fetch_user(user_id)
    return await process_account(user)


# Run with workflow ID for durable replay
result = await onboarding_workflow.run("usr_123", workflow_id="wf_123")
```

---

## Benchmarks

Benchmark runners, raw traces, and result reports are maintained in the
separate [`ish-benchmarks`](https://github.com/ish-harness/ish-benchmarks)
repository. Refer to each suite's current report for its methodology, sample
size, metrics, and limitations.

---

## Architecture

```
sdks/python/
├── pyproject.toml         # Python package and wheel configuration
├── src/ish/               # Python API and thin host-language adapters
├── tests/                 # Python SDK tests
├── uv.lock                # Locked development and test dependencies
├── LICENSE                # Apache 2.0
└── README.md
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.


## Unified durable workflows

`DurableWorkflow` is the single workflow primitive (Python also exports it as `Workflow`). It supports operation-backed and host-callback steps, plus declarative fan-out/join, bounded `map` concurrency, JSON `Condition` routing and loops, approval gates, compensations, and replay. Conditions, reducers, scheduling, limits, and WAL replay are evaluated by Rust; callbacks supply named step work only. Pass an existing persistence handle to reuse caller-owned storage; closing the workflow does not close a caller-owned store.

Connector-backed setup: Python: `store = ConnectorPersistence(connector)` and `Workflow(workflow_id="review-42", persistence=store, entry="load")`.

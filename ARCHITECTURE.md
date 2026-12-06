# ISH Harness Architecture

ISH Harness is a Rust-core agent runtime with six language SDKs. The Rust
workspace implements the shared runtime operations for model and tool
dispatch, context, persistence, workflows, policy checks, and protocol state.
SDKs expose idiomatic APIs and bridge host callbacks and native resources.

## Runtime layers

```mermaid
flowchart TD
    APP[Application]
    SDK[SDK: Rust, Python, TypeScript, Go, C#, Java]
    ABI[Versioned C ABI for host-language bindings]
    CORE[Rust execution core]
    MODEL[Model providers]
    TOOLS[Native and host tools]
    STATE[Context, Virtual Data Plane, Blackboard]
    STORE[Optional embedded SQLite WAL]
    SERVER[Optional ish-server Control Plane]

    APP --> SDK
    SDK --> CORE
    SDK --> ABI --> CORE
    CORE --> MODEL
    CORE --> TOOLS
    CORE --> STATE
    CORE --> STORE
    CORE --> SERVER
```

Rust applications call the Rust API directly. Python uses PyO3; TypeScript uses
a Node-API addon and the C ABI; Go, C#, and Java bind to the C ABI. Each SDK
also contains host-language glue for user callback execution, language runtime
and cancellation integration, opaque host objects, and native or HTTP/MCP
transport adapters.

## Shared runtime capabilities

- **Agent execution:** provider request construction, tool dispatch, turn and
  cost limits, lifecycle events, and typed output handling.
- **Virtual Data Plane:** context stores, document retrieval, object/blob
  tables, scratchpads, and Blackboard actions keep large values out of the
  prompt when applications choose those facilities. LWW scratchpad state,
  merge normalization, timestamp validation, and conflict resolution are
  Rust-owned; SDKs marshal JSON entries and manage the scratchpad handle.
- **Workflows and persistence:** workflow steps, checkpoints, approvals,
  durable side-effect claims, traces, and SQLite-backed stores run in-process.
- **Security and protocols:** shared policy evaluation, sanitization, sandbox
  operations, and protocol state; host callbacks and server transports remain
  adapters around those contracts.
- **Optional Control Plane:** `ish-server` exposes operational HTTP/SSE APIs,
  metrics, authentication, static asset hosting, and SQLite inspection
  commands. SDK applications do not require the server.

## ABI checks

The synchronized C ABI is version 1.100 with 372 registered operations and 219
published request schemas. The declared differential suite contains 150 cases
across six SDKs (900 comparisons). The strict gate also checks the two API
inventories: 2,334 Rust declarations and 5,976 SDK declarations are mapped
with zero unmapped items. The StorageConnector case covers connector-backed agent
traces, spans, session messages, snapshot and approval-resume CAS, runner
checkpoint digest rejection, and post-close errors; unified durable workflow control flow is also exercised across all six SDKs. API inventories map the public declarations
to portable contracts or documented host-specific adapters. These checks cover
the declared contracts; they do not exhaust every possible input or external
runtime environment. See
[`sdks/conformance/README.md`](sdks/conformance/README.md).

## Repository layout

- `ish-harness`: Rust workspace, language SDKs, C ABI, optional server, and
  conformance suite.
- `ish-harness.github.io`: documentation site at
  <https://ish-harness.github.io/>.
- `ish-examples`: runnable examples for all six SDKs at
  <https://github.com/ish-harness/ish-examples>.
- `ish-benchmarks`: benchmark runners, traces, and reports at
  <https://github.com/ish-harness/ish-benchmarks>.

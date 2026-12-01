# ISH TypeScript SDK

Node.js bindings for the ISH Rust runtime. Operation calls, agent execution,
streaming, cancellation, and policy callbacks use a NAPI-RS addon and share its
Rust handle registry. `koffi` checks compatibility with the stable C ABI. Model
and tool orchestration stays in Rust, with support for tools written as
JavaScript or TypeScript functions.

## Status and scope

The SDK provides generic Rust operation calls, synchronous Rust-operation
streaming, cancelable streaming, policy callbacks, and an async `Agent` facade
with JavaScript/TypeScript tools, `AbortSignal` cancellation, and async-iterable
event streaming. The operation client, `Agent`, streaming, and policy callbacks
share the addon's handle registry. Synchronous calls block the calling Node.js
thread. Synchronous stream event callbacks are delivered in order before the
method returns, after the Rust run completes; use `Agent.stream()` for live
async-iterable events.

The Rust operation client can access shared features already implemented in
the ABI, including context, skills, workflow steps, persistence, evaluation,
MCP protocol operations, and sandbox operations. Typed composition helpers are available through the SDK facade. The Rust ABI schema catalog
currently describes 208 of the 361 declared operations. All declared
operations remain callable with `invoke()`; `validate()` reports whether a
schema is available for the selected operation. Host model adapters and
transport integrations remain language-specific bridges; shared execution and
policy behavior stays in Rust.

## Build and use

For a source checkout, build the Rust runtime and the NAPI addon for the current
host:

```sh
cd sdks/typescript
npm install
npm run build:native
npm run build
```

`build:native` builds both Rust libraries and places them under
`native/<platform>-<architecture>/`; the SDK discovers those packaged files
automatically. `ISH_CORE_LIBRARY` and `ISH_LIBRARY_PATH` can override the core
library location. Published tarballs are assembled by CI from macOS ARM64, Linux
x64, Linux ARM64, and Windows x64 artifacts, and `npm pack` rejects an incomplete
platform set. See `examples/operations.mjs`.

```ts
import { createClient } from "ish-harness";

const ish = createClient();
try {
  const digest = ish.invoke<{ sha256: string }>("crypto.sha256", { text: "hello" });
  console.log(digest.sha256);
} finally {
  ish.close();
}
```

`invoke()` accepts an operation name and JSON object and returns its `data`
value. Errors are thrown as `IshError` instances with optional `code` and
`details`. The shared-library version is checked against the addon's compiled
ABI version at client creation. Use `ish.invoke("abi.schema")` to inspect published operation
schemas, or use `ish.schema()` and `ish.validate()` for typed ABI introspection
and payload validation. `ish.run()` calls `agent.run`; provider and Rust-operation tool
configuration follow the C ABI contract in [`../c/README.md`](../c/README.md).
`ModelCascade` builds an ordered provider fallback configuration consumed by
the Rust model runtime and can be passed directly as `Agent`'s `model` option.
`ModelOptions` and cascade members use typed fields for timeout, transport
headers/body, usage streaming, provider caching, and token-price provenance.

`SkillCatalog` wraps Rust skill registration, search, progressive-disclosure
prompts, standard `SKILL.md` search-path loading, and safe reference-file access.
`SkillCatalog.agentTools()` and
`MemoryStore.agentTools()` return tool descriptors generated in Rust; pass them
to `Agent` to compose shared skill and memory operations without host callbacks.
`MemoryStore` wraps Rust-scoped memory storage, lookup, search, formatted
`recall_memory` output, the compact system-prompt index, and clearing.
`ContextStore` exposes shared context CRUD, progressive document retrieval, and
the Rust batch document comparison, line/byte slicing, regex grep, append,
line replacement, section reading, JSON projection, and patch operations.
`set(..., { expectedRev })` and `delete(key, expectedRev?)` support atomic
optimistic concurrency through Rust; `set` returns the resulting revision.
`DocumentIndex` provides the standalone source-at-construction interface for
inspect, search, labeled comparison, bounded reads, and retrieval statistics.
`ContextStore.agentTools(agentName, defaultKey)` supplies the Rust-generated
progressive Blackboard descriptor, with an optional default document key.
Pass a `ContextStore` as `Agent`'s `context` option to mount its context tools
automatically; use `agentTools()` when composing descriptors manually.
`ProgressiveContext(context, defaultKey).getTools(agentName)` returns only that
Blackboard tool, matching Python's existing `ProgressiveContext.get_tools()`.
`ContextOffloader.offload()` uses the same Rust output offload routine as
Python's `ContextOffloadInterceptor`.
Set `AgentOptions.context_offload` to `true` or provide `{ max_bytes,
offload_dir, preview_chars }` to let the shared Rust runner replace large tool
observations with an artifact reference and bounded preview.

`ApprovalResumeSupport.resume(snapshotId, { executeAction, continueRun })`
uses Rust for plan validation, atomic claiming, revision-bound progress saves,
and finalization. `executeAction` receives the planned action including its
stable idempotency key; the application should honor that key for external
side effects. `continueRun` receives the persisted snapshot, plan, and updated
history so it can resume the same configured `Agent`. Callback failures leave
the claim marked uncertain for explicit reconciliation.
`markPromptCacheable()` creates the ephemeral-cache text block through Rust,
matching Python's `mark_prompt_cacheable()` helper.
`PromptAssembler` uses Rust to combine base instructions, subagent descriptions,
shared context projections, and an optional context block.
`ContextCompactor` and `BM25Index` expose the same Rust message compaction and
retrieval primitives used by Python, with metadata retained in the language
binding.
`Plan`, `CycleDetector`, `Metrics`, and `GuardrailChecker` also wrap the Rust
primitives used by Python's corresponding planning, cycle, metrics, and
guardrail components. `Plan.agentTools()` returns Rust's handle-bound
`update_plan` operation descriptor for an `Agent` request.
`AgentsMdMemory` wraps Rust-backed instruction-file reads and appends.
`ObjectTable` and `BlobTable` wrap the shared binary storage operations.
`LwwScratchpad` wraps last-write-wins shared state and merge operations.
`AsyncJobStore` exposes durable delegation job transitions and worker leases
through the shared Rust state machine; task scheduling remains an SDK adapter.
`AsyncDelegationFleet` provides that host adapter and registers the same
launch/check/update/cancel/list/reconcile tools as Python.
`DurableWorkflow` supports both Rust-operation-backed steps and
`runHostStep(name, input, callback, options)` for arbitrary host-language
callbacks. Rust owns input comparison, replay and approval decisions,
execution claims, retry policy, and durable result persistence; the callback
itself runs in TypeScript. Replay returns the stored output without calling
the callback again. Pass `signal` in the options to cancel a running callback;
the workflow records the step failure and marks its execution claim uncertain
so callers can inspect `executionClaims()` and reconcile external side effects.
`RunnerCheckpointStore` opens a shared Rust SQLite persistence handle and
supports checkpoint inspection and explicit reconciliation; pass its `handle`
as `AgentOptions.persistence_handle` when running checkpointed agents. Call
`flush()` to explicitly drain pending durable writes.
`PersistenceStore` exposes typed Rust-backed trace, span, session-message,
workflow, intent, snapshot, approval-resume claim, durable-WAL acknowledgement,
and ring-buffer-stat operations.

### Durable conversations, context, and memory

Conversation history is durable when an agent run uses a configured persistence
handle and a stable `sessionId`. `ContextStore` is working state and
`MemoryStore` is searchable cross-session state; each is in-memory unless you
pass an existing `PersistenceStore` and a non-empty namespace. Reopening a
store with the same backend and namespace restores its state.

```ts
const persistence = new PersistenceStore(client, { path: "agent-state.db" });
const context = new ContextStore(client, undefined, { persistence, namespace: "tenant-42" });
const memory = new MemoryStore(client, "profile", { persistence, namespace: "user-17" });
context.set("current_task", { status: "reviewing" });
memory.store("preferred_style", "concise", "profile");
```
`EvaluationClient` exposes Rust scoring, artifact generation, quality gates,
diffs, and persisted run history, with typed `EvalCase` inputs and
`EvalArtifactCase` captured sources. `AgentEvaluator` runs suites with bounded
concurrency, delegates scoring and artifact construction to Rust, and can save
captured runs. It also supports artifact re-execution, JSONL case files, and
scoreboard formatting. `EventBus`, `BoundedMailbox`, and
`DurableMailbox` expose Rust event delivery and mailbox state, including
bounded quotas, durable leases, and acknowledgements. `Sandbox` wraps Rust
filesystem operations, bounded shell-process execution with timeout and
resource limits, sandbox profile assessment, and WASI execution. Its
`agentTools()` method returns the shared Rust-defined eight-tool filesystem
catalog bound to that sandbox handle; pass the returned definitions to `Agent`
to register `read_file`, `write_file`, `edit_file`, `delete`, `ls`, `glob`,
`grep`, and `execute`. The exported `fetchPage()` function and
`webAgentTools()` helper use Rust's shared bounded HTTP fetch and text extractor.
`executeProcessSandbox()` applies shared best-effort defaults of 15 CPU seconds
and 512 MiB; caller-supplied limits are strict and zero disables that limit. Process
execution uses the sandbox root as its working directory; it is not an OS-level
filesystem or network isolation boundary. `executeKernelProcess()` requests the
Rust-detected `sandbox-exec` or `bwrap` backend and fails closed when neither is
available; it can also disable network access.
`PermissionsManager`, `DataPlanePolicy`, `SecretMasker`, and `SecurityClient`
wrap the portable Rust permission, masking, sanitization, and domain checks.
`HttpServerPolicy` exposes Rust's shared remote-bind, bearer-token, and
request-body-size checks for host-native HTTP server integrations.
`AgentHttpServer` provides a Node HTTP adapter for health, run, stream, events,
and approval routes. Supply host callbacks with `HttpAgentAdapter`; route
interpretation and request policy remain in Rust. `HttpServerOptions.requestTimeoutMs`
configures the request-body deadline (default 15,000 ms, minimum 100 ms); an
incomplete body receives HTTP 408.
`SecretMasker` also exposes session/tenant metadata, token validity and
revocation, scoped capability registration, policy-aware resolution, and
recursive JSON unmasking using the same Rust capability checks as Python.
`McpProtocol` exposes Rust JSON-RPC request, response, catalog, and server
dispatch helpers; network and stdio transports remain host-language adapters.
`McpServer` adds async host callbacks for tools, resources, resource templates,
prompts, and completions; Rust validates requests and creates MCP response
envelopes. Tool callback values and structured-output validation are normalized
by Rust. `handleRequest` supports embedding in a host server and `runStdio`
provides a newline-delimited stdio adapter.
`A2ARouter` and `ACPServer` use Rust-owned message/session protocol state and
language-specific callbacks for endpoint and agent execution.
`AGUIEvent` validates and serializes events in Rust; `AGUIStream` provides the
Node.js async-iterable delivery adapter.
`captureEnvironmentFingerprint`, `verifyEnvironmentIntegrity`, and
`acceptsSecretPath` are typed entry points to the shared Rust file-drift and
secret-schema checks. `parseTraceContext`, `deriveChildTraceContext`,
`projectOtelValue`, `buildOtlpSpan`, and `generateId` also expose Rust's shared
trace, telemetry, and identifier utilities; `modelSupportsTemperature` uses
the model metadata maintained by Rust.
`cryptoInfo()` and `sha256()` are typed accessors for the shared Rust crypto
backend report and SHA-256 operation.

The high-level `Agent` API uses TypeScript callbacks for tools and does not
block the Node.js event loop while the Rust runner waits on a model or tool:

```ts
import { Agent } from "ish-harness";

const agent = new Agent({
  model: { provider: "openai_chat", name: "gpt-4o-mini" },
  tools: [{
    name: "double",
    description: "Double an integer",
    parameters: {
      type: "object",
      properties: { value: { type: "integer" } },
      required: ["value"],
    },
    execute: async ({ value }) => Number(value) * 2,
  }],
});

const result = await agent.run("Double 21", {}, AbortSignal.timeout(30_000));
console.log(result.content);

for await (const event of agent.stream("Double 21")) {
  console.log(event.event_type, event.data);
}
```

`AgentOptions.policy_engine` can be synchronous or async. The Rust runner awaits
it for source-handle authorization and sanitization, and composes it with async
host tools. Return `true` / `false` for authorization or a decision object such
as `{ allowed: true, sanitized_payload: "redacted" }` for sanitization. Invalid
results and callback failures fail closed. `AgentOptions.lifecycle` exposes the
shared Rust model/tool lifecycle; ordinary lifecycle callbacks may be async.
Host tool callbacks receive the run's optional `AbortSignal` as their second
argument, so pending work can stop when `Agent.run` or the `Agent.stream`
consumer is cancelled. Existing one-argument callbacks continue to work.
`model_chunk` notifications are best effort: their return value and callback
errors are ignored, and the Node adapter dispatches them without waiting.
Set `sanitize_literal_arguments: true` to run the same callback sanitizer over
nested ordinary string arguments before Rust resolves data handles; the default
is `false`.

Portable child agents use the same Rust schema, context scoping, recursion
guard, and nested runner in every SDK. The child tool list names tools already
registered on the parent. Set the optional child `model` to a provider/model
configuration object; when omitted, the child inherits the parent's model.
Set `return_direct: true` to return the child answer without another parent
model call when it is the only configured child.

```ts
const reviewer = new Agent({
  model: "gpt-4o-mini",
  tools: [lookupTool],
  subagents: [{
    name: "reviewer",
    description: "Review records",
    instructions: "Check the supplied records and report discrepancies.",
    tools: ["lookup"],
    max_turns: 6,
    return_direct: true,
  }],
});
```

Run `npm run build` before packing so the exported JavaScript and declarations
exist. Local native builds target the host platform. The CI workflow builds the
NAPI addon and Rust core for macOS ARM64, Linux x64, Linux ARM64, and Windows
x64, then assembles those artifacts into one npm tarball. A local `npm pack`
requires the artifacts from all four platform builds to be present under
`native/` first.

## Checks

```sh
npm run typecheck
cargo check -p ish-node
```

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.


## Unified durable workflows

`DurableWorkflow` is the single workflow primitive (Python also exports it as `Workflow`). It supports operation-backed and host-callback steps, plus declarative fan-out/join, bounded `map` concurrency, JSON `Condition` routing and loops, approval gates, compensations, and replay. Conditions, reducers, scheduling, limits, and WAL replay are evaluated by Rust; callbacks supply named step work only. Pass an existing persistence handle to reuse caller-owned storage; closing the workflow does not close a caller-owned store.

Connector-backed setup: TypeScript: `const store = PersistenceStore.fromConnector(client, connector)` and `new DurableWorkflow(client, "review-42", store)`.

`StorageConnector` accepts `bigint` (or a decimal string) for unsigned revision
and query-limit values above `Number.MAX_SAFE_INTEGER`. Unsafe integer `number`
values are rejected at the connector boundary; ordinary safe integer values
remain `number`.

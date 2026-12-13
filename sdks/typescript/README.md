# ISH TypeScript SDK

Node.js bindings for the ISH Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the stable C ABI of `libish_core`; you write tools and callbacks as ordinary JavaScript or TypeScript functions.

## Install

```bash
npm install ish-harness
```

- Requires Node.js 22 or newer.
- The package is ESM-only (`import`, not `require`).
- The npm package bundles `libish_core` for macOS ARM64, Linux x64, Linux ARM64 and Windows x64. On other platforms, [build from source](#building-from-source).

## Quick start

Call any Rust operation by name. This needs no model provider:

```typescript
import { IshClient } from "ish-harness";

const ish = new IshClient();
try {
  const digest = ish.invoke<{ sha256: string }>("crypto.sha256", { text: "hello" });
  console.log(digest.sha256);
} finally {
  ish.close();
}
```

Run an agent with a TypeScript tool. This needs a configured model provider (here OpenAI):

```typescript
import { Agent, IshClient, Tool } from "ish-harness";

const ish = new IshClient();
const agent = new Agent(ish, {
  model: { provider: "openai_chat", name: "gpt-4o-mini" },
  tools: [new Tool({
    name: "double",
    description: "Double an integer",
    parameters: {
      type: "object",
      properties: { value: { type: "integer" } },
      required: ["value"],
    },
    execute: async (args) => (args as { value: number }).value * 2,
  })],
});

const result = await agent.runAsync("Double 21", AbortSignal.timeout(30_000));
console.log(result.content);

for await (const event of agent.streamAsync("Double 21")) {
  console.log(event.event_type, event.data);
}
```

Every agent call has a blocking form and an asynchronous form, named by one rule in every SDK: the bare name blocks,
the `Async` suffix is asynchronous.

`Agent` and `IshClient` have the same set of calls. An `Agent` call takes a prompt and runs it with the agent's options (its request);
an `IshClient` call takes a request: an `AgentRequest`, or its plain fields.

| Call | Blocking (bare name) | Asynchronous (`Async`) |
| --- | --- | --- |
| Run | `run(prompt, token?)`: `AgentResult` | `runAsync(prompt, signal?)`: `Promise<AgentResult>` |
| Stream (pull) | `stream(...)`: `AgentStream` (`Iterable<StreamEvent>`) | `streamAsync(...)`: `AsyncAgentStream` (`AsyncIterable<StreamEvent>`) |
| Stream (push) | `streamTo(prompt, onEvent, token?)`: `AgentResult` | `streamToAsync(prompt, onEvent, signal?)` |
| SSE frames (pull) | `streamSse(...)`: `SseStream` | `streamSseAsync(...)`: `AsyncSseStream` |
| SSE frames (push) | `streamSseTo(prompt, onFrame, token?)` | `streamSseToAsync(prompt, onFrame, signal?)` |
| Run with a policy | `runWithPolicy(prompt, policy, token?)` | `runWithPolicyAsync(prompt, policy, signal?)` |
| Stream with a policy | `streamWithPolicy(prompt, onEvent, policy, token?)` | `streamWithPolicyAsync(prompt, onEvent, policy, signal?)` |

On `IshClient` each call takes `request` in place of `prompt`: for example, `client.streamTo(request, onEvent,
token?)`.

- The asynchronous forms do not block the Node.js event loop while the Rust runner waits on a model or tool; their host
  handlers may return promises.
- A blocking form runs through a Rust pump and serves every host callback (tools, workflows, host subagents, host model
  and draft model, policy, lifecycle, host persistence) synchronously on the calling thread.
- A handler that returns a promise during a blocking call cannot complete there: Rust ends the call with
  `AsyncHandlerInSyncCallError` (code `async_handler_in_sync_call`), the same rule and code in every SDK. Use the
  `Async` form for asynchronous handlers.
- A blocking call is cancelled with a Rust token id (`client.createCancellationToken()`, cancelled from another
  thread); an asynchronous call with an `AbortSignal`.
- The blocking `stream` is lazy (the run starts at the first iteration); leaving it early closes Rust's stream. A stream also has `next()`, `event()`, `err()`, `result()`, `close()` and `fail(cause)`; the async one `await next()`, `await result()` and `await close()`.

Tools, workflows and subagents register as the `tools`, `workflows` and `subagents` option arrays or one at a time with
`agent.addTool(tool)`, `agent.addWorkflow(workflow)` and `agent.addSubagent(subagent)` (each returns the agent).

## How it works

Every call reaches Rust through `libish_core`, loaded with `koffi`. There is no Node-API addon.

- **Rust owns behavior.** Model and tool orchestration, policy, scheduling, persistence and validation run in Rust.
- **One handle registry.** Operation calls, `Agent`, streaming, cancellation and policy callbacks share Rust's handle registry.
- **Host code stays thin.** Host model adapters and transport integrations are language-specific bridges; shared execution and policy behavior stays in Rust.

The SDK source is mostly generated:

| File | Role | Origin |
| --- | --- | --- |
| `src/index.ts` | Public module | Generated |
| `src/glue/*.ts` | Host-adapter glue (async callbacks, HTTP, workflows, storage) | Generated |
| `src/generated/native.ts` | Binding that only marshals to C ABI entry points | Generated |
| `src/kernel.ts` | Loads the library, checks the ABI version, owns callback sessions and cancellation tokens | Hand-written |

Generated files come from [`sdks/generator/generate.py`](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/generate.py) (see the [TypeScript generation plan](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/TS_GENERATION_PLAN.md)). Do not edit them by hand.

### Threading and callbacks

- Async host handlers use the completion-based ABI entry points. They run concurrently, and one handler may await another.
- Async runs execute on Rust-owned threads, not the libuv thread pool, so any number of concurrent runs leave file system, DNS and nested `Agent.run` calls free.
- Synchronous calls block the calling Node.js thread.
- Synchronous APIs that take callbacks (the blocking agent calls, `DurableWorkflow.run`, `runHostStep`, `TransactionalSideEffect.execute`, the `*WithEngine` calls and the host-handler operations) run the call on a Rust thread; Rust queues its callbacks and the calling thread serves them while it blocks. No worker thread is involved, so bundling the SDK and `NODE_OPTIONS` preloads do not affect them.
- Cancellation tokens are opaque ids. An unknown, released or invalid id throws; it never reaches native code as a pointer.
- Synchronous stream event callbacks run in order on the calling thread, all before the method returns. A throwing callback closes Rust's stream with the failure: a run still going ends with `StreamHandlerFailedError` (code `stream_handler_failed`) whose `cause` is your error.
- For async-iterable events, use `streamAsync()`.

## Calling operations

`IshClient` (`new IshClient()`) exposes every operation in the ABI:

| Method | What it does |
| --- | --- |
| `invoke(name, payload)` | Calls an operation with a JSON object and returns its `data` value |
| `contextSet(request)`, `a2aMessageSend(request, handlers, token?)`, ... | One typed method per operation, with generated request and response types; a host-handler operation takes the handler table, blocks, and has an `Async` form (`a2aMessageSendAsync(request, handlers, signal?)`) |
| `callWithHandlers(operation, payload, handlers, token?)`, `callWithHandlersAsync(..., signal?)` | Runs a host-handler operation: each handler receives the JSON object Rust passes; in the `Async` form it may return a Promise |
| `workflowGraphRunHandlers(request, handlers, fallback?, token?)`, `workflowSequenceRunHandlers(...)` and their `Async` forms | Runs a workflow graph or sequence whose steps the host serves by handler name |
| `schema(name?)` | Returns published operation schemas (same as `invoke("abi.schema")`) |
| `validate(name, payload)` | Validates a payload and reports whether a schema exists for the operation |
| `run`, `stream`, `streamTo`, `streamSse`, `streamSseTo`, `runWithPolicy`, `streamWithPolicy` and their `Async` forms | The agent calls (see the table above) |

An agent call's request is Rust's `agent.run` request. A `tools` or `workflows` entry may also be a host `Tool`, whose `execute` serves the calls, a `subagents` entry a `HostSubagent`, and `model` or `speculative_draft_model` a `HostModelProvider`; `lifecycle`, `policy_engine` and `persistence` are the run's host hooks, as in `AgentRequest`. `new AgentRequest(fields)` builds one with `addTool`, `addTools`, `addWorkflow`, `addWorkflows`, `addSubagent` and `addSubagents`, the registration methods of `Agent`. The blocking forms serve the host objects on the blocked thread, so they must answer synchronously.

The ABI schema catalog describes all 461 declared operations, and every one stays callable with `invoke()`. Through it you reach context, skills, workflow steps, persistence, evaluation, MCP protocol operations and sandbox operations. Typed helpers for these are listed below.

Provider and Rust-operation tool configuration follow the [C ABI contract](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md).

### Errors

Tool errors (`new Agent(ish, { tool_errors: "raise" })`: `tool_errors`, the same setting in every SDK): by default (`"report"`, Rust's default) a failed host tool becomes the tool result the model sees, and the run continues; an unfolded call counts the child as a failed call. In report mode the model sees Rust's text `Error executing tool '<name>': <message>`. With `"raise"`, the first failed host tool ends the run with `HostCallbackFailedError` (code `host_callback_failed`) whose `cause` is the error your tool raised.

In both modes Rust still ends the run for a fatal failure, such as a policy or approval error.

A failed Rust call throws an `IshError` (a subclass of `Error`):

- `code` (optional): the stable Rust error code, for example `"approval_required"` (the catalogue is `crates/ish-core/schemas/error-codes.json`).
- `details` (optional): structured error details.
- `callbackId`, `callbackKind`, `callbackName`: set when the call failed because a host callback failed.
- `cause`: exactly the error object your callback threw (a workflow step, transactional side effect, lifecycle hook, host model, storage or policy callback) when that failure failed the call. A recovered failure, such as a tool error shown to the model or a retried step, is not attached. Classify errors with `instanceof` or `code`, never by message text.

Each code throws a typed subclass of `IshError` generated from the catalogue, `<Type>Error` (for example `BudgetExceededError`, `HostCallbackFailedError`, `LifecycleHookFailedError`, `HostCallbackNotRegisteredError`), with typed getters for its details (`BudgetExceededError.totalTokens`, `.totalCostUsd`, `.reason`). An unknown code throws `IshError` itself. An agent run that stops for approval throws `ApprovalRequiredError` with `reason`, `action`, `snapshotId`, `history`, `sourceData` and `inheritedSourceData` (getters over `details`).

A callback (tool, model, step, connector) may throw a typed error itself: every `<Type>Error` takes `(message, details = {}, options?)` and carries its type's first catalogue code.

The SDK sends Rust one failure report `{type, message, code?, details?}` and Rust classifies it once; for example a tool throwing `new ApprovalRequiredError("Approval required: needs sign-off", { reason: "needs sign-off" })` pauses the run for approval.

A cancelled call throws `CancelledError` (code `stream_cancelled`), also when the `AbortSignal` was aborted before the call. JSON integers beyond `Number.MAX_SAFE_INTEGER` arrive as `bigint` and `bigint` values are sent exactly; `NaN` and `Infinity` are sent to Rust, which rejects them with `InvalidArgumentError`.

```ts
import { Agent, ApprovalRequiredError, BudgetExceededError, IshClient } from "ish-harness";

const ish = new IshClient();
const options = { model: "gpt-4o-mini" };
try {
  await new Agent(ish, options).runAsync("Refund order 42");
} catch (error) {
  if (error instanceof ApprovalRequiredError) console.log(`approve ${error.action} for ${error.snapshotId}`);
  else if (error instanceof BudgetExceededError) console.warn(`stopped after ${error.totalTokens} tokens`);
  else throw error;
}
```

A tool passed without `execute` (and without a Rust `operation`) fails the run before the first model call with `HostCallbackNotRegisteredError` ("no callback registered for tool 'lookup'" for a tool named `lookup`). The default `trace_id` of `Agent.run`/`Agent.stream` is `tr_` followed by 32 hex digits.

Changes from 0.1.2: `IshError` is now a class (it was an interface; `error.code` and `error.details` are unchanged), `ApprovalRequiredError` extends `IshError`, failures carry `cause` as above, and the TypeScript-side "No TypeScript tool is registered as ..." error is replaced by Rust's `host_callback_not_registered` error.

Also changed from 0.1.2: `ApprovalRequiredError` (like every typed error) is constructed as `(message, details, options?)` instead of `(reason, action, snapshotId, ...)`; an aborted signal throws `CancelledError` instead of an `AbortError`; `EventBus.pollAsync(req, signal?)` waits off the event loop (`EventBus.poll(req)` is the synchronous call); `HttpAgentAdapter.onApprovalRequired` receives Rust's approval object instead of an `ApprovalRequiredError`.

## Agents

`runAsync()` returns a promise, `streamAsync()` returns an async iterable, and both accept an `AbortSignal`. `streamAsync()` is lazy: the run starts at the first pull, and events come from a bounded Rust buffer. Leaving a `for await` loop early (`break`, `return`, a thrown error) closes the stream, which cancels the run, and waits for it to end; your own error is rethrown unchanged.

### Models

- `ModelCascade` builds an ordered provider fallback configuration for the Rust model runtime. Pass it directly as the `model` option.
- `ModelOptions` and cascade members have typed fields for timeout, transport headers and body, usage streaming, provider caching and token-price provenance.
- A host model (`model: { options?, generate(request, signal?) }`) receives an `AbortSignal` that aborts when the run is cancelled or Rust abandons that model request. One-argument `generate(request)` providers keep working.

### Tools

- Tool callbacks may be async. They receive an `AbortSignal` as their second argument that aborts when the run is cancelled (`Agent.run`'s signal, or the `Agent.stream` consumer stopping) or when Rust abandons the call. On cancellation Rust abandons an in-flight read-only, unstaged tool (`read_only: true`) at once; it awaits other tools.
- Existing one-argument callbacks continue to work.
- `AgentRequest.workflows` takes agent-callable workflows: `Tool`s sent in `agent.run`'s `workflows`, served like tools. Rust lists them after the tools and reports their lifecycle events with `entity_type: "workflow"`.
- `AgentRequest.reasoning_effort` replaces the model configuration's `reasoning_effort` for the run, on every member of a cascade.
- `new Agent(client, request)` keeps the agent's own `AgentRequest`: every `run`, `stream` and `streamSse` applies them, and a call's options override them key by key. `Agent.getResumeClaim(snapshotId)` and `Agent.reconcileResume(snapshotId, resolution, processStopped, safeToRetry?)` call Rust's `persistence.snapshot.get_resume_claim` and `persistence.snapshot.reconcile_resume` on the agent's `persistence_handle`.
- Many helpers return Rust-generated tool descriptors from `agentTools()` (skills, memory, context, plans, sandbox, and an MCP server's tools through `McpClient.agentTools()`). Pass them in `tools` to compose shared operations without host callbacks.

### Policy and lifecycle callbacks

`AgentRequest.policy_engine` can be synchronous or async. The Rust runner awaits it for source-handle authorization and sanitization, and composes it with async host tools.

- Return `true` or `false` to authorize.
- Return a decision object such as `{ allowed: true, sanitized_payload: "redacted" }` to sanitize.
- Invalid results and callback failures fail closed.
- Set `sanitize_literal_arguments: true` to also run the sanitizer over nested ordinary string arguments before Rust resolves data handles. The default is `false`.

`AgentRequest.lifecycle` exposes the shared Rust model and tool lifecycle; ordinary lifecycle callbacks may be async. `model_chunk` notifications are best effort: Rust ignores their return value and errors.

### Context offload

Set `AgentRequest.context_offload` to let the Rust runner replace large tool observations with an artifact reference and a bounded preview:

- `true` uses the defaults.
- `{ max_bytes, offload_dir, preview_chars }` sets the limits.

`ContextOffloader.offload()` calls the same Rust offload operation directly.

### Child agents

Portable child agents use the same Rust schema, context scoping, recursion guard and nested runner in every SDK.

- The child `tools` list names tools already registered on the parent.
- The optional child `model` is a provider/model configuration object; when omitted, the child inherits the parent's model.
- `return_direct: true` returns the child answer without another parent model call, when it is the only configured child.

This example needs a model provider:

```typescript
import { Agent, IshClient, SubagentDefinition, Tool, type AgentRequest } from "ish-harness";

const lookupTool = new Tool({
  name: "lookup",
  description: "Look up a record by id",
  parameters: { type: "object", properties: { id: { type: "string" } }, required: ["id"] },
  execute: async (args) => ({ id: (args as { id: string }).id, status: "active" }),
});
const ish = new IshClient();
const reviewRequest: Partial<AgentRequest> = {
  model: "gpt-4o-mini",
  tools: [lookupTool],
  subagents: [new SubagentDefinition({
    name: "reviewer",
    description: "Review records",
    instructions: "Check the supplied records and report discrepancies.",
    tools: ["lookup"],
    max_turns: 6,
    return_direct: true,
  })],
};
const reviewer = new Agent(ish, reviewRequest);
const review = await reviewer.runAsync("Review the records");
```

`HostSubagent` declares a child agent implemented in TypeScript: `new HostSubagent({ name, description, execute: async (task, context, signal) => ... })` in `subagents`. Rust plans the model-facing `task` tool and calls the selected subagent.

- An `Agent.run`/`Agent.stream` started inside `execute` automatically carries the delegation state Rust passed (an `AsyncLocalStorage` value; `AgentRequest.delegation` sets it explicitly). `withDelegation(delegation, fn)` and `delegationFromContext()` set and read it.
- Rust bounds the delegation depth (`max_depth`, default 3) and refuses cycles (`A -> B -> A`) with the errors `subagent_depth_exceeded` and `subagent_cycle`.
- `HostSubagent.toTool()` still exposes one subagent as a standalone tool.

### Async delegation

- `AsyncJobStore` exposes durable delegation job transitions and worker leases through direct Rust operations.
- `AsyncDelegationFleet` runs background subagent jobs. Rust owns the job threads, job state, cancellation and drain; you supply only named handlers `(prompt, signal) => string | Promise<string>`, which run on the Node event loop. `launch`, `cancel`, `get`, `list`, `drain` and `close` (and `drainAsync` and `closeAsync`) call Rust directly, `getTools()` returns the delegation tools for an `Agent`, and a cancelled job's `signal` aborts.

## Durable workflows

`DurableWorkflow` is the single workflow primitive. It supports:

- operation-backed steps and host-callback steps;
- declarative fan-out and join;
- bounded `map` concurrency;
- JSON condition routing (`Condition.eq(...)`, `Condition.all(...)`, ...) and loops;
- approval gates, compensations and replay.

Rust evaluates conditions, reducers, scheduling, limits and WAL replay. Callbacks supply named step work only.

```typescript
import { DurableWorkflow, IshClient } from "ish-harness";

const client = new IshClient();
const workflow = new DurableWorkflow(client, "double-items")
  .entry("start")
  .addStep("start", async () => ({ items: [1, 2, 3] }))
  .addMapStep("double", async (input) => (input["item"] as number) * 2, "items", "doubled", 2)
  .addEdge("start", "double")
  .addEdge("double", "END");
try {
  const result = await workflow.runAsync({});
  console.log(result["state"]);
} finally {
  workflow.close();
  client.close();
}
```

Graph runs: `run(initialState, handler?, { token? })` blocks and serves the steps on the calling thread; `runAsync(initialState, handler?, { signal? })` awaits them. Pass `{ signal }` to cancel an asynchronous run; Rust stops it before its next step. A step that needs approval returns the `pending_approval` status object (with Rust's `approval` request); call `raiseOnPendingApproval(true)` on the workflow to have Rust end `run` with `ApprovalRequiredError` instead.

### Host steps

`runHostStep(request, callback, options)` (blocking) and `runHostStepAsync(request, callback, options)` run an arbitrary host-language callback as a durable step and return Rust's raw step outcome (`status`, `output` and related fields).

- Rust owns input comparison, replay and approval decisions, execution claims, retry policy and durable result persistence. The callback itself runs in TypeScript.
- Replay returns the stored output without calling the callback again.
- Pass `signal` in the options of `runHostStepAsync` (or `token` in those of `runHostStep`) to cancel a running callback. The workflow records the step failure and marks its execution claim uncertain, so you can inspect `executionClaims()` and reconcile external side effects.

### Persistence

- Pass an existing persistence handle (a `PersistenceStore`) to reuse caller-owned storage. Closing the workflow does not close a caller-owned store.
- Connector-backed setup: `client.openStorageConnector(connector)`, then `new DurableWorkflow(client, "review-42", { persistence: store })`. The connector implements `get`, `put`, `putIf`, `scan` and `delete` (`StorageConnector`, or `AsyncStorageConnector` with promises); it may also implement `StorageQuerier.query` for host-side filtering. `client.openWorkflowStepStore(store)` opens a `WorkflowStepStore` / `AsyncWorkflowStepStore`.
- `PersistenceStore` exposes typed Rust-backed trace, span, session-message, workflow, intent, snapshot, approval-resume claim, durable-WAL acknowledgement and ring-buffer-stat operations.
- `RunnerCheckpointStore` opens a shared Rust SQLite persistence handle with checkpoint inspection and explicit reconciliation. Pass its `handle` as `AgentRequest.persistence_handle` for checkpointed agents, and call `flush()` to drain pending durable writes.
- `ApprovalResumeSupport` exposes the Rust approval-resume begin, progress-save and finish operations. The TypeScript SDK does not coordinate resume execution; that callback-driven state machine is a future Rust migration.

- `PersistenceStore.resolve(client, persistence?, options?)` resolves a persistence argument the 0.1.2 way: nothing or a SQLite path / `sqlite:` DSN opens a store (in memory when omitted), an existing `PersistenceStore` is returned as it is, and other backends are refused.
- `AgentRequest.persistence` takes a host persistence object (`HostPersistence`) instead of a handle. Implement any of `startTrace`, `getSessionHistory`, `logSpan`, `endTrace` and `saveSessionMessage` (the 0.1.2 Python snake_case names `start_trace`, ... are accepted too); each receives one object with Rust's snake_case fields (`trace_id`, `span_id`, ...). Rust decides when each hook runs, the span ids, the order and which failures are fatal: `startTrace`, `getSessionHistory` (its messages precede the request's `history`), one `logSpan` per span, `endTrace`, then `saveSessionMessage` for each new message. A cancelled stream ends the trace with `status: "cancelled"`. It cannot be combined with `persistence_handle`.

`StorageConnector` accepts `bigint` (or a decimal string) for unsigned revision and query-limit values above `Number.MAX_SAFE_INTEGER`. Unsafe integer `number` values are rejected at the connector boundary; ordinary safe integers remain `number`.

## Context, memory and skills

Conversation history is durable when an agent run uses a configured persistence handle and a stable `session_id`.

- `ContextStore` is working state.
- `MemoryStore` is searchable cross-session state.

Each is in-memory unless you pass an existing `PersistenceStore` and a non-empty namespace. Reopening a store with the same backend and namespace restores its state.

```typescript
import { ContextStore, MemoryStore, PersistenceStore, IshClient } from "ish-harness";

const client = new IshClient();
const persistence = new PersistenceStore(client, { path: "agent-state.db" });
const context = new ContextStore(client, { namespace: "tenant-42" }, persistence);
const memory = new MemoryStore(client, { defaultScope: "profile", namespace: "user-17" }, persistence);
context.set({ key: "current_task", value: { status: "reviewing" } });
memory.store({ key: "preferred_style", content: "concise", scope: "profile" });
```

### ContextStore

- Shared JSON context CRUD and progressive document retrieval.
- Rust batch document comparison, line/byte slicing, regex grep, append, line replacement, section reading, JSON projection and patch operations.
- `set({ key, value, expectedRev })` and `delete({ key, expectedRev })` give atomic optimistic concurrency through Rust; `set` returns the resulting revision.
- Pass a `ContextStore` as `Agent`'s `context` option to mount its context tools automatically.
- `agentTools({ agentName, defaultKey })` returns the Rust-generated progressive Blackboard descriptor (with an optional default document key) for composing descriptors manually.

### MemoryStore

- Rust-scoped memory storage, lookup, search and clearing.
- Formatted `recall_memory` output and the compact system-prompt index.
- `agentTools()` returns Rust-generated memory tool descriptors.

### SkillCatalog

- Rust skill registration, search and progressive-disclosure prompts.
- Standard `SKILL.md` search-path loading and safe reference-file access.
- `agentTools()` returns Rust-generated skill tool descriptors.

### Other state and prompt helpers

| Helper | Purpose |
| --- | --- |
| `PromptAssembler` | Combines base instructions, subagent descriptions, shared context projections and an optional context block |
| `markPromptCacheable()` | Creates the ephemeral-cache text block (matches Python's `mark_prompt_cacheable()`) |
| `ContextCompactor`, `BM25Index` | Rust message compaction and retrieval |
| `Plan` | Planning; `agentTools()` returns Rust's handle-bound `update_plan` descriptor |
| `CycleDetector`, `MetricsInterceptor`, `GuardrailChecker` | Cycle detection, metrics and guardrails |
| `AgentsMdMemory` | Instruction-file reads and appends |
| `ObjectTable`, `BlobTable` | Shared binary storage |
| `Scratchpad` | Last-write-wins shared state and merge |

These wrap the same Rust primitives that the corresponding Python components use.

## Sandbox and web tools

`Sandbox` wraps Rust filesystem operations, bounded shell-process execution with timeout and resource limits, sandbox profile assessment and WASI execution.

- `agentTools()` returns the shared eight-tool filesystem catalog bound to that sandbox: `read_file`, `write_file`, `edit_file`, `delete`, `ls`, `glob`, `grep` and `execute`.
- `new WebTools(ish).fetchPage(...)` and `agentTools()` use Rust's shared bounded HTTP fetch and text extractor; `CodeEvaluator` runs the `eval_code` tool.

### Process execution

`Sandbox.executeProcess()` applies best-effort defaults of 15 CPU seconds and 512 MiB. Caller-supplied limits are strict, and zero disables a limit.

- The process runs with the sandbox root as its working directory. This is not an OS-level filesystem or network isolation boundary.
- Shell commands receive a reduced environment rather than all application variables. This reduces ambient credential exposure, but the shell can still inspect host files and other resources, so it is not a complete secret boundary.

`Sandbox.executeProcess({ kernelIsolation: true })` requests the Rust-detected `sandbox-exec` or `bwrap` backend and fails closed when neither is available. Network access is disabled unless you set `network: true`.

## Security and policy

| Helper | Purpose |
| --- | --- |
| `PermissionsManager` | Portable Rust permission checks |
| `DataPlanePolicy` | Data-plane policy for `runWithPolicy` and `streamWithPolicy` |
| `SecretMasker` | Masking plus session/tenant metadata, token validity and revocation, scoped capabilities, policy-aware resolution and recursive JSON unmasking (same Rust checks as Python) |
| `SecurityClient` | Sanitization and domain checks |
| `HttpServerPolicy` | Remote-bind, bearer-token and request-body-size checks for host-native HTTP servers |
| `captureEnvironmentFingerprint`, `verifyEnvironmentIntegrity` | Shared Rust file-drift checks |
| `acceptsSecretPath` | Shared secret-schema check |

## Protocols and servers

- MCP JSON-RPC helpers (request, response, catalog, server dispatch) are the `IshClient` `mcpClient*` / `mcpServer*` operations.
- `McpServer`: `addTool`, `addResource`, `addTemplate`, `addPrompt` and `setCompletion` register host handlers. Every handler is a `HostHandler` `(args, signal?)` that receives the JSON object Rust passes: a tool, template or prompt its arguments, a resource `{uri}`, the completion handler `{reference, argument, context}`. A `Uint8Array` resource or template result is binary content with the descriptor's `mimeType` (`McpServer.binaryContent(data, mimeType)` builds it explicitly), and the first registration of a name wins. Rust validates requests, normalizes tool results and builds response envelopes. Use `handleRequest(message, token?)` (blocking) or `handleRequestAsync(message, signal?)` to embed it in a host server. To run Rust's newline-delimited stdio loop (`mcp.server.serve_stdio`), use `serveStdio(input?, output?, token?)` (blocking) or `serveStdioAsync(input?, output?, signal?)`; both take a file descriptor or a stream (omitted: the process's stdin and stdout). Both return the number of messages handled.
- `A2ARouter`: `registerEndpoint(name, handler)`; `send` and `request` (blocking, `token?`) and `sendAsync` and `requestAsync` (`signal?`) return `{status, result}` (`dispatched` with the endpoint's result, or Rust's `unknown_recipient` / `history_full` answer with `error`). An endpoint that throws rejects with `HostCallbackFailedError`, whose `cause` is the thrown error.
- `ACPServer`: `new ACPServer(client)`, then `setRunner((prompt, sessionId, signal?) => answerText)`; `handleRpc(line, token?)` (blocking) and `handleRpcAsync(line, signal?)` return Rust's JSON-RPC response.
- `McpClient`: an MCP client over stdio (`command`) or HTTP (`url`). `agentTools()` returns the server's tools as agent tool descriptors that Rust calls itself; keep the transport open for the run. `McpToolSet` starts (or borrows, with `{ mcpTransport }`) a transport for its `tools()`.
- `AGUIEvent`: validates and serializes AG-UI events in Rust. `AGUIStream` is a shared Rust AG-UI stream with FIFO delivery; `receive(timeoutMs?)` returns the next event or its `empty`/`closed` status, waiting up to `timeoutMs` (0..60000, blocking the calling thread) for one. You can also pass event DTOs to your own host transport.
- `AgentHttpServer`: a Node.js socket/SSE adapter over Rust's `server.admit_request` and `server.handle_request`, the path every SDK server shares. A missing or wrong token (401), a declared body over `maxBodyBytes` (413) or an unknown path (404) is refused from the request head, before any body byte is read. `run`, `lookupApproval` and `resume` get the default handler deadline (the request timeout): Rust aborts their signal then and answers 500 `{"error":"context deadline exceeded"}` (Rust's timer, not the handler, decides it). `handlerTimeoutMs` is a hard bound instead, answered 504 (`0` turns both off). `keepaliveSeconds` sets the idle interval after which Rust writes `: keepalive` on `/events`. The adapter may add `onApprovalRequired(approval, signal)`, which receives Rust's approval object.
- `Agent.streamSse(prompt)` (blocking) and `Agent.streamSseAsync(prompt)` yield each streamed event as Rust's SSE frame (`server.stream_record`, `stream_event` source), as every SDK's `stream_sse` does.

## Control plane

`ControlPlaneServer` runs the ish-server control plane (HTTP/SSE API and SQLite control state) inside your process through `libish_core`. It wraps the `control_plane.start`, `control_plane.status` and `control_plane.stop` operations.

- Admin API key (at least 32 characters): pass `adminApiKey` or set `ISH_ADMIN_API_KEY`. With neither, Rust generates a random 64-character key for this server and returns it as `server.adminApiKey` (undefined when you supplied the key).
- Port 0 binds a free port; the server reports the bound `url`, `address` and `port`.
- Methods: `status()`, `stop(timeoutMs?)` and `close()`.
- It needs the default-on `server` feature. A library built without it fails these operations with code `feature_disabled`.

```typescript
import { ControlPlaneServer, IshClient } from "ish-harness";

const client = new IshClient();
const server = new ControlPlaneServer(client, {
  port: 0,
  databasePath: "control.sqlite3",
  adminApiKey: "replace-with-a-secret-of-at-least-32-chars",
});
console.log(server.url, server.status().running);
server.close();
client.close();
```

The standalone `ish-server` binary is optional. It is an HTTP/SSE service and SQLite inspection CLI that can serve a static asset directory with `--ui-dir` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.

## Evaluation, events and utilities

- `EvaluationClient`: Rust scoring, artifact generation, quality gates, diffs and persisted run history, with typed `EvalCase` inputs and `EvalArtifactCase` captured sources. It exposes the operations to prepare, record and finish runs; callback-driven suite execution is a future Rust migration.
- `EventBus`, `BoundedMailbox`, `DurableMailbox`: Rust event delivery and mailbox state, including bounded quotas, durable leases and acknowledgements. `EventBus.pollAsync({ subscription, waitMs }, signal?)` runs off the event loop: Rust waits up to `waitMs` for a message, and the signal cancels the wait with `stream_cancelled` (`IshClient.eventsPollAsync` is the same for any operation request).
- `parseTraceContext`, `deriveChildTraceContext`, `projectOtelValue`, `buildOtlpSpan`: shared trace and telemetry utilities.
- `generateId`: shared identifier generation.
- `modelSupportsTemperature`: uses the model metadata maintained by Rust.
- `toolSchemaFromSignature(client, fn, explicit)`: turns function facts (name, doc, parameters with type descriptors and defaults) into a tool name, description and parameters schema, using the same Rust rules as Python plain-function tools. Explicit values win.
- `cryptoInfo()`, `sha256()`: typed accessors for the Rust crypto backend report and SHA-256.

## Native library and ABI

### Library lookup

`new IshClient({ libraryPath })` names the library explicitly; it is loaded as given. Otherwise the SDK uses, in order (the
lookup of every ISH SDK):

1. `ISH_NATIVE_LIBRARY`, which must name an existing file.
2. The packaged file under `native/<platform>-<arch>/`.
3. The bare file name, for the system loader.

The file is `libish_core.dylib` on macOS, `libish_core.so` on Linux and `ish_core.dll` on Windows.

The first client in a process loads the library, and it is never unloaded. A later client naming a different file throws.

### ABI version check

At load, the ABI major version must be 1 and the library's minor must be at least the minor this SDK was generated against (currently 1.118, from [`sdks/c/abi/operations.json`](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/abi/operations.json)).

## Building from source

1. Install dependencies, build `libish_core` for the current host, and compile the TypeScript:

   ```bash
   cd sdks/typescript
   npm install
   npm run build:native
   npm run build
   ```

2. `build:native` runs `cargo build -p ish-core --release --locked` and copies the library to `native/<platform>-<arch>/` (re-signing the copy on macOS). The SDK finds that file automatically.

3. To skip the copy, set `ISH_NATIVE_LIBRARY` to the build output, for example `target/release/libish_core.dylib`.

`npm run example` builds the SDK and runs [`examples/operations.mjs`](https://github.com/ish-harness/ish-harness/blob/main/sdks/typescript/examples/operations.mjs).

### Packaging

- Run `npm run build` before packing so the JavaScript and declarations exist.
- Local native builds target the host platform only.
- `npm pack` rejects an incomplete platform set: all four platform libraries must be under `native/`.
- Published tarballs are assembled by CI from the macOS ARM64, Linux x64, Linux ARM64 and Windows x64 artifacts.

## Checks

```bash
npm run typecheck
npm test
cargo check -p ish-core
```

`npm test` builds the SDK and runs the Node test suite in `test/`.

## Links

- [Repository](https://github.com/ish-harness/ish-harness)
- [Documentation](https://ish-harness.github.io/)
- [TypeScript SDK source](https://github.com/ish-harness/ish-harness/tree/main/sdks/typescript)
- [C ABI reference](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md)
- [Issues](https://github.com/ish-harness/ish-harness/issues)

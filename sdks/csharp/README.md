# ISH .NET SDK

This .NET 10 SDK calls shared Rust operations through `sdks/c/include/ish.h`.
Its typed API also adapts .NET callbacks, cancellation, object values, and
native or HTTP/MCP transports.

The `Ish.Harness` NuGet package includes the matching Rust native library for
Linux x86-64, Linux ARM64, macOS ARM64, and Windows x86-64. Install the package
with `dotnet add package Ish.Harness`; NuGet selects and copies the native
runtime asset for the application's runtime identifier. No Rust toolchain or
separate native download is needed for those targets.

For development from a source checkout, or for a platform not covered by the
package, build the native library with `cargo build -p ish-core --release
--locked` and set `ISH_NATIVE_LIBRARY` or pass its path to `new IshClient(path)`.
An explicit path or `ISH_NATIVE_LIBRARY` continues to override the packaged
default.

## Use

```csharp
using Ish.Harness;

using var ish = new IshClient();
var digest = Crypto.Sha256(ish, "hello");
var backend = Crypto.Info(ish).GetProperty("backend").GetString();
Console.WriteLine($"{backend}: {digest}");
var schema = ish.Schema("crypto.sha256");

var result = ish.Run(new AgentRunRequest
{
    Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
    SystemPrompt = "Answer concisely.",
    UserPrompt = "What is 2 + 2?"
});
Console.WriteLine(result);
```

Pass a `CancellationToken` as the second argument to cancel a non-stream run.
This calls Rust's cancellable non-stream runner, so model requests keep the
same non-stream semantics and cancellation reaches nested subagents:

```csharp
using var cancellation = new CancellationTokenSource(TimeSpan.FromMinutes(2));
var result = ish.Run(request, cancellation.Token);
```
Host `AgentTool.Execute` callbacks receive that same token and can cancel
pending I/O or other cooperative work when the run is cancelled.

Use `RunAsync` with `AgentRunRequest.AsyncLifecycle` when lifecycle handlers
need to await. For asynchronous data-plane decisions, create a
`DataPlanePolicy.WithAsyncPolicy(...)` and pass it to `RunWithPolicyAsync` or
`StreamWithPolicyAsync`. The Rust callback contract stays unchanged; these
entry points run native dispatch on a worker thread so awaited handlers do not
block the caller's synchronization context. Stream event delivery remains
ordered and synchronous. `model_chunk` callback results and failures are
ignored by Rust, though this C# callback itself runs synchronously on the
streaming callback thread.

Use `new ModelCascade([ ... ]).ToAgentModel()` to configure ordered provider
fallback. The fallback policy and provider execution are handled by Rust.

Portable child agents use Rust-owned delegation and can select registered
parent tools. Set `AgentSubagent.Model` for a child-specific provider/model
configuration object; if omitted, the child inherits the parent's model. Set
`ReturnDirect = true` to return the child answer without another parent model
call when it is the only configured child.

```csharp
var request = new AgentRunRequest
{
    Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
    Tools = [],
    SystemPrompt = "Answer concisely.",
    UserPrompt = "Review the records.",
    Subagents = [new AgentSubagent
    {
        Name = "reviewer",
        Description = "Review records",
        Instructions = "Check the records and report discrepancies.",
        MaxTurns = 6,
        ReturnDirect = true
    }]
};
var result = ish.Run(request);
```

`ApprovalResumeSupport.Resume(snapshotId, continueRun, executeAction)` composes
host action and continuation callbacks around Rust-owned planning, atomic
claims, revision-bound progress saves, and finalization. The action callback
receives the stable idempotency key and should use it for external side effects.
The continuation callback receives the snapshot, plan, and updated history.
Callback failures mark the claim uncertain for explicit reconciliation.

Streaming yields JSON event values while the native run proceeds:

```csharp
using var cancellation = new CancellationTokenSource(TimeSpan.FromMinutes(2));
await foreach (var item in ish.StreamAsync(request, cancellation.Token))
    Console.WriteLine(item);
```

## Current scope

- `IshClient.Call(operation, payload)` exposes the generic Rust JSON operation
  interface. Responses are returned as `JsonElement`; ABI error envelopes
  become `IshException`.
- `SkillCatalog` exposes shared Rust skill registration, path loading, search,
  prompt, and reference-file operations. `AgentTools()` returns Rust-generated
  skill descriptors to include in `AgentRunRequest.Tools`.
- `MemoryStore` exposes the Rust scoped memory store, including lookup, search,
  formatted recall, prompt-index, and clear operations. `AgentTools()` returns
  Rust-generated memory descriptors for `AgentRunRequest.Tools`.
- `ContextStore` exposes Rust-backed context CRUD and progressive document
  retrieval, batch comparison, line/byte slicing, regex grep, append, line
  replacement, section reading, JSON projection, and patch operations.
  `SetWithRevision` and `Delete` accept expected revisions for atomic optimistic
  concurrency.
  `AgentTools(agentName, defaultKey)` returns the shared Rust-generated
  progressive Blackboard descriptor, optionally bound to a document key.
  Set `AgentRunRequest.Context` to mount the initialized context tools
  automatically; use `AgentTools()` when composing the tool list manually.
  `ProgressiveContext.GetTools(agentName)` returns only that descriptor,
  matching Python's existing progressive-context convenience.
- `DocumentIndex` wraps the same Rust retrieval engine for a standalone source,
  with inspect, search, comparison, bounded reads, and statistics.
- `RunnerCheckpointStore` opens a Rust SQLite persistence handle, retrieves
  durable runner checkpoints, and performs explicit reconciliation. Use its
  `Handle` as `AgentRunRequest.PersistenceHandle` for checkpointed runs; call
  `Flush()` to drain pending durable writes.
- `PersistenceStore` provides typed access to Rust-backed traces, spans, session
  messages, workflow records, intents, snapshots, approval-resume claims, durable WAL
  acknowledgements, and ring-buffer stats; `SQLiteLogger` in Python
  remains available with its broader persistence API.

### Dialogue, context, memory

Conversation history is persisted when an agent request uses a persistence
handle and stable session ID. `ContextStore` is task working state and
`MemoryStore` is searchable cross-session state; both are in-memory by default.
To persist either one, pass an existing `PersistenceStore` and a non-empty
namespace to its constructor. Recreate it with the same backend and namespace
to restore data. Use distinct namespaces for each user, tenant, or project.

```csharp
using var persistence = new PersistenceStore(client, path: "agent-state.db");
using var context = new ContextStore(client, persistence, "tenant-42");
using var memory = new MemoryStore(client, persistence, "user-17", "profile");
context.Set("current_task", new { status = "reviewing" });
memory.Store("preferred_style", "concise", "profile");
```
- `ContextCompactor` and `BM25Index` call the same Rust message compaction and
  retrieval implementations used by Python; per-document metadata stays in the
  thin language binding.
- `ContextOffloader.Offload()` calls the Rust output offload routine also used
  by Python's `ContextOffloadInterceptor`.
- Set `AgentRunRequest.ContextOffload` to a `ContextOffloadOptions` value to
  enable the same Rust-owned automatic tool-output offloading policy.
- `PromptCache.MarkCacheableText()` constructs the same Rust-defined cacheable
  prompt text block as Python's `mark_prompt_cacheable()`.
- `PromptAssembler.Assemble()` shares Rust prompt formatting for subagents and
  context projections with Python's Agent path.
- `Plan`, `CycleDetector`, `Metrics`, and `GuardrailChecker` wrap the shared Rust
  implementations used by Python's corresponding components. `Plan.AgentTools()`
  returns the Rust-generated `update_plan` descriptor for `AgentRunRequest.Tools`.
- `AgentsMdMemory` exposes Rust-backed instruction-file reads, appends, and
  pitfall recording.
- `ObjectTable` and `BlobTable` expose Rust-backed binary storage and blob
  metadata operations.
- `LwwScratchpad` exposes Rust-backed last-write-wins shared state.
- `AsyncJobStore` exposes Rust-backed durable delegation transitions and claim
  leases; the host application supplies its own task scheduler.
- `AsyncDelegationFleet` supplies that host adapter and the same six
  model-callable delegation tools available in Python.
- `DurableWorkflow` runs Rust-operation-backed steps and arbitrary host
  callbacks with `RunHostStepAsync`. Rust owns input comparison, replay and
  approval decisions, execution claims, retry policy, and durable result
  persistence; the callback runs in C#. Replay returns the saved result
without invoking the callback again. Pass a `CancellationToken` to
`RunHostStepAsync` to cancel; the step is recorded as failed and its execution
claim is marked uncertain. Use `ExecutionClaims()` to inspect claims and
reconcile external effects before retrying.
- `EvaluationClient` exposes Rust scoring, artifact generation, quality gates,
  diffs, and persisted run history. `EvalCase` and `EvalArtifactCase` provide
  typed assertions and captured source cases. `AgentEvaluator` runs suites
  through a host agent callback and delegates scoring and artifact construction
  to Rust. It also supports artifact re-execution, JSONL case files, and
  scoreboard formatting.
- `EventBus`, `BoundedMailbox`, and `DurableMailbox` expose Rust event delivery,
  bounded quotas, durable leases, and acknowledgements.
- `Sandbox` exposes Rust-backed filesystem and bounded shell-process operations,
  profile assessment, and WASI execution. `AgentTools()` returns the shared
  Rust-defined filesystem tool catalog bound to the sandbox handle for use in
  `AgentRunRequest.Tools`. `WebTools.FetchPage()` and `WebTools.AgentTools()`
  expose the shared bounded HTTP fetch operation. `ExecuteProcessSandbox()` applies
  shared best-effort defaults of 15 CPU seconds and 512 MiB; caller-supplied
  limits are strict and zero disables that limit. Process execution uses the sandbox root
  as its working directory; it does not provide OS-level filesystem or network
  isolation. `ExecuteKernelProcess()` uses Rust's detected `sandbox-exec` or
  `bwrap` backend and fails closed when no backend is available.
- `PermissionsManager`, `DataPlanePolicy`, `SecretMasker`, and `SecurityClient`
  expose the portable Rust permission, masking, sanitization, and domain checks.
  Set `AgentRunRequest.SanitizeLiteralArguments = true` to apply the policy
  callback's sanitizer recursively to nested literal string tool arguments in
  the shared Rust runner; handle-backed values keep their resolver path.
  `HttpServerPolicy` exposes shared bind-address, bearer-token, and request-size
  validation for host-native HTTP servers.
  The optional `Ish.Harness.AspNetCore` project provides `AgentHttpServer`, a Kestrel
  adapter for health, run, stream, events, and approval routes. Supply host
  callbacks through `HttpAgentAdapter`; Rust continues to own route
  interpretation and request policy. `requestTimeout` defaults to 15 seconds
  (minimum 100 ms) and incomplete request bodies receive HTTP 408. Only this
  optional project requires the `Microsoft.AspNetCore.App` shared framework.
  `SecretMasker` includes session/tenant metadata, token validity and
  revocation, scoped capability registration, policy-aware resolution, and
  recursive JSON unmasking through the shared Rust checks.
- `McpProtocol` exposes Rust JSON-RPC request, response, catalog, and server
  dispatch helpers; network and stdio transports remain host-language adapters.
  `McpServer` adds async managed callbacks for tools, resources, resource
  templates, prompts, and completions; `HandleRequestAsync` embeds in a host
  server and `RunStdioAsync` provides newline-delimited stdio handling. Rust
  normalizes callback values and validates structured output schemas.
- `A2ARouter` and `ACPServer` use Rust-owned message/session protocol state with
  C# callbacks for endpoint and agent execution.
- `AGUIEvent` uses Rust validation and SSE serialization; `AGUIStream` adapts
  delivery to .NET channels.
- `NativeUtilities` exposes Rust-backed environment fingerprints, drift checks,
  secret-input schema path validation, W3C trace helpers, OpenTelemetry span
  projection/building, model temperature capability lookup, and identifier
  generation.
- `Run` and `StreamAsync` expose the Rust-owned agent loop. `AgentTool` can
  declare either a Rust operation or a managed C# delegate. Rust retains tool
  scheduling, schema handling, approvals, and agent lifecycle; the delegate is
  called through the shared C ABI callback contract.
- Streaming cancellation uses the native cancellation token. It stops future
  model/tool dispatch; it cannot forcibly stop a callback that is already
  executing.
- Managed tool delegates run synchronously inside the native call. They must
  be safe for concurrent calls when a tool is marked `parallel_safe`.
- `AgentRunRequest.AdditionalProperties` and model/tool extension data let a
  caller pass fields added by newer Rust ABI versions before a typed wrapper
  property is added.
- The library must remain loaded while calls and returned process-local
  handles are in use. Dispose the client after all calls and streams finish.
- The generic operation API remains available for Rust-owned features; typed
  convenience types will continue to follow the shared ABI schema catalog.

The ABI uses UTF-8 JSON and opaque process-local handles. ABI major versions
are checked at startup; every native response is released with
`ish_ffi_free`. See [`../c/README.md`](../c/README.md) for the full ABI contract
and operation inventory.

## Build the SDK sample

```sh
dotnet build sdks/csharp/Ish.csproj
dotnet build sdks/csharp/aspnet/Ish.AspNetCore.csproj
dotnet run --project sdks/csharp/examples/IshExample.csproj
```

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.


## Unified durable workflows

`DurableWorkflow` is the single workflow primitive (Python also exports it as `Workflow`). It supports operation-backed and host-callback steps, plus declarative fan-out/join, bounded `map` concurrency, JSON `Condition` routing and loops, approval gates, compensations, and replay. Conditions, reducers, scheduling, limits, and WAL replay are evaluated by Rust; callbacks supply named step work only. Pass an existing persistence handle to reuse caller-owned storage; closing the workflow does not close a caller-owned store.

Connector-backed setup: C#: `using var store = PersistenceStore.FromConnector(client, connector)` and `new DurableWorkflow(client, "review-42", store)`.

`PutIf` revisions use `ulong?`. The legacy `Query` limit uses `int?`; implement
`QueryWide` to receive the full unsigned 64-bit limit without narrowing.

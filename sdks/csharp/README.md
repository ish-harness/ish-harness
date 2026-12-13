# ISH .NET SDK

.NET 10 bindings for the ISH Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the stable C ABI (`sdks/c/include/ish.h`), called with P/Invoke; you write tools and callbacks as ordinary C# delegates.

## Install

```sh
dotnet add package Ish.Harness
```

- Requires .NET 10.
- The `Ish.Harness` package includes the matching Rust native library for Linux x86-64, Linux ARM64, macOS ARM64 and Windows x86-64. NuGet selects and copies the native runtime asset for the application's runtime identifier.
- No Rust toolchain or separate native download is needed for those targets. On other platforms, [build the library from source](#building-from-source).

## Quick start

Call any Rust operation through its typed method. This needs no model provider:

```csharp
using Ish.Harness;

using var ish = new IshClient();
var digest = ish.CryptoSha256(new CryptoSha256Request { Text = "hello" });
Console.WriteLine(digest.Sha256);
```

Run an agent. This needs a configured model provider (here OpenAI):

```csharp
using Ish.Harness;

using var ish = new IshClient();

var result = ish.Run(new AgentRunRequest
{
    Model = new ModelProviders(ish).OpenaiChat(new ModelConfigRequest { Model = "gpt-4o-mini" }),
    SystemPrompt = "Answer concisely.",
    UserPrompt = "What is 2 + 2?",
});
Console.WriteLine(result);
```

## How it works

The SDK is generated from the specs the Rust core publishes: `operations.json`, the operation and host-callback JSON Schemas, and `facades.json`. Every Rust operation has a typed request, a typed response and one method on `IshClient`.

A small hand-written kernel loads the native library and carries bytes; everything else is generated.

## Host tools, host subagents, cancellation

Tools carry host executors; subagents carry host handlers. Rust plans the request and calls back only for:

- tools without a Rust operation (`registered_tools` is filled from the executors);
- host subagents (the reserved `__ish_host_subagent` callback).

`Workflows` takes agent-callable workflows as `Tool`s with executors: Rust plans them after `Tools` as model tools and reports their lifecycle events with `entity_type` `"workflow"`. `Agent.GetResumeClaim(snapshotId)` and `Agent.ReconcileResume(snapshotId, resolution, processStopped, safeToRetry)` read and reconcile a snapshot's resume claim in the agent's `PersistenceHandle` store.

A handler's delegation is forwarded automatically to nested runs on the same flow. `AgentDelegation.WithDelegation(delegation)` (dispose to restore) and `AgentDelegation.DelegationFromContext()` set and read it.

Tool errors (`AgentRunRequest.ToolErrors = "raise"`: `tool_errors`, the same setting in every SDK): by default (`"report"`, Rust's default) a failed host tool becomes the tool result the model sees, and the run continues; an unfolded call counts the child as a failed call. With `"raise"`, the first failed host tool ends the run and you get the error your tool raised, as for any failed callback (an `IshException` whose `InnerException` is it). In both modes Rust still ends the run for a fatal failure, such as a policy or approval error.

```csharp
using Ish.Harness;

using var ish = new IshClient();
var request = new AgentRunRequest
{
    Model = new ModelProviders(ish).OpenaiChat(new ModelConfigRequest { Model = "gpt-4o-mini" }),
    UserPrompt = "Look up the key.",
    Tools = [new Tool
    {
        Name = "lookup",
        Description = "Look a key up.",
        Execute = (arguments, cancellationToken) => new { value = "42" },
    }],
    Subagents = [new HostSubagent("reviewer", "Reviews the evidence.", async (task, context, cancellationToken) =>
    {
        await Task.Delay(10, cancellationToken);
        return (object?)$"reviewed: {task}";
    })],
};
using var cancellation = new CancellationTokenSource(TimeSpan.FromMinutes(2));
var result = await ish.RunAsync(request, cancellation.Token);
await foreach (var item in ish.StreamAsync(request, cancellation.Token))
    Console.WriteLine(item);
```

### Synchronous and asynchronous callbacks

Every host handler kind has a synchronous and an asynchronous form; set either (the asynchronous one serves when both are set):

- tools and workflows: `Execute` / `ExecuteAsync`;
- host subagents: a `HostSubagent` (or `Subagent`) is built from a synchronous or an asynchronous handler `(task, context, cancellationToken)`;
- the lifecycle hook: `Lifecycle` / `LifecycleAsync`;
- the host model provider: `ModelCallback` / `ModelCallbackAsync`, and the host draft model of speculative decoding: `DraftModelCallback` / `DraftModelCallbackAsync`;
- policy decisions: a `Func<JsonElement, object?>` or a `Func<JsonElement, CancellationToken, ValueTask<object?>>`;
- host persistence hooks: `EndTrace` / `EndTraceAsync` and so on.

Rust sends each request through a completion entry point and the SDK serves it on the thread pool, so several requests of one run are served concurrently and may await one another.

Every agent call has a blocking and an asynchronous form with the same overloads:

- `Run`/`RunAsync`;
- `Stream`/`StreamAsync` without a callback: a pull of the events (`AgentStream` / `AsyncAgentStream`, over `StreamEvent`);
- `Stream`/`StreamAsync` with an `Action<StreamEvent>`: each event to the callback, then the run's result;
- `StreamSse`/`StreamSseAsync`: the same four forms over Server-Sent Events frames (`string`);
- `RunWithPolicy`/`RunWithPolicyAsync` and `StreamWithPolicy`/`StreamWithPolicyAsync`, each with any of the three policy forms.

`IshClient` takes the request; `Agent` takes an optional prompt and runs its own request. Every form takes a `CancellationToken`.

The asynchronous forms await these callbacks. A blocking form serves them synchronously: a callback whose task is still pending when it returns ends the call with `AsyncHandlerInSyncCallException`. Its `Code` is `"async_handler_in_sync_call"`, Rust's code and message, the same in every SDK. Use the asynchronous form for callbacks that really await.

### Registering tools, workflows and subagents

`Tools`, `Workflows` and `Subagents` of `AgentRunRequest` take lists. `AddTool`, `AddWorkflow` and `AddSubagent` add one, and `AddTools`, `AddWorkflows` and `AddSubagents` add several in order: on `AgentRunRequest` each returns a new request, on `Agent` each adds to the agent's request and returns the agent. Every form sends the same request to Rust.

### Cancellation

Cancelling the run's token cancels the run in Rust, which ends it with `CancelledException` (`Code` `"stream_cancelled"`), also for a token cancelled before the call.

Each host callback (model provider, tool executor, policy, lifecycle) gets its own token, cancelled by the run's token or when Rust abandons the request, so an awaited model call or tool sees it fire.

The pull forms are lazy pulls over Rust's stream: nothing runs before the first `MoveNext`/`MoveNextAsync`, and stopping the enumeration early closes the stream and awaits the run. Rust stops waiting for an in-flight read-only, unstaged tool (`ReadOnly = true`) at once; staged and mutating tools are awaited.

### MCP tools

`transport.Tools()` on an `McpTransportHandle` returns the server's tools as agent tools: pass `Tool.FromDescriptors(transport.Tools().Tools)` in `Tools` and Rust calls the MCP server itself (no host callback).

## Host persistence

Set `HostPersistence` to a `HostPersistence` to keep traces and sessions in your own store. Rust decides when each hook runs, the trace and span ids, the order, and which failures fail the run; the hooks only store what they are given.

- The hooks are the `StartTrace`, `GetSessionHistory`, `LogSpan`, `EndTrace` and `SaveSessionMessage` properties, each also as `...Async` returning a `ValueTask` (it serves when both are set); each takes a `HostPersistenceRequest` (the hook's fields).
- The run declares the hooks that are set; the others are never called, and Rust refuses an object with none.
- `GetSessionHistory` returns the session's earlier messages (`[{ role, content, ... }]`) or null; they come before the request's `History`. The other results are ignored.
- An exception from `get_session_history`, `log_span` or `save_session_message` fails the run; `start_trace` and `end_trace` failures are ignored. A hook whose task is still pending in a blocking run ends it with `async_handler_in_sync_call`, whichever hook it is. A stream stopped early ends the trace with `Status` `"cancelled"`.
- Not combinable with `PersistenceHandle`. To open a Rust store instead, `ish.PersistenceResolve(new PersistenceResolveRequest { Path = path })` creates a SQLite store, or returns a given `Handle` unchanged.

```csharp
var traceLog = new HostPersistence
{
    LogSpanAsync = request =>
    {
        Console.WriteLine($"{request.TraceId} {request.SpanId} {request.EntityType} {request.EntityName}");
        return ValueTask.CompletedTask;
    },
    EndTraceAsync = request =>
    {
        Console.WriteLine($"{request.TraceId} ended {request.Status ?? "completed"}");
        return ValueTask.CompletedTask;
    },
};

var result = await ish.RunAsync(request with { SessionId = "s1", HostPersistence = traceLog });
```

## Data-plane policy

`DataPlanePolicy` owns a Rust policy handle. Give it a decision engine with `WithEngine` (synchronous or asynchronous): `CheckWithEngine`, `SanitizeWithEngine` and `UnmaskWithEngine` use it when given no handler. Then either:

- run with the policy as the request's `DataPolicyHandle` (`request with { DataPolicyHandle = policy.Handle }`): Rust asks the engine it keeps for each of the run's policy requests, unless the run is given a policy callback (`RunWithPolicy`), or
- call `policy.CheckWithEngine(request)` for one decision.

A decision is a `bool` or an object with `allowed`, `reason` and `sanitized_payload`.

## Transactional side effects

`new TransactionalSideEffect(persistenceStore).Execute(request, execute, statusLookup)` (also `ExecuteAsync`) runs one tool call through Rust's side-effect state machine (`ish_ffi_transactional_side_effect_run`).

The tool callback is dispatched to `execute`, or to `statusLookup` for the reserved `__ish_status_lookup` name (null: Rust runs without a lookup).

## Control plane

`ControlPlaneServer` starts the `ish-server` control plane inside the process (Rust-owned threads, operation `control_plane.start`). `Status()` and `Dispose()` (`control_plane.stop`) follow.

- Admin API key (at least 32 characters): set `AdminApiKey` on the request or `ISH_ADMIN_API_KEY`. With neither, Rust generates a random 64-character key for this server and returns it in `server.AdminApiKey` (null when you supplied the key).
- Port 0 binds a free port; the facade reports the bound `url` and `address`.
- A library built without the `server` feature throws `IshException` with `Code` `feature_disabled`.

```csharp
using Ish.Harness;

using var ish = new IshClient();
using var server = new ControlPlaneServer(ish, new ControlPlaneStartRequest { Port = 0 });
Console.WriteLine($"{server.Url} running={server.Status().Running}");
```

## API overview

| Surface | What it is |
|---|---|
| Operations | Every operation in `Ops.All` has a typed method (`IshClient.<Operation>` and `<Operation>Async`). `IshClient.Invoke` takes an operation name and an untyped payload; `IshClient.CallWithHandlers(Async)` takes an operation name, a payload and a `HostHandlers` table for an operation that calls host handlers. Facade calls that take a host handler (`CheckWithEngine`, ...) and facade waits (`EventBus.Poll`) have `...Async` forms. |
| Errors | Rust failures throw `IshException` (`Code`, `Details`, `CallbackId`/`CallbackKind`/`CallbackName`; `new IshException(message, code, details, cause)`), as the typed subclass of the envelope's code (`ApprovalRequiredException`, `BudgetExceededException`, ... one per type of `crates/ish-core/schemas/error-codes.json`, with typed detail properties; a detail named `message` is `DetailMessage`). When a host callback caused the failure, `InnerException` is exactly the exception it threw. Throw a typed error from a callback (`new ApprovalRequiredException(message, details, cause)`) and Rust uses its code and details. The message is always Rust's. |
| Host classes | Generated from `facades.json` (`ContextStore`, `PersistenceStore`, `MemoryStore`, `SkillCatalog`, `Sandbox`, `DataPlanePolicy`, `BoundedMailbox`, ...); each owns a Rust handle and releases it on `Dispose`. `DurableWorkflow`, `RunnerCheckpointStore` and `ProgressiveContext` use a handle another facade owns (or create and own one); `ContextOffloader`, `PromptCache` and `RemoteAgent` hold none. |
| Durable workflows | `DurableWorkflow` runs durable steps (`RunStep`, `RunHostStep(Async)`, `Approve`, `Reject`, `ReconcileClaim`, `Steps`, `ExecutionClaims`) and builds and runs a Rust graph (`Entry`, `AddStep`, `AddEdge`, ..., `Validate`, `Run`/`RunAsync` with a `CancellationToken` that stops the run in Rust). A run paused for approval returns `pending_approval`; after `RaiseOnPendingApproval(true)` it throws `ApprovalRequiredException`. |
| Protocol hosts | `McpServer` (`AddTool`, `AddResource`, `AddTemplate`, `AddPrompt`, `SetCompletion`, `HandleRequest(Async)`, `ServeStdio(Async)`; every handler is a `HostHandler` receiving the arguments object, `{"uri"}` for a resource or `{"reference", "argument", "context"}` for completion, and a `byte[]` resource result is binary content; `ServeStdio` runs Rust's `mcp.server.serve_stdio`), `A2ARouter` (`RegisterEndpoint`, `Send(Async)` and `Request(Async)` returning `A2aMessageSendResponse` `{Status, Result}`, `Route`), `ACPServer` (`HandleRPC(Async)`); `AsyncDelegationFleet` for delegated subagents (synchronous or asynchronous handlers). |
| Workflows | `WorkflowGraphBuilder`, `Condition`, `IWorkflowStepStore` / `IAsyncWorkflowStepStore`, `IStorageConnector` / `IAsyncStorageConnector` (and `IStorageQuerier` / `IAsyncStorageQuerier`); steps (`AddStep`, `AddMapStep`, `AddJoinStep`) take a synchronous or an asynchronous handler; `WorkflowGraphRunHandlers`, `WorkflowSequenceRunHandlers` and `WorkflowCallbackStepRunHandler` serve steps, each with its request's own `CancellationToken`. |
| HTTP server | `AgentHttpServer(client, HttpAgentAdapter, HttpServerOptions?)`: a handle over the Rust HTTP server (Rust owns the socket); `Start`, `Address`, `Stop`, `Settings`. Each adapter callback has a synchronous (`Run`, `Stream`, ...) and an asynchronous (`RunAsync`, `StreamAsync`, ...) form. |

## Native library and ABI

### Library lookup

The lookup is the same in every ISH SDK:

1. the path passed to `new IshClient(path)`, loaded as given;
2. the `ISH_NATIVE_LIBRARY` environment variable, which must name an existing file;
3. the library bundled in the application directory (`AppContext.BaseDirectory`);
4. the bare library name for the system loader.

One library is loaded per process: the first client decides, and a later path naming another file fails.

### ABI version check

The `IshClient` constructor throws `NotSupportedException` when the library's ABI major differs or its minor is below 2.0 (the ABI this SDK was generated against).

## Building from source

For development from a source checkout, or for a platform the package does not cover, build the native library from the repository root:

```sh
cargo build -p ish-core --release --locked
```

Then set `ISH_NATIVE_LIBRARY` to the built library, or pass its path to `new IshClient(path)`.

## Development

These files are generated: `ish/*.g.cs`, `native/NativeLib.g.cs`, `Ish.Harness.csproj` and this README.

- To change them, change the generator under `sdks/generator` and run `python3 sdks/generator/generate.py`.
- Hand-written C# lives only in `kernel/`, `tests/` and `conformance/`.

With the native library built, run the tests:

```sh
dotnet run --project sdks/csharp/tests/Ish.Harness.Tests.csproj -c Release
```

## Links

- [Upgrading from 0.1.2: renamed and removed names](https://ish-harness.github.io/docs/changelog)
- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md)

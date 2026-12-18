# Language SDKs

This directory contains the user-facing language SDKs for the Isolated State Harness (`ish`). Every SDK calls the shared Rust runtime through the C ABI of `libish_core`, and the SDKs are generated from specs the Rust core publishes.

## At a glance

- **C ABI:** version 4.0, with 491 operation names and 491 published request schemas.
- **Division of work:** the Rust workspace provides shared execution and state operations. SDKs expose typed APIs plus callback, runtime, and native transport adapters.
- **Conformance:** the declared six-SDK catalog contains 172 cases, or 1019 case-and-SDK pairs (five cases run on a subset of the SDKs). See the [conformance guide](https://github.com/ish-harness/ish-harness/blob/main/sdks/conformance/README.md) for its coverage and platform-specific limits.
- **SDK API inventory:** 2,396 Python and TypeScript declarations (1,372 Python, 1,024 TypeScript) with zero unmapped items. Go, C#, and Java are generated and checked by [`generator/check_generated.py`](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/check_generated.py).
- **Rust API inventory:** all 2,438 declarations across 12 crates map to portable contracts or explicitly Rust-specific API records.
- **CI reports** are attached to workflow runs.

## Directory layout

| Directory | Contents |
| --- | --- |
| [`python/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/python) | Python SDK over the C ABI: a `ctypes` kernel (`_kernel.py`) plus generated sources. Wheels bundle `libish_core`. |
| [`typescript/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/typescript) | TypeScript / Node.js SDK over the C ABI: a `koffi` kernel plus generated sources. The package bundles `libish_core`. |
| [`java/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/java) | Java SDK over the C ABI through the Foreign Function & Memory API (generated). |
| [`csharp/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/csharp) | .NET / C# SDK over the C ABI through P/Invoke (generated). |
| [`go/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/go) | Go (`cgo`) SDK that dynamically loads `libish_core` (generated). |
| [`generator/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/generator) | The generator that writes all six SDKs (the Rust crate included) from the Rust-owned specs, with its drift gate. |
| [`c/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/c) | The C ABI header (`include/ish.h`) and operation manifest (`abi/operations.json`), both generated from Rust, plus ABI specifications and dynamic loading examples. |
| [`conformance/`](https://github.com/ish-harness/ish-harness/tree/main/sdks/conformance) | The six-SDK differential conformance suite and API inventories. |

## Defaults and settings shared by every SDK

Every default lives in Rust, and every SDK exposes the same setting to override it.

- **Tool errors** (`tool_errors` of `agent.run`). `"report"` (the default): a failed host tool becomes the tool result
  the model sees and the run continues; an unfolded call counts the child as a failed call. `"raise"`: the first failed
  host tool ends the run, Rust names the failed callback (`details.callback_id`) and the SDK gives back the error your
  tool raised (the object itself, or an SDK error whose cause it is). In both modes Rust still ends the run for a fatal
  failure, such as a policy or approval error. It is the member `tool_errors` of `AgentRunRequest` in every SDK
  (`tool_errors` in Python, TypeScript and Rust, `ToolErrors` in Go and C#, `withToolErrors(...)` in Java).
- **HTTP server handler deadline.** Every SDK's agent HTTP server gets its default handler deadline from Rust
  (`server.validate_bind`): the request timeout, 15 s by default. A `run`, approval lookup or resume handler that fails
  after it is answered 500 `{"error":"context deadline exceeded"}`. Override it with the request timeout, or replace it
  with a hard handler timeout (answered 504). Both are members of `HttpServerOptions`, which `HttpServerOpenRequest.options` carries
  into `IshClient.open_http_server` (`request_timeout_seconds` / `handler_timeout_ms` in Python, TypeScript and Rust,
  `RequestTimeoutSeconds` / `HandlerTimeoutMs` in Go and C#, `withRequestTimeoutSeconds` / `withHandlerTimeoutMs` in Java).

## Native platform builds

- Configured native targets: Linux x86-64, Linux ARM64 (AArch64), macOS ARM64, and Windows x86-64.
- A shared library must match the host operating system and CPU architecture.
- Python wheels, the TypeScript package, the `Ish.Harness` NuGet package, and the Maven artifact include native artifacts for those targets.
- Go loads a matching Rust library that you build or point to with `ISH_NATIVE_LIBRARY`. Rust builds the crate for its selected target.

CI is configured to run the six-SDK conformance suite on all four native targets and compare normalized reports before the platform gate passes. See the [conformance guide](https://github.com/ish-harness/ish-harness/blob/main/sdks/conformance/README.md) for the scope and limits of that check.

## Shared document retrieval (Rust core)

Document format detection, YAML/JSON parsing, passage indexing, ranking, and output bounds are implemented in `crates/ish-context`. Bindings should call the shared Rust API rather than maintain language-specific parsers or ranking logic.

### Operations

The C ABI exposes these operations through `ish_ffi_call`:

- `context.document.inspect` with `{ "handle": "…", "key": "…" }`
- `context.document.search` with `{ "handle": "…", "key": "…", "query": "…", "limit": 6 }`
- `context.document.compare` with `{ "handle": "…", "key": "…", "queries": [{ "label": "A", "query": "…" }], "limit_each": 1 }` for a single-call comparison of labeled alternatives.
- `context.document.read` with `{ "handle": "…", "key": "…", "start_line": 1, "end_line": 80 }`; use `path` for a JSON/YAML path and set `full: true` for a deliberate full read.
- `context.document.stats` with `{ "handle": "…", "key": "…" }`
- `context.read_formatted` with `{ "handle": "…", "key": "…", "start_line": 1 }` for a numbered, bounded slice.
- `context.search_formatted` with `{ "handle": "…", "key": "…", "query": "…", "use_regex": false, "max_matches": 10 }` for numbered matches with surrounding lines.
- `context.list_formatted` with `{ "handle": "…" }` for compact entry sizes, revisions, and previews.

### Formats and retrieval

The shared core detects JSON, YAML, common source-code declarations, Markdown, and plain text. Search results retain structural paths or source line locations.

Large reads are progressive by default, and explicit full reads are counted in per-entry retrieval statistics.

### Storage directories

Context stores can accept an optional storage directory. Rust creates and canonicalizes the root, validates relative filenames against it, and performs file reads and writes through `context.file.read` and `context.file.write`.

- `ContextStore.read_file(request)` and `write_file(request)` call those operations on the store's storage directory (`readFile` / `writeFile` in TypeScript and Java, `ReadFile` / `WriteFile` in Go and C#); each has an async twin.

### Context agent tools

All SDKs obtain the Rust-generated Context tool catalog through `ContextStore.agent_tools(request)` (`agentTools` in TypeScript and Java, `AgentTools` in Go and C#). The catalog includes:

- the progressive `blackboard` tool;
- the shared write/read/list/grep/slice tools;
- rooted artifact read/write/list tools, when storage is configured.

An optional default key can be attached to the blackboard descriptor, so the same tool works over a selected document without repeating its key on every call.

- The answer is a `ContextAgentToolsResponse` whose `tools` are the Rust-generated tool descriptors, the same in every SDK.
- The `ProgressiveContext` facade (every SDK) returns only the progressive Blackboard tool.
- `ContextAgentToolsRequest.blackboard_only` asks `ContextStore.agent_tools` for the same descriptor (`BlackboardOnly` in Go and C#, `withBlackboardOnly` in Java).

## Durable agent state

Conversation history, working context, and long-term memory are separate state surfaces:

| Surface | What it holds | Default |
| --- | --- | --- |
| Conversation history | Messages of an agent run | Stored in the persistence backend when a run supplies both a persistence handle and a stable session ID; otherwise each run is independent |
| `ContextStore` | Working state for the current task or agent collaboration | In-memory |
| `MemoryStore` | Searchable information retained across sessions | In-memory |

### Persisting a store

1. Pass the handle of an existing `PersistenceStore` (`PersistenceStore.create`, or `IshClient.open_persistence_connector` for a host backend) and a non-empty namespace.
2. Reopen the store with the same backend and namespace to load its saved state.
3. Choose separate namespaces for users, tenants, or projects.

Only portable JSON entries are durable. The `ish-server memories` CLI inspects its own memory table and does not enumerate SDK `MemoryStore` namespaces.

### Durable stores

Every SDK makes a store durable the same way: the create request names the `PersistenceStore` and the namespace.

| Language | Durable form |
| --- | --- |
| Python | `ContextStore.create(client, ContextCreateRequest(persistence_handle=store.handle_id(), namespace="user-42"))`, and the same for `MemoryStore` with `MemoryCreateRequest` |
| TypeScript | `ContextStore.create(client, { persistence_handle: store.handleId(), namespace: "user-42" })`, and the same for `MemoryStore` |
| Go | `ish.ContextStore{}.Create(client, ish.ContextCreateRequest{PersistenceHandle: &handle, Namespace: &namespace})`, and the same for `MemoryStore` |
| C# | `ContextStore.Create(client, new ContextCreateRequest { PersistenceHandle = store.HandleId(), Namespace = "user-42" })`, and the same for `MemoryStore` |
| Java | `ContextStore.create(client, new ContextCreateRequest().withPersistenceHandle(store.handleId()).withNamespace("user-42"))`, and the same for `MemoryStore` |
| Rust | `ContextStore::create(&client, ContextCreateRequest { persistence_handle: Some(store.handle_id()?.into()), namespace: Some("user-42".into()), ..Default::default() })`, and the same for `MemoryStore` |

## Agent HTTP server

Every SDK exposes the same `AgentHttpServer`: a handle over the Rust agent HTTP server, opened with
`IshClient.open_http_server(request, handlers)` (`openHttpServer` in TypeScript and Java, `OpenHttpServer` in Go and C#)
and driven with `start`, `address` and `stop`. The request carries one `HttpServerOptions` whose every default (host
`127.0.0.1`, port 8000, limits and timeouts) is Rust's; the handlers are the host callbacks, keyed by name.

Rust owns the socket: it binds, accepts, reads, admits, routes, keeps connections alive, times requests out, detects
clients that leave, frames responses and event streams, and delivers the approval webhook. The SDK only runs the
callbacks Rust calls, under its native cancellation, and serves stream producers one item per pull.

The optional `ish-server` binary is a separate Control Plane service rather than an agent HTTP server.

## Shared output helpers

| Helper | Facade (every SDK) | Client operation | Rust operation |
| --- | --- | --- | --- |
| Output offload | `ContextOffloader.offload(request)` | `context_offload_output` | `context.offload_output` |
| Prompt-cache text block | `PromptCache.mark_cacheable_text(request)` | `model_cacheable_text` | `model.cacheable_text` |

The method names follow each language's spelling (`offload` / `Offload`, `markCacheableText` / `MarkCacheableText`, `contextOffloadOutput` / `ContextOffloadOutput`).

Output offload returns small outputs as absent. Oversized outputs are written to the configured directory and replaced with a bounded preview.

## Host-ergonomics layer (the only allowed differences)

All six SDKs share one surface and one behaviour, decided by the Rust core. The things in this table differ only because each
language provides them in its own way. They form a bounded host-ergonomics layer: it changes how a call is
written, never what happens. Rust semantics, results, error codes, error messages and cleanup behaviour are the
same in all six SDKs, and the shared conformance suite checks them in every SDK.

| Area | Python | TypeScript | Go | C# | Java | Rust | Identical underneath |
|---|---|---|---|---|---|---|---|
| Async model | `async`/`await` (handlers return awaitables) | `Promise` | `*Future[T]` with `Wait()` (an asynchronous handler returns the function that awaits its result) | `Task<T>` | `CompletableFuture<T>` (handlers return `CompletionStage`) | `async fn` (Tokio) | Every async form runs the same Rust operation through the SDK's one generated async helper, with the same result and errors as the blocking form |
| `Cancellation.wait` | blocks | returns a `Promise` (Node has one thread, so blocking would stop callbacks) | blocks | blocks | blocks | blocks | Rust decides the timeout (`WaitTimeout`) and the cancelled state; a pending wait keeps the process alive everywhere |
| Error types | `IshError` subclasses | `IshError` subclasses (of `Error`) | `Error` and one wrapper struct per class, checked with `errors.As` | `IshException` subclasses | `IshException` subclasses | `Error` with a typed class per code (`TryFrom<Error>`) | The same catalogue code, message, details and cause in every SDK |
| Value types | `int`, `None` | `number` up to 2^53 and exact `bigint` beyond, `undefined` | `int64` / `*big.Int`, `nil` pointer | `long` / `Number`, `null` | `Long` / `BigInteger`, `null` | `i64` / `Number`, `None` | The same value and wire JSON; Rust's `JsonNumber` decides each number's kind |
| Name spelling | `snake_case` | `camelCase` methods, wire-name members | `PascalCase` | `PascalCase` | `camelCase` methods | `snake_case` | One name per operation, member and constant; only the case convention differs |
| Member access | attributes | properties | struct fields | properties | `getX()` accessors and `withX(...)` setters (Java has no property syntax) | `pub` fields | The same members with the same values; an unset member reads as the language's absent value and is absent on the wire |
| Optional and default parameters | default arguments | optional parameters | pass `nil` for an optional pointer | default arguments | overloads (for example `DurableWorkflow.runGraph(request, handlers)` up to `runGraph(request, handlers, fallback, cancel)`) | pass `None` for an optional `Option` | The same parameters in the same order; every overload set covers each combination of the optional ones, and an omitted one means what `None` means |
| Keyword and clash escaping | trailing `_` (`from_`) | trailing `_` on locals and parameters; members keep the wire name | trailing `_` on a parameter named like a Go keyword; members are `PascalCase` | `@` prefix on a keyword parameter; a member named like its type or an `object` member gets a trailing `_` | trailing `_` on a reserved word, kept by the accessors (`withDefault_`, `getDefault_`) | raw identifier (`r#type`); `self`, `Self`, `crate` and `super` get a trailing `_` | The wire key is never changed; only the host name is escaped |
| Construction syntax | keyword arguments | object literals with optional fields | pointer fields with `omitzero` | object initializers | `new T().withX(...)` | `Option<T>` with `..Default::default()` | An unset member is absent on the wire; Rust refuses a missing required member |
| Nullability annotations | `T \| None` | `T?` | `*T` | `T?` | nullable getters, `Optional<T>` | `Option<T>` | Identical wire behaviour |
| Stream iteration | `for` / `async for` | `for...of` / `for await` | `Iter()` / `AIter()` | `foreach` / `await foreach` | `Iterable` / `Flow.Publisher` | `Iterator` / `Stream` | The same pulls, events and errors |
| Time and durations | `float` seconds | `number` seconds | `*float64` seconds | `double?` seconds | `Double` seconds | `Option<f64>` seconds | Rust validates the value and converts it to milliseconds (`WaitTimeout`) |
| Map key order | insertion order | integer keys first | unordered | unordered | insertion order | sorted | JSON objects are unordered, so the wire meaning is the same |
| Open enums | `str` subclass | string union and constants | `type X string` | `readonly struct` | `record` | `struct` over a string | The same wire strings, and unknown values are accepted the same way |
| Native library file | bundled in the wheel | bundled in the npm package | embedded per-platform Go module, extracted to a cache file | bundled in the NuGet package | extracted from the jar to a cache file | linked into the crate | The same lookup order (explicit path, `ISH_NATIVE_LIBRARY`, bundled copy, system loader), errors and ABI check |
| Cleanup without `close` | finalizer | `FinalizationRegistry` | `runtime.AddCleanup` | finalizer | `Cleaner` | `Drop` | Calling `close` gives identical behaviour; only the timing of garbage-collected cleanup differs |
| Blocking call inside a running event loop | blocks the loop (a handler awaiting that loop deadlocks) | blocks the event loop | blocks one goroutine | blocks one thread | blocks one thread | blocks the runtime thread (single-thread Tokio can deadlock) | Avoid it: use the async form. The Rust operation, result and errors are the same |
| Process exit with async work in flight | exits when `main` returns | stays alive until in-flight async work finishes | exits when `main` returns | exits when `main` returns | exits when `main` returns | exits when `main` returns | Await or close your work before exiting; Rust behaviour is the same |
| Null client options | not applicable (types forbid it) | not applicable (types forbid it) | not applicable (value type) | not applicable (types forbid it) | `IshClient.open(null)` means default options | not applicable (types forbid it) | Opening with default options is the same everywhere |
| "Library already loaded" check | file identity | file identity | file identity | OS module handle | file identity | not applicable (linked in) | The same outcome and catalogue error |
| Invalid characters in C-string arguments (operation name, error code, library path) | raises Python's `UnicodeEncodeError` | escaped, then refused by Rust | refused by Rust | refused by Rust | refused by Rust | not representable | Invalid characters in JSON text are refused by Rust in all six |
| Async results from blocking handlers | awaitables | real `Promise`s only | cannot compile | cannot compile | cannot compile | cannot compile | Refused through Rust's `async_handler_in_sync_call` error |
| Cleanup syntax | `with` / `async with` | `using` / `Symbol.dispose` | `defer Close()` | `using` / `IDisposable` | try-with-resources / `AutoCloseable` | `Drop` | `close` is the same Rust call: closing twice does nothing, and using a closed object raises the same catalogue error |

Anything not in this table is a difference to fix, not a language idiom.

## Shared runtime contract

Python, TypeScript, Go, C#, Java, and Rust use the shared Rust agent loop and Rust operations for provider requests, tool dispatch, persistence, policy, context, workflow state, evaluation primitives, and protocol state. Their public APIs also contain host adapters for callbacks, async runtimes, and transports.

### Tools and callbacks

Agent tools may be implemented as Rust operations or host-language callbacks. Rust owns schema handling, approval gates, dispatch order, and run lifecycle.

- Every SDK builds a handler with `Handler.blocking(f)` or `Handler.asynchronous(f)` (`Blocking` / `Asynchronous` in Go and C#).
- An asynchronous handler returns an awaitable in Python, a `Promise` in TypeScript, a `Task` in C#, a `CompletionStage` in Java and a future in Rust; in Go it starts the work and returns the function that awaits the result.
- Cancellation stops later dispatches, but does not forcibly interrupt a host callback already running.

### Typed bindings

| Facility | Bindings |
| --- | --- |
| Evaluation primitives | `EvaluationClient` |
| Event delivery and mailboxes | `EventBus`, `BoundedMailbox`, `DurableMailbox` |
| Filesystem and WASI | `Sandbox` |
| Security | portable security controls |

Rust owns the shared scoring, event state, quotas, sandbox filesystem behavior, WASI execution, durable lease transitions, permission checks, and sanitization. Evaluation run scheduling and host callback invocation integrate with the language runtime.

### Process sandbox

The `ProcessSandbox` profile defaults (15 CPU seconds and 512 MiB) are resolved in Rust and exposed as:

- `Sandbox.execute_process(request)` (with `Sandbox.process_options(request)` for the resolved profile) in Python and Rust;
- `Sandbox.executeProcess` / `Sandbox.processOptions` in TypeScript and Java;
- `Sandbox.ExecuteProcess` / `Sandbox.ProcessOptions` in Go and C#;
- the `process_sandbox` member of `SandboxCreateRequest` selects the process profile.

Security limits:

- Shell children do not directly inherit arbitrary application variables; they receive a small environment allowlist.
- This reduces ambient credential exposure, but it is not a complete secret boundary, because host-shell execution can inspect other host resources.
- Kernel-isolated execution denies network access unless enabled, but current profiles still allow host filesystem reads.
- Use WASI or a container/VM with minimal mounts when untrusted code must not read host files or secrets.

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir DIR` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.

The same control plane runs inside the application through `libish_core` (the default-on `server` feature):

- Operations: `control_plane.start`, `control_plane.status`, and `control_plane.stop`, wrapped by `ControlPlaneServer` in every SDK.
- Admin key: at least 32 characters. Pass `admin_api_key` or set `ISH_ADMIN_API_KEY`. With neither, Rust generates a random 64-character key for this server and returns it (`admin_api_key` in the start response; the facade's `admin_api_key()` / `adminApiKey()` / `AdminApiKey()` accessor, `getAdminApiKey()` in Java).
- Port 0 binds a free port; the facade reports the bound `url()` and `address()` (`Url()` / `Address()` in Go and C#, `getUrl()` / `getAddress()` in Java).
- A library built without the feature fails these operations with code `feature_disabled`.

```python
import ish

client = ish.IshClient.open(ish.ClientOptions())
server = ish.ControlPlaneServer.create(client, ish.ControlPlaneStartRequest(port=0, database_path="control.sqlite3"))
print(server.url(), server.status(ish.ControlPlaneStatusRequest()).running)
server.close()
client.close()
```

Every SDK has the same `ControlPlaneServer` facade:

| Language | Constructor (each has an async twin) |
| --- | --- |
| Python | `ish.ControlPlaneServer.create(client, request)`, `create_async` |
| TypeScript | `ControlPlaneServer.create(client, request)`, `createAsync` |
| Go | `ish.ControlPlaneServer{}.Create(client, request)`, `CreateAsync` |
| C# | `ControlPlaneServer.Create(client, request)`, `CreateAsync` |
| Java | `ControlPlaneServer.create(client, request)`, `createAsync` |
| Rust | `ControlPlaneServer::create(&client, request)`, `create_async` |

`attach(client, handle)` takes ownership of a handle you hold, and `close()` releases it, in every SDK.

## Durable workflows with storage connectors

One engine runs durable workflows in every SDK:

| Language | Workflow API |
| --- | --- |
| All six | `DurableWorkflow`, created with `DurableWorkflow.create(client, request, options)`: `run_step` (durable steps), `run_host_step` (host steps) and `run_graph(request, handlers, fallback, cancellation)`, which runs a built graph with one `ToolHandler` per graph handler name. The graph builder is `WorkflowGraphBuilder`. |

The methods are spelled `runStep` / `runGraph` in TypeScript and Java, `RunStep` / `RunGraph` in Go and C#.

The engine runs ordinary persisted steps and declarative fan-out/join, bounded map work, Rust-evaluated JSON conditions and loops, approval gates, and compensation. Rust owns routing, reducers, bounds, and WAL replay.

To store WAL records in an existing backend, a host supplies a storage connector:

| Language | Storage connector |
| --- | --- |
| Python | `client.open_persistence_connector(request, storage, storage_close)` |
| TypeScript | `client.openPersistenceConnector(request, storage, storageClose)` |
| Go | `client.OpenPersistenceConnector(request, storage, storageClose)` |
| C# | `client.OpenPersistenceConnector(request, storage, storageClose)` |
| Java | `client.openPersistenceConnector(request, storage, storageClose)` |
| Rust | `client.open_persistence_connector(request, storage, storage_close)` |

Each returns a `PersistenceStore`; `storage` is a `StorageHandler` and `storage_close` an optional `StorageCloseHandler`. Each has an async twin.

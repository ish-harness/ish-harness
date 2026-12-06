# Language SDKs

This directory contains the user-facing language SDKs for the Isolated State Harness (`ish`):

The C ABI is synchronized at version 1.100 with 372 operation names and 219
published request schemas. The Rust workspace provides shared execution and
state operations. SDKs expose typed APIs plus callback, runtime, and
native transport adapters. The declared six-SDK conformance catalog contains
150 cases (900 case-and-SDK pairs); see [`conformance/README.md`](conformance/README.md)
for its coverage and platform-specific limits. The inventories contain 5,976
SDK declarations with zero unmapped items. The Rust inventory maps all 2,334
declarations across 13 crates to portable contracts or explicitly Rust-specific
API records. CI reports are attached to workflow runs.

- **[`python/`](python/)**: Native Python SDK powered by `crates/ish-py` via PyO3 & Maturin.
- **[`typescript/`](typescript/)**: TypeScript / Node.js SDK bridging to the native core.
- **[`java/`](java/)**: Java SDK bridging to the native core.
- **[`csharp/`](csharp/)**: .NET / C# SDK bridging to the native core.
- **[`go/`](go/)**: Go (`cgo`) SDK dynamically loading `libish_core`.
- **[`c/`](c/)**: C ABI header (`include/ish.h`), ABI specifications, and dynamic loading examples.

## Native platform builds

The configured native targets are Linux x86-64, Linux ARM64 (AArch64), macOS
ARM64, and Windows x86-64. A shared library must match the host operating
system and CPU architecture. Python wheels and the TypeScript package include
native artifacts; Go, C#, and Java load the matching Rust library, while Rust
builds the crate for its selected target.

CI is configured to run the six-SDK conformance suite on all four native
targets and compare normalized reports before the platform gate passes. See
[`conformance/README.md`](conformance/README.md) for the scope and limits of
that check.

## Shared document retrieval (Rust core)

Document format detection, YAML/JSON parsing, passage indexing, ranking, and output bounds are implemented in `crates/ish-context`. Bindings should call the shared Rust API rather than maintain language-specific parsers or ranking logic. The C ABI exposes these operations through `ish_ffi_call`:

- `context.document.inspect` with `{ "handle": "…", "key": "…" }`
- `context.document.search` with `{ "handle": "…", "key": "…", "query": "…", "limit": 6 }`
- `context.document.compare` with `{ "handle": "…", "key": "…", "queries": [{ "label": "A", "query": "…" }], "limit_each": 1 }` for a single-call comparison of labeled alternatives.
- `context.document.read` with `{ "handle": "…", "key": "…", "start_line": 1, "end_line": 80 }`; use `path` for a JSON/YAML path and set `full: true` for a deliberate full read.
- `context.document.stats` with `{ "handle": "…", "key": "…" }`
- `context.read_formatted` with `{ "handle": "…", "key": "…", "start_line": 1 }` for a numbered, bounded slice.
- `context.search_formatted` with `{ "handle": "…", "key": "…", "query": "…", "use_regex": false, "max_matches": 10 }` for numbered matches with surrounding lines.
- `context.list_formatted` with `{ "handle": "…" }` for compact entry sizes, revisions, and previews.

Context stores can accept an optional storage directory. Rust creates and
canonicalizes the root, validates relative filenames against it, and performs
file reads and writes through `context.file.read` and `context.file.write`.
`listFiles()` uses the shared Rust directory-listing operation. Python retains
its existing `storage_dir`, `write_file`, `read_file`, and `list_files` API.

All SDKs can obtain the Rust-generated Context tool catalog through
`ContextStore.agentTools()`. An optional default key can be attached to the
blackboard descriptor so the same tool works over a selected document without
repeating its key on every call. It includes the progressive `blackboard` tool and
the shared write/read/list/grep/slice tools; when storage is configured it also
includes rooted artifact read/write/list tools. Python's existing `Context.get_tools()`
continues to return callable `Tool` objects and routes their portable actions
through the same Rust implementation.

The Python `ProgressiveContext` convenience, which returns only the progressive
Blackboard tool, is also available as `ProgressiveContext` in TypeScript, C#,
Java, and Go. Each implementation selects the same Rust-generated descriptor and
preserves its SDK's existing context API.

The shared core detects JSON, YAML, common source-code declarations, Markdown, and plain text. Search results retain structural paths or source line locations. Large reads are progressive by default, and explicit full reads are counted in per-entry retrieval statistics.

## Durable agent state

Conversation history, working context, and long-term memory are separate state
surfaces. Conversation messages are stored in the configured persistence
backend when an agent run supplies both a persistence handle and a stable
session ID. Without those options, each run is independent. `ContextStore` is
working state for the current task or agent collaboration; `MemoryStore` is
searchable information retained across sessions. Both are in-memory by default.
To persist either store, pass an existing `PersistenceStore` (or Python
`SQLiteLogger` / `ConnectorPersistence`) and a non-empty namespace. Reopen a
store with the same backend and namespace to load its saved state; choose
separate namespaces for users, tenants, or projects. Python's opaque host
objects in `Context` remain process-local; only portable JSON entries are
durable. The `ish-server memories` CLI inspects its own memory table and does
not enumerate SDK `MemoryStore` namespaces.

The language APIs keep their existing in-memory constructors and add explicit
durable forms: Python `Context(persistence=store, namespace="user-42")` and
`MemoryStore(persistence=store, namespace="user-42")`; TypeScript accepts
`{ persistence, namespace }` options on `ContextStore` and `MemoryStore`; Go
provides `NewContextStoreWithPersistence` and `NewMemoryStoreWithPersistence`;
C# and Java provide `ContextStore` and `MemoryStore` constructor overloads that
take a `PersistenceStore` and namespace. Rust's low-level equivalents are
`SqliteWalLogger` application records and the shared `context.create` and
`memory.create` operations.

Python, TypeScript, Go, C#, and Java expose host-native agent HTTP server
adapters. Python keeps `HTTPServer`; TypeScript, Go, and Java provide
`AgentHttpServer`; C# provides the optional `Ish.Harness.AspNetCore` adapter. Each
delegates bind, authorization, body checks, and route planning to shared Rust
operations while the SDK handles its native socket and streaming APIs. The
Rust SDK exposes the shared policy operations, while the optional `ish-server`
binary is a separate Control Plane service rather than an agent HTTP adapter.

`ContextOffloader` in all SDKs calls the same Rust output offload operation.
Small outputs are
returned as absent; oversized outputs are written to the configured directory
and replaced with a bounded preview.

The prompt-cache text-block helper is also shared: Python's
`mark_prompt_cacheable`, TypeScript's `markPromptCacheable`, and the C#/Java/Go
`PromptCache` methods all call the Rust `model.cacheable_text` operation.

## Shared runtime contract

Python, TypeScript, C#, Java, and Go use the shared Rust agent loop and Rust
operations for provider requests, tool dispatch, persistence, policy, context,
workflow state, evaluation primitives, and protocol state. Their public APIs
also contain host adapters for callbacks, async runtimes, and transports.

Agent tools may be implemented as Rust operations or host-language callbacks.
Rust owns schema handling, approval gates, dispatch order, and run lifecycle.
Callbacks follow each language's async model: Python and TypeScript await
callbacks natively; C# accepts `ValueTask` and Java accepts `CompletionStage`
through synchronous C-ABI callback adapters. Cancellation stops later
dispatches, but does not forcibly interrupt a host callback already running.

Typed bindings expose Rust evaluation primitives (`EvaluationClient`), event
delivery (`EventBus`), bounded mailboxes (`BoundedMailbox`), and durable
mailboxes (`DurableMailbox`) plus filesystem and WASI facilities (`Sandbox`)
and portable security controls in TypeScript, C#, Java, and Go. Python also
exposes async evaluation and event APIs. Rust owns the shared scoring, event
state, quotas, sandbox filesystem behavior, WASI execution, durable lease
transitions, permission checks, and sanitization. Evaluation run scheduling
and host callback invocation integrate with the language runtime. Python's
`EventBus` uses Rust-backed subscribe/poll and direct publish operations; a
shared Rust callback dispatcher is future work.
The `ProcessSandbox` profile defaults (15 CPU seconds and 512 MiB) are resolved
in Rust and exposed as `ProcessSandbox` in Python and `executeProcessSandbox`
through the TypeScript, C#, Java, and Go `Sandbox` APIs.
Shell children do not directly inherit arbitrary application variables; they
receive a small environment allowlist. This reduces ambient credential
exposure, but it is not a complete secret boundary because host-shell execution
can inspect other host resources. Kernel-isolated execution denies network
access unless enabled, but current profiles still allow host filesystem reads;
use WASI or a container/VM with minimal mounts when untrusted code must not read
host files or secrets.

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.


## Durable workflows with storage connectors

`DurableWorkflow` is the shared workflow primitive across Python, TypeScript, Go, C#, and Java; Rust exposes the same engine as `Workflow`. The same object runs ordinary persisted steps and declarative fan-out/join, bounded map work, Rust-evaluated JSON conditions and loops, approval gates, and compensation. Rust owns routing, reducers, bounds, and WAL replay. A host can supply `StorageConnector` through Python `ConnectorPersistence` or `PersistenceStore.fromConnector` / `FromConnector` (TypeScript, Go, C#, Java) to store WAL records in an existing backend.

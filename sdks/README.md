# Language SDKs

This directory contains the user-facing language SDKs for the Isolated State Harness (`ish`). Every SDK calls the shared Rust runtime through the C ABI of `libish_core`, and the SDKs are generated from specs the Rust core publishes.

## At a glance

- **C ABI:** version 7.0, with 531 operation names and 531 published request schemas.
- **Division of work:** the Rust workspace provides shared execution and state operations. SDKs expose typed APIs plus callback, runtime, and native transport adapters.
- **Conformance:** every `sdk` case of the six-SDK catalog runs in all six SDKs. The [conformance guide](https://github.com/ish-harness/ish-harness/blob/main/sdks/conformance/README.md) has the current case and declaration counts, its coverage and its platform-specific limits.
- **API inventories:** the public declarations of all six SDKs and of the Rust workspace are mapped, with zero unmapped items. Go, C#, Java, Python and TypeScript are generated and checked by [`generator/check_generated.py`](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/check_generated.py).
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
  with a hard handler timeout (answered 504). Both are settings on `HttpServer`
  (`request_timeout_seconds` / `handler_timeout_ms` in Python, TypeScript and Rust,
  `RequestTimeoutSeconds` / `HandlerTimeoutMs` in Go and C#, `withRequestTimeoutSeconds` / `withHandlerTimeoutMs` in Java).

## Native platform builds

- Configured native targets: Linux x86-64, Linux ARM64 (AArch64), macOS ARM64, and Windows x86-64.
- A shared library must match the host operating system and CPU architecture.
- Python wheels, the TypeScript package, the `Ish.Harness` NuGet package, and the Maven artifact include native artifacts for those targets.
- The Go module embeds the library for those targets, one Go module per platform (`sdks/go/native/<goos>-<goarch>`), and extracts it before loading. Rust builds the crate for its selected target. `ISH_NATIVE_LIBRARY` overrides the bundled copy.

The Cross-SDK Behavioral Parity workflow (`.github/workflows/parity.yml`) runs on every push to `main` beside CI, weekly, and on demand; a release does not wait for it. It runs the six-SDK conformance suite on all four native targets and compares the normalized reports. See the [conformance guide](https://github.com/ish-harness/ish-harness/blob/main/sdks/conformance/README.md) for the scope and limits of that check.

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

A `Context` can accept an optional storage directory. Rust creates and canonicalizes the root, validates relative filenames against it, and performs file reads and writes through `context.file.read` and `context.file.write`.

- `Context.storage_directory()` is a method in every SDK (`storageDirectory()` in TypeScript and Java, `StorageDirectory()` in Go and C#), like every other value a creating operation returns.
- `Context.read_file(filename)` and `write_file(filename, content)` call those operations on the context's storage directory (`readFile` / `writeFile` in TypeScript and Java, `ReadFile` / `WriteFile` in Go and C#); each has an async twin.

### Context agent tools

An agent gets the Rust-generated Context tool catalog by being given the context: `Agent(context=context)` (`context` in every SDK, a member of `Agent`). There is no method to call and no tool list to pass. The catalog includes:

- the progressive `blackboard` tool;
- the shared write/read/list/grep/slice tools;
- rooted artifact read/write/list tools, when storage is configured.

The same holds for `Memory`, `Sandbox`, `EventBus`, `Plan`, `Skills`, web access and MCP servers: each is a member of `Agent`, and Rust builds its tools. The tool descriptors are the same in every SDK.

## Durable agent state

Conversation history, working context, and long-term memory are separate state surfaces:

| Surface | What it holds | Default |
| --- | --- | --- |
| Conversation history | Messages of an agent run | Stored in the persistence backend when a run supplies both a persistence handle and a stable session ID; otherwise each run is independent |
| `Context` | Working state for the current task or agent collaboration | In-memory |
| `Memory` | Searchable information retained across sessions | In-memory |

### Persisting a store

1. Pass an existing `Persistence` (`Persistence(path=...)`, or `Persistence` with `storage` and optional `storage_close` members for a host backend) and a non-empty namespace.
2. Reopen the store with the same backend and namespace to load its saved state.
3. Choose separate namespaces for users, tenants, or projects.

Only portable JSON entries are durable. The `ish-server memories` CLI inspects its own memory table and does not enumerate SDK `Memory` namespaces.

### Durable stores

Every SDK makes a store durable the same way: the `Persistence` object and the namespace are members of the store, given when the store is constructed (construction is eager: an invalid configuration fails there).

| Language | Durable form |
| --- | --- |
| Python | `Context(persistence=persistence, namespace="user-42")`, and the same for `Memory` |
| TypeScript | `new Context({ persistence, namespace: "user-42" })`, and the same for `Memory` |
| Go | `ish.NewContext(ish.ContextOptions{Persistence: persistence, Namespace: new("user-42")})`, and the same for `Memory` |
| C# | `new Context(persistence: persistence, @namespace: "user-42")`, and the same for `Memory` |
| Java | `new Context(new ContextOptions().withPersistence(persistence).withNamespace("user-42"))`, and the same for `Memory` |
| Rust | `Context::new(ContextOptions::new().persistence(&persistence).namespace("user-42"))?`, and the same for `Memory` |

## Agent HTTP server

Every SDK exposes the same `HttpServer`: a value over the Rust agent HTTP server, built from the tools it serves
(`HttpServer([weather])`, `new HttpServer([weather])`, `ish.NewHttpServer([]ish.Tool{weather}, ish.HttpServerOptionsInit{})`,
`new HttpServer([weather])`, `new HttpServer(List.of(weather), new HttpServerOptionsInit())`, `HttpServer::new([&weather], HttpServerOptionsInit::new())?`) and driven with `start`,
`address` and `stop`.

Pass server settings as constructor members (the options value of Go, Rust, Java and TypeScript, the named parameters of Python and C#); the constructor creates the server and validates its settings. Rust supplies the defaults, including host `127.0.0.1` and port 8000. There is no client to open first.

Rust owns the socket: it binds, accepts, reads, admits, routes, keeps connections alive, times requests out, detects
clients that leave, frames responses and event streams, and delivers the approval webhook. The SDK only runs the
callbacks Rust calls, under its native cancellation, and serves stream producers one item per pull.

A client that shuts down its sending side after the request (a half-close) is still answered. It has left when its
connection is reset or a write to it fails. A closed connection looks like a half-close until something is written, so
after the end of a client's input the server writes to it, first after 100 ms and then less often, up to every
`keepalive_seconds`:

- before a response or event, a `100 Continue` interim response, which HTTP/1.1 clients pass over (some limit how many
  they take);
- in an event stream, a comment line;
- in NDJSON, a space, which JSON allows before the next record; a stream that ends with no further record ends with
  spaces on a line of their own;
- to HTTP/1.0, which has no interim responses, the first nine bytes of the response, one at a time: a client that
  closes later than that during a silent run is noticed only when the answer is written.

The optional `ish-server` binary is a separate Control Plane service rather than an agent HTTP server.

## Sessions while a turn runs

`AgentSession` queues and steers messages, answers the model's questions, decides on plans and shows live output and
usage: see [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md) for each operation in its SDK, HTTP and ACP form.

## Fleets and sessions

A `Fleet` is the application's object, not a session's. A job that a session's model launches through the fleet's
launch tool is that turn's subagent: a run your function starts with the job's `delegation` passes the session's mode,
rules and sandbox with its model and tool calls and its subagents, and counts in the session's usage. A job a session's
turn launched ends when that session is closed or deleted: it makes no more model requests, starts no tool, and fails at
its next step with what it used; the fleet and other jobs go on.

What your function does otherwise is your application's code and is not held to the session. A job your own code starts
with `Fleet.launch`, also from a tool of a session, belongs to no session.

Closing or deleting a session does not close the fleet, which other sessions may share; to end jobs before their next step
use `Fleet.cancel`, `drain` or `close`. A fleet job is not a background job: `jobs`, `end_job` and `job_output`
list the commands the session's tools started, nothing else. Fleet jobs are not stored with a session, and a load
resumes none.

## Shared output helpers

Output offload and the prompt-cache text block are internal to the Rust agent loop in 0.2.1: neither is a public class or method in any SDK.

## Host-ergonomics layer (the only allowed differences)

All six SDKs share one surface and one behaviour, decided by the Rust core. The things in this table differ only because each
language provides them in its own way. They form a bounded host-ergonomics layer: it changes how a call is
written, never what happens. Rust semantics, results, error codes, error messages and cleanup behaviour are the
same in all six SDKs, and the shared conformance suite checks them in every SDK.

| Area | Python | TypeScript | Go | C# | Java | Rust | Identical underneath |
|---|---|---|---|---|---|---|---|
| Async model | `async`/`await` (handlers return awaitables) | `Promise` | `*Future[T]` with `Wait()` (an asynchronous handler returns the function that awaits its result) | `Task<T>` | `CompletableFuture<T>` (handlers return `CompletionStage`) | `async fn` (Tokio) | Every async form runs the same Rust operation through the SDK's one generated async helper, with the same result and errors as the blocking form |
| `Cancellation.wait` (Java: `Cancellation.await`, since every Java object has its own `wait`) | blocks | returns a `Promise` (Node has one thread, so blocking would stop callbacks) | blocks | blocks | blocks | blocks | Rust decides the timeout (`WaitTimeout`) and the cancelled state; a pending wait keeps the process alive everywhere |
| Error types | `IshError` subclasses | `IshError` subclasses (of `Error`) | `Error` and one wrapper struct per class, checked with `errors.As` | `IshException` subclasses | `IshError` subclasses | `Error` with a typed class per code (`TryFrom<Error>`) | The same catalogue code, message, details and cause in every SDK |
| Value types | `int`, `None` | `number` up to 2^53 and exact `bigint` beyond, `undefined` | `int64` / `*big.Int`, `nil` pointer | `long` / `Number`, `null` | `Long` / `BigInteger`, `null` | `i64` / `Number`, `None` | The same value and wire JSON; Rust's `JsonNumber` decides each number's kind |
| Name spelling | `snake_case` | `camelCase` methods, wire-name members | `PascalCase` | `PascalCase` | `camelCase` methods | `snake_case` | One name per operation, member and constant; only the case convention differs |
| Member access | attributes | properties | struct fields | properties | `getX()` accessors on value classes and options classes, and `withX(...)` setters on options classes and request values (Java has no property syntax; a handle takes its members in its constructor and has no setters) | `pub` fields | The same members with the same values; an unset member reads as the language's absent value and is absent on the wire |
| Optional and default parameters | required members are positional and optional members are keyword (named) arguments, typed `name, /, **options: Unpack[XRequest]` with required members positional-only (for example `agent.run("And tomorrow?", history=result.history)`) | required members are positional and optional members are a trailing `options` object literal whose keys are the members of the method's request type (`agent.run("And tomorrow?", { history: result.history })`) | the `RunWith` form takes the request as a struct literal (`agent.RunWith("And tomorrow?", types.AgentRunRequest{History: result.History})`) | generated optional named parameters, one per member (`agent.Run("And tomorrow?", history: result.History)`) | the request as the last argument, built with `with` setters (`agent.run("And tomorrow?", new AgentRunRequest().withHistory(result.getHistory()))`) | the `_with` form takes the request, built with chained setters (`agent.run_with("And tomorrow?", AgentRunRequest::new().history(&result.history))`) | The same parameters in the same order; the request type stays in `types` and is what is sent. Rust receives the same request however it was written, and an omitted member means what absent means on the wire |
| Keyword and clash escaping | trailing `_` (`from_`) | trailing `_` on locals and parameters; members keep the wire name | trailing `_` on a parameter named like a Go keyword; members are `PascalCase` | `@` prefix on a keyword parameter; a member named like its type or an `object` member gets a trailing `_` | trailing `_` on a reserved word, kept by the accessors (`withDefault_`, `getDefault_`) | raw identifier (`r#type`); `self`, `Self`, `crate` and `super` get a trailing `_` | The wire key is never changed; only the host name is escaped |
| Construction syntax (eager: a handle is created by its constructor, which runs the creating operation, so an invalid configuration fails there and the first later call carries no setup cost) | `Sandbox(root_dir="./work")`: required members positional, optional members keyword arguments | `new Sandbox({ root_dir: "./work" })`: required members positional, then an optional `SandboxOptions` object literal | `ish.NewSandbox(ish.SandboxOptions{RootDir: new("./work")})` returns the handle and an error; required members come first, then one `SandboxOptions` struct (always passed); a member is a pointer, written `new(12)`, only where its zero value is a meaningful value distinct from absent | `new Sandbox(rootDir: "./work")`: required members first, then optional named parameters | `new Sandbox(new SandboxOptions().withRootDir("./work"))`: required members first, then one `SandboxOptions` value | `Sandbox::new(SandboxOptions::new().root_dir("./work"))?` returns `Result`; required members first, then one `SandboxOptions` value with chained setters taking `impl Into<T>` | An unset member is absent on the wire; Rust refuses a missing required member and an invalid configuration at construction; a required member is positional in every SDK. `<Type>Options` is declared in TypeScript, Go, Rust and Java and not in Python or C# (`<Type>OptionsInit` where the schema already has a type of that name: `HttpServerOptionsInit`) |
| Tool kinds | `class AsyncTool(Tool)` | `class AsyncTool extends Tool` | `ish.Tool{..., IsAsync: true}` | `sealed class AsyncTool : Tool` | `final class AsyncTool extends Tool` | `AsyncTool::new(...)` returns `Tool` | One `Tool` value whose function is blocking or asynchronous; `tool.is_async` tells them apart in every SDK; the same wire bytes and the same refusal |
| Nullability annotations | `T \| None` | `T?` | `*T` | `T?` | nullable getters, `Optional<T>` | `Option<T>` | Identical wire behaviour |
| Stream iteration | `for` / `async for` | `for...of` / `for await` | `Next()` / `NextAsync()` | `foreach` / `await foreach` | `Iterable` / `Flow.Publisher` | `Iterator` / `Stream` | The same pulls, events and errors |
| Time and durations | `float` seconds | `number` seconds | `*float64` seconds | `double?` seconds | `Double` seconds | `Option<f64>` seconds | Rust validates the value and converts it to milliseconds (`WaitTimeout`) |
| Map key order | insertion order | integer keys first | unordered | unordered | insertion order | sorted | JSON objects are unordered, so the wire meaning is the same |
| Open enums | `str` subclass | string union and constants | `type X string` | `readonly struct` | `record` | `struct` over a string | The same wire strings, and unknown values are accepted the same way |
| Native library file | bundled in the wheel | bundled in the npm package | embedded per-platform Go module, extracted to a cache file | bundled in the NuGet package | extracted from the jar to a cache file | linked into the crate | The same lookup order (`ISH_NATIVE_LIBRARY`, bundled copy, system loader), errors and ABI check |
| Cleanup without `close` | finalizer | `FinalizationRegistry` | `runtime.AddCleanup` | finalizer | `Cleaner` | `Drop` | Calling `close` gives identical behaviour; only the timing of garbage-collected cleanup differs |
| Blocking call inside a running event loop | blocks the loop; an async function on that loop that the call cannot end without is refused | blocks the event loop; the same refusal | blocks one goroutine | blocks one thread | blocks one thread | blocks the runtime thread (single-thread Tokio can deadlock) | Avoid it: use the async form. The refusal is `async_handler_in_sync_call`; the Rust operation, result and errors are the same |
| Process exit with async work in flight | exits when `main` returns | stays alive until in-flight async work finishes | exits when `main` returns | exits when `main` returns | exits when `main` returns | exits when `main` returns | Await or close your work before exiting; Rust behaviour is the same |
| Invalid characters in C-string arguments (operation name, error code, library path) | raises Python's `UnicodeEncodeError` | escaped, then refused by Rust | refused by Rust | refused by Rust | refused by Rust | not representable | Invalid characters in JSON text are refused by Rust in all six |
| Async results from blocking handlers | awaitables | real `Promise`s only | a `*Future` returned as `any` | a `Task` or `ValueTask` returned as `object` | a `CompletionStage` returned as `Object` | cannot compile | A blocking call refuses it through Rust's `async_handler_in_sync_call` error; an async call awaits it, and the model reads what it gave |
| Cleanup syntax | `with` / `async with` | `using` / `Symbol.dispose` | `defer Close()` | `using` / `IDisposable` | try-with-resources / `AutoCloseable`; also around a `for` loop over a stream: Java does not tell an `Iterable` that the loop was left early, so without it such a stream is released by the garbage collector | `Drop`; a `for` loop over `&mut stream` that is left early keeps the stream open, and its run going, until the stream is dropped | `close` is the same Rust call: closing twice does nothing, and using a closed object raises the same catalogue error |

A close that fails: an explicit close hands its failure to the caller in the language's way (raise, or returned error); a close the language runs for you where it cannot hand on an error (C# `using`/`Dispose`, Rust `Drop`, a loop that is left) is Rust's warning. Java does not tell a stream that a `for` loop over it was left early: without try-with-resources the stream stays open until it is closed or collected.

In Python and TypeScript a callback may be an async function. In C#, Java, Go and Rust each callback of a run is called on a thread of its own, so it may wait for asynchronous work inside itself; that blocks neither the run, nor other callbacks, nor a cancel.

Anything not in this table is a difference to fix, not a language idiom.

## Shared runtime contract

Python, TypeScript, Go, C#, Java, and Rust use the shared Rust agent loop and Rust operations for provider requests, tool dispatch, persistence, policy, context, workflow state, evaluation primitives, and protocol state. Their public APIs also contain host adapters for callbacks, async runtimes, and transports.

### Tools and callbacks

Agent tools may be implemented as Rust operations or host-language callbacks. Rust owns schema handling, approval gates, dispatch order, and run lifecycle.

- A tool, a subagent, a graph node or a side effect is a plain function. `Tool` takes a blocking function and `AsyncTool` an asynchronous one (in Go, `ish.Tool{..., IsAsync: true}`, the "Tool kinds" row); `Subagent` and `AsyncSubagent` follow the same pattern. The handler types are internal.
- An asynchronous function returns an awaitable in Python, a `Promise` in TypeScript, a `Task` in C#, a `CompletionStage` in Java and a future in Rust; in Go it starts the work and returns the function that awaits the result.
- Cancellation stops later dispatches, but does not forcibly interrupt a host callback already running.

### Images on Chat Completions

A tool message of Chat Completions carries text only, so images that tools return are sent in one user message after the tool results. A turn that returns images therefore ends on a user message. Some chat templates drop the reasoning of the turns before the last user message: the model may then not see its earlier reasoning, although ish sends it. Responses, Anthropic and Gemini carry the images in the tool result or beside it in the same message.

### What Chat Completions providers do not give

Many servers speak Chat Completions (`openai_chat`), and each reports what it chooses to. ish sends the same requests to all of them, and with some of them has less to work with:

- Reasoning: ish shows and sends back the reasoning of a reply only when the server streams it (`reasoning`, `reasoning_content` or `reasoning_details`). OpenAI's own endpoint does not, so its reasoning models start each turn without their earlier reasoning; use `openai_responses`, where it comes back encrypted.
- Token counts: `cache_write_tokens` is always 0, because this API has no such count. `cached_prompt_tokens` and `reasoning_tokens` are 0 when the server leaves them out, which does not mean that nothing was cached or reasoned. When a server reports no usage at all, ish works with its own estimates of the context and warns with `usage_missing`.
- Reasoning effort: any text is sent as given, so a level the model does not have is refused by the server, not by ish.
- End of a reply: some servers send no finish reason. ish then takes the reply as complete when it ends with `[DONE]` and every tool call in it is whole, and otherwise repeats the request as for a broken stream.

### Agent runs

Construct an `Agent` directly. Use `subagents` for host subagents and `subagent_definitions` for declarative definitions. Run and stream options include `approved_actions`, `history`, `trace_id`, `trace_context`, `checkpoint_run_id` and `resume_checkpoint`.

`Graph.add_node` returns the node index. `McpServer` registers tools supplied to `handle` or `serve_stdio`. An unknown skill read returns `{"content": null}`. Tool names beginning with `__ish_` are reserved and refused.

`ProviderKind` carries an open string value. Rust validates provider support. Typed errors take a message and, where applicable, a details record. The root error takes message, code, details and cause.

### Typed bindings

| Facility | Bindings |
| --- | --- |
| Evaluation primitives | `Evaluation`, `EvalRun` |
| Event delivery and mailboxes | `EventBus`, `Mailbox` (durable when given a `path`) |
| Filesystem and WASI | `Sandbox` |
| Security | portable security controls |

Rust owns the shared scoring, event state, quotas, sandbox filesystem behavior, WASI execution, durable lease transitions, permission checks, and sanitization. Evaluation run scheduling and host callback invocation integrate with the language runtime.
- Debug text (`repr`, `ToString`, `%v`, `util.inspect`, `Debug`) shows the names of secret members and never their values. An MCP `url`, `mcp_servers` and `webhook_url` are hidden whole; `base_url`, a remote agent's `url`, an OTLP `endpoint` and an MCP server's `command` and `args` are shown, so put credentials in the key, header and env members.

### Process sandbox

The `ProcessSandbox` profile defaults (15 CPU seconds and 512 MiB) are resolved in Rust and exposed as:

- `Sandbox.execute` (with `Sandbox.process_options` for the resolved profile) in Python and Rust;
- `Sandbox.execute` / `Sandbox.processOptions` in TypeScript and Java;
- `Sandbox.Execute` / `Sandbox.ProcessOptions` in Go and C#;
- the `process_sandbox` member of `SandboxCreateRequest` selects the process profile.

Security limits:

- A process that a command leaves in the background ends when the sandbox is closed (not with `isolated`); one that cannot be ended is named in the close warnings.
- Shell children do not directly inherit arbitrary application variables; they receive a small environment allowlist.
- ish removes its own credentials (the model providers' keys, `ISH_ADMIN_API_KEY`, the tracing exporters' secrets), the variables `secret_env_vars` names, and every variable whose value holds one of them (shorter secrets than 16 characters only as a whole value, and only those of `secret_env_vars`). A sandbox with `isolated` passes on every other variable. ish leaves the environment of the host process as it is, and a command may be able to read it: other secrets are the host's to remove.
- This reduces ambient credential exposure, but it is not a complete secret boundary, because host-shell execution can inspect other host resources.
- Kernel-isolated execution denies network access unless enabled, but current profiles still allow host filesystem reads.
- Use WASI or a container/VM with minimal mounts when untrusted code must not read host files or secrets.

### Containers and an application's own sandbox

A `Sandbox` runs the commands and file tools of an agent in one of three places:

| Built with | Commands and files |
|---|---|
| `root_dir` | a folder of this machine, as above |
| `container` | a container on this machine, through the installed `docker` or `podman` |
| `backend` | wherever the application's functions put them |

```python
from ish import Agent, Sandbox
from ish.types import ContainerOptions

sandbox = Sandbox(container=ContainerOptions(image="python:3.12-slim"))
agent = Agent(model="openai:gpt-4o", preset="coding", sandbox=sandbox)
```

The `coding` preset puts the workspace's `AGENTS.md`, `CLAUDE.md` and `.agents/AGENTS.md` into the system prompt. A workspace may be a cloned repository, so a file is read
only when it is a regular file in the workspace folder once every link is resolved (`AGENTS.md` may link to `CLAUDE.md`, not out of the folder), and only its first 256 KiB.
The run warns of a file that is left out (`instructions_not_loaded`) or cut (`instructions_cut`).

The container starts with the first command or file. It has no network unless `network` is true, sees no folder of the machine unless `mounts` names it, and gets no variable
that `environment` does not name. The image needs a POSIX shell and the usual small programs. Each session has a container of its own; `scope="shared"` uses one for all.
`Sandbox.close()` removes the containers.

With `mount_workspace=True` a session works in the folders of the machine it was given: `agent.start_session(cwd="/home/me/project")` mounts that folder, and each of
`additional_folders`, at its own path for the commands to change. Without it `cwd` is a path inside. The folders are fixed while the session is open, and a fork has a container of
its own: files outside the mounts are not copied, which its model is told.

`SandboxBackend` takes three functions of the application and, when wanted, `close_session`:

```python
from typing import Any, Callable

from ish import Sandbox, SandboxBackend
from ish.types import SandboxCommand, SandboxCommandResult, SandboxDownload, SandboxFile, SandboxUpload


def sandbox_of(box: Callable[[str | None], Any]) -> Sandbox:
    """`box` answers with the provider's sandbox of a session."""

    def execute(request: SandboxCommand) -> SandboxCommandResult:
        done = box(request.session_id).run(["sh", "-c", request.command], timeout=request.timeout)
        return SandboxCommandResult(output=done.output, exit_code=done.status)

    def upload_files(request: SandboxUpload) -> list[SandboxFile]:
        for file in request.files:
            box(request.session_id).write(file["path"], file.get("content"))
        return []  # the files that failed, each with its `error`

    def download_files(request: SandboxDownload) -> list[SandboxFile]:
        return [{"path": path, "content": box(request.session_id).read(path)} for path in request.paths]

    return Sandbox(backend=SandboxBackend(execute=execute, upload_files=upload_files, download_files=download_files))
```

`execute` has to take a second command while one runs: ish ends a command with another one. Where that is not possible, a command past its time fails the tool call and runs on until
the function's own timeout.

An optional fourth function, `close`, is told when a sandbox is not needed any more: with the id of a session that is over, and with null when the `Sandbox`
was closed. In Python and TypeScript the functions may be asynchronous; in the other SDKs they block the thread they are called on, which is never one of the application's. After eight
calls that were given up and never returned, the functions are not called any more until one returns (`sandbox_unavailable`).

What to know before you rely on it:

- The agent loop, the model calls and the keys stay in the application's process. The application's own tools, MCP servers and hooks act on the machine, not in the sandbox.
- Nothing falls back to the machine. Without an engine, or when a function raises `SandboxUnavailableError`, the run ends with `sandbox_unavailable`; `sandbox_gone` says that a sandbox was lost with its files. A function that raises a cancellation (`stream_cancelled`) ends the run with it.
- Put no secret into a sandbox: a command in it can read it, and send it when there is a network. A sandbox does not stop prompt injection; it limits what an injected command reaches.
- `edit` refuses a file that changed since it was read. The last check and the write are two steps, so what another program (a command still running, or one outside on a mounted folder) writes between them is overwritten.
- With a writable mount, commands can change and delete what is in that folder. `session.info().sandbox.write_roots` lists those folders.
- The boundary is the container engine's or the application's provider's. ish does not test attempts to break out of it.
- `Sandbox.upload_files` and `Sandbox.download_files` take absolute paths of the sandbox. `kernel_isolation`, `max_memory_bytes` and the other limits of a folder are refused with `invalid_argument`.

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir DIR` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.

The same control plane runs inside the application through `libish_core` (the default-on `server` feature):

- Operations: `control_plane.start`, `control_plane.status`, and `control_plane.stop`, wrapped by `ControlPlaneServer` in every SDK, which is built from its members like every other class.
- Admin key: at least 32 characters. Pass `admin_api_key` or set `ISH_ADMIN_API_KEY`. With neither, Rust generates a random 64-character key for this server and returns it (`admin_api_key` in the start response).
- Port 0 binds a free port; `status()` reports the bound address.
- A library built without the feature fails these operations with code `feature_disabled`.

```python
from ish import ControlPlaneServer

server = ControlPlaneServer(port=0, database_path="control.sqlite3")
print(server.status().running)
server.close()
```

Every SDK has the same `ControlPlaneServer`, with no client to open and an async twin of each method:

| Language | Construction |
| --- | --- |
| Python | `ControlPlaneServer(port=8787)` |
| TypeScript | `new ControlPlaneServer({ port: 8787 })` |
| Go | `ish.NewControlPlaneServer(ish.ControlPlaneServerOptions{Port: 8787})` (returns the server and an error) |
| C# | `new ControlPlaneServer(port: 8787)` |
| Java | `new ControlPlaneServer(new ControlPlaneServerOptions().withPort(8787))` |
| Rust | `ControlPlaneServer::new(ControlPlaneServerOptions::new().port(8787))?` |

`close()` releases the server in every SDK.

## Durable workflows with storage connectors

One engine runs durable workflows in every SDK:

| Language | Workflow API |
| --- | --- |
| All six | `Workflow`, built from its `workflow_id` (`Workflow("trip-1")`; Go `ish.NewWorkflow("trip-1", ish.WorkflowOptions{})`, Rust `Workflow::new("trip-1", WorkflowOptions::new())?`, Java `new Workflow("trip-1", new WorkflowOptions())`): `run_step` (durable steps), `run_host_step` (host steps) and `run_graph(graph, initial_state, fallback=..., cancellation=...)`, which runs a built `Graph` whose nodes are plain functions. |

The methods are spelled `runStep` / `runGraph` in TypeScript and Java, `RunStep` / `RunGraph` in Go and C#.

The engine runs ordinary persisted steps and declarative fan-out/join, bounded map work, Rust-evaluated JSON conditions and loops, approval gates, and compensation. Rust owns routing, reducers, bounds, and WAL replay.

To store WAL records in an existing backend, construct a `Persistence` with a `storage` function and an optional `storage_close` function.

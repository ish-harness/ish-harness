# ISH Java SDK

Java bindings for the ISH Rust runtime through the stable C ABI. The initial
SDK targets **JDK 25+** and uses the finalized Foreign Function & Memory API
(Panama); it does not require JNI or a generated native wrapper.

## Install and run

The published Maven artifact includes the Rust runtime for Linux x86-64, Linux
ARM64, macOS ARM64, and Windows x86-64. `IshClient.load()` selects the matching
library and extracts it to a private temporary directory automatically. A
consumer only needs the Java dependency and JDK 25+; no Rust toolchain or
separate native download is needed.

```java
import io.github.ishharness.Agent;
import io.github.ishharness.IshClient;

try (IshClient ish = IshClient.load();
     IshClient.AgentRequest request = new IshClient.AgentRequest("Say hello in one sentence.")
         .model("gpt-4o-mini");
     Agent agent = new Agent(ish, request)) {
    System.out.println(agent.run().path("content").asText());
}
```

You can still override the bundled library by setting `ISH_NATIVE_LIBRARY` or
by passing a path to `new IshClient(Path)`.

## Build from source

When working from a source checkout, build the native library for the current
OS and CPU:

From the repository root:

```sh
cargo build -p ish-core --release --locked
```

The output is `target/release/libish_core.dylib` on macOS,
`target/release/libish_core.so` on Linux, and `target/release/ish_core.dll` on
Windows. The binary must match the host operating system and architecture.

## Build guide

```sh
cd sdks/java
export ISH_NATIVE_LIBRARY="../../target/release/libish_core.dylib" # use libish_core.so on Linux or ish_core.dll on Windows
mvn test
```

Set `ISH_NATIVE_LIBRARY` before running Maven when building from source. The
Surefire configuration enables the FFM native-access permission required by
the test process. The published artifact does not need this setting.

`mvn package` also creates the main, source, and Javadoc jars. The optional
`maven-central-release` profile configures GPG signatures and the Central
Publisher Portal. It requires a configured signing key and a Maven `central`
user token; `mvn deploy -Pmaven-central-release` uploads a validated bundle but
leaves the final publish action manual. Ordinary test and package commands do
not upload artifacts.

The SDK source and unit tests compile with Maven. To run the included example,
build the native library first, then from `sdks/java` provide
`OPENAI_API_KEY` and run:

```sh
MAVEN_OPTS="--enable-native-access=ALL-UNNAMED -Djava.library.path=../../target/release" \
  mvn -q -Dexec.mainClass=io.github.ishharness.AgentExample \
  -Dexec.args=../../target/release/libish_core.dylib exec:java
```

The example is `io.github.ishharness.AgentExample`; change the library filename for
Linux or Windows. Native access may require
`--enable-native-access=ALL-UNNAMED` with JDK 25+.

## API sketch

```java
import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.Agent;
import io.github.ishharness.IshClient;
import java.nio.file.Path;

try (IshClient ish = new IshClient(Path.of("target/release/libish_core.dylib"))) {
    try (Agent agent = new Agent(
            ish,
            new IshClient.AgentRequest("Say hello.")
                .model("gpt-4o-mini"))) {
        JsonNode result = agent.run("Say hello.");
    }
}
```

`Agent` is a reusable thin facade; `IshClient` sends the request plan and run
to Rust. The facade owns no native handle, so `close()` is a no-op.

`ModelCascade` builds the ordered provider list for the Rust model fallback
runtime; pass it to `AgentRequest.modelCascade(...)`. Configure fallback
members with `ModelCascade.fromOptions(List<ModelProviderOptions>)`; primary
model settings such as timeout, extra headers/body, caching, and token prices
also have typed `AgentRequest` builder methods. Rust-backed tool descriptors can
be created with `AgentOperationTool`, including typed parameters, result text
field, base payload, and `AgentToolOptions` metadata.

`ApprovalResumeSupport` exposes direct Rust-backed `begin`, `saveProgress`, and
`finish` operations for callers that manage approval-resume lifecycles in Rust.

Host-language tools are also supported. Rust owns the model loop and tool
lifecycle. Java supports both ordinary handlers and `CompletionStage`-based
handlers; the FFM callback waits for the stage to complete before returning the
tool result to Rust:

```java
var schema = new com.fasterxml.jackson.databind.ObjectMapper().readTree(
        "{\"type\":\"object\",\"properties\":{\"value\":{\"type\":\"integer\"}},\"required\":[\"value\"]}");
var request = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Double 21")
        .tool("double", "Double an integer", schema,
                arguments -> arguments.path("value").asInt() * 2);
request.asyncTool("doubleAsync", "Double an integer asynchronously", schema,
        arguments -> java.util.concurrent.CompletableFuture.supplyAsync(
                () -> arguments.path("value").asInt() * 2));
var result = ish.runAgent(request);
```

For awaitable Rust lifecycle hooks, register `request.lifecycleAsync(...)` and
use `runAgentAsync(...)` or `streamAgentAsync(...)`. Use
`DataPlanePolicy.withAsyncPolicy(...)` with `runAgentWithPolicyAsync(...)` or
`streamAgentWithPolicyAsync(...)` for asynchronous authorization and
sanitization. Native callbacks await these stages on worker threads so the
calling thread remains available. Stream event consumers remain synchronous
and ordered. `model_chunk` callback results and failures are ignored by Rust,
but the Java callback runs synchronously on the native callback thread.

Portable child agents execute in the shared Rust runner. Tool names in a child
definition refer to tools registered on the parent request. Use
`AgentSubagent.model(ModelProviderOptions)` for typed child-specific provider
settings, or the `JsonNode` overload for advanced configurations; when omitted,
the child inherits the parent model.
Set `.returnDirect(true)` to return the child answer without another parent
model call when it is the only configured child.

```java
var child = new IshClient.AgentSubagent("reviewer", "Check the supplied records.")
        .description("Review records")
        .maxTurns(6)
        .returnDirect(true);
var request = new IshClient.AgentRequest("gpt-4o-mini", "Be concise", "Review these records")
        .subagents(java.util.List.of(child));
var result = ish.runAgent(request);
```

`IshClient.invoke(operation, payload)` exposes any operation implemented by
`ish_ffi_call` and returns the decoded `data` value. `runAgent` and
`streamAgent` are convenience methods over `agent.run`; streaming callbacks run
synchronously on the native calling thread. For cancellable streams, create a
`CancellationToken`, cancel it from another thread, and close it only after the
stream has returned.
`IshClient.schema(operation)` and `validate(operation, payload)` provide typed
ABI schema lookup and Rust-backed request validation.

For non-stream cancellation, create a native `CancellationToken`, pass it to
`runAgent(request, token)`, cancel it from another thread, then close it after
the run returns. This uses Rust's cancellable non-stream runner and propagates
cancellation into nested subagents. The policy-enabled run has the matching
`runAgentWithPolicy(request, authorizer, token)` overload.
For host tools that need to stop promptly, use the `CancellableToolHandler` or
`CancellableAsyncToolHandler` overload; it receives the same token passed to
`runAgent(request, token)` and can observe `isCancelled()`.

The wrapper checks the ABI major version and frees native response memory with
`ish_ffi_free`. Keep the client open while using handles returned by stateful
operations: those handles belong to the loaded native library process.

`SkillCatalog` wraps Rust skill registration, standard `SKILL.md` path loading,
search, progressive-disclosure prompts, and safe reference-file access.
`SkillCatalog.attachTools()` and
`MemoryStore.attachTools()` add Rust-generated descriptors to an
`AgentRequest`, with tool contracts and execution semantics shared in Rust.
`MemoryStore` provides the shared Rust scoped memory operations, formatted
recall output, and the compact system-prompt memory index.
`ContextStore` provides shared context CRUD, progressive document retrieval,
batch document comparison, line/byte slicing, regex grep, append, line
replacement, section reading, JSON projection, and patch operations.
`setWithRevision` and the `delete(key, expectedRevision)` overload use atomic
optimistic concurrency; `setWithRevision` returns the resulting revision.
`ContextStore.agentTools(agentName, defaultKey)` returns the same Rust-generated
progressive Blackboard descriptor with an optional default document key.
Attach a `ContextStore` to an `AgentRequest` with `context(context)` to mount its
context tools automatically; `agentTools()` remains available for manual composition.
`ProgressiveContext.getTools(agentName)` returns only that descriptor, matching
Python's existing progressive-context convenience.
`ContextOffloader.offload()` uses the shared Rust output offload operation.
`AgentRequest.contextOffload(maxBytes, directory, previewChars)` enables the
same automatic policy inside the shared Rust runner.
`PromptCache.markCacheableText()` creates the same Rust-defined ephemeral-cache
text block as Python's `mark_prompt_cacheable()`.
`PromptAssembler` uses the shared Rust formatting for base instructions,
subagent descriptions, context projections, and an optional context block.
`ContextCompactor` and `BM25Index` expose the same Rust message compaction and
retrieval implementations as Python, with metadata held by the binding.

### Dialogue, context, memory

Conversation messages are saved when an agent request supplies a persistence
handle and stable session ID. `ContextStore` holds task working state and
`MemoryStore` holds searchable information across sessions; both are in-memory
by default. Pass an existing `PersistenceStore` and non-empty namespace to
persist one of these stores, then reopen it with the same namespace to restore
its contents.

```java
var persistence = new PersistenceStore(client, "agent-state.db", "DiskSync", 1024L, "Reject");
var context = new ContextStore(client, persistence, "tenant-42");
var memory = new MemoryStore(client, persistence, "user-17", "profile");
context.set("current_task", Map.of("status", "reviewing"));
memory.store("preferred_style", "concise", "profile");
```
`Plan`, `CycleDetector`, `Metrics`, and `GuardrailChecker` wrap the same shared
Rust implementations used by Python. `Plan.agentTools()` returns Rust's
handle-bound `update_plan` descriptor for `AgentRequest.operationTool(...)`.
`AgentsMdMemory` wraps shared instruction-file reads and appends.
`DataTables.ObjectTable` and `DataTables.BlobTable` wrap Rust binary storage.
`LwwScratchpad` wraps Rust last-write-wins shared state and merge operations.
`AsyncJobStore` wraps durable Rust delegation state and claim leases; task
scheduling is supplied by the host application.
`DurableWorkflow` supports Rust-operation-backed steps and host callbacks with
`runHostStep` / `runHostStepSync`. Rust owns input comparison, replay and
approval decisions, execution claims, retry policy, and durable result
persistence; the callback itself runs in Java. Replay returns the saved result
without invoking the callback again. The cancellable overload accepts a
`WorkflowStepCancellationToken`; cancellation records a failed step with an
uncertain execution claim. Inspect claims with `executionClaims()` and
reconcile external effects before retrying.
`RunnerCheckpointStore` opens shared Rust SQLite persistence for checkpointed
agent runs, exposes its handle for `AgentRequest.persistenceHandle(...)`, and
provides typed checkpoint lookup, explicit reconciliation, and `flush()`.
`PersistenceStore` exposes typed Rust-backed trace, span, session-message,
workflow, intent, snapshot, approval-resume claim, durable-WAL acknowledgement,
and ring-buffer-stat operations.
`EvaluationClient` exposes Rust scoring, artifact generation, quality gates,
diffs, and persisted run history, with typed `EvaluationClient.EvalCase`
assertions and `EvalArtifactCase` captured sources. Evaluation assignment and
run coordination are Rust-owned; Java exposes the direct operations through
`EvaluationClient`.
`EventBus`, `BoundedMailbox`, and
`DurableMailbox` expose Rust event delivery, bounded quotas, durable leases,
and acknowledgements. `EventBus` exposes direct Rust publish, subscription,
polling, history, and inbox operations; host callback registration and inline
publish dispatch are not part of the Java surface. `Sandbox` exposes Rust-backed filesystem and bounded
shell-process operations, profile assessment, and WASI execution. Its
`agentTools()` method returns the shared Rust-defined filesystem tool catalog,
bound to that sandbox handle; add each descriptor to an `AgentRequest` with
`operationTool(JsonNode)`. `WebTools.fetchPage()` and `WebTools.agentTools()`
expose the same Rust-backed bounded HTTP fetch operation and agent tool.
`executeProcessSandbox()` applies shared best-effort defaults of 15 CPU seconds
and 512 MiB; caller-supplied limits are strict and zero disables that limit. Process
execution sets the sandbox root as its working directory and is not an OS-level
filesystem or network isolation boundary. `executeKernelProcess()` uses Rust's
detected `sandbox-exec` or `bwrap` backend and fails closed when none is available.
`executeKernelProcess()` requires an explicit network boolean; pass `false` to
keep network access disabled. Shell commands do not directly inherit arbitrary application variables; they receive
a reduced environment. This reduces ambient credential exposure, but the shell
can still inspect host files and other resources, so it is not a complete
secret boundary.
`PermissionsManager`, `DataPlanePolicy`,
`SecretMasker`, and `SecurityClient` wrap Rust permission, masking,
sanitization, and domain operations.
Custom data policy callbacks are invoked only during `runAgentWithPolicy` or
`streamAgentWithPolicy`; direct `check` and `sanitize` calls always use the
corresponding Rust policy operations.
Call `AgentRequest.sanitizeLiteralArguments(true)` to apply the custom policy
sanitizer recursively to nested literal string tool arguments in the shared Rust
runner; handle-backed values keep their resolver path.
`HttpServerPolicy` exposes the same Rust-owned bind-address, bearer-token, and
request-size checks for host-native HTTP servers.
`AgentHttpServer` provides a JDK HTTP adapter for health, run, stream, events,
and approval routes. Supply host callbacks through `HttpAgentAdapter`; route
interpretation and request policy remain in Rust. Its `Duration requestTimeout`
constructor argument defaults to 15 seconds and is clamped to at least 100 ms.
The JDK transport closes the connection without a response on body timeout;
it cannot reliably return HTTP 408 while its body read is blocked.
The masker also provides session/tenant metadata, token validity and
revocation, scoped capability registration, policy-aware resolution, and
recursive JSON unmasking using shared Rust capability checks.
`McpProtocol` exposes Rust JSON-RPC request, response, catalog, and server
dispatch helpers; network and stdio transports remain host-language adapters.
`McpServer` adds `CompletionStage` callbacks for tools, resources, resource
templates, prompts, and completions; `handleRequest` embeds in a host server
and `runStdio` provides newline-delimited stdio handling. Rust normalizes tool
callback values and validates structured output schemas.
`AgentProtocols.A2ARouter` and `AgentProtocols.ACPServer` use Rust-owned
message/session protocol state with Java callbacks for endpoint and agent work.
`AGUIEvent` uses Rust validation and SSE serialization.
`NativeUtilities` exposes Rust-backed environment fingerprints, drift checks,
secret-input schema path validation, W3C trace helpers, OpenTelemetry span
projection/building, model temperature capability lookup, and identifier
generation.
`Crypto.sha256()` and `Crypto.info()` provide typed access to the shared Rust
SHA-256 and crypto-backend operations.

## Scope limits

This SDK calls Rust-owned JSON operations and supports host-language tool
callbacks, streaming, and cancellation. Java callbacks execute on a Rust
runtime worker thread and must be safe for concurrent calls. Asynchronous tool
handlers are awaited by the callback bridge; cancellation stops future native
dispatch but cannot interrupt a Java handler already running. The SDK does not
promise zero-copy JSON transfer: requests and responses cross the C ABI as
UTF-8 JSON strings.

See the [C ABI specification](../c/README.md) for ABI versioning, operation
schemas, callback lifetime rules, and the complete operation catalog.

## Optional Control Plane

`ish-server` is an optional HTTP/SSE service and SQLite inspection CLI. It can serve a static asset directory with `--ui-dir <dir>` or `ISH_STUDIO_UI_DIR`; its API also works without a web interface.


## Unified durable workflows

`DurableWorkflow` is the single workflow primitive (Python also exports it as `Workflow`). It supports operation-backed and host-callback steps, plus declarative fan-out/join, bounded `map` concurrency, JSON `Condition` routing and loops, approval gates, compensations, and replay. Conditions, reducers, scheduling, limits, and WAL replay are evaluated by Rust; callbacks supply named step work only. Pass an existing persistence handle to reuse caller-owned storage; closing the workflow does not close a caller-owned store.

Connector-backed setup: Java: `var store = PersistenceStore.fromConnector(client, connector)` and `new DurableWorkflow(client, "review-42", store)`.

The legacy connector methods use `Long` revisions and `Integer` query limits.
Implement `putIfUnsigned` and `queryWide` to receive exact `BigInteger` values
outside those ranges; defaults fail explicitly rather than truncating them.

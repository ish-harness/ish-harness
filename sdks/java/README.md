# ISH Java SDK

Java bindings for the ISH Rust runtime through the stable C ABI. Agents, tools, workflows, storage and policy all run in Rust. The whole SDK is generated from one language-neutral description of the Rust operations, including the native-library loader and the Foreign Function & Memory (Panama) binding, so it has no hand-written code and needs no JNI.

## Install

The Maven artifact is `io.github.ish-harness:ish-harness`.

- Requires **JDK 25+**.
- The artifact bundles the Rust runtime for Linux x86-64, Linux ARM64, macOS ARM64 and Windows x86-64. A consumer needs no Rust toolchain or separate native download.
- On other platforms, [build the library from source](#building-from-source).
- The SDK calls restricted FFM methods, so the JVM prints a native-access warning unless the application runs with `--enable-native-access=ALL-UNNAMED`.

## Quick start

Open an explicit client and call any Rust operation through its typed method. This needs no model provider:

```java
import io.github.ishharness.ClientOptions;
import io.github.ishharness.CryptoSha256Request;
import io.github.ishharness.Client;
import java.util.Map;
import java.util.Optional;

try (Client ish = Client.open(new ClientOptions())) {
    var digest = ish.cryptoSha256(new CryptoSha256Request(Optional.of("hello"), Optional.empty(), Optional.empty(), Map.of()));
    System.out.println(digest.sha256());
}
```

Run an agent with a host tool. This needs a configured model provider:

```java
import com.fasterxml.jackson.databind.ObjectMapper;
import io.github.ishharness.AgentHandlers;
import io.github.ishharness.AgentRunRequest;
import io.github.ishharness.ClientOptions;
import io.github.ishharness.HostTool;
import io.github.ishharness.Client;
import io.github.ishharness.ToolDescriptor;
import io.github.ishharness.ToolHandler;
import java.util.List;
import java.util.Map;
import java.util.Optional;

try (Client ish = Client.open(new ClientOptions())) {
    ToolHandler weather = ToolHandler.blocking((name, arguments, cancel) -> new ObjectMapper().valueToTree("Sunny"));
    ToolDescriptor descriptor = new ToolDescriptor(
        Optional.of("weather"), // name
        Optional.empty(), // operation
        Optional.of("Look up the weather"), // description
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // parameters, basePayload, argumentsField, requiresApproval
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // secretInputs, rawHandles, exposedToModel, readOnly
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // returnDirect, parallelSafe, mutates, staged
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // unfoldable, unfoldStrategy, requiresSkill, skillCatalogHandle
        Optional.empty(), Optional.empty(), Map.of() // resultTextField, entityType, extra
    );
    AgentHandlers handlers = new AgentHandlers(
        List.of(new HostTool(descriptor, weather)), // tools
        List.of(), List.of(), Map.of(), Optional.empty(), // workflows, hostSubagents, hostPersistence, stream
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // lifecycle, model, draftModel, policyDecision
        Optional.empty() // toolStages
    );
    AgentRunRequest request = new AgentRunRequest(
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // circuitBreakerThreshold, lifecycleObservers, model, reasoningEffort
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // tools, workflows, maxTurns, agentName
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // preset, sovereign, speculativeDraftModel, speculativeGate
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // subagents, maxDepth, passByReference, traceId
        Optional.empty(), // systemPrompt
        Optional.of("Weather in Paris?"), // userPrompt
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // history, approvedActions, timeout, maxCostUsd
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // costRateProvenance, promptCostPerMillionTokens, completionCostPerMillionTokens, cachedPromptCostPerMillionTokens
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // cacheWriteCostPerMillionTokens, maxTotalTokens, structuredOutputSchema, structuredOutputRetries
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // onBudgetExceeded, toolErrors, autoVirtualize, virtualizeThreshold
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextOffload, tombstoneObservations, tombstoneThreshold, contextCompaction
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // compactionTurnThreshold, enableCircuitBreaker, skipRustDeref, resolveSourceDataInRust
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // sanitizeLiteralArguments, maxUnfoldedCalls, knownSecrets, expectedArtifacts
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // artifactBarrier, maxArtifactRetries, initialSourceData, inheritedSourceData
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // workerId, guardrails, blobTableHandle, objectTableHandle
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // persistenceHandle, sessionId, hostPersistence, dataPolicyHandle
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // secretMaskerHandle, dataPlanePolicy, checkpointRunId, resumeCheckpoint
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // executionFingerprint, traceContext, contextWindowTokens, skillCatalogHandle
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // instructions, hostSubagents, registeredTools, delegation
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextHandle, contextKeys, contextStorageDir, contextDefaultKey
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // maxActiveSkills, maxSkillPromptItems, catalogFormat, streamHandle
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextTools, contextHostEntries, contextProjections, contextPrompt
        Optional.empty(), Optional.empty(), Map.of() // skillPrompt, hostWarnings, extra
    );
    var response = ish.agentRun(request, handlers, null);
    System.out.println(response.content());
}
```

## How it works

Every SDK (Python, TypeScript, Go, C#, Java and Rust) is generated from the same description, so they have the same public surface and behaviour. Only casing, the async primitive and the cancellation primitive differ.

- One typed request in, one typed response out. A request or response is a record with `Optional` members, built with its plain constructors: one takes every member in declared order, and one takes only the required members when there are optional ones.
- Every call has a blocking form `name` and an async form `nameAsync` that returns a `CompletableFuture`.
- The client is explicit. `close()` is idempotent and every later call fails with Rust's `client_closed` error.
- Enums are open string-backed value types and Rust validates them.
- Cancellation is a `Cancellation` you create and `cancel()`; pass `null` for none.
- One handler class per callback kind (`ToolHandler`, `ModelHandler`, `LifecycleHandler`, `PolicyDecisionHandler`, `StreamHandler`, `StorageHandler`), each built with `blocking(...)` or `asynchronous(...)`.
- A stream (`AgentStream`) is `Iterable` (synchronous iteration) and has `aiter()` (asynchronous iteration, a `Flow.Publisher`), `next`, `request`, `result` and `close`; each has an async form.
- Errors are one hierarchy generated from Rust's error catalogue: `IshException` with `code`, `details` and Rust's message verbatim, and a subclass per error type. When a host callback caused the failure, `getCause()` is the exception your callback threw.
- Facade classes (`Scratchpad`, `ContextStore`, `PersistenceStore`, `DurableWorkflow` and the rest) are made with `create`, `attach` or `borrow`; each owns a Rust handle and `close()` releases it.

## Building from source

Build the native library for the current OS and CPU from the repository root:

```sh
cargo build -p ish-core --release --locked
```

The output is `target/release/libish_core.dylib` on macOS, `target/release/libish_core.so` on Linux and `target/release/ish_core.dll` on Windows. Then, from `sdks/java`:

```sh
export ISH_NATIVE_LIBRARY="../../target/release/libish_core.dylib" # libish_core.so on Linux, ish_core.dll on Windows
mvn test
```

- The library lookup order is the path in `ClientOptions`, then `ISH_NATIVE_LIBRARY`, then the bundled library, then the system loader.
- The Surefire configuration passes `--enable-native-access=ALL-UNNAMED` to the test JVM.
- `mvn package` also creates the main, source and Javadoc jars.

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md): ABI versioning, operation schemas, callback lifetime rules and the complete operation catalog

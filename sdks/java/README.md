# ISH Java SDK

Java bindings for the ISH Rust runtime through the stable C ABI. Agents, tools, workflows, storage and policy all run in Rust. The whole SDK is generated from one language-neutral description of the Rust operations, including the native-library loader and the Foreign Function & Memory (Panama) binding, so it has no hand-written code and needs no JNI.

## Install

The Maven artifact is `io.github.ish-harness:ish-harness`.

- Requires **JDK 25+**.
- The artifact bundles the Rust runtime for Linux x86-64, Linux ARM64, macOS ARM64 and Windows x86-64. A consumer needs no Rust toolchain or separate native download.
- On other platforms, [build the library from source](#building-from-source).
- The SDK calls restricted FFM methods, so the JVM prints a native-access warning unless the application runs with `--enable-native-access=ALL-UNNAMED`.

## Quick start

There is no client to open, pass or close. A tool is a plain function, and an agent is a value built from its members; a handle class (`Context`, `Sandbox`, ...) makes its Rust handle in its constructor, which throws `IshError` for an invalid configuration. This needs a configured model provider (here OpenAI, with `OPENAI_API_KEY` set):

```java
import io.github.ishharness.*;
import io.github.ishharness.types.*;
import java.util.List;

var weather = new Tool("get_weather", "Current weather for a city.", "city: string",
    (args, c) -> "Sunny in " + args.get("city").asText());
var agent = new Agent()
    .withName("assistant")
    .withModel("openai:gpt-4o")
    .withInstructions("You are a helpful assistant.")
    .withTools(List.of(weather));

AgentRunResponse result = agent.run("What's the weather in Oslo?");
System.out.println(result.getContent());
System.out.println(agent.run("And tomorrow?", new AgentRunRequest().withHistory(result.getHistory())).getContent());
```

The model is a `provider:model` string. An agent does not remember the conversation between runs: pass `history`, or a session id with persistence. A tool that must not hold a run thread is an `AsyncTool` over a function that returns a `CompletableFuture`, and `runAsync` returns the run as one:

```java
import io.github.ishharness.*;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;

var price = new AsyncTool("lookup_price", "Look up an item's list price.", "item: string",
    (args, c) -> CompletableFuture.<Object>completedFuture(Map.of("item", args.get("item").asText(), "price", 240.0)))
    .withReadOnly(true);
var agent = new Agent().withModel("openai:gpt-4o").withTools(List.of(price));

System.out.println(agent.runAsync("What is 15% off the lamp?").get().getContent());
```

## How it works

Every SDK (Python, TypeScript, Go, C#, Java and Rust) is generated from the same description, so they have the same public surface and behaviour. Only casing, the async primitive and the cancellation primitive differ.

- Every class is a value built with `new` from its required members (`new Tool(name, description, parameters, function)`) and set with `withX(value)`, which sets the member on the same object and returns it. A member is read with `getX()`; an unset member is null, is not sent, and Rust refuses a missing required member. Stateless classes are called statically (`Security.sanitize`, `CodeEvaluator.eval`, `Evaluation.evaluateCase`, `Decisions.decide`, `Web.fetchPage`, `Trace.parse`).
- Optional members of a call are the last argument, a request built with `with` setters (`agent.run("And tomorrow?", new AgentRunRequest().withHistory(result.getHistory()))`). Request and response types live in `io.github.ishharness.types` and errors in `io.github.ishharness.errors`.
- Every call has a blocking form `name` and an async form `nameAsync` that returns a `CompletableFuture`.
- Enums are open string-backed value types and Rust validates them.
- Cancellation is a `Cancellation` you create and `cancel()`; it is a member of the per-run request (`new AgentRunRequest().withCancellation(cancellation)`).
- Tools, subagents, graph nodes and side effects are plain functions. Models, skills and MCP servers are strings on `Agent`; `Context`, `Memory`, `Sandbox`, `Plan`, `EventBus` and `Persistence` are objects passed as members.
- A stream (`AgentStream`) is `Iterable` (synchronous iteration) and has `aiter()` (asynchronous iteration, a `Flow.Publisher`), `next`, `request`, `result` and `close`; each has an async form.
- Errors are one hierarchy generated from Rust's error catalogue: `IshException` with `code`, `details` and Rust's message verbatim, and a subclass per error type (`ApprovalRequiredError`, ...); when a host function caused the failure, `getCause()` is the exception it threw.
- Each object owns a Rust handle and `close()` releases it; closing twice does nothing.

## Streaming, errors and cancellation

```java
import io.github.ishharness.*;
import io.github.ishharness.errors.ApprovalRequiredError;
import io.github.ishharness.types.*;
import java.util.List;

var cancellation = new Cancellation();
var agent = new Agent().withModel("openai:gpt-4o");
AgentStream stream = agent.stream("Plan a trip to Oslo.", new AgentRunRequest().withCancellation(cancellation));
for (StreamEvent e : stream) System.out.println(e.getEventType());
System.out.println(stream.result().getContent());

var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) -> "deleted").withRequiresApproval(true);
try {
    new Agent().withModel("openai:gpt-4o").withTools(List.of(deleteFiles)).run("Delete the files in /tmp/demo.");
} catch (ApprovalRequiredError error) {
    System.out.println("needs approval: " + error.getDetails().getReason());
} finally {
    cancellation.cancel();
}
```

## State, policy and servers

```java
import io.github.ishharness.*;
import java.util.List;
import java.util.Map;

var context = new Context(new ContextOptions());
var memory = new Memory(new MemoryOptions());
var sandbox = new Sandbox(new SandboxOptions().withRootDir("./work"));
var persistence = new Persistence(new PersistenceOptions().withPath("ish.db"));
var agent = new Agent().withModel("openai:gpt-4o").withContext(context).withMemory(memory).withSandbox(sandbox)
    .withPersistence(persistence);

context.set("plan", Map.of("steps", 3));
System.out.println(context.get("plan"));
memory.store("policy", "All changes need a review.");
sandbox.writeFile("notes.txt", "hello");
System.out.println(sandbox.readFile("notes.txt"));

var weather = new Tool("get_weather", "Current weather for a city.", "city: string", (args, c) -> "Sunny");
System.out.println(new HttpServer(List.of(weather), new HttpServerOptionsInit()).start());
System.out.println(new ControlPlaneServer(new ControlPlaneServerOptions().withPort(8787)).status());
```

## Building from source

The SDK sources are generated and not committed. From the repository root, generate them, then build the native library for the current OS and CPU:

```sh
python3 sdks/generator/generate.py
cargo build -p ish-core --release --locked
```

The output is `target/release/libish_core.dylib` on macOS, `target/release/libish_core.so` on Linux and `target/release/ish_core.dll` on Windows. Then, from `sdks/java`:

```sh
export ISH_NATIVE_LIBRARY="../../target/release/libish_core.dylib" # libish_core.so on Linux, ish_core.dll on Windows
mvn test
```

- The Surefire configuration passes `--enable-native-access=ALL-UNNAMED` to the test JVM.
- `mvn package` also creates the main, source and Javadoc jars.

## Native library

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The `ISH_NATIVE_LIBRARY` environment variable, trimmed; blank is none. It must name an existing regular file. The SDKs have no client or options object, so this is the only way to name a library.
2. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the jar's resources (`/native/<os>-<arch>/<file>`, extracted before loading to `ish/native/<abi>-<sha256>/<file>` in a per-user, owner-only folder: the user's cache folder (the first of `ISH_CACHE_DIR`, `LOCALAPPDATA` on Windows, `~/Library/Caches` on macOS, `XDG_CACHE_HOME`, `~/.cache`, `XDG_RUNTIME_DIR`), else `<temporary directory>/ish-<uid>`; the file's sha256 is checked before it is loaded; a cache folder that cannot be used falls back to the temporary one).
3. The platform file name (`libish_core.so`, `libish_core.dylib` or `ish_core.dll`) for the system loader.

A path in step 1 that is not an existing regular file fails with `library_not_found` (detail `path`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

The library is loaded once, on first use, and stays loaded for the process.

| OS | Architecture | Bundled copy |
| --- | --- | --- |
| linux | x86_64 | `native/linux-x86_64/libish_core.so` |
| linux | aarch64 | `native/linux-aarch64/libish_core.so` |
| macos | x86_64 | `native/macos-x86_64/libish_core.dylib` |
| macos | aarch64 | `native/macos-aarch64/libish_core.dylib` |
| windows | x86_64 | `native/windows-x86_64/ish_core.dll` |
| windows | aarch64 | `native/windows-aarch64/ish_core.dll` |

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 2.

The releases bundle `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`; the other rows are recognised, but no release carries them.

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md): ABI versioning, operation schemas, callback lifetime rules and the complete operation catalog

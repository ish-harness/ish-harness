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
import io.github.ishharness.IshClient;

try (IshClient ish = IshClient.open(new ClientOptions())) {
    var digest = ish.cryptoSha256(new CryptoSha256Request().withText("hello"));
    System.out.println(digest.getSha256());
}
```

Run an agent with a host tool. This needs a configured model provider:

```java
import com.fasterxml.jackson.databind.ObjectMapper;
import io.github.ishharness.AgentHandlers;
import io.github.ishharness.AgentRunRequest;
import io.github.ishharness.ClientOptions;
import io.github.ishharness.HostTool;
import io.github.ishharness.IshClient;
import io.github.ishharness.ToolDescriptor;
import io.github.ishharness.ToolHandler;
import java.util.List;

try (IshClient ish = IshClient.open(new ClientOptions())) {
    ToolHandler weather = ToolHandler.blocking((name, arguments, cancel) -> new ObjectMapper().valueToTree("Sunny"));
    ToolDescriptor descriptor = new ToolDescriptor().withName("weather").withDescription("Look up the weather").withParameters(new ObjectMapper().createObjectNode());
    AgentHandlers handlers = new AgentHandlers().withTools(List.of(new HostTool().withDescriptor(descriptor).withHandler(weather)));
    AgentRunRequest request = new AgentRunRequest().withUserPrompt("Weather in Paris?");
    var response = ish.agentRun(request, handlers, null);
    System.out.println(response.getContent());
}
```

## How it works

Every SDK (Python, TypeScript, Go, C#, Java and Rust) is generated from the same description, so they have the same public surface and behaviour. Only casing, the async primitive and the cancellation primitive differ.

- One typed request in, one typed response out. A request or response is a mutable value class made with `new` whose members are all nullable (null means not set and is not sent; Rust refuses a request that lacks a required member). Read a member with `getX()`; set it with `withX(value)`, which sets it on the same object and returns it: `new AgentRunRequest().withMaxTurns(5L).withUserPrompt("Hi")`. An open type keeps the members it does not know in `getExtra()`. A JSON-schema member (`parameters`, `output_schema`) is one plain `JsonNode`.
- Every call has a blocking form `name` and an async form `nameAsync` that returns a `CompletableFuture`.
- The client is explicit. `close()` is idempotent and every later call fails with Rust's `client_closed` error.
- Enums are open string-backed value types and Rust validates them.
- Cancellation is a `Cancellation` you create and `cancel()`. It is the last, optional parameter of the operations Rust declares cancellable (an overload leaves it out) and of every call that runs host callbacks; pass `null` for none.
- One handler class per callback kind (`ToolHandler`, `ModelHandler`, `LifecycleHandler`, `PolicyDecisionHandler`, `StreamHandler`, `StorageHandler`), each built with `blocking(...)` or `asynchronous(...)`.
- A stream (`AgentStream`) is `Iterable` (synchronous iteration) and has `aiter()` (asynchronous iteration, a `Flow.Publisher`), `next`, `request`, `result` and `close`; each has an async form.
- Errors are one hierarchy generated from Rust's error catalogue: `IshException` with `code`, `details` and Rust's message verbatim, and a subclass per error type; `typedDetails()` returns the details typed as Rust decides them (empty when there are none). When a host callback caused the failure, `getCause()` is the exception your callback threw.
- Facade classes (`Scratchpad`, `ContextStore`, `PersistenceStore`, `DurableWorkflow` and the rest) are made with `create`, `attach` or `borrow`; each owns a Rust handle and `close()` releases it.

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

1. The explicit path given to the client (`nativeLibrary` in its options), trimmed; blank is none. It must name an existing regular file.
2. The `ISH_NATIVE_LIBRARY` environment variable, trimmed; blank is none. It must name an existing regular file.
3. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the jar's resources (`/native/<os>-<arch>/<file>`, extracted to a content-addressed temporary file before loading).
4. The platform file name (`libish_core.so`, `libish_core.dylib` or `ish_core.dll`) for the system loader.

A path in step 1 or 2 that is not an existing regular file fails with `library_not_found` (detail `path`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

A process loads one library: the first load decides, and a later explicit path naming a different file fails with `library_already_loaded` (details `loaded` and `asked`).

| OS | Architecture | Bundled copy |
| --- | --- | --- |
| linux | x86_64 | `native/linux-x86_64/libish_core.so` |
| linux | aarch64 | `native/linux-aarch64/libish_core.so` |
| macos | x86_64 | `native/macos-x86_64/libish_core.dylib` |
| macos | aarch64 | `native/macos-aarch64/libish_core.dylib` |
| windows | x86_64 | `native/windows-x86_64/ish_core.dll` |
| windows | aarch64 | `native/windows-aarch64/ish_core.dll` |

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 3.

The releases bundle `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`; the other rows are recognised, but no release carries them.

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md): ABI versioning, operation schemas, callback lifetime rules and the complete operation catalog

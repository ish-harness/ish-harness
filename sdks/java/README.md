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
- A stream (`AgentStream`) is `Iterable` (synchronous iteration) and has `aiter()` (asynchronous iteration, a `Flow.Publisher`), `next`, `request`, `result` and `close`; each has an async form. Open it in a try-with-resources statement: Java does not tell the stream that a `for` loop was left early, and without it the stream stays open until it is garbage-collected.
- Errors are one hierarchy generated from Rust's error catalogue: `IshError` with `getCode()`, `getRawDetails()` and Rust's message verbatim, and a subclass per error type (`ApprovalRequiredError`, ..., with typed `getDetails()` where the code documents them); when a host function caused the failure, `getCause()` is the exception it threw.
- Each object owns a Rust handle and `close()` releases it; closing twice does nothing.

## Streaming, errors and cancellation

```java
import io.github.ishharness.*;
import io.github.ishharness.errors.ApprovalRequiredError;
import io.github.ishharness.types.*;
import java.util.List;

var cancellation = new Cancellation();
var agent = new Agent().withModel("openai:gpt-4o");
try (AgentStream stream = agent.stream("Plan a trip to Oslo.", new AgentRunRequest().withCancellation(cancellation))) {
    for (StreamEvent e : stream) System.out.println(e.getEventType());
    System.out.println(stream.result().getContent());
}

var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) -> "deleted").withRequiresApproval(true);
try {
    new Agent().withModel("openai:gpt-4o").withTools(List.of(deleteFiles)).run("Delete the files in /tmp/demo.");
} catch (ApprovalRequiredError error) {
    var details = error.getDetails();
    System.out.println("needs approval: " + (details == null ? error.getMessage() : details.getReason()));
} finally {
    cancellation.cancel();
}
```

## Sessions

`Agent.startSession()` keeps a conversation with permissions, modes, background jobs, undo and an event log. `Agent.serveAcp()` serves sessions to editors and `Agent.serveHttp()` to HTTP clients. See [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md).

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

1. The `ISH_NATIVE_LIBRARY` environment variable, trimmed of ASCII white space at both ends (space, tab, line feed, vertical tab, form feed, carriage return, and nothing else); blank is none. It must name an existing regular file by an absolute path; a relative one is `library_not_found`, so nothing is ever loaded from the current folder. The SDKs have no client or options object, so this is the only way to name a library.
2. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the jar's resources (`/native/<os>-<arch>/<file>`, extracted before loading: see Extraction).

The library is always loaded by the absolute path of the file found, never by a bare file name that the system loader would search for (on Windows and macOS that search includes the current folder, where a planted library could wait). On a platform with no bundled copy, set `ISH_NATIVE_LIBRARY`. A library in a folder whose name is not ASCII is found only when the JVM runs with a UTF-8 locale (for example `LC_ALL=C.UTF-8`); otherwise it fails with `library_not_found` although the file is there.

A path in step 1 that is not an existing regular file fails with `library_not_found` (detail `path`), and so does a lookup where neither step finds a file (detail `path`: the platform file name, `libish_core.so`, `libish_core.dylib` or `ish_core.dll`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

The library is loaded once, on first use, and stays loaded for the process. A library that passes no answer to the ABI check fails with `native_null`, and one whose answer is not an envelope with `envelope_malformed`; the SDK words both itself and does not ask that library again.

#### Extraction

- The bundled copy is extracted to `<base>/native/<abi>-<sha256>/<file>`: the path depends only on the content, so every process gets the same file.
- `<base>` is the cache base: the first of `ISH_CACHE_DIR`, `LOCALAPPDATA` on Windows, `~/Library/Caches` on macOS, `XDG_CACHE_HOME`, `~/.cache`, `XDG_RUNTIME_DIR` that is set, with `ish` added (the folder the core's job supervisor caches under). A cache base that cannot be used (a read-only home, a folder that fails the check below) is left as it is and the temporary base is used instead: `<temporary directory>/ish-<user>`, `<user>` being the user id on Unix and, on Windows, the security identifier (SID) that owns the process's new files. When that fails too, the failure is the cache base's (`library_load_failed`, details `path`).
- Every folder from the base down, and the file, must be real (a symbolic link, a Windows junction or any other reparse point is refused before its owner is read) and belong to the current user, and no other user may be able to write it: on Unix no group or other write bit; on Windows no allow entry in its access list for anyone but the owner.
- The folder a base is in must not let another user swap the base after it was checked. On Unix it belongs to the current user or root, and has the sticky bit (as `/tmp` has) or no group or other write bit. On Windows it belongs to the current user or the system's own accounts (SYSTEM, the Administrators group, TrustedInstaller), and no one else may delete or rename what is in it, rename it, or change its access list or owner; adding to it is allowed (as in `C:\Windows\Temp`, which is also accepted when its access list may not be read, as an ordinary user may not). A base in any other folder is refused, and nothing is created in it. The folders further up are not checked.
- The cache base is shared with the core, so the loader checks it and never changes its mode or access list; on Windows its list may also allow SYSTEM and the Administrators group. An entry for OWNER RIGHTS counts as one for the owner.
- The folders that are the loader's alone (`native`, `<abi>-<sha256>` and the temporary base) are created owner-only; on Windows one whose list allows anyone else is given a protected list with one entry, full access for the owner, which nothing inherited from its parent can widen. On Unix no mode is ever changed.
- The sha256 of the bundled bytes is computed once, for the folder name; a file already there is reused when its bytes equal the bundled bytes, else the bytes are written to a temporary file of the process's own and renamed into place; on Unix the rename replaces in one step, so processes that start together never find the file missing; on Windows none replaces a file that holds the bytes. Every start reads the whole extracted file to compare it. A process stopped while it writes leaves its temporary `part-*.tmp` file there; the loaded library removes it once it was last written more than a day before the machine started.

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

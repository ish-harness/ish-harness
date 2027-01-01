# ISH .NET SDK

.NET 10 bindings for the ISH Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the stable C ABI (`sdks/c/include/ish.h`); you write tools and callbacks as ordinary C# delegates.

## Install

```sh
dotnet add package Ish.Harness
```

- Requires .NET 10.
- The `Ish.Harness` package includes the matching Rust native library for Linux x86-64, Linux ARM64, macOS ARM64 and Windows x86-64. NuGet selects and copies the native runtime asset for the application's runtime identifier.
- No Rust toolchain or separate native download is needed for those targets. On other platforms, [build the library from source](#building-from-source).

## Quick start

There is no client to open, pass or close. A tool is a plain function, and an agent is a value built from its members. A handle class (`Context`, `Sandbox`, `Memory`, ...) is created when you construct it: its constructor runs Rust's creator, throws `IshException` when Rust refuses the configuration, and `Close()` can be called any number of times (a later call fails with `handle_closed`). This needs a configured model provider (here OpenAI, with `OPENAI_API_KEY` set):

```csharp
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Types;

static object GetWeather(JsonObject args, Cancellation c) => $"Sunny in {args["city"]}";

var weather = new Tool("get_weather", "Current weather for a city.", "city: string", GetWeather);
var agent = new Agent
{
    Name = "assistant",
    Model = "openai:gpt-4o",
    Instructions = "You are a helpful assistant.",
    Tools = [weather],
};

AgentRunResponse result = agent.Run("What's the weather in Oslo?");
Console.WriteLine(result.Content);
Console.WriteLine(agent.Run("And tomorrow?", history: result.History).Content);
```

The model is a `provider:model` string. An agent does not remember the conversation between runs: pass `history`, or a session id with persistence. A tool that must not hold a run thread is an `AsyncTool` over an `async` method, and `RunAsync` awaits the run:

```csharp
using System.Text.Json.Nodes;
using Ish.Harness;

static Task<object> LookupPrice(JsonObject args, Cancellation c) => Task.FromResult<object>(new { item = (string?)args["item"], price = 240.0 });

var price = new AsyncTool("lookup_price", "Look up an item's list price.", "item: string", LookupPrice, readOnly: true);
var agent = new Agent(model: "openai:gpt-4o", tools: [price]);

Console.WriteLine((await agent.RunAsync("What is 15% off the lamp?")).Content);
```

## How it works

Rust decides everything. The SDK is generated from one language-neutral description of the Rust core (`sdks/generator/describe/api.json`); no line of it is hand-written, including the native-library loader and the raw binding.

- Every class is a value built from its members, built by its constructor with named parameters (`new Sandbox(rootDir: "./work")`); construction is eager, so an invalid configuration fails there. Required members are positional (`new Tool(name, description, parameters, function)`). Stateless classes are called statically (`Security.Sanitize`, `CodeEvaluator.Eval`, `Evaluation.EvaluateCase`, `Decisions.Decide`, `Web.FetchPage`, `Trace.Parse`).
- Every method has a blocking form and an `Async` twin. Optional members of a call are named arguments (`agent.Run("And tomorrow?", history: result.History)`), and cancellation is one of them (`cancellation: cancellation`).
- Request and response types live in `Ish.Harness.Types` and errors in `Ish.Harness.Errors`. Enums are open string-backed value types.
- An object owns its handle: `Dispose()` / `Close()` is idempotent, and using a closed object fails with Rust's catalogue error.
- Streams (`AgentStream`) iterate synchronously (`foreach`) and asynchronously (`await foreach`), and offer `Result` and `Close`.
- Failures are `IshException` subclasses named after the catalogue code (`ApprovalRequiredError`, ...) with `Code`, `RawDetails` and `Message` exactly as Rust sent them, and typed `Details` where the code documents them; a host exception that caused a failure is its `InnerException`.

## Streaming, errors and cancellation

A stream starts with the first pull. Cancelling the token cancels the run in Rust and fires the token each tool function receives. A blocking call serves a function whose task is still pending with Rust's `async_handler_in_sync_call` error; use the `Async` form of the call for tools that really await.

```csharp
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

var cancellation = new Cancellation();
var agent = new Agent(model: "openai:gpt-4o");
AgentStream stream = agent.Stream("Plan a trip to Oslo.", cancellation: cancellation);
foreach (StreamEvent e in stream) Console.WriteLine(e.EventType);
Console.WriteLine(stream.Result().Content);

var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) => "deleted", requiresApproval: true);
try
{
    new Agent(model: "openai:gpt-4o", tools: [deleteFiles]).Run("Delete the files in /tmp/demo.");
}
catch (ApprovalRequiredError error)
{
    Console.WriteLine($"needs approval: {error.Details?.Reason}");
}
finally
{
    cancellation.Cancel();
}
```

## Sessions

`Agent.StartSession()` keeps a conversation with permissions, modes, background jobs, undo and an event log. `Agent.ServeAcp()` serves sessions to editors and `Agent.ServeHttp()` to HTTP clients. See [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md).

## State, policy and servers

```csharp
using System.Text.Json.Nodes;
using Ish.Harness;

var (context, memory) = (new Context(), new Memory());
var sandbox = new Sandbox(rootDir: "./work");
var persistence = new Persistence(path: "ish.db");
var agent = new Agent(model: "openai:gpt-4o", context: context, memory: memory, sandbox: sandbox, persistence: persistence);

context.Set("plan", new { steps = 3 });
Console.WriteLine(context.Get("plan"));
memory.Store("policy", "All changes need a review.");
sandbox.WriteFile("notes.txt", "hello");
Console.WriteLine(sandbox.ReadFile("notes.txt"));
Console.WriteLine(Security.Sanitize("mail me at a@b.c", maskPii: true));

var weather = new Tool("get_weather", "Current weather for a city.", "city: string", (args, c) => "Sunny");
Console.WriteLine(new HttpServer([weather]).Start());
Console.WriteLine(new ControlPlaneServer(port: 8787).Status());
```

## Native library and ABI

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The `ISH_NATIVE_LIBRARY` environment variable, trimmed of ASCII white space at both ends (space, tab, line feed, vertical tab, form feed, carriage return, and nothing else); blank is none. It must name an existing regular file by an absolute path; a relative one is `library_not_found`, so nothing is ever loaded from the current folder. The SDKs have no client or options object, so this is the only way to name a library.
2. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the application's base directory (the NuGet package copies `native/<os>-<arch>/<file>` there).

The library is always loaded by the absolute path of the file found, never by a bare file name that the system loader would search for (on Windows and macOS that search includes the current folder, where a planted library could wait). On a platform with no bundled copy, set `ISH_NATIVE_LIBRARY`.

A path in step 1 that is not an existing regular file fails with `library_not_found` (detail `path`), and so does a lookup where neither step finds a file (detail `path`: the platform file name, `libish_core.so`, `libish_core.dylib` or `ish_core.dll`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

The library is loaded once, on first use, and stays loaded for the process. A library that passes no answer to the ABI check fails with `native_null`, and one whose answer is not an envelope with `envelope_malformed`; the SDK words both itself and does not ask that library again.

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

The first call fails when the library's ABI major is not 7 or its minor is below 7.0.

## Building from source

For development from a source checkout, or for a platform the package does not cover, generate the SDK sources (they are not committed) and build the native library from the repository root:

```sh
python3 sdks/generator/generate.py
cargo build -p ish-core --release --locked
```

Then set `ISH_NATIVE_LIBRARY` to the built library.

## Development

Everything under `ish/`, `native/` and `Ish.Harness.csproj` is generated: change the generator under `sdks/generator` and run `python3 sdks/generator/generate.py`. Tests and the conformance runner live in `tests/` and `conformance/`.

With the native library built, run the tests:

```sh
dotnet run --project sdks/csharp/tests/Ish.Harness.Tests.csproj -c Release
```

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md)

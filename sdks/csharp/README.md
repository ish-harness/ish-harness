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

Open a client and call any Rust operation through its typed method. This needs no model provider:

```csharp
using Ish.Harness;

using var client = IshClient.Open(new ClientOptions());
var digest = client.CryptoSha256(new CryptoSha256Request { Text = "hello" });
Console.WriteLine(digest.Sha256);
```

Run an agent with a host tool. This needs a configured model provider (here OpenAI):

```csharp
using System.Text.Json;
using Ish.Harness;

using var client = IshClient.Open(new ClientOptions());

var lookup = new HostTool
{
    Descriptor = new ToolDescriptor { Name = "lookup", Description = "Look a key up." },
    Handler = ToolHandler.Blocking((name, arguments, cancellationToken) => JsonSerializer.SerializeToElement(new { value = "42" })),
};

var request = new AgentRunRequest
{
    Model = new ModelConfig { Provider = "openai_chat", Name = "gpt-4o-mini" },
    UserPrompt = "Look up the key.",
};
var response = client.AgentRun(request, new AgentHandlers { Tools = [lookup] });
Console.WriteLine(response.Content);
```

## How it works

Rust decides everything. The SDK is generated from one language-neutral description of the Rust core (`sdks/generator/describe/api.json`); no line of it is hand-written, including the native-library loader and the raw binding. Every operation has a typed request, a typed response and two methods on `IshClient`: `<Operation>` (blocking) and `<Operation>Async`. Both take a `CancellationToken`. Every call takes its one request object (an empty request is `new XRequest()`), never an optional parameter.

- Enums are open string-backed value types (`new ModelConfigProvider("openai_chat")`, or a plain string): Rust validates the value.
- Classes that own a Rust handle (`ContextStore`, `PersistenceStore`, `DurableWorkflow`, ...) are created with `Create(client, request)` / `CreateAsync`, attached to a handle you already hold with `Attach`, or borrow another class's handle with `Borrow`. `Close()` releases an owned handle and is idempotent; later calls fail with Rust's `handle_closed` error.
- Streams (`AgentStream`) iterate synchronously (`foreach`) and asynchronously (`await foreach`), and offer `Next`, `Request`, `Result` and `Close`.
- Failures are `IshException` with `Code`, `Details` and `Message` exactly as Rust sent them, as the typed subclass of the code (`ClientClosedException`, `HostCallbackFailedException`, ...); a host exception that caused a failure is its `InnerException`.

## Host handlers

Every callback kind has one handler type with a synchronous and an asynchronous constructor: `ToolHandler`, `StreamHandler`, `LifecycleHandler`, `ModelHandler`, `PolicyDecisionHandler`, `StorageHandler`. A blocking call serves a handler whose task is still pending with Rust's `async_handler_in_sync_call` error; use the `Async` form of the call for handlers that really await.

Cancelling the call's token cancels the run in Rust and fires the token each host callback receives.

## Native library and ABI

The lookup is the same in every ISH SDK:

1. the path passed in `new ClientOptions { NativeLibrary = path }`, loaded as given;
2. the `ISH_NATIVE_LIBRARY` environment variable, which must name an existing file;
3. the library bundled next to the application (the system loader looks in the application directory first);
4. the bare library name for the system loader.

One library is loaded per process: the first client decides, and a later path naming another file fails. `IshClient.Open` fails when the library's ABI major is not 4.

## Building from source

For development from a source checkout, or for a platform the package does not cover, build the native library from the repository root:

```sh
cargo build -p ish-core --release --locked
```

Then set `ISH_NATIVE_LIBRARY` to the built library, or pass its path in `ClientOptions`.

## Development

Everything under `ish/`, `native/` and `Ish.Harness.csproj` is generated: change the generator under `sdks/generator` and run `python3 sdks/generator/generate.py`. Tests and the conformance runner live in `tests/` and `conformance/`.

With the native library built, run the tests:

```sh
dotnet run --project sdks/csharp/tests/Ish.Harness.Tests.csproj -c Release
```

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md)

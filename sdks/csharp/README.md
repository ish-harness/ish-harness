# `Ish.Harness` (.NET SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![.NET](https://img.shields.io/badge/.NET-10.0-purple.svg)](https://dotnet.microsoft.com/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Official .NET 10 bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime. Build autonomous agents, tools, durable workflows, context stores, and MCP/sandbox integrations backed by the shared Rust core.

---

## Documentation

- **[Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[.NET SDK Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Package coordinates and runtime configuration.
- **[Agent API](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, lifecycle hooks, and execution.
- **[Model Providers](https://ish-harness.github.io/docs/integrations/models)** — Provider configuration and `ModelCascade` fallback.
- **[Persistence](https://ish-harness.github.io/docs/persistence)** — SQLite WAL, state snapshots, and approval gates.
- **[Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/csharp)** — End-to-end C# examples.

---

## Installation

```bash
dotnet add package Ish.Harness
```

Optional ASP.NET Core HTTP server adapter:

```bash
dotnet add package Ish.Harness.AspNetCore
```

Requires **.NET 10**. The `Ish.Harness` NuGet package bundles native Rust libraries for **Linux x64**, **Linux ARM64**, **macOS ARM64**, and **Windows x64**—NuGet selects the matching runtime asset automatically with no Rust toolchain required.

---

## Quickstart

Set `OPENAI_API_KEY` (and optionally `OPENAI_BASE_URL`), then run an agent:

```csharp
using System;
using Ish.Harness;

using var client = new IshClient();
var agent = new Agent(client, new AgentRunRequest
{
    Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
    SystemPrompt = "Answer clearly and briefly."
});

var result = agent.Run("Explain a Rust ownership rule in one sentence.");
Console.WriteLine(result.GetProperty("content").GetString());
```

---

## Key Capabilities

- **Agents & .NET Tools** — Synchronous and streaming `Agent` execution with C# tool callbacks, `CancellationToken` support, and policy hooks.
- **Model Providers & Cascades** — OpenAI-compatible, Anthropic, Gemini, and ordered `ModelCascade` fallback configuration.
- **Context, Skills & Memory** — `ContextStore` (progressive retrieval and optimistic concurrency), `SkillCatalog`, `MemoryStore`, and `ContextOffloader`.
- **Durable Workflows & Persistence** — SQLite WAL traces, state snapshots, approval gates, and resumable workflows.
- **MCP & Sandboxing** — MCP client/transport helpers and sandboxed execution tools.
- **Optional HTTP Server** — Pair with [`Ish.Harness.AspNetCore`](https://www.nuget.org/packages/Ish.Harness.AspNetCore) for Kestrel-based `AgentHttpServer` endpoints.

---

## Building from Source

From a clone of [`ish-harness/ish-harness`](https://github.com/ish-harness/ish-harness):

```bash
cargo build -p ish-core --release --locked
dotnet test sdks/csharp/tests/Ish.Tests.csproj
```

To override the bundled native library at runtime, pass a path to `new IshClient(path)` or set `ISH_NATIVE_LIBRARY`.

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).

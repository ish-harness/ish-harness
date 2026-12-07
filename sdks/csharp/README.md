# `Ish.Harness` (.NET SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![.NET](https://img.shields.io/badge/.NET-10.0-purple.svg)](https://dotnet.microsoft.com/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Official .NET 10 bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime. Build autonomous agents, host-language tools, durable workflows, context stores, and MCP/sandbox integrations backed by the shared Rust core.

---

## Official Documentation

- **[Getting Started & Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[SDK Installation Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Package coordinates and native runtime packaging.
- **[Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, streaming, cancellation, and subagents.
- **[Model Providers & Cascades](https://ish-harness.github.io/docs/integrations/models)** — OpenAI-compatible, Anthropic, Gemini, and `ModelCascade` fallback.
- **[Context & State](https://ish-harness.github.io/docs/api-reference/context)** — `ContextStore`, progressive retrieval, and optimistic concurrency.
- **[Persistence & Approvals](https://ish-harness.github.io/docs/persistence)** — SQLite WAL traces, state snapshots, and approval gates.
- **[MCP & Protocols](https://ish-harness.github.io/docs/integrations/protocols/mcp)** — MCP, A2A, ACP, and AG-UI integrations.
- **[Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/csharp)** — End-to-end C# examples.

---

## Installation

```bash
dotnet add package Ish.Harness
```

Optional ASP.NET Core Kestrel HTTP server adapter:

```bash
dotnet add package Ish.Harness.AspNetCore
```

Requires **.NET 10**. `Ish.Harness` bundles native Rust libraries for **Linux x64**, **Linux ARM64**, **macOS ARM64**, and **Windows x64**—NuGet selects the matching runtime asset automatically with no Rust toolchain required.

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

## Tools & Streaming

Attach .NET tool callbacks, stream events, and pass a `CancellationToken` (see the [Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)):

```csharp
using System;
using System.Collections.Generic;
using System.Text.Json;
using Ish.Harness;

using var client = new IshClient();
var request = new AgentRunRequest
{
    Model = new AgentModel { Provider = "openai_chat", Name = "gpt-4o-mini" },
    Tools = new List<AgentTool>
    {
        new AgentTool
        {
            Name = "get_weather",
            Description = "Get the current weather for a city.",
            Parameters = JsonSerializer.Deserialize<JsonElement>(
                """{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}"""),
            Execute = (_, args) => new { city = args.GetProperty("city").GetString(), forecast = "Sunny, 20C" }
        }
    }
};

var result = client.Stream(request with { UserPrompt = "What is the weather in Boston?" },
    evt => Console.WriteLine(evt));
```

---

## Context, Workflows, Persistence & Protocols

Visit [ish-harness.github.io](https://ish-harness.github.io/) for complete guides on all runtime capabilities:

- **Context, Skills & Memory** ([Context docs](https://ish-harness.github.io/docs/api-reference/context)): `ContextStore` (progressive retrieval and optimistic concurrency), `SkillCatalog`, `MemoryStore`, and `ContextOffloader`.
- **Model Cascades & Interceptors** ([Models](https://ish-harness.github.io/docs/integrations/models) · [Interceptors](https://ish-harness.github.io/docs/api-reference/interceptors)): `ModelCascade` fallback, lifecycle hooks, guardrails, and policy callbacks.
- **Durable Workflows & SQLite WAL** ([Persistence](https://ish-harness.github.io/docs/persistence)): Resumable workflows, traces, snapshots, and approval gates.
- **MCP, HTTP & Sandboxing** ([MCP docs](https://ish-harness.github.io/docs/integrations/protocols/mcp)): MCP clients, sandboxed tools, and [`Ish.Harness.AspNetCore`](https://www.nuget.org/packages/Ish.Harness.AspNetCore) for `AgentHttpServer`.

---

## Building from Source

From a clone of [`ish-harness/ish-harness`](https://github.com/ish-harness/ish-harness):

```bash
cargo build -p ish-core --release --locked
dotnet test sdks/csharp/tests/Ish.Tests.csproj
```

Override the bundled native library at runtime by passing a path to `new IshClient(path)` or setting `ISH_NATIVE_LIBRARY`.

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).

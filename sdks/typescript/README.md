# `ish-harness` (TypeScript / Node.js SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Node.js](https://img.shields.io/badge/Node.js-22%2B-green.svg)](https://nodejs.org/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

TypeScript and Node.js bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime. Build autonomous agents, host-language tools, durable workflows, context stores, and MCP/sandbox integrations backed by the shared Rust core.

---

## Official Documentation

- **[Getting Started & Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[SDK Installation Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Package coordinates, native binaries, and runtime overrides.
- **[Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, streaming, cancellation, and subagents.
- **[Model Providers & Cascades](https://ish-harness.github.io/docs/integrations/models)** — OpenAI-compatible, Anthropic, Gemini, and `ModelCascade` fallback.
- **[Context & State](https://ish-harness.github.io/docs/api-reference/context)** — `ContextStore`, progressive retrieval, and optimistic concurrency.
- **[Persistence & Approvals](https://ish-harness.github.io/docs/persistence)** — SQLite WAL traces, state snapshots, and approval gates.
- **[MCP & Protocols](https://ish-harness.github.io/docs/integrations/protocols/mcp)** — MCP, A2A, ACP, and AG-UI integrations.
- **[Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/typescript)** — End-to-end TypeScript examples.

---

## Installation

```bash
npm install ish-harness
```

Requires **Node.js 22+**. Published tarballs bundle prebuilt native binaries for **Linux x64**, **Linux ARM64**, **macOS ARM64**, and **Windows x64**—no Rust toolchain required.

---

## Quickstart

Set `OPENAI_API_KEY` (and optionally `OPENAI_BASE_URL`), then run an agent:

```typescript
import { Agent } from "ish-harness";

const agent = new Agent();
try {
  const result = await agent.run(
    "Explain a Rust ownership rule in one sentence.",
    {
      name: "assistant",
      model: { provider: "openai_chat", name: "gpt-4o-mini" },
      instructions: "Answer clearly and briefly.",
    },
  );
  console.log(result.content);
} finally {
  agent.close();
}
```

---

## Tools, Streaming & Cancellation

Attach JavaScript/TypeScript tools, stream live events with `agent.stream()`, and cancel runs with `AbortSignal` (see the [Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)):

```typescript
import { Agent } from "ish-harness";

const controller = new AbortController();
const agent = new Agent();

try {
  for await (const event of agent.stream("What is the weather in Boston?", {
    name: "weather-assistant",
    model: { provider: "openai_chat", name: "gpt-4o-mini" },
    signal: controller.signal,
    tools: [
      {
        name: "get_weather",
        description: "Get the current weather for a city.",
        parameters: {
          type: "object",
          properties: { city: { type: "string" } },
          required: ["city"],
        },
        execute: async ({ city }) => ({ city, forecast: "Sunny, 20C" }),
      },
    ],
  })) {
    console.log(event.type, event);
  }
} finally {
  agent.close();
}
```

---

## Context, Workflows, Persistence & Protocols

The SDK exposes the full Rust runtime surface—visit [ish-harness.github.io](https://ish-harness.github.io/) for full guides:

- **Context, Skills & Memory** ([Context docs](https://ish-harness.github.io/docs/api-reference/context)): `ContextStore` (progressive document retrieval and optimistic concurrency via `expectedRev`), `SkillCatalog` (`SKILL.md` discovery), `MemoryStore`, and `ContextOffloader`.
- **Model Cascades & Interceptors** ([Models](https://ish-harness.github.io/docs/integrations/models) · [Interceptors](https://ish-harness.github.io/docs/api-reference/interceptors)): `ModelCascade` ordered fallback, lifecycle hooks, guardrails, and policy callbacks.
- **Durable Workflows & SQLite WAL** ([Persistence](https://ish-harness.github.io/docs/persistence)): Resumable workflow execution, traces, spans, state snapshots, and approval gates.
- **MCP & Sandboxing** ([MCP docs](https://ish-harness.github.io/docs/integrations/protocols/mcp)): MCP stdio/HTTP clients and local/sandboxed execution tools.
- **Low-Level ABI** ([Native Interface](https://ish-harness.github.io/docs/api-reference/overview)): `createClient()` provides `invoke()`, `schema()`, and `validate()` for direct Rust operation calls.

---

## Building from Source

From a clone of [`ish-harness/ish-harness`](https://github.com/ish-harness/ish-harness):

```bash
cd sdks/typescript
npm install
npm run build:native
npm run build
npm test
```

Override the bundled native library path with `ISH_CORE_LIBRARY` or `ISH_LIBRARY_PATH`.

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).

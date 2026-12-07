# `ish-harness` (TypeScript / Node.js SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Node.js](https://img.shields.io/badge/Node.js-22%2B-green.svg)](https://nodejs.org/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

TypeScript and Node.js bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime. Build autonomous agents, tools, durable workflows, context stores, and MCP/sandbox integrations backed by the shared Rust core.

---

## Documentation

- **[Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[TypeScript SDK Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Coordinates, runtime options, and streaming.
- **[Agent API](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, lifecycle hooks, and execution.
- **[Model Providers](https://ish-harness.github.io/docs/integrations/models)** — Provider configuration and `ModelCascade` fallback.
- **[Persistence](https://ish-harness.github.io/docs/persistence)** — SQLite WAL, state snapshots, and approval gates.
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

For live token/event streaming, use `agent.stream(...)` with an async-iterable loop and optional `AbortSignal` cancellation.

---

## Key Capabilities

- **Agents & Host Tools** — Async `Agent` facade with TypeScript/JavaScript tool callbacks, `AbortSignal` cancellation, and `Agent.stream()` async-iterable events.
- **Model Providers & Cascades** — Built-in OpenAI-compatible, Anthropic, Gemini, and `ModelCascade` ordered fallback support.
- **Context, Skills & Memory** — `ContextStore` (progressive retrieval, optimistic concurrency via `expectedRev`), `SkillCatalog` (`SKILL.md` loading), `MemoryStore`, and `ContextOffloader`.
- **Durable Workflows & Persistence** — SQLite WAL telemetry/traces, state snapshots, approval gates, and resumable workflow execution.
- **MCP & Sandboxing** — MCP stdio/HTTP client support and local/sandboxed execution tools.
- **Low-Level ABI Access** — `createClient()` exposes `invoke()`, `schema()`, and `validate()` for direct Rust operation calls.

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

You can override the bundled native library path with `ISH_CORE_LIBRARY` or `ISH_LIBRARY_PATH`.

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).

# `ish-harness` (Python SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Python](https://img.shields.io/badge/Python-3.11%2B-blue.svg)](https://www.python.org/)
[![Core](https://img.shields.io/badge/Core-Rust%20%2B%20PyO3-blue.svg)](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-core)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Official Python bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime, built with PyO3. Build autonomous agents, tools, durable workflows, context stores, and MCP/sandbox integrations backed by the shared Rust core.

---

## Documentation

- **[Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[Agent API](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, lifecycle hooks, and execution.
- **[Model Providers](https://ish-harness.github.io/docs/integrations/models)** — Provider configuration and `ModelCascade` fallback.
- **[Persistence](https://ish-harness.github.io/docs/persistence)** — SQLite WAL, state snapshots, and approval gates.
- **[Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/python)** — End-to-end Python examples.

---

## Installation

```bash
pip install ish-harness
# or with uv
uv add ish-harness
```

Requires **Python 3.11+**. Published wheels bundle the compiled Rust extension for **Linux x64**, **Linux ARM64**, **macOS ARM64**, and **Windows x64**—no Rust toolchain required.

---

## Quickstart

Set `OPENAI_API_KEY` (and optionally `OPENAI_BASE_URL`), then run an agent:

```python
import asyncio
from ish import Agent, OpenAICompatibleModel

async def main():
    agent = Agent(
        name="assistant",
        model=OpenAICompatibleModel(model="gpt-4o-mini"),
        instructions="Answer clearly and briefly.",
    )
    try:
        result = await agent.run("Explain a Rust ownership rule in one sentence.")
        print(result.content)
    finally:
        agent.close()

asyncio.run(main())
```

---

## Key Capabilities

| Capability | ISH Harness |
| :--- | :--- |
| **Execution Loop** | **Rust-owned model/tool loop** with async Python tools, streaming, and cancellation. |
| **Subagent Context** | **Isolated by default**, with explicit context forwarding and shared-context tools. |
| **Telemetry & Persistence** | **Embedded SQLite WAL** (`traces`, `spans`, `snapshots`, `memories`) out of the box. |
| **Approval Gates** | **Native state snapshots** (`requires_approval=True`) and resumable `DurableWorkflow`. |
| **HTTP Server** | **Zero-dependency native HTTP & SSE server** on `asyncio.start_server`. |
| **Context, Skills & MCP** | `Context` (progressive retrieval + `expected_rev`), `SkillCatalog`, `MemoryStore`, MCP, and sandboxing. |

---

## Building from Source

From a clone of [`ish-harness/ish-harness`](https://github.com/ish-harness/ish-harness):

```bash
uv sync --locked --directory sdks/python --extra all --extra dev
uv run --directory sdks/python pytest
```

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).

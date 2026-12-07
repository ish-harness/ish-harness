# `ish-core`

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-orange.svg)](https://www.rust-lang.org/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Core Rust agent execution runtime and C ABI for the **Isolated State Harness (`ish-harness`)**.

> For most Rust applications, prefer the higher-level [`ish-harness`](https://crates.io/crates/ish-harness) facade crate, which re-exports `ish-core`.

---

## Documentation

- **[Rust Quickstart](https://ish-harness.github.io/docs/getting-started/rust)** — Setup, model configuration, and your first agent.
- **[Agent API](https://ish-harness.github.io/docs/api-reference/agent)** — `Agent`, `CoreRunner`, tools, and lifecycle hooks.
- **[Persistence](https://ish-harness.github.io/docs/persistence)** — SQLite WAL, state snapshots, and approval gates.
- **[Repository](https://github.com/ish-harness/ish-harness)** — Full workspace and multi-language SDKs.

---

## Installation

```toml
[dependencies]
ish-core = "0.1.2"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Requires **Rust 1.97+**.

---

## Quickstart

```rust
use std::{env, io, sync::Arc};
use ish_core::{Agent, OpenAIModel};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = OpenAIModel::new(
        "gpt-4o-mini".into(),
        "https://api.openai.com/v1".into(),
        env::var("OPENAI_API_KEY")?,
        0.2,
    );
    let agent = Agent::builder(Arc::new(model))
        .name("assistant")
        .instructions("Answer clearly and briefly.")
        .build()
        .map_err(io::Error::other)?;
    let result = agent
        .run("Explain a Rust ownership rule in one sentence.")
        .await
        .map_err(io::Error::other)?;
    println!("{}", result.content);
    Ok(())
}
```

---

## Key Capabilities

- **Agent & Runner Engine** — `Agent` builder, `CoreRunner`, tool execution (`ToolBackend`), streaming, and cancellation.
- **Models & Cascades** — OpenAI-compatible, Anthropic, Gemini, and `ModelCascade` provider routing.
- **Context, Skills & Memory** — `ContextStore`, progressive document retrieval, `SkillCatalog`, and scoped memory.
- **Durable Workflows & SQLite WAL** — Resumable workflows, traces, spans, snapshots, and approval gates.
- **Shared C ABI** — Stable FFI surface powering the Python, TypeScript, Go, .NET, and Java SDKs.

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).

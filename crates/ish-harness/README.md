# `ish-harness` (Rust Crate)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-orange.svg)](https://www.rust-lang.org/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

The user-facing Rust SDK facade for the **Isolated State Harness (`ish-harness`)**, re-exporting [`ish-core`](https://crates.io/crates/ish-core) and providing the `ish` headless task runner CLI.

---

## Official Documentation

- **[Rust Quickstart](https://ish-harness.github.io/docs/getting-started/rust)** — Installation, model setup, and your first agent.
- **[Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)** — `Agent`, `CoreRunner`, tools, streaming, and cancellation.
- **[Model Providers & Cascades](https://ish-harness.github.io/docs/integrations/models)** — OpenAI-compatible, Anthropic, Gemini, and `ModelCascade` fallback.
- **[Context & State](https://ish-harness.github.io/docs/api-reference/context)** — `ContextStore`, progressive retrieval, and optimistic concurrency.
- **[Persistence & Approvals](https://ish-harness.github.io/docs/persistence)** — SQLite WAL traces, state snapshots, and approval gates.
- **[Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/rust)** — End-to-end Rust examples.

---

## Installation

```toml
[dependencies]
ish-harness = "0.1.2"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Requires **Rust 1.97+**.

---

## Quickstart

Set `OPENAI_API_KEY` (and optionally `OPENAI_BASE_URL`), then run an agent:

```rust
use std::{env, io, sync::Arc};
use ish_harness::{Agent, OpenAIModel};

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

## Sandbox Tools & Context

Mount the shared Rust-defined filesystem and process tools with `AgentBuilder::sandbox` (or `sandbox_with_eval` to include `eval_code`), and inspect the [Context Docs](https://ish-harness.github.io/docs/api-reference/context) for `ContextStore`:

```rust
use std::{env, sync::Arc};
use ish_harness::sandbox::LocalSandbox;
use ish_harness::{Agent, OpenAIModel};

let model = OpenAIModel::new(
    "gpt-4o-mini".into(),
    "https://api.openai.com/v1".into(),
    env::var("OPENAI_API_KEY")?,
    0.0,
);
let sandbox = LocalSandbox::new("./workspace");
let agent = Agent::builder(Arc::new(model))
    .name("workspace_agent")
    .instructions("Use workspace tools to inspect and update files.")
    .sandbox(&sandbox)
    .build()?;
```

---

## Headless CLI (`ish`)

Run a one-shot workspace task from a source checkout:

```bash
cargo run --release -p ish-harness --bin ish -- \
  run --model gpt-4o-mini --workspace . --mode readonly --task "Summarize this project"
```

- `--mode readonly` mounts read-only workspace tools.
- `--mode auto` enables file edits and host-shell execution with the workspace as working directory (not an OS-level filesystem sandbox; use WASI or a container/VM when running untrusted code).

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).

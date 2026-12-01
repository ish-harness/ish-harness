# ish-core

Rust agent execution runtime and shared ISH harness core.

`ish-core` is the Rust entry point for the ISH runtime. It exposes the
`Agent` builder, `CoreRunner`, model adapters, context store, workflow and
persistence types, and the native interfaces used by the language SDKs. Rust
applications can use the high-level builder or compose the core directly and
implement tools with the `ToolBackend` trait.
The crate requires Rust 1.97 or newer.

## Registry dependency after release

```toml
[dependencies]
ish-core = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

This dependency line becomes usable after the crate and its internal
`ish-*` dependencies are released to a registry. The repository change only
prepares packaging; it does not release any crate.

Release the internal crates in dependency order before publishing `ish-core`:
`ish-data-plane`; then `ish-storage`, `ish-context`, `ish-models`, `ish-caps`,
and `ish-eval`; then `ish-workflows`; then `ish-engine`; then `ish-testkit`;
finally `ish-core`. Each internal dependency has a matching versioned path
entry in its manifest so workspace builds use local sources and registry
packages resolve the released version.

## Run an agent

Set `OPENAI_API_KEY`, then build an agent with the shared Rust model adapter:

```rust
use std::{env, io, sync::Arc};

use ish_core::{Agent, OpenAIModel};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let api_key = env::var("OPENAI_API_KEY")?;
    let model = OpenAIModel::new(
        "gpt-4o-mini".into(),
        "https://api.openai.com/v1".into(),
        api_key,
        0.2,
    );
    let agent = Agent::builder(Arc::new(model))
        .name("assistant")
        .instructions("Answer clearly and briefly.")
        .max_turns(8)
        .build()
        .map_err(io::Error::other)?;

    let result = agent
        .run("Explain the difference between a list and a tuple in Python.")
        .await
        .map_err(io::Error::other)?;
    println!("{}", result.content);
    Ok(())
}
```

Run the checked-in example from the workspace root with
`cargo run -p ish-core --example basic_agent`. For advanced run controls,
`AgentBuilder::config` accepts the complete `RunnerConfig`; `Agent::runner()`
also exposes the lower-level execution API.

`ish-core` is the core high-performance Rust runtime engine for the `ish-harness` multi-agent framework.

## Architecture

`ish-core` provides the foundational execution primitives, sandbox isolation, content-addressed data plane, model wire protocols, and durable persistence for autonomous AI agents:

- **`engine`**: Core turn execution loop, prompt assembly, trajectory recording, read-only batching, budget limits, context compaction, and typed error handling.
- **`caps`**: Capabilities and external isolation boundaries (Seatbelt, Bubblewrap, Docker isolation, Wasmtime WASM engine, and native async MCP stdio/HTTP transports).
- **`data_plane`**: Content-addressed virtual memory (`$BLOB:`, `$DATA:`), 64 MiB FIFO blob storage, bounded capacity ObjectTable, secret unmasking (`SecretMasker`), and input/output guardrails.
- **`models`**: LLM provider protocol adapters (OpenAI Chat/Responses, Anthropic Messages with ephemeral prompt caching, Google Gemini, Ollama), SSE streaming, gateway header/cost extraction, and failover cascade.
- **`storage`**: Durable SQLite WAL persistence, transactional checkpoints with CAS revision concurrency, bounded event mailbox, and background job state machines.
- **`workflows`**: One durable workflow primitive for sequential execution, declarative routing, parallel branches, bounded maps and loops, replay, and Saga compensation.
- **`context`**: Inverted-postings BM25 search, Markdown/YAML skill catalog discovery, and scoped SQLite memory store.
- **`eval`**: Deterministic cryptographic artifact diffing, quality gate evaluations, and benchmark aggregation.
- **`testkit`**: Shared deterministic mock LLM and test harness tools.

## Build verification

```bash
# Build the crate
cargo build -p ish-core

# Run all unit and integration tests
cargo test -p ish-core

# Check Clippy status
cargo clippy -p ish-core --all-targets
```


## Shared persistence with durable workflows

`StorageConnector` is the driver-free host record interface. `SqliteWalLogger::from_connector` keeps validation, atomic claim policy, and durable replay in Rust while the host implements `get`, `put`, `put_if`, `query`, and `delete`. `ish-core::Workflow` combines sequential durable steps with declarative fan-out, joins, `map`, JSON conditions, bounded loops, approval gates, and compensation; the Rust engine owns routing, reducers, and replay.

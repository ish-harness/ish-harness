# ish-core

Rust agent execution runtime and shared ISH harness core.

`ish-core` is the Rust entry point for the ISH runtime and the native library every language SDK loads over the C ABI. Most Rust applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which re-exports this crate.

It exposes:

- the `Agent` builder and `CoreRunner`;
- model adapters;
- the context store, workflow and persistence types;
- the native interfaces used by the language SDKs.

Rust applications can use the high-level builder, or compose the core directly and implement tools with the `ToolBackend` trait. The crate requires Rust 1.97 or newer.

## Install

```toml
[dependencies]
ish-core = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## Quick start: run an agent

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

Run the checked-in example from the workspace root:

```bash
cargo run -p ish-core --example basic_agent
```

For advanced run controls:

- `AgentBuilder::config` accepts the complete `RunnerConfig`.
- `Agent::runner()` exposes the lower-level execution API.

## Architecture

`ish-core` provides the foundational execution primitives, sandbox isolation, content-addressed data plane, model wire protocols, and durable persistence for autonomous AI agents. It is built from these crates; name the crate for anything `ish_core` does not re-export at its root:

- **`ish-engine`**: Core turn execution loop, prompt assembly, trajectory recording, read-only batching, budget limits, context compaction, and typed error handling.
- **`ish-caps`**: Capabilities and external isolation boundaries (Seatbelt, Bubblewrap, Wasmtime WASM engine, and native async MCP stdio/HTTP transports).
- **`ish-data-plane`**: Content-addressed virtual memory (`$BLOB:`, `$DATA:`), 64 MiB FIFO blob storage, bounded capacity ObjectTable, secret unmasking (`SecretMasker`), and input/output guardrails.
- **`ish-models`**: LLM provider protocol adapters (OpenAI Chat/Responses, Anthropic Messages with ephemeral prompt caching, Google Gemini, Ollama), SSE streaming, gateway header/cost extraction, and failover cascade.
- **`ish-storage`**: Durable SQLite WAL persistence, transactional checkpoints with CAS revision concurrency, bounded event mailbox, and background job state machines.
- **`ish-workflows`**: One durable workflow primitive for sequential execution, declarative routing, parallel branches, bounded maps and loops, replay, and Saga compensation.
- **`ish-context`**: Inverted-postings BM25 search, Markdown/YAML skill catalog discovery, and scoped SQLite memory store.
- **`ish-eval`**: Deterministic cryptographic artifact diffing, quality gate evaluations, and benchmark aggregation.
- **`ish-testkit`**: Shared deterministic mock LLM and test harness tools, used by the tests only.

## Shared persistence with durable workflows

`StorageConnector` is the driver-free host record interface. The host implements `get`, `put`, `put_if`, `query` and `delete`; `SqliteWalLogger::from_connector` keeps validation, atomic claim policy and durable replay in Rust.

`ish-core::Workflow` is one durable primitive that combines:

- sequential durable steps;
- declarative fan-out and joins;
- `map`, JSON conditions and bounded loops;
- approval gates and compensation.

The Rust engine owns routing, reducers and replay.

## Control plane

With the default-on `server` feature, `ish-core` depends on [`ish-server`](https://crates.io/crates/ish-server) and exposes the `control_plane.start`, `control_plane.status` and `control_plane.stop` operations (the `ControlPlaneServer` facade in every SDK). Built with `--no-default-features --features native-tls` (no control plane, the TLS stack of a default build), those operations fail with code `feature_disabled`.

The control plane serves plain HTTP and adds no TLS stack of its own: HTTPS calls (model providers, web tools) use the stack chosen by the `native-tls` feature, which is on by default, and `--no-default-features` alone builds `ish-core` with neither the control plane nor any TLS stack, for tests that make no HTTPS calls (an HTTPS call then fails with a TLS error).

## Build and test

From the workspace root:

```bash
# Build the crate
cargo build -p ish-core

# Run all unit and integration tests
cargo test -p ish-core

# Check Clippy status
cargo clippy -p ish-core --all-targets
```

## Releasing

`sdks/conformance/publish_crates.py` publishes the workspace crates in dependency order. Each internal dependency has a matching versioned path entry in its manifest, so workspace builds use local sources and registry packages resolve the released version. The order is:

1. `ish-data-plane`
2. `ish-caps`, `ish-context`, `ish-eval` and `ish-models`
3. `ish-storage`
4. `ish-engine` and `ish-workflows`
5. `ish-server` and `ish-testkit`
6. `ish-core`
7. `ish-harness`

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [C ABI reference](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md)
- [ISH documentation](https://ish-harness.github.io/)

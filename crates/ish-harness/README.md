# ish-harness

The user-facing Rust SDK facade for the **Isolated State Harness (`ish-harness`)**. It re-exports [`ish-core`](https://github.com/ish-harness/ish-harness/blob/main/crates/ish-core/README.md) and ships the `ish` headless task runner.

## Install

```bash
cargo add ish-harness
```

## Quick example

```rust
use ish_harness::ContextStore;
use serde_json::json;

let store = ContextStore::new();
store.set("goal", json!("Verify Rust parity"), "host", "", None);
```

See the [Rust quickstart](https://ish-harness.github.io/docs/getting-started/rust) and the [repository README](https://github.com/ish-harness/ish-harness) for full setup and examples.

## Run one headless task

The `ish` binary is a small Rust-only task runner, separate from `ish-server` (the Control Plane service). Build and run it from a source checkout:

```bash
cargo run --release -p ish-harness --bin ish -- run --model gpt-4o-mini \
  --workspace . --mode readonly --task "Summarize this project"
```

- Set `OPENAI_API_KEY`; use `OPENAI_BASE_URL` for an OpenAI-compatible endpoint.
- The `readonly` default mounts read-only workspace tools.
- `--mode auto` enables file changes and host-shell execution, which is not restricted to the workspace at the operating-system level.

See the [root README](https://github.com/ish-harness/ish-harness#rust-headless-task-runner) for task-file input and the complete safety scope.

## Attach sandbox tools to an agent

`AgentBuilder::sandbox` mounts the same Rust-defined filesystem and process tool set available through the host SDK sandbox helpers. Use `AgentBuilder::sandbox_with_eval` when the agent should also have the restricted deterministic `eval_code` tool.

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

### Security scope

- The filesystem boundary applies to sandbox file operations.
- The `execute` tool runs a shell with the workspace as its working directory; it is not an OS filesystem sandbox.
- Shell processes inherit only a small environment allowlist, not arbitrary application variables. This reduces direct credential exposure, but is not a complete secret boundary because a shell can inspect other host resources.
- The one-shot CLI has no interactive approval mode.
- Kernel-isolated execution denies network access unless explicitly enabled, but its current profiles still allow reads from the host filesystem.

Use WASI or a container/VM with minimal mounts when untrusted code must not read host files or secrets.

## Shared persistence with durable workflows

`StorageConnector` is the driver-free host record interface. The host implements `get`, `put`, `put_if`, `query` and `delete`; `SqliteWalLogger::from_connector` keeps validation, atomic claim policy and durable replay in Rust.

`ish-core::Workflow` combines sequential durable steps with declarative fan-out, joins, `map`, JSON conditions, bounded loops, approval gates and compensation. The Rust engine owns routing, reducers and replay.

# `ish-harness` (Rust Crate)

The user-facing Rust SDK facade for the **Isolated State Harness (`ish-harness`)**, re-exporting [`ish-core`](https://github.com/ish-harness/ish-harness/blob/main/crates/ish-core/README.md).

## Quick Example

```rust
use ish_harness::ContextStore;
use serde_json::json;

let store = ContextStore::new();
store.set("goal", json!("Verify Rust parity"), "host", "", None);
```

See the [Rust quickstart](https://ish-harness.github.io/docs/getting-started/rust) and [repository README](https://github.com/ish-harness/ish-harness) for full setup and examples.

## Attach sandbox tools to an agent

`AgentBuilder::sandbox` mounts the same Rust-defined filesystem and process
tool set available through the host SDK sandbox helpers. Use
`AgentBuilder::sandbox_with_eval` when the agent should also have the
restricted deterministic `eval_code` tool.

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

The filesystem boundary applies to sandbox file operations. The `execute`
tool runs a shell with the workspace as its working directory; it is not an OS
filesystem sandbox. Use the kernel/WASI sandbox APIs when process isolation is
required.

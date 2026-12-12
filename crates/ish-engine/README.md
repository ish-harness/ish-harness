# ish-engine

Core turn execution loop, batch orchestration, budget management, and typed runner errors for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-engine
```

## Features

- **CoreRunner**: Central turn execution engine managing message history, streaming tokens, tool dispatch, and checkpoints.
- **Rust Agent composition**: `AgentBuilder::sandbox` and `sandbox_with_eval` mount the shared local sandbox tool catalog directly into Rust agents.
- **Typed Error Control Flow**: Zero-substring typed error returns via `CoreRunnerError`.
- **Read-Only Batching**: High-concurrency parallel dispatch of side-effect-free tools.
- **Lossless Compaction**: Transparent conversation compaction to content-addressed archive anchors.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-engine)

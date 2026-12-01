# ish-engine

Core turn execution loop, batch orchestration, budget management, and typed runner errors for `ish-harness`.

## Features
- **CoreRunner**: Central turn execution engine managing message history, streaming tokens, tool dispatch, and checkpoints.
- **Rust Agent composition**: `AgentBuilder::sandbox` and `sandbox_with_eval` mount the shared local sandbox tool catalog directly into Rust agents.
- **Typed Error Control Flow**: Zero-substring typed error returns via `CoreRunnerError`.
- **Read-Only Batching**: High-concurrency parallel dispatch of side-effect-free tools.
- **Lossless Compaction**: Transparent conversation compaction to content-addressed archive anchors.

# ish-testkit

Deterministic mock LLMs, test tools, and verification harnesses for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-testkit
```

## Features

- **MockModel**: Predictable scripted LLM backend: `MockModel::new(responses)` replays the given model responses in order.
- **Mock tools**: Deterministic tool schemas for tool-dispatch tests, such as `echo_tool_schema`.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-testkit)

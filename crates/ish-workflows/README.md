# ish-workflows

Rust-owned durable workflow execution for `ish-harness`, from sequential steps to declarative control flow.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-workflows
```

## Features

- **Unified Workflow**: One durable primitive for sequential steps, declarative routing, fan-out, joins, map concurrency, bounded loops, and replay.
- **Saga Compensation**: Forward step execution with automatic reverse topological compensation on failure (`compensate`).
- **ForkJoin**: Concurrent Tokio branch execution for parallel workflow steps (`StepKind::ForkJoin`).

## Shared persistence with durable workflows

`StorageConnector` is the driver-free host record interface. The host implements `get`, `put`, `put_if`, `query` and `delete`; `SqliteWalLogger::from_connector` keeps validation, atomic claim policy and durable replay in Rust.

`ish-core::Workflow` combines sequential durable steps with declarative fan-out, joins, `map`, JSON conditions, bounded loops, approval gates and compensation. The Rust engine owns routing, reducers and replay.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-workflows)

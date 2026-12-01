# ish-workflows

Rust-owned durable workflow execution for `ish-harness`, from sequential steps to declarative control flow.

## Features
- **Unified Workflow**: One durable primitive for sequential steps, declarative routing, fan-out, joins, map concurrency, bounded loops, and replay.
- **Saga Compensation**: Forward step execution with automatic reverse topological compensation on failure (`compensate`).
- **ForkJoin**: Concurrent Tokio branch execution for parallel workflow steps (`StepKind::ForkJoin`).


## Shared persistence with durable workflows

`StorageConnector` is the driver-free host record interface. `SqliteWalLogger::from_connector` keeps validation, atomic claim policy, and durable replay in Rust while the host implements `get`, `put`, `put_if`, `query`, and `delete`. `ish-core::Workflow` combines sequential durable steps with declarative fan-out, joins, `map`, JSON conditions, bounded loops, approval gates, and compensation; the Rust engine owns routing, reducers, and replay.

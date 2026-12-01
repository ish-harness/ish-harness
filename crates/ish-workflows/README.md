# ish-workflows

Structured workflow execution, DAGs, Saga reverse compensation, and Fork-Join steps for `ish-harness`.

## Features
- **WorkflowEngine**: Deterministic DAG step executor with dependency validation and topological cycle detection.
- **Saga Compensation**: Forward step execution with automatic reverse topological compensation on failure (`compensate`).
- **ForkJoin**: Concurrent Tokio branch execution for parallel workflow steps (`StepKind::ForkJoin`).


## Shared persistence and durable workflow API

`StorageConnector` is the driver-free host record interface. `SqliteWalLogger::from_connector` keeps validation, atomic claim policy, and durable replay in Rust while the host implements `get`, `put`, `put_if`, `query`, and `delete`. `ish-core::Workflow` combines sequential durable steps with declarative fan-out, joins, `map`, JSON conditions, bounded loops, approval gates, and compensation; the Rust engine owns routing, reducers, and replay.

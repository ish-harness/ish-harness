# ish-storage

Durable SQLite WAL persistence, state checkpointer, and mailbox event bus for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-storage
```

## Features

- **SqliteWalLogger**: Full SQLite Write-Ahead Logging persistence for run spans, turn traces, message history, and checkpoints.
- **Transactional Checkpoints**: Content-addressed CAS revision claims enabling safe pause/resume across agent execution slices.
- **Mailbox**: Asynchronous agent-to-agent (A2A) event bus with bounded FIFO message queues.
- **Durable app records**: Namespaced JSON records for Rust-backed ContextStore working state and MemoryStore entries, using either SQLite WAL or a host `StorageConnector`.

## Shared persistence with durable workflows

`StorageConnector` is the driver-free host record interface. The host implements `get`, `put`, `put_if`, `query` and `delete`; `SqliteWalLogger::from_connector` keeps validation, atomic claim policy and durable replay in Rust.

`ish-core::Workflow` combines sequential durable steps with declarative fan-out, joins, `map`, JSON conditions, bounded loops, approval gates and compensation. The Rust engine owns routing, reducers and replay.

## Conversation history, context and memory

Conversation history is persisted in `session_messages` when the agent run is configured with this logger and a stable session ID.

Working context and cross-session memory are separate from that transcript. The core `context.create` and `memory.create` operations accept a persistence handle plus a non-empty namespace, and store portable JSON entries in application-record collections. These stores do not persist automatically unless the caller opts into the durable backend and supplies a namespace.

Rust callers that need the lower-level record API can also use:

- `get_app_record`
- `put_app_record`
- `put_app_record_if`
- `query_app_records`
- `delete_app_record`

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-storage)

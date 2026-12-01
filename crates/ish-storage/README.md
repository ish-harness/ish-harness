# ish-storage

Durable SQLite WAL persistence, state checkpointer, and mailbox event bus for `ish-harness`.

## Features
- **SqliteWalLogger**: Full SQLite Write-Ahead Logging persistence for run spans, turn traces, message history, and checkpoints.
- **Transactional Checkpoints**: Content-addressed CAS revision claims enabling safe pause/resume across agent execution slices.
- **Mailbox**: Asynchronous agent-to-agent (A2A) event bus with bounded FIFO message queues.
- **Durable app records**: Namespaced JSON records for Rust-backed ContextStore working state and MemoryStore entries, using either SQLite WAL or a host `StorageConnector`.


## Shared persistence and durable workflow API

`StorageConnector` is the driver-free host record interface. `SqliteWalLogger::from_connector` keeps validation, atomic claim policy, and durable replay in Rust while the host implements `get`, `put`, `put_if`, `query`, and `delete`. `ish-core::Workflow` combines sequential durable steps with declarative fan-out, joins, `map`, JSON conditions, bounded loops, approval gates, and compensation; the Rust engine owns routing, reducers, and replay.

Conversation history is persisted in `session_messages` when the agent run is
configured with this logger and a stable session ID. Working context and
cross-session memory are separate from that transcript: core `context.create`
and `memory.create` operations accept a persistence handle plus a non-empty
namespace and store portable JSON entries in application-record collections.
The `get_app_record`, `put_app_record`, `put_app_record_if`, `query_app_records`,
and `delete_app_record` methods are also available for Rust callers that need
the lower-level record API. These stores do not persist automatically unless
the caller opts into the durable backend and supplies a namespace.

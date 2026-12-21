# ish-server

`ish-server` is the optional local Control Plane HTTP/SSE daemon for the ISH Harness. It can serve the Control Plane API without a UI and stores runtime traces and workflow state in SQLite.

## Install

Build it from the repository root:

```bash
cargo build --release -p ish-server
```

## Run the daemon

Start the daemon with the default host and port, or configure them explicitly:

```bash
./target/release/ish-server serve --host 127.0.0.1 --port 8787 --db ./ish.db
```

The server requires `ISH_ADMIN_API_KEY` (at least 32 characters).

The daemon serves plain HTTP. To expose it beyond the local machine, put it behind a TLS-terminating reverse proxy.

## Inspect the SQLite state

| Command | Shows |
| --- | --- |
| `logs` | Recent traces: agent, status, duration and prompt |
| `inspect TRACE_ID` | The spans of one trace |
| `workflows` | Workflows with step counts and last activity |
| `inspect-workflow WORKFLOW_ID` | The steps of one workflow: status, duration and output |
| `memories` | A note that `MemoryStore` is process-local and not stored in this database |

Each command accepts `--db PATH`; the list commands also accept `--limit N`.

## Embedding

The crate is a library too. `start_control_plane(ControlPlaneConfig, Arc<dyn CoreHost>)`:

- binds the listener (port 0 picks a free port);
- opens the SQLite control state;
- serves on its own thread and Tokio runtime.

The returned `ServerHandle` reports `local_addr()`, `url()` and `uptime()`. `shutdown(timeout)` stops accepting connections and drains open ones.

`CoreHost` is how the server reaches the ISH core (`invoke(operation, request)` and `abi_version()`), so this crate does not depend on `ish-core`. The binary passes `StandaloneCoreHost`.

## Use it from an SDK

`ish-core` depends on this crate behind its default-on `server` feature. It exposes the server to every SDK as the `control_plane.start`, `control_plane.status` and `control_plane.stop` operations (the `ControlPlaneServer` facade), so SDK applications can run the control plane in-process without building this binary.

Built with `--no-default-features`, `ish-core` keeps those operations and fails them with code `feature_disabled`.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-server)

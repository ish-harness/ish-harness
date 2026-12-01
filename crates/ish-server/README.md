# ish-server

`ish-server` is the optional local Control Plane HTTP/SSE daemon for the ISH
Harness. It can serve the Control Plane API without a UI and stores runtime
traces and workflow state in SQLite.

Build it from the repository root:

```bash
cargo build --release -p ish-server
```

Start the daemon with the default host and port, or configure them explicitly:

```bash
./target/release/ish-server serve --host 127.0.0.1 --port 8787 --db ./ish.db
```

The SQLite inspection commands are `logs`, `inspect <trace_id>`, `workflows`,
`inspect-workflow <workflow_id>`, and `memories`. Each accepts `--db <path>`;
list commands also accept `--limit <n>`.

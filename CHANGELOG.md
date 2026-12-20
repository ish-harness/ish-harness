# Changelog

## 0.2.0

The six SDKs expose a shared, Rust-backed API built from values. There is no client to open. Construct an `Agent` directly and pass required method members positionally. Optional members travel together as options, using keyword arguments in Python.

### Breaking changes

- Client and handler wrappers are removed. Supply functions through tools, subagents and other values.
- Use `subagent_definitions` for declarative subagents and `subagents` for host subagents.
- Request and response types live in the SDKs' types namespaces. Errors have typed classes and details.
- Run and stream options carry `approved_actions`, `history`, `trace_id`, `trace_context`, `checkpoint_run_id` and `resume_checkpoint` to Rust.
- `Graph.add_node` returns the node index. `McpServer` registers tools passed to `handle` or `serve_stdio`.
- Unknown skill reads return `{"content": null}`. Tool names beginning with `__ish_` are reserved and refused.
- `ProviderKind` is an open value. Rust validates provider support.

Typed errors take a message and, for errors with details, a details record. The root error takes message, code, details and cause.

See [the migration guide](MIGRATING-0.2.md) for API mappings.

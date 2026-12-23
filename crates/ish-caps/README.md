# ish-caps

Capabilities, process sandboxing, WASM isolation, and Model Context Protocol (MCP) transports for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-caps
```

## Features

- **OS Sandbox**: Kernel-backed process profiles using macOS Seatbelt (`sandbox-exec`) or Linux Bubblewrap (`bwrap`). Network access is opt-in and shell children receive a reduced environment. Current profiles restrict writes but still allow host filesystem reads, so they are not a secret boundary; use WASI or a container/VM with minimal mounts for untrusted code.
- **Agent tools**: `LocalSandbox::agent_tools` exposes the built-in tools (`bash`, `read`, `edit`, `write`, `grep`, `glob`, `ls`, `delete`) as `ToolBackend`s; `agent_tools_with_eval` adds the restricted expression evaluator.
- **WASM Engine**: High-performance Wasmtime execution engine with SHA-256 compiled module caching and epoch interruption timers.
- **MCP Transports**: Pure async stdio and streamable HTTP framing for the Model Context Protocol.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-caps)

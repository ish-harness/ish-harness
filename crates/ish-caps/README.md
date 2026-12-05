# ish-caps

Capabilities, process sandboxing, WASM isolation, and Model Context Protocol (MCP) transports for `ish-harness`.

## Features
- **OS Sandbox**: Kernel-backed process profiles using macOS Seatbelt (`sandbox-exec`) or Linux Bubblewrap (`bwrap`). Network access is opt-in and shell children receive a reduced environment. Current profiles restrict writes but still allow host filesystem reads, so they are not a secret boundary; use WASI or a container/VM with minimal mounts for untrusted code.
- **Agent tools**: `LocalSandbox::agent_tools` exposes the shared Rust filesystem and process descriptors as `ToolBackend`s; `agent_tools_with_eval` adds the restricted expression evaluator.
- **WASM Engine**: High-performance Wasmtime execution engine with SHA-256 compiled module caching and epoch interruption timers.
- **MCP Transports**: Pure async stdio and streamable HTTP framing for the Model Context Protocol.

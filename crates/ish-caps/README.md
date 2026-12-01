# ish-caps

Capabilities, process sandboxing, WASM isolation, and Model Context Protocol (MCP) transports for `ish-harness`.

## Features
- **OS Sandbox**: Process-level isolation supporting macOS Seatbelt (`sandbox-exec`), Linux Bubblewrap (`bwrap`), and Docker.
- **Agent tools**: `LocalSandbox::agent_tools` exposes the shared Rust filesystem and process descriptors as `ToolBackend`s; `agent_tools_with_eval` adds the restricted expression evaluator.
- **WASM Engine**: High-performance Wasmtime execution engine with SHA-256 compiled module caching and epoch interruption timers.
- **MCP Transports**: Pure async stdio and streamable HTTP framing for the Model Context Protocol.

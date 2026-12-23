# ish-caps

Capabilities, process sandboxing, WASM isolation, and Model Context Protocol (MCP) transports for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-caps
```

## Features

- **Confined commands** (`confine`): a `bash` call and everything it starts under Landlock and seccomp (Linux 5.19 and later, x86_64 and aarch64) or Seatbelt (macOS), with no installed tool. Off unless a sandbox asks for it (`LocalSandbox::with_confinement`, or `kernel_isolation` of `sandbox.create`); `execute_process` is held to the same. Files change only in the named folders, the user's keys (`~/.ssh`, `~/.aws` and the like) and ish's own files are not read, git's settings and hooks and `.ish` stay as they are where the system can keep them, no Unix socket is opened, and there is no network, `localhost` included, unless it is allowed. `confine::status()` says what this machine enforces and what stays open. On Windows nothing is enforced, and a command asked to be confined does not run.
- **Agent tools**: `LocalSandbox::agent_tools` exposes the built-in tools (`bash`, `read`, `edit`, `write`, `grep`, `glob`, `ls`, `delete`) as `ToolBackend`s; `agent_tools_with_eval` adds the restricted expression evaluator.
- **WASM Engine**: High-performance Wasmtime execution engine with SHA-256 compiled module caching and epoch interruption timers.
- **MCP Transports**: Pure async stdio and streamable HTTP framing for the Model Context Protocol.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-caps)

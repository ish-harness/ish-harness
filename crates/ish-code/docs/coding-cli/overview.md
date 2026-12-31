---
id: overview
title: ish code Overview
slug: /coding-cli/overview
---

# `ish code` Overview

`ish code` is the coding agent of the `ish` command-line binary (the `ish-code` crate of
[ish-harness](https://github.com/ish-harness/ish-harness)) for coding tasks and IDE protocol integrations. It is built on
the same agent runtime as the SDKs, the C ABI and the optional `ish-server` Control Plane.

## Build and configure

Install the `ish` binary, which includes `ish code`, with Cargo (Rust 1.97 or newer), or build it from an
`ish-harness` checkout. Set a model provider API key before running it:

```bash
export OPENAI_API_KEY="your-api-key"
cargo install ish-cli
# or, in an ish-harness checkout:
cargo build --release -p ish-cli
```

Each `ish-harness` GitHub release also carries the `ish` binary for Linux, macOS and Windows. On Linux and macOS
`scripts/install_ish.sh` downloads it, checks its sha256 and installs it; on Windows unzip the release's `.zip`. See the
[install instructions](../../README.md#released-binaries), including what each system says about an unsigned download.

By default, the app selects `ISH_MODEL`, then `OPENAI_MODEL`, then
`AZURE_AI_MODEL`, and falls back to `gpt-4o-mini`.

## Commands

| Command | Use |
| --- | --- |
| `ish code` | Interactive workspace session with token streaming and slash commands |
| `ish code run "<prompt>"` | Headless task for shells and CI |
| `ish code settings --format json` | Print the harness settings record of an invocation |
| `ish code eval <jsonl>` | Run a JSONL task set (one `AgentResult` JSON object per case on stdout) |
| `ish code serve-acp` | ACP JSON-RPC over stdio |
| `ish code serve-mcp` | MCP stdio server exposing a `run` tool |

`serve-mcp` hears its client while a `run` call works. `notifications/cancelled` cancels that call, which is then not
answered. A client that closes its input still gets its answers. SIGINT or SIGTERM cancels the running call and ends
the server with status 130.

Shared options include `--workspace`, `--model`, `--mode auto|ask|readonly` (and `plan` for a session),
`--output-format text|json`, `--max-turns`, `--db`, `--resume`, and the opt-in `--subagents`, `--planner`, `--skills` and `--context-tools`. The interactive commands are
`/help`, `/status`, `/clear`, `/compact`, `/undo`, `/model`, `/context`,
`/skills`, `/plan`, `/history`, and `/exit`. `/undo` puts the files and the conversation back as
they were before the latest agent turn.

Permission modes limit mounted workspace tools. `readonly` omits write and
process tools; `ask` (interactive session only) shows each `bash`, `write` and `edit` call and runs it after
approval; `auto` mounts them without the approval requirement. A mode has exactly one spelling; any other value is a
usage error (exit status 2). See [sandboxing and safety](./sandboxing-and-safety).

## Relationship to the SDKs

The Python, TypeScript, Go, C#, Java and Rust APIs in `ish-harness` stay
general-purpose:

- Compose an agent with a sandbox, `AGENTS.md` memory, a skill catalog, a
  context store and a plan for an application-specific workflow.
- Every SDK names these `Sandbox`, `AgentsMd`, `Skills`, `Context` and
  `Plan`, builds each as a plain value with no client to open, and passes them
  to `Agent` as members.
- The SDKs have no `CodingClient`, coding-agent factory or coding-specific ABI
  operations. The `Agent` member `preset` set to `coding` selects the shared configuration preset (a
  lean tool set and a short prompt) that `ish code` is also built on.

```mermaid
flowchart LR
    Runtime["ish-harness runtime and SDKs"] -->|"general agent capabilities"| Code["ish code (the ish binary)"]
    Runtime -->|"HTTP API"| Server["ish-server Control Plane"]
    Studio["ish-studio web UI"] -->|"HTTP API"| Server
```

For primitive examples, see [agents](../primitives/agents),
[sandboxes](../integrations/sandboxes), and
[repository memory](../memory/repository-memory). For IDE transport details, see
[ACP and MCP integration](./ide-integration).

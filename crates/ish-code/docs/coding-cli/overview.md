---
id: overview
title: ish-code Overview
slug: /coding-cli/overview
---

# ish-code Overview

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

On Linux a static binary is also attached to each `ish-harness` GitHub release, for x86_64 and aarch64
(`scripts/install_ish.sh` downloads it, checks its sha256 and installs it).

By default, the app selects `ISH_MODEL`, then `OPENAI_MODEL`, then
`AZURE_AI_MODEL`, and falls back to `gpt-4o-mini`.

## Commands

| Command | Use |
| --- | --- |
| `ish code` | Interactive workspace session with token streaming and slash commands |
| `ish code run "<prompt>"` | One-shot task for shells and CI |
| `ish-code eval <jsonl>` | Run a JSONL task set |
| `ish code serve-acp` | ACP JSON-RPC over stdio |
| `ish code serve-mcp` | MCP stdio server exposing a `run` tool |

Shared options include `--workspace`, `--model`, `--mode auto|ask|readonly`,
`--output-format text|json`, `--max-turns`, `--db`, and the opt-in `--subagents`, `--planner`, `--skills` and `--context-tools`. The interactive commands are
`/help`, `/status`, `/clear`, `/compact`, `/undo`, `/model`, `/context`,
`/skills`, `/plan`, `/history`, and `/exit`. `/undo` restores the previous
working tree checkpoint in Git workspaces.

Permission modes limit mounted workspace tools. `readonly` omits write and
process tools; `ask` marks those operations for approval; `auto` mounts them
without the approval requirement. See [sandboxing and safety](./sandboxing-and-safety).

## Relationship to the SDKs

The Python, TypeScript, Go, C#, Java and Rust APIs in `ish-harness` stay
general-purpose:

- Compose an agent with a sandbox, `AGENTS.md` memory, a skill catalog, a
  context store and a plan for an application-specific workflow.
- Every SDK names these `Sandbox`, `AgentsMd`, `Skills`, `Context` and
  `Plan`, builds each as a plain value with no client to open, and passes them
  to `Agent` as members.
- The SDKs have no `CodingClient`, coding-agent factory or coding-specific ABI
  operations.

```mermaid
flowchart LR
    Runtime["ish-harness runtime and SDKs"] -->|"general agent capabilities"| Code["ish-code terminal app"]
    Runtime -->|"HTTP API"| Server["ish-server Control Plane"]
    Studio["ish-studio web UI"] -->|"HTTP API"| Server
```

For primitive examples, see [agents](../primitives/agents),
[sandboxes](../integrations/sandboxes), and
[repository memory](../memory/repository-memory). For IDE transport details, see
[ACP and MCP integration](./ide-integration).

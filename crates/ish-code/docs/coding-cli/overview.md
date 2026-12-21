---
id: overview
title: ish-code Overview
slug: /coding-cli/overview
---

# ish-code Overview

`ish code` is a [standalone Rust application](https://github.com/ish-harness/ish-code) for coding tasks and IDE
protocol integrations. It is maintained separately from `ish-harness`, which
provides the reusable agent runtime, SDKs, C ABI and the optional `ish-server`
Control Plane.

## Build and configure

Build `ish code` with Rust and Cargo. Its Cargo path dependencies expect an
`ish-harness` 0.2.0 checkout next to the `ish code` checkout (each dependency
names `version = "0.2.0"`). Set a model provider API key before running it:

```bash
export OPENAI_API_KEY="your-api-key"
cargo install --path .
```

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

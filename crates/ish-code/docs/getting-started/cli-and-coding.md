---
id: cli-and-coding
title: Coding CLI
---

# Coding CLI

The coding-focused terminal application is the separate Rust project
[`ish-code`](https://github.com/ish-harness/ish-code). It uses the general
agent, sandbox, skills, context, and persistence capabilities from
`ish-harness`. The language SDKs remain general-purpose runtimes; they do not
include a coding-agent preset or terminal command.

## Build and run

From a local `ish-code` checkout (with `ish-harness` cloned next to it), set
provider credentials and install the binary with Cargo:

```bash
export OPENAI_API_KEY="your-api-key"
cargo install --path .
ish-code code --workspace . --model gpt-4o-mini --mode ask
```

For a one-shot task or JSONL evaluation:

```bash
ish-code run "Summarize the repository structure" --workspace . --mode readonly
ish-code eval cases.jsonl --workspace . --output-format json
```

`ish-code` also provides `serve-acp` and `serve-mcp` stdio commands. Run
`ish-code --help` for the command-line options. The interactive session supports
`/help`, `/status`, `/clear`, `/compact`, `/undo`, `/model`, `/context`,
`/skills`, `/plan`, `/history`, and `/exit`. `/undo` uses a Git stash checkpoint
to restore the workspace state from before the latest agent turn.

## General SDKs

The six `ish-harness` SDKs expose the same general runtime primitives. When an
application needs workspace access, compose an agent with a Rust-backed
`Sandbox` and `AGENTS.md` memory (`AgentsMd`). Use [agents](../primitives/agents),
[sandbox integrations](../integrations/sandboxes), and
[repository instructions](../memory/repository-memory) for language-specific
examples. No SDK-specific coding factory is required.

## Safety

The workspace permission mode controls which filesystem and process tools are
mounted. Start with `readonly` to inspect a workspace; use `ask` to require
approval for changes and process execution. Review [sandboxing and safety](../coding-cli/sandboxing-and-safety)
before granting write or shell access.

## Related pages

- [Coding CLI overview](../coding-cli/overview)
- [Interactive commands](../coding-cli/interactive-repl)
- [ACP and MCP integration](../coding-cli/ide-integration)
- [ish-server Control Plane](../integrations/control-plane-studio)

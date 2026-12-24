---
id: cli-and-coding
title: Coding CLI
---

# Coding CLI

The coding-focused terminal application is `ish code`, a command of the `ish`
binary (the `ish-cli` crate; the coding agent itself is the `ish-code` crate of
[ish-harness](https://github.com/ish-harness/ish-harness)). It uses the general
agent, sandbox, skills, context, and persistence capabilities of
`ish-harness`. The language SDKs remain general-purpose runtimes; they do not
include a coding-agent preset or terminal command.

## Install and run

Install the `ish` binary with Cargo and Rust 1.97 or newer (`cargo install ish-cli`, or
`cargo install --path crates/ish-cli` in an `ish-harness` checkout). Each
GitHub release also carries the `ish` binary for Linux, macOS and Windows; on
Linux and macOS `scripts/install_ish.sh` downloads it, checks its sha256 and
installs it (see the
[install instructions](../../README.md#released-binaries)). Then set provider credentials and start a session:

```bash
export OPENAI_API_KEY="your-api-key"
cargo install ish-cli
ish code --workspace . --model gpt-4o-mini --mode ask
```

For a one-shot task or a JSONL evaluation:

```bash
ish code run "Summarize the repository structure" --workspace . --mode readonly
ish code eval cases.jsonl --workspace .
```

`ish code` also provides the `settings`, `serve-acp` and `serve-mcp` commands. Run `ish code --help` for the
command-line options. The interactive session supports
`/help`, `/status`, `/clear`, `/compact`, `/undo`, `/model`, `/context`,
`/skills`, `/plan`, `/history`, and `/exit`. `/undo` puts the workspace's files and the conversation back as they were
before the latest agent turn that is still shown, also after a restart. It needs no Git repository, and leaves commits,
the index and the stash list untouched.

## General SDKs

The six `ish-harness` SDKs expose the same general runtime primitives. When an
application needs workspace access, compose an agent with a Rust-backed
`Sandbox` and `AGENTS.md` memory (`AgentsMd`). Use [agents](../primitives/agents),
[sandbox integrations](../integrations/sandboxes), and
[repository instructions](../memory/repository-memory) for language-specific
examples. The `Agent` member `preset` set to `coding` selects the shared configuration preset (a lean tool set and a short
prompt) that `ish code` is also built on; no SDK-specific coding factory is required.

## Safety

The workspace permission mode controls which filesystem and process tools are
mounted. Start with `readonly` to inspect a workspace; use `ask` in the interactive session to approve each change
and each command before it runs (`ish code run` never prompts and refuses `ask`). Review [sandboxing and safety](../coding-cli/sandboxing-and-safety)
before granting write or shell access.

## Related pages

- [Coding CLI overview](../coding-cli/overview)
- [Interactive commands](../coding-cli/interactive-repl)
- [ACP and MCP integration](../coding-cli/ide-integration)
- [ish-server Control Plane](../integrations/control-plane-studio)

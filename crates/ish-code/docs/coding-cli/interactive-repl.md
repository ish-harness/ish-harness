---
id: interactive-repl
title: Interactive REPL and Commands
slug: /coding-cli/interactive-repl
---

# Interactive REPL and Commands

Launch the interactive terminal coding session (`ish-code`):

```bash
ish-code code --workspace . --model gpt-4o-mini
```

Inside the REPL, the agent inspects files, proposes edits and tracks plans. It
applies your approval mode before it changes files or runs commands.

## Slash commands

| Command | Purpose |
| :--- | :--- |
| `/help` | Show available REPL commands and shortcuts |
| `/model` | Show the selected model; changing models requires restarting with `--model` |
| `/plan` | Show the current structured plan |
| `/compact` | Compact conversation history |
| `/undo` | Revert the latest session edit checkpoint |
| `/clear` | Clear active conversation history |
| `/status` | Show the workspace and conversation message count |
| `/history` | Show the conversation history |
| `/context` / `/skills` | Inspect loaded workspace context and skills |
| `/exit` (`/quit`, `/q`) | Exit the coding REPL |

## Session compaction

`/compact` trims a long conversation but keeps the first (system) messages and the most recent turns. It runs inside
the native Rust `ish-code` binary; the SDKs compact the history of an agent run on their own and expose no separate
compaction call.

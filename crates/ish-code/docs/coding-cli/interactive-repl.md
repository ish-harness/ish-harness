---
id: interactive-repl
title: Interactive REPL and Commands
slug: /coding-cli/interactive-repl
---

# Interactive REPL and Commands

Launch the interactive terminal coding session (`ish code`):

```bash
ish code --workspace . --model gpt-4o-mini
```

Inside the REPL, the agent inspects files, proposes edits and tracks plans. It
applies your approval mode before it changes files or runs commands.

The conversation is a session in ish's session store, the one `ish code serve-acp` uses (`sessions.db`, in
`--config-dir` when it is given). When it ends, ish prints how to go on with it: `ish code --resume ID`, in the folder
and mode it had. The session starts at the first prompt, or at the first command that
needs one (such as `/status`); its hooks and MCP servers start then. Opening and leaving `ish code` stores nothing.

## What the agent asks

- In `ask` mode, before a change or a command: `y` allows it once; any other answer, or the end of the input, refuses it.
  Where the request offers more (allow it for the session), those options are numbered.
- A question of the agent: type the number of an option, or your own words when it takes them. An empty line skips it.
- With `--mode plan` the agent changes nothing until you approve its plan: type the number of a decision, or what the plan
  must change.

- A folder's `.ish/settings.json` can start MCP servers, run hooks and allow calls. Before it does, the session shows what
  the file asks for and asks whether you trust it; only `y` does. The answer is kept for exactly these files: a changed one
  is asked about again. `ish code trust [path]` shows the same and asks outside a session, and `--remove` takes every answer
  about the folder back. Without a terminal nothing is asked and nothing is trusted.

Input that is not a terminal is read the same way: the line after a prompt answers what that prompt's turn asks.

## Slash commands

| Command | Purpose |
| :--- | :--- |
| `/help` | Show available REPL commands and shortcuts |
| `/model [name]` | Show the selected model, or use another one from the next turn on: one given with `--models`, `ISH_MODELS` or a settings file |
| `/plan [task]` | Enter plan mode and show the current plan; with a task, start planning it |
| `/compact [instructions]` | Replace the older conversation with a summary |
| `/<skill> [request]` | With `--skills`: start a turn that uses this workspace skill (a built-in command of the same name wins) |
| `/undo` | Put the workspace's files and the conversation back as they were before the latest agent turn |
| `/clear` | Start a new conversation; the one before stays stored |
| `/status` | Show the workspace, mode, model, sandbox, trust, message count, background jobs, waiting messages and cost |
| `/history` | Show the conversation history |
| `/context` / `/skills` | Inspect loaded workspace context and skills |
| `/exit` (`/quit`, `/q`) | Exit the coding REPL |

A slash with any other name (`/usr/bin`, `/unknown`) is ordinary text for the model. A command that takes nothing
refuses words after it and says how it is used. `/help`, `/clear`, `/model`, `/history` and `/exit` belong to the
terminal; the others are the same in every client of a session.

## Session compaction

`/compact` runs the agent runtime's compaction now: the model summarises the older conversation, and the summary and
the latest messages take its place. Text after the command (`/compact keep the names of the failing tests`) says
what the summary must keep. The command prints the size before and after and what the summary call used. The removed
messages stay readable to the agent for the rest of the session. A conversation too short to gain from it is left as
it is, without a model call, and when the summary fails or Ctrl-C cancels it the conversation is as it was.
Independently of `/compact`, a turn whose request nears the model's context window is compacted the same way, as in
every SDK.

## Ctrl-C and failed turns

- Ctrl-C while a turn runs cancels that turn: the command it was waiting for is stopped, a question it asked is
  withdrawn, and the prompt returns. `/undo` still restores the files the turn changed.
  Pressing it again while the turn is still winding down does nothing more; a restore that has begun is finished.
- Ctrl-C at the prompt ends the session with exit status 130, cleaning up as `/exit` does.
- A turn that fails (the provider refused the request, a tool failed fatally) prints `ish code: the turn failed: ...`
  and the session goes on. The conversation keeps what the turn did, the files it changed stay changed, and the
  message says that `/undo` takes the turn back.

## Undo checkpoints

`/undo` restores the session's checkpoint of the latest turn that is still shown: the files, and the conversation
from before that turn. Running it again goes back one turn more. The checkpoints are the ones every client of a
session has: they are taken at each prompt, kept with the stored session (so `/undo` works after `--resume`), and need
no Git repository. Nothing is written into the repository of the workspace.

A file the user or another session changed since is left as it is, and so is a file that is new since a command and
may not be the command's; `/undo` names each file it restored, removed, left and could not restore. A file you saved while
a command ran goes back too, because it cannot be told from the command's: it is listed as `changed during a command`, and
the checkpoint named in the last line of the answer holds what you saved. What a checkpoint
records and what it does not is in the
[session checkpoints guide](https://github.com/ish-harness/ish-harness/blob/main/docs/session-checkpoints.md).

Version 0.2.0 kept these checkpoints under `refs/ish/undo/` in the workspace's repository. ish no longer reads or
removes them. To delete what is left of them:

```bash
git for-each-ref --format='delete %(refname)' refs/ish/undo/ | git update-ref --stdin
rm -f "$(git rev-parse --git-dir)"/ish-undo-*
```

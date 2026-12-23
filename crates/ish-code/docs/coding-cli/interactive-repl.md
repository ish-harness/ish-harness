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

## Slash commands

| Command | Purpose |
| :--- | :--- |
| `/help` | Show available REPL commands and shortcuts |
| `/model` | Show the selected model; changing models requires restarting with `--model` |
| `/plan` | Show the current structured plan |
| `/compact [instructions]` | Replace the older conversation with a summary |
| `/<skill> [request]` | With `--skills`: start a turn that uses this workspace skill (a built-in command of the same name wins) |
| `/undo` | Put the workspace's files back as they were before the latest agent turn |
| `/clear` | Clear active conversation history |
| `/status` | Show the workspace, mode, model, message count and running background jobs |
| `/history` | Show the conversation history |
| `/context` / `/skills` | Inspect loaded workspace context and skills |
| `/exit` (`/quit`, `/q`) | Exit the coding REPL |

A slash with any other name (`/usr/bin`, `/unknown`) is ordinary text for the model.

## Session compaction

`/compact` runs the agent runtime's compaction now: the model summarises the older conversation, and the summary and
the latest messages take its place. Text after the command (`/compact keep the names of the failing tests`) says
what the summary must keep. The command prints the size before and after and what the summary call used. The removed
messages stay readable to the agent for the rest of the session. A conversation too short to gain from it is left as
it is, without a model call, and when the summary fails or Ctrl-C cancels it the conversation is as it was.
Independently of `/compact`, a turn whose request nears the model's context window is compacted the same way, as in
every SDK.

## Ctrl-C and failed turns

- Ctrl-C while a turn runs cancels that turn: the command it was waiting for is stopped, a tool call left without a
  result is removed from the conversation, and the prompt returns. `/undo` still restores the files the turn changed.
  Pressing it again while the turn is still winding down, or while `/undo` runs, does nothing more.
- Ctrl-C at the prompt ends the session with exit status 130, cleaning up as `/exit` does.
- A turn that fails (the provider refused the request, a tool failed fatally) prints `ish code: the turn failed: ...`
  and the session goes on with the conversation as it was before that turn. The files the turn changed stay
  changed, and the message says that `/undo` puts them back.

## Undo checkpoints

`/undo` puts the workspace's files back as they were before the latest agent turn. Before each turn (not in
`readonly` mode) the session records the workspace's files (tracked, changed and untracked; not the files Git
ignores, nor the files of a nested repository) as a commit under `refs/ish/undo/`, built with a temporary index, and
copies the index file of the enclosing Git repository into its Git folder: the working tree, the index, the stash
list and file modification times are left as they are. A session keeps one checkpoint, the latest turn's (a prompt cancelled
before its turn starts leaves the one before, and `/undo` then undoes that turn, in the files and in the
conversation; when a turn left the files as they were, `/undo` says there was nothing to undo); it is
removed when the session ends, and what a killed session left behind is removed after seven days.

`/undo` writes back every recorded file the turn changed or deleted and puts the index file back as it was
(staged, partly staged and unmerged entries, and files a sparse checkout leaves out). It deletes a file or folder
only when it saw a `write` or `edit` call of the turn create it. Any other path that is new since the checkpoint
(a file a command made or moved, a file Git ignored when the checkpoint was taken) is left in place and listed,
never deleted. A commit the turn made, a branch it changed and a stash it pushed stay; `/undo` says so when `HEAD`
moved. `/undo` prints what it restored, removed, left in place and could not restore. When something could not be
restored (a folder now stands where a file was, another Git command holds the index lock) the checkpoint is kept:
put that right and run `/undo` again.

Files are recorded and written back byte for byte, whatever line-ending conversion or filters the repository
configures. A file over 100 MiB that would have to be copied, tracked or not, and a file that cannot be read, is not
recorded: you are warned when the checkpoint is taken and `/undo` lists it (`git checkout -- <path>` restores a tracked
one that is unchanged). File names are printed with control and invisible characters written as escapes. Where the repository converts files (`core.autocrlf`, or a `text`, `eol`, `filter`, `ident`
or `working-tree-encoding` attribute), the first checkpoint reads every such tracked file. On Windows a file's length and time do not tell a replaced file, so
every checkpoint and `/undo` read every file there. A checkpoint that takes more than a second is reported, and Ctrl-C
stops it. While a session
runs, `ish-undo-*` files in the Git folder hold the copy of the index, the temporary index and the session's lock. A session killed inside `/undo` can leave a
`.ish-undo-<session>+<numbers>` file beside the file it was writing; a checkpoint seven days later removes it.

What `/undo` does not cover:

- Commits, branch changes and stashes the turn made.
- Submodules and nested repositories.
- A workspace that is not in a Git repository: no checkpoint is taken.
- Your own edits to recorded files after the checkpoint: `/undo` reverts those too.

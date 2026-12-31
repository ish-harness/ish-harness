# Checkpoints, undo and changed files

Each prompt of a session has a checkpoint: the point before it. A client can list them, see what going back to one
would do, bring back the files, the conversation or both, and list what the session changed. Every form does the same
thing in the Rust core; the SDK names are Python's, the other five spell them in their own style.
All operations and events of a session are in the [UI contract](ui-contract.md).

| | SDK (`AgentSession`) | HTTP (`/api/sessions/{id}`) | ACP |
| --- | --- | --- | --- |
| List the checkpoints | `checkpoints()` | `GET /checkpoints` | `_ish/session/checkpoints/list` |
| Look before going back | `preview_checkpoint(checkpoint_id, restore, paths=)` | `POST /checkpoints/{checkpoint_id}/preview` | `_ish/session/checkpoints/preview` |
| Go back | `restore_checkpoint(checkpoint_id, restore, include_command_changes=, paths=)` | `POST /checkpoints/{checkpoint_id}/restore` | `_ish/session/checkpoints/restore` |
| Free the space of the copies | `clear_checkpoint_files(through_checkpoint_id=)` | `POST /checkpoints/clear_files` | `_ish/session/checkpoints/clear_files` |
| List the changed files | `changes(checkpoint_id=, diff=)` | `GET /changes?checkpoint_id=ID&diff=true` | `_ish/session/changes` |

The members of an ACP extension request are `sessionId` and those of the HTTP body and path. A stored session that is
not open is opened by such a request; over HTTP and ACP it stays open as after a load.

```python
for point in session.checkpoints().checkpoints:
    print(point.checkpoint_id, point.prompt_preview, point.changed_files)
plan = session.preview_checkpoint("cp-3", "both")
done = session.restore_checkpoint("cp-3", "both")
session.restore_checkpoint(done.undo_checkpoint_id, "both")  # and forward again
```

```bash
curl -X POST $URL/api/sessions/$ID/checkpoints/cp-3/restore -H 'Content-Type: application/json' \
  -d '{"restore": "files", "include_command_changes": true}'
```

```json
{"jsonrpc": "2.0", "id": 9, "method": "_ish/session/checkpoints/restore",
 "params": {"sessionId": "ID", "checkpoint_id": "cp-3", "restore": "both"}}
```

## Going back

`restore` is `files`, `conversation` or `both`. A restore runs between turns: while a turn runs it fails with
`turn_running`, and no turn starts before it is done.
A restore holds the [queue](session-turns.md) with the reason `restored`: a message that waits starts no turn until
`resume_queue`.

Files are written one by one, each as a whole or not at all, and only when the file still is as the session left it.
The answer names every file:

- `restored`: it is as it was before.
- `deleted`: the session had created it.
- `left`: it stays, with the reason. `conflict`: someone else changed it since. `uncertain`: it is not known who
  changed it. Any other reason says why its earlier content was not kept.
- `failed`: it could not be written.

`notes` says in sentences what the restore did not cover: commits, what is staged, commands whose changes are not known.
git's own files (commits, branches, the index) are never touched; `head_moved` says that `HEAD` moved since. A renamed
file is one deleted and one added file.

A restore makes a checkpoint of its own, `undo_checkpoint_id`, that undoes it. What a restore overwrites is kept there
first; a file whose content cannot be kept is not replaced.

The conversation goes back to before the prompt, which the answer returns to edit or send again. Send it as a new
message: under the `message_id` it had, a queued message is only answered with the turn that is now hidden. The later events stay in
the log. `hidden` (here and in `info()`) names their sequences, and the history leaves them out. The checkpoints of the
hidden prompts, the one the conversation went back to included, are not listed and answer `item_not_found`, also to
`fork`, until the restore is undone. To bring back its files too, use `both`. The session keeps its title.

After a restore of files only, the next message tells the model which files went back. Hooks, permission rules and guardrails
do not see a restore: it is the user's own act. A server that takes requests lets its clients restore.

When the process ends during a restore, the list shows it as `restore_incomplete`. The same restore finishes it; the next
prompt or another restore gives it up, with a `checkpoint_restored` event that says what it had done and `left` with the
reason `interrupted`.

A delete of the session first ends such a restore, file by file. When it cannot tell what became of a file, the delete is
refused with the reason `restore_incomplete`. When the record of the file is damaged, the delete goes on, leaves the files as
they are and names them in `warnings`, also those the restore left beside it.

A file that goes back keeps its permissions. On Linux and macOS, when its group is one the user is not in and a new
file cannot be given it (a folder that does not hand that group on), it has the group a new file gets there: that
group may do nothing with it, others only what both could before, and no set-id bit is set. A note of the answer names
each such file.

## In a copy of a session

A copy (`fork`) has the source's checkpoints from before its point, under the same numbers, and numbers its own after
them. Files belong to the source, so none can go back through a copied checkpoint. The conversation can go back where
the copy has it: a restore that was in force can be taken back in the copy too. A checkpoint from before a compaction,
or from before the agent's instructions were first put in front of the conversation, is listed, and going back or
copying there answers `unavailable` with `details.reason` `forked`.

## Whose change it is

| What happened | `attribution` | `certain` | A restore |
| --- | --- | --- | --- |
| A `write` or `edit` call of the session changed it | `tool` | yes | takes it back |
| It changed while a command, a background job, a subagent or another tool of the session ran | `command` | no | leaves it, unless `include_command_changes` is set or `paths` names it |
| The user or another session changed it too | `mixed` | no | leaves it as a conflict |
| Only the user or another session changed it | not listed | | leaves it |

A file the user saves while a command runs cannot be told from one the command changed. That is why `restore_checkpoint`
leaves such changes until they are asked for. [`/undo`](#undo) asks for them, and names them apart. A file that is new since
a command began is deleted only when `paths` names it.

`preview_checkpoint` tells what a restore without `include_command_changes` would do. `paths` are absolute, or in the session's
working directory; a session without one takes absolute paths only.

`changes` lists at most 2,000 files, by path, each with one diff over all its changes. It reads the files for at most five
seconds; what it did not get to has `current` false. `diff_omitted` says why a diff is missing: `too_large`, `binary`,
`cleared`, `secret` (a file whose name says that it holds credentials), `disk_full`, `damaged` or `unreadable`. A diff with `masked` holds a masked secret and cannot
be applied.

## What is recorded

Copies of changed files lie beside the session store, by content and private to the user, and go with the session.
`files_bytes` tells their size. In a git repository the files git tracks or does not ignore are watched during commands.
A folder without git is watched up to 20,000 files, 20,000 folders and 256 MiB, and while it is listed within 10 s. Nested repositories and several session folders are watched
each by itself.

The workspace is listed before and after each command. Cancelling the turn, closing the session or
disconnecting stops a listing that takes longer than a quarter of a second more. What the command then changed is not
known: `files` is `partial` with the reason `interrupted`, a `checkpoint_files_partial` warning says so, none of it is
restored, and a restore names it in `notes`.

`files` is `available`, `partial` or `unavailable`, with a `reason`, and `not_recorded` names what is missing. Not kept
are:

- a file over 100 MiB
- a file that holds a secret ish knows, or whose name says that it holds credentials
- what commands change in the files git ignores and in dependency and cache folders
- anything outside the session's folders and in `.git`
- new copies while less than 1 GiB of disk space is free

- in a git repository, everything, while `PATH` finds `git` only where the session's commands can write: that `git` is
  not started

Limits:

- On Windows git does not notice a file that is replaced within two seconds by another of the same length and date.
- Two writes of the same length within one tick of the file system's clock, one just before and one just after ish read
  the file, look like one.
- On a network share whose clock is more than three seconds off, a file changed at the moment it is read can be taken for unchanged.
- A record of another session's write that is damaged and has no end keeps its file from going back (`conflict`, or
  `uncertain`) until that session is deleted: ish cannot tell whether the write still runs.

## `/undo`

The command `/undo` of a session restores the checkpoint of the latest turn the conversation shows, files and
conversation, as `restore_checkpoint` does with `both` and `include_command_changes`. Run again, it goes back one turn more.

- A file that changed while a command ran goes back too, also when it was the user who saved it then. The answer names each as
  `Restored (changed during a command)`.
- What it overwrites is kept first. The answer ends with the checkpoint that takes the `/undo` back: restore that one with
  `restore_checkpoint`.
- When the files of the turn were not recorded, only the conversation goes back, and the answer says so. A turn that has no
  checkpoint at all is not taken back.
- When the record cannot be read after files went back, it says that it did not finish. The next `/undo` finishes it.
- It does not stop background jobs; the answer says when one still runs.

## Events

`checkpoint_created` follows `turn_start`, or comes with a restore. `files_changed` comes before `turn_end` when the turn
changed files. `checkpoint_restored` is the answer of the restore, with at most 200 paths of each list, the `counts` of all,
`truncated` when a list is cut, and only the text of the prompt. `checkpoints_changed` says that copies were cleared.

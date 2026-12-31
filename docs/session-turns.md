# Sessions while a turn runs

What a client can do with a session during a turn: send more messages, answer the model's questions, decide on a plan,
watch a command print and read what the session used. Every form does the same thing in the Rust core; the SDK names
are Python's, the other five spell them in their own style (`enqueue`, `Enqueue`, `updateQueued`, ...).
All operations and events of a session are in the [UI contract](ui-contract.md).

| | SDK (`AgentSession`) | HTTP (`/api/sessions/{id}`) | ACP |
| --- | --- | --- | --- |
| Send a message | `enqueue(parts, delivery=, message_id=)` | `POST /queue` | `_ish/session/queue/add` |
| List the waiting messages | `queue()` | `GET /queue` | `_ish/session/queue/list` |
| Change one | `update_queued(message_id, parts=, delivery=, position=)` | `PATCH /queue/{message_id}` | `_ish/session/queue/update` |
| Remove one | `delete_queued(message_id)` | `DELETE /queue/{message_id}` | `_ish/session/queue/remove` |
| Go on with a held queue | `resume_queue()` | `POST /queue/resume` | `_ish/session/queue/resume` |
| Answer a question | `answer_question(request_id, selected=, text=, declined=)` | `POST /questions/{request_id}` | the answer to `elicitation/create` |
| Decide on a plan | `answer_plan(request_id, decision, mode=, text=)` | `POST /plans/{request_id}` | the answer to `session/request_permission`, or `_ish/session/plan/answer` |
| Run a command | `prompt("/status")` | `POST /prompt` | `session/prompt` |
| Command output | `tool_update` events | the same events in `GET /events` | `tool_call_update` |
| Context and cost | `usage` events, `info().usage` | the same events, `GET /api/sessions/{id}` | `usage_update`, `_ish/session/info` |

The server is `Agent.serve_http`, or `ish-server`. The members of an ACP extension request are `sessionId` and those of
the HTTP body and path. In the examples `$URL` is the server's address, and a server with a token also wants
`-H "Authorization: Bearer $TOKEN"`.

## Messages

`enqueue` never fails because a turn runs. A message without a running turn starts one (`state` `started`). Otherwise
`delivery` decides:

- `queue`: the message is the next turn, after those that wait before it.
- `steer`: the model reads it in the running turn, after the results of the calls it made and before its next request.
  A turn that ends first leaves the message in the queue. Only the sender whose turn runs can steer it; the message of
  another sender is queued.

A `message_id` of your own makes a repeat safe: the same id with the same content adds nothing, with other content it
is a conflict. It has 1 to 128 characters of `A-Z`, `a-z`, `0-9`, `.`, `_` and `-`, and the session knows it for as long
as it exists, also after the message ran or was removed. At most 32 messages and 16 MiB wait. A message can carry images, and the input guardrails check it when
it is taken. Every change is a `queue_changed` event, and the queue is stored: it is there after a restart, and no
message runs twice.

A turn that ends by itself lets the next message run, also one that reached its turn limit (`max_turns`) or its longest
answer (`length_error`), or whose final answer is empty (`empty_final`). Otherwise the queue is held: the messages stay,
and none of them starts a turn until `resume_queue`. `queue()` names the reason:

- `cancelled`: the turn was cancelled.
- `turn_failed`: it ended with an error, a refusal of the model or a context that is too long.
- `reloaded`: the session was loaded again, or the turn was interrupted.
- `restored`: the session went back to a checkpoint. The prompt that a restore of the conversation gives back is
  sent again under a new `message_id`: the old one only answers with the turn that is now hidden.

An empty queue is not held.

```python
session.enqueue([types.TextPart(text="and add a test")], delivery="steer", message_id="m1")
```

```bash
curl -X POST $URL/api/sessions/$ID/queue -H 'Content-Type: application/json' \
  -d '{"parts": [{"type": "text", "text": "and add a test"}], "delivery": "steer", "message_id": "m1"}'
```

```json
{"jsonrpc": "2.0", "id": 7, "method": "_ish/session/queue/add",
 "params": {"sessionId": "ID", "parts": [{"type": "text", "text": "and add a test"}], "delivery": "steer", "message_id": "m1"}}
```

## Questions

In a session started with `interactive`, the model has the tool `ask_user`: a question, up to 10 options, one or
several of them to choose, and free text. The turn waits; `question_requested` carries the `request_id`, the answer
settles it with `question_resolved`. `declined` lets the model go on without an answer, and so does the time limit
(`answer_timeout_seconds`), if one is set.

In an `interactive` session a question, a plan and a permission wait for whoever holds the session: an attached ACP
client, an HTTP client or the application. A client that loads the session is asked what is still open. Such a request
waits for an answer, for the answer limit (`answer_timeout_seconds`) or for a cancel, so set a limit when nobody may be
there.

The one exception is `ask_user`: while ACP clients are attached and none of them shows forms (`elicitation.form`), the
model is not offered it. A question that is open when the last client that shows forms leaves ends as cancelled, and the
turn goes on. A turn that runs when the last ACP client leaves is cancelled (see below). A session nobody answers for is
not offered `ask_user`, and a subagent never is.

```python
session.answer_question(request_id, selected=["o2"], text="and soon")
```

```bash
curl -X POST $URL/api/sessions/$ID/questions/$REQUEST -H 'Content-Type: application/json' \
  -d '{"selected": ["o2"], "text": "and soon"}'
```

## Plan mode

In the mode `plan` only read-only tools run. The core refuses the others, whoever calls them: commands, MCP tools and
subagents too. In an `interactive` session the model presents its plan with the tool `present_plan`, and the turn waits
(`plan_presented`):

- `approved`, with the `mode` to work in (`auto` or `ask`): the mode changes and the same turn does the work.
- `changes_requested`, with a `text`: the model presents the next revision.
- `rejected`: the turn ends, still in plan mode.

A plan nobody decided on is `undecided`: it stays in `info().plan`, and its request can no longer be answered. Its
`reason` is `cancelled` (the turn was cancelled), `interrupted` (the session was closed, or the process ended) or
`timed_out` (`answer_timeout_seconds` passed; that ends the turn too). Prompt again to go on with it.

A switch of the mode decides on a plan that waits: `auto` and `ask` approve it, `plan` and `readonly` reject it. An
approval that comes after the mode was changed is refused with `conflict`.

```python
session.answer_plan(request_id, "approved", mode="auto")
```

```bash
curl -X POST $URL/api/sessions/$ID/plans/$REQUEST -H 'Content-Type: application/json' \
  -d '{"decision": "approved", "mode": "auto"}'
```

```json
{"jsonrpc": "2.0", "id": 8, "method": "_ish/session/plan/answer",
 "params": {"sessionId": "ID", "request_id": "REQUEST", "decision": "approved", "mode": "auto"}}
```

## Commands

With the option `commands` a message whose first text starts with a known command (`/status`) is that command. The
option is on for every ACP client and off otherwise: `start_session(commands=True)`, or `"commands": true` in the body
of `POST /api/sessions`. A command is sent like any other prompt or queued message.

| Command | Says |
| --- | --- |
| `/undo` | What it put back: the session's checkpoint of the latest turn that is shown, files and conversation. The same restore as `restore_checkpoint` with `both` and `include_command_changes`: a file that changed while a command ran goes back too, and is named apart. The answer names the checkpoint that [takes it back](session-checkpoints.md#undo) |
| `/compact [what the summary must keep]` | What the compaction saved; the same as `compact(instructions=)` |
| `/plan [task]` | Alone: the session is in the mode `plan` from then on; the plan that was presented, and the steps the agent works through. With a task: the model's answer to it, in that mode |
| `/context` | The entries of the context store |
| `/status` | The folders, mode, model, sandbox, trust of the folders' settings, messages, background jobs, waiting messages and cost |
| `/skills` | The skills |
| `/<skill> [what to do with it]` | The model's answer: a skill is a prompt for the model |

- The event `available_commands` lists them when the session starts, and again after a load that finds others. ACP
  clients get `available_commands_update`.
- A command is a turn of its own: `turn_start` with `source` `command` and the `command`, its answer as a `token`
  event, and `turn_end` with `end_turn`, also when the answer is why it failed. A cancelled `/compact` ends as
  `cancelled`. The model never gets a built-in command or its answer.
- While a turn runs, a command is refused as every prompt is (`turn_running`). A queued one runs in its place. A steered
  one is queued: no running turn can take it.
- A command that takes nothing refuses what follows it. A skill with the name of a built-in command is not offered as
  one.
- Everything else is text for the model: an unknown `/word`, and a path such as `/usr/bin/x`.
## Webhook

`serve_http` with a `webhook_url` posts every permission, question and plan that waits for the user, however the turn
began: with a prompt or from the queue. It does so for each session a client of the server made, loaded or named in a
request, from then on, and at once for a request that is open then. The body is the event's members, secrets masked, with `event`, `session_id` and `resume_url`,
the address the answer is posted to.

## Live output

A command ish runs itself sends what it prints as `tool_update` events: `output.text`, its `output.offset`, and
`output.truncated` when output before it was left out. Pieces are at most 8 KiB and come at most five times a second,
less often in a long command, and 256 KiB of a command are shown. Secrets are masked, also one that is printed in two
parts. No piece comes after the call's `tool_end`, whose result is the same as without the updates.

On Windows without the supervisor, live output comes when the command has ended.

This holds for the tools of a sandbox given to the agent. A sandbox that an app's own tool calls from another thread
shows no live output: nothing ties that command to a call of the session.

## Closing a turn's stream

Closing or dropping the stream that `prompt` or `prompt_parts` returned does not cancel the turn: `cancel()` or closing the session does. (Closing the stream of an agent's own `stream` does cancel its run.)

## When an ACP client leaves

While another ACP client follows the session, the turn goes on and the session stays open. When the last one leaves, a
running turn is cancelled, and a server that closes its clients' sessions (as `Agent.serve_acp` does) closes it, unless
an SDK handle holds it. A reader over HTTP or an SDK is no such follower: the turn is cancelled although it still reads.

## Context and cost

`usage` events and `info().usage` carry `context_used`, `context_window` and `session_cost_usd`, which counts subagents
too. A number ish does not know is null: the window of an unknown model, and the cost of a session in which the price
of one call was not known. After a compaction `context_estimated` says that `context_used` is ish's own estimate. ACP's
`usage_update` is sent when both context numbers are known, and names a cost only when it is known.

## When the store is busy

All sessions of a process write one database file, and other ish processes may write the same one. While another process
holds it, a session's next event waits for it, for up to about ten seconds; the other sessions, cancels and timers go
on. A request to the session that waits is answered once the store is free.

This needs a runtime with more than one worker thread, which every SDK and `ish-server` have. A Rust program that uses
`ish-engine` directly on a runtime of one thread (`#[tokio::main(flavor = "current_thread")]`) stands still while a
session waits: its streams, cancels and timers come late. On a runtime with more than one thread, the tasks of a tokio
`LocalSet` that `block_on` drives must not use the engine's sessions: tokio panics when one of them has to wait there.

A session is open in one process at a time. ish knows that by a lock on a file beside the database. On a file system
without locks, and between containers that share the file but not their processes, it can take a session that is open
elsewhere for one that was left behind, and open it. Nothing is stored twice then: the process that had the session is
refused its next write, and closes it there with the reason `store_failed`.

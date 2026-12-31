<!-- Written by sdks/conformance/ui_contract.py. Do not edit: change the script or the core, and run it. -->

# UI contract

What a user interface can do with a session of ish, and what it is told. There is one core: an SDK, the HTTP routes and
the Agent Client Protocol (ACP) are three ways to the same operations and the same events. This page is written from the
core, and a check fails when it lacks an operation, a route, a method, an event or an error code.

The [turns](session-turns.md), the [stored sessions](session-manage.md) and the [checkpoints](session-checkpoints.md)
have pages with examples.

- **SDK**: the names are Python's. The other five SDKs have the same methods in their own spelling (`set_title`,
  `setTitle`, `SetTitle`), each also as an async call.
- **HTTP**: the routes of `Agent.serve_http` and of `ish-server`, with JSON bodies. A server decides what its clients may
  do: deleting a session, for example, is refused (`forbidden`) unless the server allows it.
- **ACP**: protocol version 1, as `Agent.serve_acp` and `ish code serve-acp` speak it on standard input and output.

## What is standard and what is an extension

A name that begins with `_ish/` is an extension of ish; every other ACP method and update on this page is ACP's own.
**ext** marks the extensions in the tables. `initialize` lists those a server has in `_meta.ish.methods` and
`_meta.ish.notifications`: ask there and not by the version. The members of an extension request are `sessionId` (all
but `_ish/session/search`, which is not about one session) and those of the HTTP path, query and body, and its answer is the body of the HTTP answer.

ACP's own messages carry the whole event in `_meta.ish.event`: its `sequence`, its `kind` and the members ACP has no
place for. A client that ignores `_meta` loses only that.

A member of a request that nothing declares is refused over HTTP, and in an `_ish/...` request, with
`invalid_argument` (`unknown option '<name>'; options are [...]`). ACP's own messages ignore a member they do not
know, as the protocol is extended through `_meta`.

## Operations

### Sessions

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| Start a session on an agent: a durable event log, controls that act on a running turn, modes, config options, background jobs and session-scoped MCP servers. | `Agent.start_session` | `POST /api/sessions` | `session/new` |
| Load a stored session of this agent's store and continue its event log. | `Agent.load_session` | `POST /api/sessions/{id}/load` | `session/load` (replays the history), `session/resume` (does not) |
| The stored sessions of this agent, the most recently changed first. | `Agent.sessions` | `GET /api/sessions` | `session/list` |
| Search the titles, prompts and replies of this agent's stored sessions: the best match first, then the newest. | `Agent.search_sessions` | `POST /api/sessions/search` | `_ish/session/search` **ext** |
| The session's current state: what a client shows, and the open requests it can answer after a reconnect. | `AgentSession.info` | `GET /api/sessions/{id}` | `_ish/session/info` **ext** |
| A page of the session's past events, for reading backwards: the newest `limit` events before `before`, in ascending order. | `AgentSession.history` | `GET /api/sessions/{id}/history` | `_ish/session/history` **ext** |
| Set the session's title; it is not changed automatically after that. | `AgentSession.set_title` | `PUT /api/sessions/{id}/title` | `session/set_title` |
| Start a new session with this one's conversation, mode, options, folders and rules. | `AgentSession.fork` | `POST /api/sessions/{id}/fork` | `_ish/session/fork` **ext** |
| The session's stored events so far as a trajectory: one step per prompt and per model reply, with its tool calls, results and subagents. | `AgentSession.trajectory` | none | none |
| Close the session: its turn is cancelled, its jobs end. What it stored stays, and it can be loaded again. | `AgentSession.close` | `DELETE /api/sessions/{id}` | `session/close` |
| Delete a stored session with everything kept for it: its log, conversation, checkpoints, file copies and tool output. | `Agent.delete_session` | `DELETE /api/sessions/{id}?stored=true` | `session/delete` |

### Turns

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| Start a turn with a text prompt and return its event stream (an agent stream whose events carry the turn's session events: event_type is the kind and data the payload; the stream ends after turn_end, and agent.stream.result answers the turn's result). | `AgentSession.prompt` | `POST /api/sessions/{id}/prompt` | `session/prompt` |
| Start a turn with content parts and return its event stream, as session.prompt. | `AgentSession.prompt_parts` | `POST /api/sessions/{id}/prompt` | `session/prompt` |
| Open an event stream over the session's log: events after `after_sequence` from the store, then live events, until the session closes. | `AgentSession.events` | `GET /api/sessions/{id}/events` | `session/update` notifications, and `_ish/session_event` **ext** |
| Cancel the running turn: it ends with stop reason cancelled. | `AgentSession.cancel` | `POST /api/sessions/{id}/cancel` | `session/cancel` (a notification) |
| Replace the conversation the model sees by a summary now, whatever its size; the call returns when that is done, and cancel stops it. | `AgentSession.compact` | `POST /api/sessions/{id}/compact` | `_ish/session/compact` **ext** |

### Messages that wait

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| Send a message whether or not a turn runs. | `AgentSession.enqueue` | `POST /api/sessions/{id}/queue` | `_ish/session/queue/add` **ext** |
| The messages that wait, in the order they will be delivered. | `AgentSession.queue` | `GET /api/sessions/{id}/queue` | `_ish/session/queue/list` **ext** |
| Change a message that waits; a member left out stays as it is. | `AgentSession.update_queued` | `PATCH /api/sessions/{id}/queue/{message_id}` | `_ish/session/queue/update` **ext** |
| Remove a message that waits. | `AgentSession.delete_queued` | `DELETE /api/sessions/{id}/queue/{message_id}` | `_ish/session/queue/remove` **ext** |
| Let a held queue go on: without a running turn, the first waiting message starts one. | `AgentSession.resume_queue` | `POST /api/sessions/{id}/queue/resume` | `_ish/session/queue/resume` **ext** |

### Answers to what a session asks

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| Answer a permission request: the paused turn resumes in the same stream. | `AgentSession.answer_permission` | `POST /api/sessions/{id}/permissions/{request_id}` | the answer to `session/request_permission` |
| Answer a question of the agent (a question_requested event): the paused turn goes on. | `AgentSession.answer_question` | `POST /api/sessions/{id}/questions/{request_id}` | the answer to `elicitation/create` |
| Answer a plan the agent presented (a plan_presented event). | `AgentSession.answer_plan` | `POST /api/sessions/{id}/plans/{request_id}` | the answer to `session/request_permission`, or `_ish/session/plan/answer` **ext** |

### Mode, options, rules, trust and folders

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| Change the session's mode; it acts on the running turn too. | `AgentSession.set_mode` | `PUT /api/sessions/{id}/mode` | `session/set_mode` |
| The session's config options with their current values. | `AgentSession.config` | `GET /api/sessions/{id}/config` | `configOptions` in the answer of `session/new`, `session/load` and `session/resume` |
| Set a config option; the next turn uses it. | `AgentSession.set_config` | `PATCH /api/sessions/{id}/config` | `session/set_config_option` |
| The permission rules that hold in the session, in the order they are checked: those of its answers, of the project and of the settings files. | `AgentSession.rules` | `GET /api/sessions/{id}/rules` | `_ish/session/rules/list` **ext** |
| Remove a rule of the session or of the project; a project rule is then gone for every session. | `AgentSession.delete_rule` | `DELETE /api/sessions/{id}/rules/{rule_id}` | `_ish/session/rules/remove` **ext** |
| Whether the settings file of each workspace folder is trusted, and what it asks for. | `AgentSession.trust` | `GET /api/sessions/{id}/trust` | `_ish/session/trust/get` **ext** |
| Trust or decline the settings file of a workspace folder; a trusted one starts its MCP servers and hooks and applies its rules from the next turn. | `AgentSession.set_trust` | `PUT /api/sessions/{id}/trust` | `_ish/session/trust/set` **ext** |
| Lets this session use the folder at `path` as an extra workspace folder from the next turn; nothing on disk is created or changed. | `AgentSession.register_folder` | `POST /api/sessions/{id}/folders` | `_ish/session/folders/add` **ext** |
| Stops this session from using the extra workspace folder at `path` from the next turn; nothing on disk is deleted or changed, and the folder's recorded changes can still be restored. | `AgentSession.unregister_folder` | `POST /api/sessions/{id}/folders/remove` | `_ish/session/folders/remove` **ext** |

### Checkpoints and changed files

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| The points the session can go back to, newest first. | `AgentSession.checkpoints` | `GET /api/sessions/{id}/checkpoints` | `_ish/session/checkpoints/list` **ext** |
| What restore_checkpoint would do; nothing changes. | `AgentSession.preview_checkpoint` | `POST /api/sessions/{id}/checkpoints/{checkpoint_id}/preview` | `_ish/session/checkpoints/preview` **ext** |
| Bring files, the conversation or both back to a checkpoint. | `AgentSession.restore_checkpoint` | `POST /api/sessions/{id}/checkpoints/{checkpoint_id}/restore` | `_ish/session/checkpoints/restore` **ext** |
| Delete the file copies of checkpoints to free disk space; their files can then no longer be restored. | `AgentSession.clear_checkpoint_files` | `POST /api/sessions/{id}/checkpoints/clear_files` | `_ish/session/checkpoints/clear_files` **ext** |
| The files the session changed, each with one diff over all its changes when asked for. | `AgentSession.changes` | `GET /api/sessions/{id}/changes` | `_ish/session/changes` **ext** |

### Background jobs

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| The background jobs of the session this process knows. | `AgentSession.jobs` | `GET /api/sessions/{id}/jobs` | `_ish/session/jobs/list` **ext** |
| Read the output of a background job of the session, while it runs or after it ended. | `AgentSession.job_output` | `GET /api/sessions/{id}/jobs/{job_id}/output` | `_ish/session/jobs/output` **ext** |
| End a background job (a signal to its process group) and wait for it to exit. | `AgentSession.end_job` | `DELETE /api/sessions/{id}/jobs/{job_id}` | `_ish/session/jobs/end` **ext** |

### Serving

| What it does | SDK | HTTP | ACP |
| --- | --- | --- | --- |
| Serve the Agent Client Protocol (protocol version 1) on this process's standard input and output, with the agent's sessions. | `Agent.serve_acp` | none | serves these methods |
| Serve the session routes (/api/sessions...) over HTTP with Server-Sent Events on a TCP port, with the agent's sessions. | `Agent.serve_http` | serves these routes | none |

### The ACP connection

Signing in has no HTTP or SDK form: a server and a program have their keys from whoever starts them.

| Method | Sent by | What it does |
| --- | --- | --- |
| `initialize` | client | Says what the client can do. The answer names the sign-in methods and, in `_meta.ish`, the extensions. |
| `authenticate` | client | Checks that the chosen sign-in method has a key. |
| `auth/status` | client | Whether a key is there and where it comes from. Served by `ish code serve-acp`. |
| `logout` | client | Removes the stored key. Served by `ish code serve-acp`. |
| `auth/status_update` | ish | The sign-in state changed. Sent by `ish code serve-acp`. |
| `$/cancel_request` | ish | Takes back a request to the client that was answered elsewhere or ended. |
| `_ish/session_event` **ext** | ish | One event that has no standard message; see [Events](#events). |
| `fs/read_text_file` | ish | Reads a file through the client, if it can. |
| `fs/write_text_file` | ish | Writes a file through the client, if it can. |
| `terminal/create` | ish | Runs a command in a terminal of the client, if it has them. |
| `terminal/output` | ish | Reads that terminal. |
| `terminal/wait_for_exit` | ish | Waits for its command. |
| `terminal/kill` | ish | Stops its command. |
| `terminal/release` | ish | Gives the terminal back. |

## Start options

`Agent.start_session` takes them by name, `POST /api/sessions` as members of `options`, and an ACP client in
`session/new`. A load takes all but `mode`; what it leaves out stays as it was stored. Over HTTP a server refuses
what it does not allow its clients (`forbidden`), such as a folder without `allow_session_cwd`.

| Option | What it does | ACP |
| --- | --- | --- |
| `mode` | auto runs every tool; ask pauses for a permission answer before a tool that changes files or processes; readonly offers only tools that change nothing; plan offers those too and has the agent present a plan before it changes anything. | `session/set_mode` after it |
| `cwd` | The folder the session's file tools resolve relative paths against and bash starts in; a relative one starts at the root of the agent's sandbox. | `cwd` |
| `mcp_servers` | MCP servers started for the session and closed with it. | `mcpServers` |
| `interactive` | Someone answers this session's permission requests, questions and plans. | always on |
| `answer_timeout_seconds` | Seconds a permission request, a question or a plan waits for its answer, more than 0 and at most 31536000 (a year); after that the call is refused or goes unanswered and the turn goes on, or ends for a plan. | none |
| `commands` | A prompt that starts with the name of a command, such as /compact, runs that command. | always on |
| `settings_files` | Read the user's settings file and the .ish/settings.json of the workspace folders, their hooks included. | the server's: `settings_files` of `serve_acp`; `ish code serve-acp` always |
| `additional_folders` | Absolute paths of further folders the session's tools may work in, beside cwd; at most 16. | `additionalDirectories` |
| `sandbox` | What confines the session's commands. | `session/set_config_option` after it |

## Config options

`config` lists those a session has, each with its value and the allowed ones, and `set_config` changes one for the
next turn. `config_changed` has the whole list again: read it there, since one option can change another's values.

| Key | Values | What it does |
| --- | --- | --- |
| `model` | a name, or one of a list | The model of the next turn. A list the server or a settings file gives is the choice; else any name. |
| `effort` | one of a list | How much the model reasons. The list has what the current model takes, and all efforts where ish does not know that; it changes with `model`. An effort that a newly chosen model does not take is replaced, in the same `config_changed`, by that of the settings files, else the agent's, else `default`. |
| `planner` | on or off | The planning tools. Listed where the agent has them; so are the next two. |
| `subagents` | on or off | The tool that gives a task to a subagent. |
| `skills` | on or off | The workspace's skills, as commands and for the model. |
| `sandbox` | one of a list | What confines the commands of the session, as at the start. |

## Events

An event has `event_id`, `session_id`, `sequence`, `kind`, `payload` and `time_ms`; one of a subagent also has
`parent_tool_call_id`. HTTP sends it as a Server-Sent Event with `kind` as its name and `sequence` as its id, an SDK
gives it as `CoreEvent`. A member with `?` can be missing.

A prompt is a list of `PromptPart`, told apart by `type`: `text`, `image` (with an optional `uri`), `resource_link`
and `resource`. A session takes the parts it tells (in `turn_start`, `queue_changed` and `checkpoint_restored`) and
refuses another kind with `invalid_request`, and a member a kind does not have with `invalid_argument`. A later
version may tell kinds of its own.

The ACP columns name the update of `session/update`, or the request to the client. **ext** is an event without a
standard message: during a turn it comes with the next update, in `_meta.ish.ext`, and else as a
`_ish/session_event` notification. In the history a request is shown as a `tool_call_update`.

| Event | What happened | Payload | ACP | ACP, client with the capability |
| --- | --- | --- | --- | --- |
| `turn_start` | A turn began. | `turn_id`, `prompt`, `source`, `message_id`?, `command`? | **ext**; a turn this client did not start with `session/prompt`: `user_message_chunk` |  |
| `token` | A piece of the text the model writes. | `text`, `attempt` | `agent_message_chunk` |  |
| `thought` | A piece of the model's reasoning. | `text`, `attempt` | `agent_thought_chunk` |  |
| `tool_start` | A tool call began. | `id`, `name`, `kind`, `title`, `arguments`, `locations`, `allowed_by`?, `confinement`? | `tool_call` |  |
| `tool_update` | A running tool call says something. | `id`, `status`?, `locations`?, `terminal_id`?, `output`? | `tool_call_update` |  |
| `tool_end` | A tool call ended. | `id`, `name`, `status`, `kind`, `locations`, `result`, `raw_output_path`?, `terminal_id`?, `signal`?, `refused`?, `diff`? | `tool_call_update` |  |
| `plan` | The task list of the agent. | `entries` | `plan` |  |
| `usage` | What one model call used, and where the session stands. | `prompt_tokens`?, `completion_tokens`?, `cached_tokens`?, `cache_write_tokens`?, `reasoning_tokens`?, `cost_usd`?, `context_used`, `context_estimated`, `context_window`, `session_cost_usd` | `usage_update` |  |
| `permission_requested` | A tool call waits for permission. | `request_id`, `tool_call_id`?, `from`?, `tool`, `kind`, `title`, `arguments`, `locations`, `options`, `diff`?, `diff_omitted`?, `masked`?, `unconfined`?, `expires_at`? | `session/request_permission` |  |
| `permission_resolved` | A permission request ended, or a call was refused without one. | `request_id`?, `tool_call_id`?, `outcome`, `rule_id`?, `hook_id`? | **ext**; `$/cancel_request` when it was answered elsewhere |  |
| `mode_changed` | The session has another mode. | `mode`, `reason` | `current_mode_update` |  |
| `config_changed` | A config option has another value. | `key`, `value`, `options` | **ext** |  |
| `available_commands` | The commands a prompt can start with. | `commands` | `available_commands_update` |  |
| `background_job_started` | A background job began. | `job_id`, `pid`, `command`, `started_at` | **ext** |  |
| `background_job_ended` | A background job ended. | `job_id`, `exit_code`, `signal` | **ext** |  |
| `compaction` | A compaction ended. | `compaction_id`, `status`, `context_used_before`?, `context_used`?, `error`?, `kind`?, `messages_before`?, `messages_after`?, `removed_messages`?, `kept_messages`?, `summary_calls`?, `archive_id`?, `summary`? | **ext** | `compaction_update` |
| `stream_retry` | A model call is tried again: the text of the attempts before is taken back. | `attempt`, `reason`, `status`, `delay_ms` | `_ish/session_event` **ext**; with the next update when it does not wait (`delay_ms` 0) | `notice` |
| `warning` | Something the user should know; the turn goes on. | `code`, `message`, `path`?, `pids`? | **ext** | `notice` |
| `error` | What went wrong. | `code`, `message`, `details`?, `server`?, `tool`? | **ext** |  |
| `turn_end` | A turn ended. | `turn_id`, `stop_reason`, `result`?, `message`?, `error`? | **ext**; the answer of `session/prompt`, for the client that sent it |  |
| `session_closed` | The session was closed. | `reason` | **ext** |  |
| `queue_changed` | The waiting messages changed. | `change`, `message`?, `message_id`?, `delivered_as`?, `turn_id`?, `held`, `reason`? | **ext** |  |
| `question_requested` | The agent asks the user a question. | `request_id`, `tool_call_id`?, `from`?, `question`, `options`, `multiple`, `allow_text`, `expires_at`? | **ext** | `elicitation/create` |
| `question_resolved` | A question ended. | `request_id`, `outcome`, `selected`?, `text`? | **ext**; `$/cancel_request` when it was answered elsewhere |  |
| `plan_presented` | The agent presents a plan and waits for a decision. | `request_id`, `tool_call_id`?, `from`?, `revision`, `text`, `options`, `expires_at`? | `session/request_permission` | `plan_update` and `session/request_permission` |
| `plan_resolved` | A presented plan was decided about. | `request_id`, `outcome`, `mode`?, `text`? | **ext**; `$/cancel_request` when it was answered elsewhere |  |
| `rules_changed` | A permission rule was added or removed. | `change`, `rule` | **ext** |  |
| `trust_changed` | Whether the settings file of one workspace folder is trusted, and what it asks for. | `path`, `settings_path`, `state`, `content_hash`?, `asks`, `error`? | **ext** |  |
| `folders_changed` | The workspace folders changed. | `cwd`, `folders`, `excluded` | **ext** |  |
| `hook_run` | A hook began or ended. | `run_id`, `hook_id`, `source`, `event`, `tool_call_id`?, `state`, `outcome`?, `exit_code`?, `duration_ms`?, `message`? | **ext** |  |
| `sandbox_state` | What confines the session's commands. | `mode`, `files`, `network`, `backend`, `write_roots`, `limits`, `reason`? | **ext** | `notice` |
| `compaction_started` | The conversation is being made shorter. | `compaction_id`, `trigger` | **ext** | `compaction_update` |
| `checkpoint_created` | A checkpoint was made. | `checkpoint_id`, `number`, `source`, `turn_id`?, `files`, `reason`?, `not_recorded` | **ext** |  |
| `checkpoint_restored` | What a restore did. | `checkpoint_id`, `restore`, `undo_checkpoint_id`, `files`?, `conversation`?, `head_moved`, `notes` | **ext** |  |
| `checkpoints_changed` | File copies of checkpoints were removed. | `cleared_through`, `freed_bytes` | **ext** |  |
| `files_changed` | A turn changed files. | `turn_id`, `files`, `truncated` | **ext** |  |
| `session_info_changed` | The session has another title. | `title`, `title_source` | `session_info_update` |  |
| `session_forked` | The session is a copy of another one; the events before are copied. | `from_session_id`, `checkpoint_id`? | **ext** |  |
| `subagent` | A subagent's run ended. | `tool_call_id`, `name`, `task`, `content`, `stop_reason`, `compactions`? | not sent | **ext** |

### What confines the commands

`sandbox_state` says it for the session, with the values below. The option `sandbox` of a session has the value of
`mode`. An agent whose Sandbox is a container or the application's own has that one value only, and its commands
and file tools never go through the client.

| Member | Values | What they mean |
| --- | --- | --- |
| `mode` | `workspace`, `workspace_network`, `off`, `container`, `container_network`, `app` | What confines the session's commands. workspace: they write only in the workspace folders and have no network; workspace_network: the same with the network; off: they are not confined; container, container_network, app: they run in the container (without or with a network) or in the application's sandbox that is the agent's Sandbox, which leaves this one value. |
| `files` | `enforced`, `not_enforced`, `off`, `delegated` | enforced: writing outside the write roots is refused; not_enforced: it was asked for but is not refused; off: it was not asked for; delegated: left to the container engine or the application's sandbox, which ish has not tried. |
| `network` | `enforced`, `not_enforced`, `allowed`, `off`, `delegated` | enforced: no connection can be made; not_enforced: that was asked for but is not, or not fully, refused; allowed: confined with the network on; off: not confined; delegated: left to the container engine or the application's sandbox, which ish has not tried. |
| `backend` | `seatbelt`, `landlock`, `docker`, `podman`, `app`, `none` | What confines the commands: seatbelt (macOS), landlock (Linux), the container engine docker or podman, the application's own sandbox (app), or nothing. |
| `reason` | `unsupported_platform`, `no_backend`, `network_filter_missing`, `probe_failed` | Why something that was asked for is not enforced; present only then. |

## What a client must handle

**A session that asks.** Three events stop a turn until someone answers: `permission_requested`, `question_requested`
and `plan_presented`. Each has a `request_id`. `permission_resolved`, `question_resolved` and `plan_resolved` say that it
is settled, by whoever it was: another client, the time limit (`answer_timeout_seconds`) or a cancel. Take the request off the
screen then; an answer that comes later changes nothing (HTTP and SDK: `item_not_found`). Over ACP ish sends `$/cancel_request` for a request that was
settled elsewhere. Only a session that is `interactive` asks (every session of an ACP client is); there a request
waits for its answer, so show it also when the session is not in front. The change a request shows for `edit` or `write`
is made against the file on disk, or against the text an ACP client holds where the call is delegated to it: of a new
file where the client's read fails and there is none on disk, and not at all where the read fails for a file on disk or
is not answered within 5 seconds.

**A reload.** A client that comes back needs three things: the events it missed, the state, and what is still open.

- HTTP: `GET /api/sessions/{id}/events` with `Last-Event-ID` or `?after=` goes on after that `sequence`. Sequences have
  no gaps and go on after a restart. A session that is not open is opened by `POST /api/sessions/{id}/load`,
  also a new copy made by a fork.
- SDK: `load_session`, then `events(after_sequence=)`.
- ACP: `session/load` sends the history as updates before it answers; `session/resume` sends none of it, and
  `_ish/session/history` reads it a page at a time. A `session/resume` without `mcpServers` keeps the session's MCP
  servers; an empty list leaves it none.
- `info()` has the state and the open requests; of a session that is not open it has the same folder trust, excluded
  files and command rules, and no open request. An ACP client is asked them again after the answer of the load or the
  resume; after a resume it is also sent the commands, the title, the usage and the task list as they are.
- A turn that ran when the process ended is closed with `turn_end` and the `stop_reason` `interrupted`, and messages
  that waited are held (`reloaded`) until `resume_queue`.

**A cancel.** `cancel` returns at once; the turn is over with its `turn_end` and the `stop_reason` `cancelled` (ACP: the
answer of `session/prompt`). Open requests are settled as cancelled, and messages that wait are held (`cancelled`)
until `resume_queue`. A cancel without a turn does nothing. It also ends a compaction.

**A restore.** After `checkpoint_restored` with a conversation, some earlier events no longer count. `info()` names their
sequences in `hidden`; the history and a load leave them out.

**Events it does not know.** Ignore a `kind`, a member or an ACP `_meta` you do not know: later versions add some.

### A client without a capability

A client can have none of these: ish sends it no request or update that belongs to a capability it did not name.
They are members of `clientCapabilities` in `initialize`.

| Capability | With it | Without it |
| --- | --- | --- |
| `elicitation.form` | `ask_user` is offered to the model and a question is an `elicitation/create` request. | While only such clients are attached, the model is not offered `ask_user`. A question that is open anyway is an extension event, and HTTP or an SDK can answer it. |
| `plan` | The text of a presented plan is also a `plan_update`. | The text of the plan is in its `session/request_permission` request only. |
| `session.compaction` | A compaction is a `compaction_update`. | It is an extension event. |
| `session.notices` | A warning, a wait before a model call is tried again, commands that run without a sandbox, and files of the workspace that the sandbox cannot keep (Linux without a mount namespace; the text says what helps) are a `notice`. | They are extension events. |
| `subagents` | A subagent is a session of its own with `subagent_update`s. | What a subagent says is content of the tool call that runs it. |
| `session.configOptions.boolean` | An option that is on or off is a boolean option. | It is a choice of two values. |
| `fs.readTextFile` | With `writeTextFile`: files are read and written through the client. | ish reads and writes the files itself. |
| `fs.writeTextFile` | See `readTextFile`; ish wants both. | ish reads and writes the files itself. |
| `terminal` | Commands run in terminals of the client. | ish runs them itself and sends their output while they run. |
| `auth.terminal` | `initialize` offers a sign-in that runs in a terminal (`ish code serve-acp`). | Only the methods that name a key variable are offered. |

## Errors

An operation that is refused has one of these codes: in the error of the SDK, in the `code` of the HTTP
answer and in the `data` of the JSON-RPC error. Go by the code and not by the number or the text.

| Code | HTTP status | JSON-RPC code |
| --- | --- | --- |
| `session_not_found` | 404 | -32002 |
| `job_not_found` | 404 | -32602 |
| `job_not_ended` | 409 | -32603 |
| `unknown_option` | 400 | -32602 |
| `invalid_option_value` | 400 | -32602 |
| `unknown_permission_option` | 400 | -32602 |
| `invalid_argument` | 400 | -32602 |
| `invalid_request` | 400 | -32600 |
| `auth_required` | 401 | -32000 |
| `context_overflow` | 422 | -32603 |
| `interrupted` | 409 | -32603 |
| `model_failure` | 502 | -32603 |
| `turn_running` | 409 | -32600 |
| `item_not_found` | 404 | -32602 |
| `conflict` | 409 | -32010 |
| `unavailable` | 409 | -32011 |
| `forbidden` | 403 | -32012 |

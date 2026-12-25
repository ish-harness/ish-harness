# Changelog

## 0.2.1

Handles are built when they are constructed, with one construction rule per language. Agents gain sessions: `Agent.start_session()`, `Agent.serve_acp()` and `Agent.serve_http()` replace `AcpServer`. The coding agent `ish code` gains a headless `run` command for scripts and CI. Run results, usage and warnings are typed, and run totals include compaction, failed attempts, subagents and background jobs.

### Breaking changes

- **Your stored data is kept when you upgrade.** Before a database of an earlier release is changed, an untouched copy is made beside it (`<file>.before-0.2.1`); if that fails, nothing is changed. `ish-server` imports the sessions of its control database into the new session store, under their ids, and warns about anything it cannot import. 0.2.0 cannot use an upgraded database: restore the copy to go back (`MIGRATING-0.2.1.md`, "Upgrading from 0.2.0").
- Python: an option a method does not declare raises `IshError` with code `state_unexpected` (was `TypeError`), as in TypeScript; an `is_async` attribute on a function no longer changes how it is served (use `async def`, `AsyncTool` or `AsyncSubagent`).
- Rust, Python, C#: `Model.generate` sends the `model_config`, `messages`, `tools` and `timeout` given to the constructor, as Go, Java and TypeScript do; they were ignored. An option of the call replaces the constructor's.
- A text or a member name that spells an SDK's internal mark for a non-finite number is sent as it is (TypeScript, Go, C# and Rust rewrote it, which broke the request).
- Rust decides what the debug text of a secret member shows, so it is the same in all six SDKs. Only a member that is a list of name-value pairs (`NameValue`) shows the names of its pairs.
- The members of an object in JSON text keep the order in which they were written; 0.2.0 sorted them by name.
- Every handle a caller constructs runs its Rust creator in the constructor and raises there. `close()` is idempotent; a call on a closed handle fails with `handle_closed`.
- Construction takes required members positionally, then one options value: `ish.NewType(..., ish.TypeOptions{})` in Go, `Type::new(..., TypeOptions)` in Rust, `new Type(..., TypeOptions)` in Java. Java handles lose their `.with<Member>` setters.
- `storage_directory()` and the other creator-response properties of a handle are methods in all six SDKs.
- `compaction` and `compaction_ceiling` replace seven context-management options. `temperature` has no default. `model.supports_temperature` is removed.
- A cancelled agent run returns a result with `stop_reason` `cancelled` instead of raising `stream_cancelled`.
- `AcpServer` and the `acp.*` operations are removed.
- `ish-server` no longer has `POST /api/chat/stream`. Use the session API under `/api/sessions`. `POST /api/chat` stays; it keeps no history between calls.
- ish-studio's chat does not work with `ish-server` 0.2.1 until Studio is updated, because `/api/chat/stream` was removed; use Studio with 0.2.0.
- The Rust crate `ish-caps` no longer exports `ProcessGroupLauncher`; `bash` runs under the job supervisor unless the caller sets its own launcher.
- `McpClient.call_tool` returns a record (`text`, `parts`) instead of a string.
- Go stream loops are `for event, err := range stream.Events()`; a pull error is yielded once and closes the stream.
- In Rust a list or map member whose empty value means something other than a missing one is an `Option` (`Agent.skill_paths`, `AgentRunRequest.known_secrets`, `EvalAssertRequest.expected_tool_sequence` and others), so a call can give an empty list over the agent's, as in the other SDKs; the setters take what they took. In Go `SubagentDefinition.Tools` and `SessionLoadRequest.McpServers` are plain slices, where nil is "not given".
- The `compaction` event names its archive `archive_id` (was `archive`) and carries `context_used_before` and `context_used`, ish's own estimates in tokens.
- A message of a run's `history` without `content` is refused with `invalid_argument`, as one with null is; only an assistant message that calls tools may leave it out. Before, it was sent as an empty message.
- An unknown `preset` is refused with `invalid_argument`.
- `model.decide` that runs out of its `timeout`, and a model call that runs out of its deadline, always fail with the message that names the deadline, also when a connect, headers or idle limit of the same length ends in the same moment.
- A misspelled choice is refused with `invalid_argument` and the accepted names: a mailbox's `overflow_policy` and `message_class`, the event bus `grammar`, an intent's `status`, an OpenTelemetry exporter's `preset`, `trace_export_data` and `mode`, the `forced_backend` of `sha256`, and a permission or data-policy `mode`. Before, an unknown name silently became a default.
- A permission rule for a path that starts with `!` no longer allows access when its `mode` is misspelled.
- An agent's MCP tools without `readOnlyHint` count as tools that change things: their calls do not run beside other calls.
- A session goes by the same declaration: in `readonly` mode a tool that is not declared read-only is not offered, whatever its name, and in `ask` mode it is asked about.
- `Agent.configuration()` reports the read-only mode the run uses.
- A failed ACP `session/prompt` also carries the turn's events that no update carried, such as `turn_start` and `error`: `ext` in the error's `data.details`, like `_meta.ish.ext` of an answer.
- ACP tool-call updates say how the call ended in `_meta.ish.outcome`; `_meta.ish.event.extra.status` is gone.
- The constructors of `CancelledError`, `InvalidArgumentError` and `UnclassifiedError` take a details record after the message in every SDK, like the new `InvalidRequestError`.
- The details of `approval_required` leave out `history`, `source_data`, `inherited_source_data` and the new `spent` when the paused run did not report them, and those of `security_policy_violation` leave out `marker`. In 0.2.0 such a member was null.
- `preset: "nano"` turns compaction on. In 0.2.0 it turned on `auto_virtualize` and `tombstone_observations`, which are gone. Its cap of 10 turns stays.
- The connect timeout of a model call is 30 s when `connect_timeout` is not set (15 s in 0.2.0).
- C#: the members of a handle are read-only after construction, and many constructors and calls have new optional parameters between the old ones: name the optional arguments.
- Rust: the readers `get_path`, `get_root_dir`, `get_node_id` and those of `OtelExporter` are named without `get_`, and `EvalRun::new` is gone: `Evaluation::prepare_run` returns an `EvalRun`.
- Rust, for code built against 0.2.1 before its release (0.2.0 had none of these): `ish_code::atif` is `ish_engine::atif`; `read_only_foreign_tools` and `declares_read_only` of `ish_caps::coding_tools` and `DeclaredTool` and `read_only_external_tools` of `ish_engine::presets` are removed for `ToolBackend::declared_read_only`; `Preset::parse` returns a `Result`; `ish_models::images::omitted_note` takes the image's path.
- `Agent.enable_circuit_breaker` and the `temperature` of `model.decide` are optional members in Go and Rust (`*bool`, `Option<bool>`).
- `ChatMessage.content` is a list of content parts; `warnings` is a list of `Warning` (`code`, `message`).
- No public item of the Rust crates has a second name. `ish_core` no longer re-exports the other crates as modules: `caps`, `context`, `data_plane`, `engine`, `eval`, `models`, `storage` and `testkit` are the crates `ish_caps`, `ish_context`, `ish_data_plane`, `ish_engine`, `ish_eval`, `ish_models`, `ish_storage` and `ish_testkit`; `runner` is `ish_engine`, `sandbox` is `ish_caps::os_sandbox`, `sandbox_wasm` is `ish_caps::wasm`, `events` is `ish_storage::mailbox`, `persistence` is `ish_storage::wal` (its storage connectors are in `ish_storage`), and `eval_aggregate`, `eval_diff` and `eval_quality` are `aggregate`, `diff` and `quality` of `ish_eval`. The other crates' module aliases go too: `ish_caps::sandbox` is `os_sandbox`, `ish_data_plane::runner` is `tool_backend` and `ish_engine::agent_tools` is `native_agent_tools`. The functions re-exported as `mcp_client_*`, `mcp_complete_*` and `mcp_server_dispatch` are in `ish_core::mcp` without the prefix `mcp_` (`mcp_complete_tool_call` is `mcp::complete_tool_call`). `WorkflowEngine` is `Workflow`, `WorkflowStep` is `WorkflowStepDefinition` (both in `ish_workflows`) and `DataPlanePolicy` of `ish_data_plane` is `NativeDataPlanePolicy`. `AcpSessionManager`, which nothing used, is removed.
- A message without content is refused with `invalid_argument` unless it is an assistant message with tool calls. `context.compact_messages` takes `content` as a list of parts.
- C# `Fleet.Drain` takes the cancellation first: name the timeout, `Drain(timeoutSeconds: 5)`. Java's `Cancellation.wait` is `await`.
- TypeScript: `new ModelConfig({...})` keeps its members; it ignored them before. An unknown member is `invalid_argument`.
- JSON nested more than 127 levels is refused by Rust (`invalid_argument`), and more than 200 by the SDK (`encode_failed`). A number no 64-bit float can hold is `invalid_argument` in a call and `decode_failed` in a host function's answer; in a tool call the model wrote, it follows `tool_errors`.
- C ABI 6.0: `agent.stream.advance` and `session.events.advance` take `after` and answer `sequence`; a pull that does not name the last event is answered with it again.
- Rust: `ModelError::ProviderResponse` has the new public field `retry_after_seconds`.

### Sessions and agents

- `ish code --sandbox workspace|workspace_network|off` (`ISH_SANDBOX`): `bash` runs under an OS sandbox on Linux and macOS. On for `ish code`, `serve-acp` and `serve-mcp` with the network off; off for `run` and `eval`. Where there is no sandbox (Windows, Linux before 5.19) a warning says so. The sandbox limits what commands can do by accident or by simple means. It was not tested against deliberate attempts to break out, so do not rely on it alone for untrusted code.
- **The `bash` of a session runs under the OS sandbox** (sessions of all SDKs, of ish-server and of `ish code`): it writes only in the session's folders and the sandbox's root, without network. `sandbox` at start or load, or the config option `sandbox`, changes that: `workspace`, `workspace_network` or `off`. The event `sandbox_state`, `info().sandbox` and `tool_start.confinement` say what is enforced; where nothing is (Windows, Linux before 5.19) they say so and commands run without. An app's own functions, MCP servers and hooks are not confined. Commands outside a session (`Agent.run`) run as before. The sandbox limits what commands can do by accident or by simple means. It was not tested against deliberate attempts to break out, so do not rely on it alone for untrusted code.
- `Sandbox.execute` runs its command as `Sandbox.bash` does: it returns when the command ends, without waiting for processes left in the background, and `close()` ends those, including ones in a session of their own and on Windows. What cannot be ended is named in `close_warnings()`. On macOS a program that makes itself a session of its own and whose parent has ended can outlive the close. On Windows it now needs the job supervisor: where that cannot start, the call fails.
- The `bash` of a `Sandbox` with `kernel_isolation` runs isolated too, background jobs included. File tools never open ish's own folders, also with `isolated`.
- `AgentSession`: prompt, cancel, permission answers, modes, config options, background jobs and a durable event log (`events()`).
- The option `effort` of a session offers the values its current model takes, and changes with the option `model`. Where ish does not know what a model takes it offers all of them.
- Settings files, for the user and for a project, set the models, mode, features, MCP servers, permission rules and hooks of a session (`settings_files`, also of `serve_acp` for the sessions of its clients; `ish code serve-acp` reads them). A project's file can only make a session stricter until its folder is trusted, and asks again when its content changes.
- `sandbox` in a settings file is one value, or one for each mode (`{"auto": "workspace", "ask": "workspace_network"}`) that changes with the mode of the session.
- "Always" in a permission request keeps a stated rule, such as a command prefix, for the session or the project; a compound command is covered only when each of its commands is. The request for an edit shows its diff. Rules can be listed and removed.
- Hooks: commands of a settings file that run at session start, before a prompt, before and after a tool call and at turn end. A `before_tool` hook can block the call.
- A session can have further workspace folders beside `cwd`, given at the start or added later (`additionalDirectories` over ACP).
- `ish code serve-acp` has `planner`, `subagents` and `skills` as options of each session.
- An agent's own functions (tools, workflows, subagents, `model_handler`, `policy_handler`, `on_event`) work in sessions and in `serve_acp` and `serve_http` as they do in a run. Session mode `ask` asks before a function that is not declared read-only, `readonly` leaves it out, and a tool with `requires_approval` is asked for at every call. A session asks only when it is started with `interactive` on; otherwise (the default) it refuses what it would ask for. `persistence_hooks` is refused with `invalid_argument`.
- Messages while a turn runs: `AgentSession.enqueue` leaves a message as the next turn (`queue`) or gives it to the model at the next step of the running one (`steer`). Waiting messages are stored with the session; they can be listed, changed and removed, and a cancel, a failure or a reload holds them until `resume_queue`.
- The model can ask the user a question (`ask_user`, answered with `answer_question`; over ACP `elicitation/create`). It is offered only while somebody can answer.
- The output of a running command is sent as `tool_update` events, masked, at most five times a second and up to 256 KiB of a command. Over ACP it is the content of the tool call.
- `usage` events and `info().usage` have the context in use, the context window and the cost of the session; a number ish does not know is null. Over ACP they are `usage_update`. A client that says it has them also gets `compaction_update`, `notice` and `subagent_update`.
- Stored sessions: a title from the first prompt or from `set_title`, `history` a page at a time and backwards, `fork` (whole or up to a checkpoint), `compact` on request, `job_output` from a position, and `Agent.search_sessions` over titles, prompts and replies. ACP's `session/resume` attaches to a session without a replay.
- `docs/ui-contract.md` lists every operation and event of a session with its SDK, HTTP and ACP form, says which are extensions of ish, and what a client must handle. It is written from the core and checked in CI.
- `/undo`, in `ish code` and in every other client of a session, restores the session's checkpoint of the latest turn: files and conversation, with and without a git repository, also after a restart. The checkpoints that 0.2.0 kept under `refs/ish/undo/` are no longer read or removed (`MIGRATING-0.2.1.md` says how to delete them).
- Slash commands in sessions: with the option `commands` (always on over ACP) a prompt such as `/status`, `/plan`, `/context`, `/skills`, `/compact` or `/undo` runs as a turn of its own that the model does not see, and `/<skill>` starts one with that skill. The event `available_commands` lists them.
- Python and TypeScript: a blocking call on the thread of an event loop that cannot end before an async function on that loop has answered fails the function with `async_handler_in_sync_call` instead of hanging, also when the function was already waiting.
- The `cwd` of a session is the folder its file tools and `bash` work in, with an agent's `Sandbox` too; before, they worked in the sandbox's root. A `cwd` that does not exist or lies outside the root is refused when the session is started or loaded.
- `Agent.load_session` and `POST /api/sessions/{id}/load` take a `cwd`, checked as at the start and saved with the session: a session whose folder is gone is loaded into another folder.
- A tool that is not ish's own counts as read-only in a session only when it is declared so, never by its name.
- `Agent.serve_acp()` serves ACP on standard input and output; `Agent.serve_http()` serves the session API over HTTP with Server-Sent Events.
- Undo and changed files: each prompt of a session has a checkpoint. `AgentSession.checkpoints`, `preview_checkpoint`, `restore_checkpoint` and `clear_checkpoint_files` list them, tell what going back would do, and bring back files, the conversation or both, with and without a git repository; a restore can be undone. A file that the user or another session changed since is left as it is and named. `AgentSession.changes` lists the files the session changed, with diffs, and says which changes, those made while its commands ran, are not certain. The same over HTTP and ACP: `docs/session-checkpoints.md`.
- Each call the model makes has one start and one end event. A call that did not run says why in `refused`: the user, a rule, a hook, the policy handler, the mode, an excluded tool, nobody to ask, an unknown tool or arguments that do not fit.
- A session belongs to the agent that made it: another agent over the same store does not find it by its id.
- A stored session stays until it is deleted (`session/delete` over ACP, `DELETE /api/sessions/{id}?stored=true` over HTTP, where the server allows it). ish deletes none on its own, so the storage grows until then. An interactive `ish code` starts its session at the first prompt, or at the first command that needs one (such as `/status`), so opening and leaving it stores nothing.
- Over ACP a free-text option of an agent, such as `model`, is a select that also takes any other text.
- New agent options: `compaction` (on by default), `compaction_ceiling`, `finish_gate`, `tool_toggles`, `preset`. New `ModelConfig` options: `preserve_thinking`, `headers_timeout`, `idle_timeout`, `images`. New `Sandbox` options: `isolated`, `read_only`, `secret_env_vars`.
- The model's reasoning is sent back on every assistant turn, in the field and shape it came in, on Chat Completions, Responses, Anthropic and Gemini.
- `ModelUsage` types all 11 fields. Run results carry `stop_reason` and `background_jobs`. `StreamEvent.attempt` and the `stream_retry` event count attempts from 1.
- New error codes `job_not_ended` and `chunk_refused`.
- `next` of a stream and `Fleet.drain` take a cancellation and end with `stream_cancelled`. A cancelled or timed-out pull loses no event, and a cancelled drain leaves the jobs running.
- Only a tool declared read-only (`read_only=True`) is dropped at once when its run is cancelled. A run waits up to 10 seconds for a tool that declares nothing, keeps its result, and never lets the draft model of `speculative_draft_model` call it in advance.
- A run that is cancelled while its model answers ends as `cancelled`, with the usage of that answer. A tool that is waiting when its run is cancelled is always told; under load the notice could get lost.
- `ModelFailureDetails.retry_after_seconds` is the wait a provider asked for, when a call failed because that wait is too long.
- `Workflow.warnings()` and `Sandbox.close_warnings()` say what opening a workflow's store or closing a sandbox could not do.
- A prompt can carry images. They are scaled once to the model's limits. An image that cannot be decoded fails the request with `invalid_argument` (`details.kind` `invalid_image`, with the part's index and the reason) before any model call; nothing is stored, and the session can take the next prompt.
- A CMYK JPEG is converted to RGB before it is sent.
- Guardrails (`blocked_keywords`, `denied_commands`) check the text of prompts, tool arguments, tool results and replies. They do not inspect images.
- `preset: "coding"` gives every SDK the prompt, workspace instructions (`AGENTS.md`, `CLAUDE.md`, `.agents/AGENTS.md`), tools and shell settings of `ish code`. Without a sandbox it works in the current folder.
- `tool_toggles.planner`, `.subagents`, `.skills` and `.context` mount their tools.
- An agent with a read-only sandbox mounts host, workflow, MCP and object tools only when they are declared read-only (`read_only` is true and `mutates` is not true; for an MCP tool `readOnlyHint` and `destructiveHint`), and no subagents that run in the host. A read-only sandbox counts however the agent got it: as its `sandbox`, or through the sandbox's own tools. A `tool_not_mounted` warning names what was left out.
- A tool result longer than `max_tool_result_chars` (12,000; 0 turns it off) is cut for the model: a third of the limit from its start, the rest from its end. The model can read the whole text with `ish_read_context_archive`. A tool sets its own limit with `max_result_chars`.
- A model that repeats a refused or malformed tool call gets the same reminder as for a repeated call that ran.
- Every `context_overflow` error names the size of the request, of its fixed part, of the window and of the reply limit.
- A tool result too large for the turns a compaction keeps is cut head and tail; those turns are no longer dropped, and the full text stays readable with `ish_read_context_archive`.
- Every summary call of a compaction sends the run's system prompt and tools, so the provider's prompt cache is used.
- A note that replaces an image names its file when the image came from a tool call with a path.
- Tools added during a run are counted against the context window at once.
- `usage` events carry `cache_write_tokens` and `reasoning_tokens`.
- A subagent that lists `grep`, `glob`, `ls` or an MCP tool can open stored tool output. Its edits carry `diff` in session events and over ACP.
- `Agent.serve_http` takes `webhook_url` and posts each permission request of a turn that a client started there, also while a client is connected. `public_base_url` is the server's address in the posted `resume_url`; `webhook_timeout_seconds` (5; from 0.1 to 30), `webhook_max_redirects` (5; from 0 to 5) and `allow_private_webhooks` (off) set how it is posted.
- `Agent.configuration()` returns every setting a run will use, with the defaults filled in. It sends no request and starts no program.
- `Trace.trajectory(run)` and `AgentSession.trajectory()` export a run or a session as an ATIF-v1.7 trajectory, and write it to a file when given a `path`.
- Closing a session keeps the background jobs of an isolated sandbox running; only its unfinished calls are ended. `end_job` ends one.
- Background jobs are tracked and ended in containers whose seccomp filter denies `pidfd_send_signal`.
- A graph run that waits for approval on several parallel branches or `map_fan_out` items lists every request in `approvals` (also in the details of its `ApprovalRequired` error), and the paused state keeps the outputs of the completed items; before, one snapshot id was returned.

### Network and MCP

- `Agent.serve_http` and `HttpServer` refuse requests from browser pages of other sites (403) and bodies that are not JSON (415).
- Model providers and MCP servers over HTTP follow no redirect. Gemini's API key travels in the `x-goog-api-key` header.
- MCP over HTTP is Streamable HTTP; the legacy `sse` transport is refused. An MCP tool whose name is taken is offered under a derived name.
- Stdio MCP servers get an allowlisted environment without ish's provider credentials, plus the spec's own `env`.
- On macOS a stdio MCP server ends when its host ends, also by Ctrl-C.

### Files, tools and permissions

- An agent's tools can run away from the machine the SDK runs on. `Sandbox(container=ContainerOptions(image=...))` runs `bash`, `read`, `write`, `edit` and the other file tools in a container on this machine, through the installed `docker` or `podman`, without network unless `network` is true. `Sandbox(backend=SandboxBackend(...))` runs them wherever three functions of the application put them. The agent loop, the model calls and the keys stay in the application's process, and nothing falls back to the machine: without an engine a call fails with the new code `sandbox_unavailable`, and `sandbox_gone` when a sandbox was lost with its files. Containers are tested with real engines on Linux only (Docker, and Podman without root); Docker without root, hosts with SELinux, and Windows and macOS hosts are not covered.
- `ContainerOptions.mount_workspace` mounts the folders of a session of this machine in its container, at their own paths, with the git folder a linked worktree shares. Without it `cwd` is a path inside.
- A session of an agent whose `Sandbox` is a container or an application's own says so: `info.sandbox.mode` is `container`, `container_network` or `app`, which is also the one value its `sandbox` option takes, `files` and `network` are `delegated`, and `write_roots` lists the folders of the machine commands can change. Its folders cannot be changed while it is open (`unavailable`, reason `container_started`), and `fork` answers `sandbox_not_copied` when the copy has a sandbox of its own; its model is told once.
- `ish code --sandbox container` and `container_network`, with `--sandbox-image` (`ISH_SANDBOX_IMAGE`): the commands and file tools of every command of `ish code` run in a container that has the workspace and nothing else of the machine. A container that does not start ends the command with `sandbox_unavailable`. `sandbox` and `sandbox_image` in the user's settings file do the same for `ish code` and `serve-acp`.
- `AgentBuilder::build` of `ish-engine` refuses a second sandbox.
- ish starts no program of its own (`git`, `docker`, `podman`, `ps`, the shell) that a session's command can have put on `PATH`, such as `.venv/bin/git` in the workspace: entries that are relative or lie where commands write are passed over, and a program found nowhere else is not started, with the reason. The same holds for an MCP server named by a plain name while commands are confined or in a container; its absolute path starts it. ish's `git` calls start no pager and fetch over no protocol, whatever the repository configures.
- Two sessions that change one file take turns, so an `edit` of one no longer takes away what another wrote. `edit` refuses a file that something else (an editor,
  a command) changed while it was being edited, and writes nothing.
- The user's settings file is used only when nobody but the user and the system's administrator can change it, since it can start programs. On Unix it may be written by
  its group only when that is the user's private group (named after the user, their primary group, with nobody else in it) and no access list adds others; on macOS an
  access list that lets others write is refused too. On Windows its owner and access list are checked. Where this cannot be told, the file is refused.
- Windows: a stdio MCP server starts suspended and runs only once it is in its job object, so nothing it starts is left running when it is closed; a server that cannot
  be put in one does not start.
- A login or logout that the system's credential store did not answer stays pending: a later change of the same key waits for it and fails, saying so, until the
  store has answered, so a late answer cannot bring back a key that was removed.
- In a container or an application's sandbox `write` and `edit` replace a file as a whole and keep its mode and owner, so
  a full disk or a call that is cut short leaves the old one; where that cannot be done (a link, a file mounted by itself,
  a folder that is not writable) the file is written in place and the result says so. `edit` refuses a file that
  something else changed since it was read.
- `info.sandbox.limits` has `selinux_labels_off` for a container with mounts on a host with SELinux.
- A stored session is loaded only by an agent whose tools work where the session's did (this machine, a container, a sandbox
  of the application), also when no option named the sandbox; another one is refused with `conflict` and
  `details.reason` `sandbox`, and nothing stored changes.
- `ish code serve-acp` ends at the start with exit code 1 and the reason on standard error when a flag or variable is not
  valid; standard output stays empty. A missing key is still told to each session.
- The application's own tools, MCP servers and hooks still act on the machine, not in the sandbox. A command in a sandbox can read and send whatever is in it: put no secret there.
- `Sandbox.upload_files` and `Sandbox.download_files` carry files as bytes, also for a folder of this machine. `Sandbox.working_dir()` says where relative paths start. `Sandbox.execute` takes a `session_id`.
- The model may set only the parameters a tool declares; any other is refused with a message that lists them. Host settings such as `allow_private_hosts` of `fetch_page` come only from the host.
- `write` and `edit` replace a file in one step, so a crash or a full disk does not leave it half written. They keep its owner, group, mode, ACLs and extended attributes; when a new file cannot carry them, or the folder refuses one, the file is written in place, which is not crash-safe. Set-user and set-group-ID bits are kept only for root. Outside isolated mode, a file with hard links is never written in place: the call fails and the file is unchanged.
- `read` of an image gives the model the image; one over 20 MiB is refused.
- On Windows `bash` is also found through `git --exec-path`, in the other usual Git for Windows folders and in MSYS2. Without a bash the tool fails with an error that says what to install. An `ISH_BASH` path that is not a file is refused.
- Windows: ending a shell of Git for Windows, MSYS2 or Cygwin that is still starting (a `bash` call that is cancelled or times out, a stdio MCP server that is stopped) could make other shells hang for 15 seconds and fail. ish now ends it only while a second shell keeps their shared state whole; when that shell is not ready within 2.5 seconds, the call or server is ended all the same. For an MCP server this covers its own program and every program that still runs below it, also a shell started through `cmd` or `npx`. When the process that runs ish exits or is killed, Windows ends its MCP servers at once and no shell is held.

### Server (`ish-server`)

- `ISH_ALLOW_STDIO_MCP` allows stdio MCP servers in session requests and `ISH_ALLOW_PRIVATE_MCP_URLS` allows MCP servers at non-public addresses (both off by default); `ISH_ALLOWED_BASE_URLS` lists the endpoints a request may name with a server-side key.
- `ISH_ALLOW_UNCONFINED` lets the clients of ish-server turn a session's sandbox off or let a command run outside it (off by default: 403, `forbidden`). `ISH_ALLOW_STDIO_MCP` also allows them to change which folders are trusted.
- The admin key needs at least 32 non-whitespace characters.
- Issued keys have a role: a `developer` writes and spends, an `auditor` reads the audit entries and traces of its own tenant. Keys issued in the tenant `default` by 0.2.0 no longer work.
- Requests, connections, reads and `decide` calls have limits (413, 429 and 503), and the control database is in write-ahead-log mode.

### Coding CLI (`ish code`)

- `ish code run` runs one task headless: no prompts, the task passed as written, `--task-file` (or `-` for standard input), and `--output-format json` for a one-line JSON result.
- Every setting has a flag and an `ISH_*` variable. Exit statuses: 0 finished, 1 the run failed for another reason, 2 configuration or usage, 3 provider failure, 4 context overflow, 130 interrupted.
- `ish code settings --format json` prints what a run would do, with a `file:line` source for each entry.
- `ish code settings` also records retries, timeouts, `preserve_thinking`, parallel tool calls and image limits. Trajectory step metrics include reasoning and cache-write tokens.
- `--trajectory` writes an ATIF trajectory, atomically after every step. `--log-dir` keeps logs in files. `--isolated` states that the run is inside a container.
- The `ish` binary trusts the system's root certificates (on Linux beside its built-in ones), and those that `SSL_CERT_FILE` or `SSL_CERT_DIR` names.
  On macOS and Windows the SDKs' libraries trust the named ones too, beside the system's.
- `ish code login` stores the provider's API key in the macOS Keychain or the Windows Credential Manager, on other systems in a file only its owner can read; `ish code logout` removes it. A stored key is used only for the provider and address it was entered for, and a variable wins over it.
- `ish code serve-acp` offers sign-in in a terminal, `auth/status`, `auth/status_update` and `logout`, and a `model` option per session (`--models` or `ISH_MODELS`).
- The interactive session is a session of ish's session store: `--resume ID` goes on with it after a restart, `/clear` starts a new one and keeps the old one stored, and permissions, questions of the agent and plans (`--mode plan`) are answered at the prompt.
- `--mode ask` is refused by a headless run. Subagents, planning, skills and context tools are off by default.
- `--mode readonly` mounts only `read`, `grep` and `glob`.

### SDKs and packaging

- `Cancellation.wait` no longer answers "not cancelled" at once when the cancelled call ends while it reads the state (Python, TypeScript, Java, C#, Rust). In TypeScript a cancel that arrived as the wait began could also reject it with a `ReferenceError`.
- C# and Java: ish calls none of your functions once the process exits (`ProcessExit`, a JVM shutdown hook), as in Python. Before, a call that came while the JVM shut down could crash it. A run that is still alive at that point ends with the error `spawn_failed`, so an exit handler that waits for it does not hang (in Python too): let runs end before the process does.
- A session that was started, but whose start then fails, is closed before the error is raised.
- Debug text shows `<redacted>` for more members: model configurations, subagents, MCP servers with their URLs, `webhook_url`, and the agent inside session and run requests.
- C ABI: an open on a host that was quiesced fails with `interrupted`; a pump ends with `ish_ffi_pump_release` or with the thread that created it.
- The Go module embeds the native library, one module per platform, and extracts it before loading.
- The bundled Linux libraries use rustls with the system's root certificates instead of OpenSSL.
- The macOS wheel is tagged for what its library needs: macOS 11.0 or later on Apple silicon. Earlier wheels claimed macOS 10.13 and Intel.
- TypeScript: a Node.js worker thread that ends or is terminated no longer crashes the process. A thread of the library was still inside a JavaScript callback when Node unloaded the code under it.
- The published `ish-harness` crate contains its unit tests.
- Each GitHub release carries the `ish` binary for Linux (static, x86_64 and aarch64), macOS 11 or newer (Apple silicon and Intel) and Windows (x86_64 and ARM64); `scripts/install_ish.sh` installs it on Linux and macOS after checking its sha256. The macOS and Windows binaries are not signed unless the release notes say so, and the file listing marks the unsigned ones.
- Cancelling an agent run now also ends the wait for an MCP server of `mcp_servers` that does not connect or list its tools; before, the run waited out the server's timeout.
- A cancellation passed to `Model.generate` ends the call with `stream_cancelled` while the provider has not answered; before, the call waited for the provider.
- A failed `Model.generate` has the code an agent run gives the same failure, `model_failure` with `kind`, `message` and `retry_after_seconds` in its details, also when its `timeout` ran out; before, the code was `unclassified_error`.
- A command's output is no longer cut silently on a busy machine: the call waits for all the shell wrote, or fails with or warns `output_incomplete`. Loading a session while it runs no longer reads on as the log grows.

### Release and CI

- A release publishes only a commit whose CI run passed conformance: every case in all six SDKs on the four release platforms.
- A version that a registry already holds is compared with the tested files; a difference stops the release.
- The `v<version>` tag and the GitHub release are made only after every registry serves the release.
- The Python suite runs on Linux, macOS and Windows, and CI builds the workspace with the minimum Rust version (1.97).
- Every CI action is pinned to a commit and every container image to a digest.

See [the migration guide](MIGRATING-0.2.1.md) for API mappings.

## 0.2.0

The six SDKs expose a shared, Rust-backed API built from values. There is no client to open. Construct an `Agent` directly and pass required method members positionally. Optional members travel together as options, using keyword arguments in Python.

### Breaking changes

- Client and handler wrappers are removed. Supply functions through tools, subagents and other values.
- Use `subagent_definitions` for declarative subagents and `subagents` for host subagents.
- Request and response types live in the SDKs' types namespaces. Errors have typed classes and details.
- Run and stream options carry `approved_actions`, `history`, `trace_id`, `trace_context`, `checkpoint_run_id` and `resume_checkpoint` to Rust.
- `Graph.add_node` returns the node index. `McpServer` registers tools passed to `handle` or `serve_stdio`.
- Unknown skill reads return `{"content": null}`. Tool names beginning with `__ish_` are reserved and refused.
- `ProviderKind` is an open value. Rust validates provider support.

Typed errors take a message and, for errors with details, a details record. The root error takes message, code, details and cause.

See [the migration guide](MIGRATING-0.2.md) for API mappings.

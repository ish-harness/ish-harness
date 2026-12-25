# Migrating from 0.2.0 to 0.2.1

0.2.1 builds every handle a caller constructs directly when it is constructed, changes the construction call of Go, Rust and Java, makes
`storage_directory()` a method in Python and TypeScript, replaces seven request options by `compaction` and `compaction_ceiling`, types the
usage, message, warning and stop-reason fields of a run, returns a result (not an error) for a cancelled agent run, and replaces `AcpServer`
by `Agent.serve_acp()`, `Agent.serve_http()` and `AgentSession`. It also makes `McpClient.call_tool` return a record (`text`, `parts`)
instead of a string, counts compaction, failed attempts, subagents and background jobs in a run's usage and budgets (`AsyncJob.usage`,
`DelegationState.usage_scope`), adds `StreamEvent.attempt` and the `stream_retry` event (attempts counted from 1), adds the error codes
`job_not_ended` and `chunk_refused`, refuses HTTP requests from browser pages of other sites and the legacy MCP `sse` transport, and moves
the bundled Linux libraries from OpenSSL to rustls. There is no compatibility layer: every old name below is gone.

This guide maps the 0.2.0 Python API to the 0.2.1 surface. Python is shown; the other five SDKs
(TypeScript, Go, C#, Java and the Rust crate) change identically, spelled per the
[host-ergonomics table](https://github.com/ish-harness/ish-harness/blob/main/sdks/README.md#host-ergonomics-layer-the-only-allowed-differences). The [0.2.0 guide](MIGRATING-0.2.md) maps 0.1.8 to 0.2.0.

The summary lists every change. Section 2 shows the construction call of each language. Section 5 lists every method of each class that changes, and section 6 the operations that are removed. Section 7 names every other declaration of the six SDKs that is gone or changed. Async forms follow the blocking forms. Signatures below use Python spelling.

## Summary

- **Members of JSON texts keep the order they were written in**; 0.2.0 sorted them by name.
- **The `bash` of a session is confined by default.** Agents gain sessions, and in every session `bash` runs under the OS sandbox of Linux (5.19 or later) and macOS:
  it writes only in the session's folders and the sandbox's root, and has no network, `localhost` included. `sandbox` at start or load, or the config option `sandbox`,
  changes that (`workspace`, `workspace_network`, `off`); a client of `serve_http` or `ish-server` may choose `off` only where the host allows it (`allow_unconfined` for `serve_http`). Where the system has no
  sandbox (Windows, older Linux) commands run unconfined, and `sandbox_state`, `info().sandbox` and `tool_start.confinement` say so. `Agent.run` is unchanged.
  The sandbox limits what commands can do by accident or by simple means.
  It was not tested against deliberate attempts to break out, so do not rely on it alone for untrusted code.
- **Handles are built eagerly.** The constructor of every handle a caller constructs directly (`Context`, `DocumentIndex`, `Sandbox`, `Memory`, ...) runs the
  Rust creator and raises the Rust error at construction. There is no lazy first-use creation and no `open` step; the first call after construction runs no create
  operation. Handles that a call returns (`AgentStream`, `AgentSession`, `AgentHttpServer`, `SessionEventStream`) keep their factories. `close()` is idempotent, and every
  later call on a closed handle fails with the error code `handle_closed`.
- **One construction rule per language.** Required members are positional and first, in the same order in every SDK, followed by one options value holding the optional
  members: Python `Type(required..., **options)`; TypeScript `new Type(required..., options?)`; Go `ish.NewType(required..., opts ish.TypeOptions) (*ish.Type, error)`;
  Rust `Type::new(required..., opts: TypeOptions) -> Result<Type, Error>`; Java `new Type(required..., TypeOptions)` throwing `IshError`; C# `new Type(required..., optional named parameters)`
  throwing `IshException`. In Go, Rust and Java the options value is always passed (an empty `TypeOptions` for none); it is declared only when the handle has optional members.
  A handle with no members at all has a zero-argument `ish.NewType()` / `Type::new()` / `new Type()`. The options type is `<Type>Options`, and `<Type>OptionsInit` where `<Type>Options` is already a schema
  type (`HttpServerOptionsInit`).
- **Java handles lose their `.with<Member>` setters**: the setters live on `<Type>Options`, which the constructor takes.
- **`storage_directory()` is a method in all six SDKs** (Python and TypeScript made it a property); so are the other creator-response properties of a handle (`path`, `root_dir`, `node_id`, `db_path`, ...).
- **`Agent.run` / `Agent.stream`** take `**overrides` (the run's options). New options: `compaction` (default on), `compaction_ceiling`, `finish_gate` (default off), `tool_toggles`, `preset`; on `ModelConfig`
  `preserve_thinking`, `headers_timeout`, `idle_timeout`, `images`; on `Sandbox` `isolated`, `read_only`, `secret_env_vars`.
- **Removed request options:** `compaction_turn_threshold`, `context_compaction`, `auto_virtualize`, `virtualize_threshold`, `tombstone_observations`, `tombstone_threshold` and `context_offload`, replaced by
  `compaction` and `compaction_ceiling`. `temperature` has no default any more. The operation `model.supports_temperature` is removed.
- **Typed results:** `ModelUsage` types all 11 fields; `ChatMessage.content` is `list<ContentPart>` (text, image or reasoning parts); `warnings` is `list<Warning>` (`code`, `message`), also on `AgentRunResponse`;
  `stop_reason` is one of `end_turn`, `empty_final`, `max_turns`, `length_error`, `refusal`, `cancelled`; `background_jobs` lists the job id, pid, command, started_at, state and exit code of the jobs a run left.
  `ApprovalRequiredDetails.history` is `list<ChatMessage>`.
- **A cancelled agent run returns a result** with `stop_reason` `cancelled` instead of raising (`Agent.run`, `Agent.stream`, `AgentSession.prompt`); `stream_cancelled` stays for every other cancellable operation. New error codes: `context_overflow`, `job_not_found`.
- **A tool without a function.** A `Tool` built with no function (`None`, `undefined`, `null`, `nil`, or a builder that sets none) is the same in every SDK: a `Tool` with an `operation` and no function is run by
  Rust (in Python, TypeScript, Java and C# it was reported as a host function, so the operation was not run). Rust refuses a tool or workflow with
  neither a function nor an operation before the model is asked (`no callback registered for tool 'x'`), a `Subagent` without a function, and a
  tool without a function given to `McpServer`. `HttpServer`, `Fleet` and `A2aRouter` serve no name that has no
  function.
- **Tool calls in a history must be answered.** A cancelled run's `history` now holds a result for every tool call (a synthetic "The call was cancelled before it finished ..." for a call that did not). A call that only reads always gets that text; a call that may change something is waited for up to 10 seconds, and what it answers in that time is kept. A `history` passed to a run
  whose calls and results do not pair up is refused before the first request with `invalid_argument` (`details.kind` `invalid_history`); in 0.2.0 the provider refused it.
- **A session asks before an app's operation tool unless it is declared `read_only`.** Its name (`fetch`, `read`) does not count, and in `readonly` mode an undeclared one is not offered.
- **Several tool calls in one reply** follow the rules of a single call: a cancel ends the running ones, tools get the run's registers and trace context.
- **A cancelled run waits for its file calls.** The built-in file tools stop at their next safe point and the run ends only then (within 10 s, as for a tool that changes state), so nothing is still at work in the workspace once the result is returned; a change that was already made is reported as the call's result. A `bash` call is ended by its job supervisor, as before.
- **Approval resume history**: the tool results follow their calls directly and the drift warning comes after them (it came before).
- **Approval resume budgets**: the `approval_required` details and the resume plan carry `spent`; pass it as the resumed run's `spent` and that run counts on from what the paused run used, held to the original caps. In 0.2.0 a
  resumed run started its budgets from zero, as it still does without `spent`.
- **Run error codes**: a failed context summary call reports the model's own failure (`model_failure` or `auth_required`), an answer that never matched its schema is `structured_output_invalid`,
  a failed lifecycle hook is always `lifecycle_hook_failed`, a data-plane control that itself failed is `data_plane_policy_violation`, and a checkpoint or session history that could not be
  read or written during the run is `checkpoint_error` or `session_history`. In 0.2.0 these were `unclassified_error`. The messages are unchanged.
- **Fleet jobs are subagents of the run that launches them**: `max_depth` and the cycle guard apply (`subagent_depth_exceeded`, `subagent_cycle`). In 0.2.0 a job always started a new chain.
- **Events**: `tool_start` has no `history`; `usage` is also sent for summary calls and billed attempts that failed; `tool_end` no longer carries `full_result` (the whole stored output); read the file `raw_output_path` names.
- **Subagents**: a subagent that stops at its turn limit, at the length limit or with an empty reply is a failed `task` call (its empty or partial text was returned as a normal result).
- **A missing API key is `auth_required`** (`AuthRequired`, `details.variables` names the environment variables) in `agent.run` (it was `model_failure`), in `model.generate` (it was `unclassified_error`) and in session turns.
- **A provider failure of `model.generate` is `model_failure`**, as in `agent.run`, with `kind`, `message` and `retry_after_seconds` in its details; a call that ran out its `timeout` is one of these. In 0.2.0 it was `unclassified_error`.
- **Session messages after a compaction**: a `session_id` run goes on from the summary; the stored transcript keeps every message. The summary message has `name` `ish_compaction`: a host store must keep `name`.
- **`Sandbox.grep`**: the request member `query` is `pattern`.
- **`AcpServer` is removed**; `Agent.serve_acp()` runs the ACP server on stdin/stdout, `Agent.serve_http(options)` serves the session API over HTTP, and `Agent.start_session` / `Agent.load_session` return
  an `AgentSession` (prompt, cancel, permissions, modes, config, jobs, `events()` returning a `SessionEventStream`). The top-level public names go from 56 to 59 (`AgentSession`, `AgentHttpServer`,
  `SessionEventStream` and `SandboxBackend` added, `AcpServer` removed).
- **Rust crates, one name per item.** No public item of the Rust crates has a second name. `ish_core` no longer re-exports the other crates as modules: `caps`, `context`, `data_plane`, `engine`, `eval`, `models`, `storage` and `testkit` are the crates `ish_caps`, `ish_context`, `ish_data_plane`, `ish_engine`, `ish_eval`, `ish_models`, `ish_storage` and `ish_testkit`; `runner` is `ish_engine`, `sandbox` is `ish_caps::os_sandbox`, `sandbox_wasm` is `ish_caps::wasm`, `events` is `ish_storage::mailbox`, `persistence` is `ish_storage::wal` (its storage connectors are in `ish_storage`), and `eval_aggregate`, `eval_diff` and `eval_quality` are `aggregate`, `diff` and `quality` of `ish_eval`. The other crates' module aliases go too: `ish_caps::sandbox` is `os_sandbox`, `ish_data_plane::runner` is `tool_backend`, `ish_data_plane::permissions::secret_masker` is `ish_data_plane::masking` and `ish_engine::agent_tools` is `native_agent_tools`. The functions re-exported as `mcp_client_*`, `mcp_complete_*` and `mcp_server_dispatch` are in `ish_core::mcp` without the prefix `mcp_` (`mcp_complete_tool_call` is `mcp::complete_tool_call`). `WorkflowEngine` is `Workflow`, `WorkflowStep` is `WorkflowStepDefinition` (both in `ish_workflows`) and `DataPlanePolicy` of `ish_data_plane` is `NativeDataPlanePolicy`. `AcpSessionManager`, which nothing used, is removed.
- **`McpClient.call_tool` returns a record**, `types.McpTransportCallToolResponse` (`text`, the text it returned before; `parts`, the tool's content
  in order, images as image parts), instead of a string. A result the server marks `isError` fails the call. MCP `http` is Streamable HTTP
  (revision 2025-11-25); an MCP server spec with transport `sse` is refused with `invalid_request`.
- **Usage and budgets cover the whole run:** compaction summaries, failed attempts, subagents, host subagents and `Fleet` jobs that pass their
  `delegation` on (jobs until the launching run returns) count toward the run's totals and its `max_total_tokens` / `max_cost_usd`. New members
  `DelegationState.usage_scope`, `FleetSubagentRequest.delegation` (required), `AsyncJob.usage` (`JobUsage`: `total`, `in_launching_run`, each a
  `UsageCounts`). Under `max_cost_usd` a call without a price fails with `model_usage_error`.
- **Streams:** `StreamEvent.attempt` on token and reasoning chunks (1 for the first attempt); the new `stream_retry` event (a model reply asked again) carries the new
  attempt's number, counted from 1, so the first retry is 2. Closing or dropping the `AgentStream` of an agent run cancels the run (that of a session turn, from `AgentSession.prompt` or `prompt_parts`, cancels nothing: `cancel()` or closing the session does), and `result()` on a closed stream raises
  `stream_closed`. In every SDK a pull that fails (the stream itself, not the run) surfaces its error once and closes the stream; a run that fails
  ends the loop normally, and `result()` reports the failure. In Go, `AgentStream.Events()` and `SessionEventStream.Events()` are
  `iter.Seq2[event, error]` (`for event, err := range stream.Events()`): a pull error comes once, with the zero event, and ends the loop.
  Generated tool-call ids are `call_` and 24 hex digits, unique in the run.
- **Handle lifetime:** a handle that is not closed is released when its SDK object is garbage-collected (dropped in Rust), and kept while a
  session, stream, eval run, fleet, server or call uses it (the internal operation `handle.release`). `close()` is unchanged.
- **New error codes:** `job_not_ended` (HTTP 409, JSON-RPC -32603) and `chunk_refused` (a host model
  function's stream chunk was refused: `reason` `unknown_request`, `request_finished` or `invalid_text`).
- **A client can act while a turn runs** ([session-turns.md](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md)). New: `AgentSession.enqueue`, `queue`, `update_queued`, `delete_queued` and `resume_queue` for messages
  that wait or steer the running turn, `answer_question` for the model's tool `ask_user`, `answer_plan` for the mode `plan`, `tool_update` events with the output of a command that runs,
  and `context_used`, `context_window` and `session_cost_usd` in `usage` events and `info().usage`. All operations and events with their SDK, HTTP and ACP form are in
  [ui-contract.md](https://github.com/ish-harness/ish-harness/blob/main/docs/ui-contract.md).
- **`kernel_isolation` of a `Sandbox` also confines its `bash`** and the background jobs that starts, not only `execute`; where the system has nothing to confine a command with, the command fails.
  In 0.2.0 `bash` ran unconfined.
- **Kept sessions can be managed** through the SDKs, HTTP and ACP alike ([session-manage.md](https://github.com/ish-harness/ish-harness/blob/main/docs/session-manage.md)). New: `AgentSession.set_title`, `history`, `fork`, `compact` and
  `job_output`, `Agent.search_sessions` and `Agent.delete_session`, the HTTP routes and `_ish/session/...` requests of the same names, and ACP's `session/resume`, which attaches to a
  session without a replay. The first prompt gives a session its title. In 0.2.0 only a route of `ish-server` could copy a session, and only a whole one.
- **A client over HTTP can delete a stored session only when the server allows it:** `DELETE /api/sessions/{id}?stored=true` is refused (403, `forbidden`) without
  `Agent.serve_http(allow_session_delete=True)`, or `ISH_ALLOW_SESSION_DELETE=1` for `ish-server`. Closing a session needs no option.
- **`SessionFactory::build_turn` has no side effects** (Rust hosts that write their own factory): it may be called without a turn that follows. The first message of
  a sender the session does not know builds an agent once, only to learn which secrets to hide in the message, and an approved plan builds the turn's agent again.
- **Session errors have seventeen codes:** `session_not_found` (JSON-RPC -32002, HTTP 404), `job_not_found` and `item_not_found` (-32602, HTTP 404), `unknown_option`, `invalid_option_value`,
  `unknown_permission_option` and `invalid_argument` (-32602, HTTP 400; `invalid_argument` is a value that cannot be used, such as a prompt image), `invalid_request`
  (-32600, HTTP 400, or the status of the refusal: see the next item), `turn_running` (-32600, HTTP 409), `conflict` (-32010, HTTP 409), `unavailable` (-32011, HTTP 409),
  `forbidden` (-32012, HTTP 403), `auth_required` (-32000, HTTP 401), `context_overflow` (-32603, HTTP 422), `job_not_ended` and `interrupted` (-32603, HTTP 409) and
  `model_failure` (-32603, HTTP 502).
- **The session server answers `invalid_request` with other statuses too:** 403 for a request from a browser page of another site, a wrong `Host` on a loopback
  bind; 404 for an unknown
  route, 408 for a request that is sent too slowly, 413 for a body over the limit, 415 for a body that is not JSON, and 503 when connections, event streams or live sessions are at their limit.
- **What `serve_http` does not allow its clients is `forbidden` (403)**, with the option that allows it in `details.option`: a stdio MCP server (`allow_stdio_mcp_servers`), an MCP server at a
  non-public address (`allow_private_mcp_servers`), a `cwd` or an added folder (`allow_session_cwd`), the sandbox `off` (`allow_unconfined`) and the delete of a stored session
  (`allow_session_delete`). `ish-server` refuses such an MCP server with `invalid_request` (400) and a `cwd` outside its workspace with `invalid_argument` (400).
- **Error constructors take a details record.** `CancelledError`, `InvalidArgumentError` and `UnclassifiedError` are built from the message and `CancelledDetails`,
  `InvalidArgumentDetails` or `UnclassifiedDetails` in every SDK, like the new `InvalidRequestError` with `InvalidRequestDetails`. In 0.2.0 they took the message only.
- **Details that are not known are left out, not null:** `history`, `source_data`, `inherited_source_data` and the new `spent` of `approval_required`, and `marker` of
  `security_policy_violation`. In 0.2.0 such a member was present with the value null.
- **`preset: "nano"`** is `max_turns` of at most 10 with `compaction` on, also when the caller turned it off. In 0.2.0 it was at most 10 turns with `auto_virtualize` and
  `tombstone_observations` on; both options are gone.
- **`timeout` of a model is one limit for the whole call**, its retries and the waits between them included, and has no default. In 0.2.0 it limited each attempt and
  was 120 s. Without it only the connect (30 s; 15 s in 0.2.0), headers (300 s) and idle (1,800 s) limits apply.
- **Retries of a model call:** 429 and every 5xx status but 501 and 505 are retried (0.2.0: 429, 500, 502, 503 and 504), five times by default (three before). The
  first wait is 1 s (0.5 s before), doubled each time, with up to 25% added. When the provider asks for a wait with
  `Retry-After` (seconds or a date), the call waits as long as asked, also above `retry_backoff_max` (60 s): up to 600 s, or with a `timeout` as long as that
  leaves time. A longer one ends the call at once with an error that names the seconds. In 0.2.0 such a wait was cut to the maximum. A `stream_retry` event tells
  each wait before it begins (`delay_ms`), and a cancel ends it. `model.decide`, which has no events, does not wait longer than `retry_backoff_max`.
- **An optional field an endpoint refuses is left out and the request sent again**, and later requests of that model leave it out from the start: `stream_options`,
  `parallel_tool_calls`, `include` (encrypted reasoning) and `thinking.display`; `max_completion_tokens` becomes `max_tokens`. In 0.2.0 the call failed.
- **`temperature` and Anthropic models:** models from Claude Opus 4.7 on, and a Claude name ish does not know, accept only temperature 1, so another value is not
  sent and the result carries the warning `temperature_dropped`. Claude 4.5 and 4.6 accept another value only without thinking, so with one set the request asks for
  no thinking. 0.2.0 sent the temperature (0.7 when none was set) to every Anthropic model.
- **HTTP servers refuse browser requests:** `Agent.serve_http` and `HttpServer` refuse a non-loopback `Host` on a loopback bind, a foreign `Origin`,
  `Sec-Fetch-Site` `cross-site` / `same-site` (403), and a body that is not `application/json` (415).
- **HTTP servers have a connection limit:** `HttpServer` and `Agent.serve_http` serve at most `max_connections` at once (default 256, from 2 to 10,000); one more is
  answered 503. Event streams may hold all but an eighth of them (224 of 256). 0.2.0's `HttpServer` had no limit. `serve_http` also has `max_sessions` (64; one more
  is 503) and `session_idle_seconds` (1,800; 0 means never), a request body limit of 8 MiB (`HttpServer`: 1 MiB, as before) and a request timeout of 30 s
  (`HttpServer`: 15 s, as before).
- **Redirects are not followed** by model providers or MCP servers over HTTP. A request that sends a credential would carry it to wherever the
  redirect points, so a provider `base_url` or an MCP server `url` that answers with a redirect (for example `http://` to `https://`, another host
  name, or `/mcp` to `/mcp/`) now fails with an error that names the status and says where the redirect goes ("the same URL with a trailing `/`",
  "the same URL over https", "another path on the same host", or the other host's `scheme://host:port`). Configure the URL it redirects to.
  An MCP server URL is sent exactly as given: a trailing `/` is no longer removed.
- **Closing a stdio MCP server** (`McpClient.close`, the end of a run or session) closes its standard input, waits up to 0.25 s for it to exit, then on Linux and
  macOS sends SIGTERM and waits up to 1 s, then kills it. So a close takes up to 1.25 s longer, and only with a server that ignores both.
- **Gemini's API key is sent in the `x-goog-api-key` header** instead of the `?key=` query parameter. A proxy in front of Gemini must pass that header on.
- **MCP server headers the transport sets itself are refused.** A server spec whose `headers` include `Accept`, `Content-Type`, `Content-Length`,
  `Transfer-Encoding`, `Mcp-Session-Id`, `MCP-Protocol-Version`, `Mcp-Method` or `Mcp-Name` (in any case) fails to start with an error naming the
  header; remove it from the spec. 0.2.0 sent no `Accept` header, so a spec written for a server that requires one carried
  `Accept: application/json, text/event-stream` itself: that spec now fails to start, and the header can simply be removed, since the client
  sends it. A header name or value that is not valid HTTP, or a server `url` that is empty, not a URL, or not `http`/`https`, also fails at start.
- **An MCP server that ends its session** (HTTP 404 for its `Mcp-Session-Id`) gets a new session: the client sends `initialize` again and repeats
  the request on the new session (a paged listing starts again from its first page). A tool call the server received and answered with that 404
  is not sent again, since whatever the server kept for the old session is gone: it fails with an error saying that the call did not run and may
  be called again, and the next call uses the new session. A tool call that was held back, unsent, while the new session was opened is sent on it.
- **MCP tools on an agent never replace or hide another tool.** An MCP tool whose name is taken (by an application tool, a sandbox, memory or web
  tool, the `task` tool of subagents, or another MCP server's tool) is offered under a derived name, `<name>_<16 hex digits>`, as in a session.
  Before, an application tool of the same name hid the MCP tool and an MCP tool replaced a sandbox tool of the same name.
- **Stdio MCP servers get the environment of a non-isolated shell:** the allowlisted variables (`PATH`, `HOME`, locale, toolchain variables and,
  on Windows, the profile and system folders and `PATHEXT`) without ish's provider credentials, plus the spec's own `env`, which wins. The variables that
  name a CA bundle (`SSL_CERT_FILE`, `SSL_CERT_DIR`, `NODE_EXTRA_CA_CERTS`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO`, `PIP_CERT`,
  `CARGO_HTTP_CAINFO`, `AWS_CA_BUNDLE`) are on the list. Anything else a server needs, such as a proxy, goes in the spec's `env`. On Windows a command
  such as `npx` or `uvx` is found through `PATH` and `PATHEXT`, so `.cmd` and `.bat` launchers start.
- **MCP server timeout.** `McpServerSpec` has a `timeout` member: the seconds each request to that server may take, above 0 and at most 86400.
  When it is absent, starting the server and listing its tools get 30 s each, as before, and a tool call gets 300 s (before, 30 s). The same holds
  for the `timeout` of an MCP client (`mcp.transport.start`, `start_stdio`, `start_http`): omitted, a tool call now gets 300 s and every other
  request 30 s; given, it limits every request. A `timeout` that is not a number above 0 and at most 86400 fails with `invalid_argument` (a
  session's server spec: `invalid_request`): before, zero or a negative value became 1 ms, a value that was not a number became 30, and a very
  large one failed the call.
- **An MCP request ish stops waiting for is cancelled on the server.** When a request times out, or its run is cancelled, the server is told, so
  it can stop the work instead of finishing a call the model may retry: over stdio, and over HTTP with protocol revision 2025-11-25, it gets
  `notifications/cancelled` with the request id; over HTTP with revision 2026-07-28 the request's response stream is closed, which is that
  revision's cancellation. `initialize` is never cancelled.
- **`Mcp-Name` carries any tool name or resource URI** (HTTP, revision 2026-07-28). A value that is not printable ASCII, begins or ends with a
  space, or both begins with `=?base64?` and ends with `?=` is sent as `=?base64?<Base64 of its UTF-8>?=`, as the revision defines. Before, such a call failed.
- **Tool parameters a server wants in headers are sent there** (HTTP, revision 2026-07-28). A tool parameter whose schema carries
  `"x-mcp-header": "<Name>"` is sent in the header `Mcp-Param-<Name>` as well as in the body of each call: a string as it is, an integer in
  decimal, a boolean as `true` or `false`, in the same `=?base64?...?=` form when a header cannot carry it; an absent or `null` argument sends
  none. An argument of another type than its schema declares fails the call before it is sent. A tool whose annotation breaks the revision's
  rules (not on a property reached through `properties` alone, not a header name, a duplicate, or not on a string, integer or boolean) is left
  out of the listing, as the revision requires: a session says so in an `error` event with code `mcp_tool_rejected` (`server`, `tool`,
  `message`), an agent in a warning log. When the server refuses a call because its headers do not match (HTTP 400, error -32020), the tools are
  listed again and the call is sent once more if that changes its headers. A server spec may not give a header whose name begins with
  `Mcp-Param-`. Nothing changes for stdio servers and for revision 2025-11-25.
- **MCP tool listings are bounded.** A listing of more than 10,000 items or more than 32 MiB over all its pages fails. A tool description over
  8,192 characters is cut. A listed tool without a name is left out on an agent too (before, the agent's listing failed), a missing description
  is `MCP tool <name>` in a session too (before, empty), and a tool schema that is not an object becomes an empty object schema in a session too.
- **A long MCP tool result is cut for the model and kept whole for it to read.** When the text of a result is over 12,000 characters, the model
  gets its first 4,000 and last 8,000 characters with a note between them that says how much was left out and where the whole text is; the whole
  text is stored in a private folder of that MCP client until the client stops (a session keeps one for all its servers: it stays readable after the
  session is closed and loaded again, until the session is deleted; a session kept in a file has it beside that file, in `<store file>.mcp/<session id>/`). A client without a session keeps at most 256 MiB, the oldest results removed first; a session's results all stay.
  With less than 1 GiB free on the disk a result is cut without a stored copy, and its text says so. A folder left by a process that died is removed the next time a result is stored. A session or an agent with MCP tools offers one more tool,
  `read_mcp_output` (`path`, `offset`, `limit`, `byte_offset`; named `read_mcp_output_2`, ... when the name is taken), which reads stored results
  and nothing else. The text is counted, cut and stored as the server sent it (a carriage return is a character like any other). Images of a
  result are kept, and are held to the model's image limits like every tool's. An application that calls a tool
  itself (`McpClient.call_tool`) gets the whole result, as before.
- **A result's `structuredContent` is not dropped.** When a tool result has content and a `structuredContent` that none of its text parts
  repeats, the structured content follows the content as JSON text (before, the model got the content only).
- **Errors of an MCP server are bounded and do not repeat the server's credentials.** An error message of a server longer than 4,000 characters
  becomes its first 3,000 and last 1,000 characters around a note that says how many were left out. In every error of an MCP client (also in
  the part that quotes the server's stderr), a value of the server's `env` or `headers` of eight characters or more is replaced by
  `[value of <NAME>]` or `[value of header <Name>]`; for a header like `Authorization: Bearer <token>` the token alone is replaced too. A reply
  of a stdio server that is not valid JSON or UTF-8 fails its request at once with that reason (before, the request waited for its timeout).
- **Session MCP servers start together**, so a slow or unreachable server no longer delays the others. A stdio server that exits when its first
  message is not `initialize` is started once more and sent `initialize` straight away.
- Two sessions that change one file take turns, so an `edit` of one no longer takes away what another wrote. `edit` refuses a file that something else (an editor,
  a command) changed while it was being edited, and writes nothing.
- The user's settings file is used only when nobody but the user and the system's administrator can change it, since it can start programs. On Unix it may be written by
  its group only when that is the user's private group (named after the user, their primary group, with nobody else in it) and no access list adds others; on macOS an
  access list that lets others write is refused too. On Windows its owner and access list are checked. Where this cannot be told, the file is refused.
- Windows: a stdio MCP server starts suspended and runs only once it is in its job object, so nothing it starts is left running when it is closed; a server that cannot
  be put in one does not start.
- A login or logout that the system's credential store did not answer stays pending: a later change of the same key waits for it and fails, saying so, until the
  store has answered, so a late answer cannot bring back a key that was removed.
- **`readOnlyHint` is believed only for MCP servers the host configured** (the SDK's and ACP's sessions). The tools of a server that a client of
  the HTTP API put in `mcp_servers` (`POST /api/sessions` and `.../load`) all count as tools that change things: they are asked about in `ask`
  mode and are not offered in `readonly` mode, whatever the server says about them. Before, any server's hint was believed. A session imported
  from 0.2.0 has no such servers.
- **A session's "always" decision about an MCP tool is about that tool of that server.** It is kept under the server (name, transport, command
  and arguments or URL) and the tool's own name, not under the offered `mcp__<server>__<tool>` name, so after a load with other servers a
  different server's tool of the same name does not inherit it. 0.2.0 saved no such decisions.
- **The values of a session MCP server's environment variables and headers are not saved.** The session database keeps their names only. A
  server `url` is saved without its user information, query, fragment and any segment of its path that looks like a key (`ish-not-saved` stands in
  their place), and a credential in a server's `args` (the value of a flag or name that says it is one, or what looks like a key) is left out the
  same way. Such a session is loaded with its `mcp_servers` like one with `env` or `headers`. Put credentials in `env` and `headers`: the rest of a
  `url` and of `args` is saved as given. Start the first 0.2.1 process while no other process uses the database. Load a
  saved session whose servers have `env` or `headers` with its `mcp_servers` (`Agent.load_session(id, mcp_servers=...)`, ACP `session/load`,
  `POST /api/sessions/{id}/load`); without them the load fails with `invalid_request` and a message that names each server and the variables and
  headers it needs. 0.2.0 saved no sessions of this kind. Only a session database written by a build of 0.2.1 before its release can hold such values: before they are
  erased, an untouched copy of the database is kept beside it (`sessions.db.before-0.2.1`, never written again; without it nothing is erased and the database does not
  open). The values are then erased from the database's files and are not used. **The copy still holds them**: once you have checked that you have the credentials
  elsewhere and the upgrade is good, remove the copy yourself.
- **Warnings of the `bash` tool:** `supervisor_fallback` (no job supervisor could be started: the call's processes are tracked by process
  group only), `cleanup_incomplete` (a process could not be ended), `output_incomplete` (some output could not be written or read),
  `cgroup_unavailable` (Linux: the shell could not be placed in the call's cgroup, so its processes are tracked without it) and
  `memory_limit_unavailable` (macOS cannot limit a process's memory, so a sandbox memory limit that is not required was left out; a required
  one fails the call).
  A run is told `supervisor_fallback`, `cgroup_unavailable` and `memory_limit_unavailable` once each.
- **C ABI 6.0.** The ABI major goes from 5 to 6: the entry points `ish_ffi_agent_run_completion` and `ish_ffi_agent_stream_completion` are
  removed (`ish_ffi_agent_run_completion_v2` and `ish_ffi_agent_stream_completion_v2` stay). An SDK and a native library of different majors
  are refused at load (`library_abi_mismatch`).
  For a program that calls the C ABI itself:
  - `agent.stream.advance` and `session.events.advance` take `after` (the `sequence` of the last event the caller handed out, null at first) and answer
    `sequence`. Rust keeps the last event it answered and answers it again to a pull that does not name it, so a pull that was cancelled or dropped loses
    nothing. A loop that never sends `after` gets the first event again and again. An `after` before the event handed
    out last is `invalid_argument`. The SDKs send it themselves: the `after`, `stream` and `demanded` that the pull options of Go, Java and Rust show are ignored.
  - `ish_ffi_pump_next` takes a second pump, which other calls share (0: none). New: `ish_ffi_session_id`, `ish_ffi_agent_host_open_completion`, `ish_ffi_thread_loop`, `ish_ffi_callback_on_loop`, `ish_ffi_callback_answers_later` and `ish_ffi_host_quiesce`. A pump lives until `ish_ffi_pump_release` or until the thread that created it ends; a request
    nobody can serve any more then fails. Once a host is quiesced, opening an object that would call it fails with `interrupted`.
- **A pull can be cancelled.** `next` of `AgentStream` and `SessionEventStream` takes a cancellation in all six SDKs: the wait ends with `stream_cancelled`, and the event it waited
  for comes with the next pull. Pulls made at once each get an event of their own, in order. A pull ended by a timeout (`asyncio.wait_for`, `tokio::time::timeout`) loses none either.
- **A cancelled run says so.** A run cancelled while its model answers ends as `cancelled`, with the usage of that answer. A tool that waits when its run is cancelled is always told; under
  load the notice could get lost, and the tool then waited without an end.
- **A tool counts as read-only only when it says so.** In 0.2.0 a tool that declared nothing was taken for read-only: a cancel dropped its call at once, and the model read that it might not have
  run although it did. Now only a tool with `read_only=True` (and not `mutates=True`) is dropped at once. A cancelled run or session waits up to 10 seconds for any other and keeps its
  result; after that the run ends without it. The same declaration decides whether the draft model of `speculative_draft_model` may call a tool in advance, and whether two calls in one reply that
  name the same `path` may run at once. Other calls of tools that declare nothing still run side by side, as in 0.2.0; declare `mutates=True` or `parallel_safe=False` when yours must not.
- **`Fleet.drain` takes a cancellation.** A cancelled drain fails with `stream_cancelled`; the jobs go on, and a later drain waits for them.
- **A message without content** (left out or null) is accepted only for an assistant message that has tool calls. Any other is refused with `invalid_argument` before a model is called.
  `context.compact_messages` takes each message's `content` as a list of parts (`[{"type": "text", "text": "..."}]`), as every other message does: a plain string is refused.
- **Depth of JSON values.** Rust reads a request of at most 127 nested lists and objects, the request's own included; a deeper one is `invalid_argument`. An SDK writes at most 200 and fails
  with `encode_failed` above that, also for a value that contains itself.
- **Numbers no 64-bit float can hold** (`1e400`): in a call's arguments `invalid_argument`; in what a host function answers `decode_failed`. One the model wrote in a tool call's arguments follows
  `tool_errors`: the tool is not called and the model is told, or the run fails under `raise`. Events and results show such an argument as text (`"1e+400"`).
- **`ModelFailureDetails.retry_after_seconds`:** the wait the provider's `Retry-After` asked for, when the call failed because that wait is too long. In the Rust crate `ish-models`, `ModelError::ProviderResponse`
  has the public field `retry_after_seconds: Option<f64>`: code that builds it or matches every field must name it, or use `..`.
- **Debug text hides more.** Members that hold a credential, or an object that can hold one, are shown by their names with `<redacted>`: also model configurations, subagents, MCP servers and their `url`, `webhook_url`, and the
  agent inside a session or run request. `base_url`, a remote agent's `url`, an OTLP `endpoint` and an MCP server's `command` and `args` are still shown, so keep credentials out of them. What is sent does not change.
- **An option a method does not declare** (`agent.run("x", bogus=True)`) raises `IshError` with code `state_unexpected` in Python (was `TypeError`), as in TypeScript.
- **Only the declaration makes a function asynchronous** in Python: `async def`, `AsyncTool` or `AsyncSubagent`. An `is_async` attribute set on a function is ignored.
- **A `Model` sends what its constructor was given** in Rust, Python and C#: `messages`, `tools`, `timeout` and `model_config` were ignored. `model_config` beside `model` is now refused with `invalid_argument`, and a call's own option replaces the constructor's.
- **Text is sent as it is.** In TypeScript, Go, C# and Rust, a text or a member name such as `"\0ish:NaN\0"` was rewritten on the way to Rust; it no longer is.
- **TypeScript worker threads:** a worker may end at any time, also by `terminate()` and with a call under way: what the call still asks of its functions fails, and the process goes on.
- **TypeScript: `new ModelConfig({...})` keeps the members given.** In 0.2.0 it ignored them and built an empty configuration. A value that is no plain object and an unknown member are `invalid_argument`
  (`extra` holds a member the SDK does not know); `ModelConfig.fromName` returns a `ModelConfig`. A plain object literal still works.
- **`Workflow.warnings()` and `Sandbox.close_warnings()`** return what opening a workflow's store, or closing a sandbox, could not do.
- **Signatures in C# and Java:** C# `Fleet.Drain` and `DrainAsync` take the cancellation first: name the timeout (`Drain(timeoutSeconds: 5)`), as `Drain(5)` no longer compiles. The C# asynchronous forms also take
  a `CancellationToken`. In Java the cancellation is a member of the options: `next(new AgentStreamAdvanceRequest().withCancellation(c))`, `drain(new AsyncFleetDrainRequest().withCancellation(c))`.
- **Evaluation run claims:** closing or releasing an `EvalRun` whose claim is in a host storage connector returns without waiting for the
  store: the claim is released after the call returned (`finish` with status `failed` or `cancelled` releases it before it returns). The next
  claim of that run in the same process takes it over, also when the release failed. A claim lasts 24 hours: after that, a claim left by a
  process that ended can be claimed again, and an evaluation run that takes longer can lose its run id to another claim. A claim left by
  0.2.0 has no end: release it with `Evaluation.release_run_claim(run_id, persistence=...)`
  (new in all six SDKs, the operation `eval.run.release`), which also releases any other claim at once.
- **`eval.run.finish` without `run_handle`** (`Evaluation.finish_run` with `handle` and `run_id`) releases no claim: it holds no claim
  token, so the claim may be another runner's. 0.2.0 released it for status `failed` or `cancelled` and when a `completed` finish failed, and
  answered `released: true`; 0.2.1 answers `released: false`. Release a claim with
  `Evaluation.release_run_claim`.
- **Packages:** the bundled Linux libraries use rustls with the system's root certificates and need glibc 2.28: OpenSSL configuration and FIPS
  mode no longer apply and TLS 1.0/1.1 are not supported. Java and Go extract the library to a per-user cache folder. Every start
  compares the whole extracted file with the bundled one before it loads it, so a process reads the library twice.

| Area | 0.2.0 | 0.2.1 |
|---|---|---|
| Handle construction | Lazy: created at the first call | Eager: created, and can fail, at construction |
| Go / Rust / Java construction | Struct literal / `Type::new()` builder / required parameters and `.with<Member>` setters | `NewType(required..., opts)` / `Type::new(required..., opts)` / `new Type(required..., TypeOptions)` |
| `Context.storage_directory` | Property (Python, TypeScript) | Method in all six SDKs |
| Context management options | Seven separate options | `compaction`, `compaction_ceiling` |
| Cancelled agent run | Raises `stream_cancelled` | Returns a result with `stop_reason` `cancelled` |
| `bash` in a session | — | Runs under the OS sandbox where the system has one (`sandbox`: `workspace`, `workspace_network`, `off`); `Agent.run` is unchanged |
| `ish code` in a container | Not available | `--sandbox container` or `container_network`, `--sandbox-image` |
| ACP | `AcpServer` | `Agent.serve_acp()`, `AgentSession` |
| `McpClient.call_tool` | Returns `str` | Returns `McpTransportCallToolResponse` (`text`, `parts`) |
| `stream_retry` event | — | `attempt` counted from 1: the first retry is 2 |
| Go stream loop | `for event := range stream.Events()` (`iter.Seq`); a pull error ended the loop silently | `for event, err := range stream.Events()` (`iter.Seq2[event, error]`); a pull error is yielded once and closes the stream |
| HTTP request from a browser page of another site | Served | Refused (403); a body that is not JSON is 415 |
| TLS of the bundled Linux libraries | OpenSSL | rustls, system root certificates; TLS 1.2+ |
| Provider or MCP endpoint that redirects | Followed | Fails; configure the URL it redirects to |
| Trailing `/` of an MCP server URL | Removed | Kept |
| Gemini API key | `?key=` query parameter | `x-goog-api-key` header |
| MCP server spec header the transport sets (`Accept`, `Mcp-Session-Id`, ...) | Sent | Refused at start |
| MCP tool named like another tool of an agent | Hidden or replacing | Offered as `<name>_<16 hex digits>` |
| Session MCP server request limit | 30 s, fixed | `McpServerSpec.timeout`; absent: 30 s, and 300 s for a tool call |
| MCP client without a `timeout`: limit of a tool call | 30 s | 300 s |
| MCP `timeout` of zero, below zero, not a number or over 86400 | 1 ms, 30 s or a failed call | `invalid_argument` |
| MCP request that timed out or whose run was cancelled | Left running on the server | Cancelled on the server |
| MCP tool result text over 12,000 characters, given to a model | Given whole | First 4,000 and last 8,000 characters; the rest through `read_mcp_output` |
| `readOnlyHint` of a server an HTTP API client supplied | Believed | Ignored: every tool is asked about |
| MCP server error message over 4,000 characters | Given whole | First 3,000 and last 1,000 characters, with a note |
| A value of an MCP server's `env` or `headers` in an error of its client | Repeated | `[value of <NAME>]` |
| `structuredContent` of an MCP tool result that has other content | Dropped | Follows the content as JSON text, unless a text part repeats it |
| "Always" decision about an MCP tool after a load with other servers | Applied to any tool of that name | Applies to that server's tool only |
| Values of a session MCP server's `env` and `headers` | Saved in the session database | Not saved; given again on load (0.2.0 saved no server definitions) |
| Agent's own functions in a session, `serve_acp` or `serve_http` | Not offered by `AcpServer`'s sessions | Served as in `run` |
| Tool that is not ish's own, named like a tool that reads | Read-only in a session by its name | Read-only only when declared so |
| `persistence_hooks` in a session | — | Refused with `invalid_argument` (was `invalid_request` in earlier builds of 0.2.1) |
| Tool with `requires_approval` in a session | — | Asked for in every mode at every call; no "always" answer |
| Permission requests nobody answers | — | `AgentSessionOptions.interactive=False`: refused with a result |
| Permission request for a call with a secret | — | Shows the secret's token, as the other events and the stored log do; the tool gets the value |
| Session `cwd` and an agent's `Sandbox` | Ignored: the sandbox's root | Base of relative paths and start of `bash`; refused when missing or outside the root |
| Session `cwd` and an agent whose `Sandbox` is a container or an application's own | Not available | A path inside; with `mount_workspace` the folder of this machine that the container gets |
| Stored session whose folder is gone | Loaded | Refused with `invalid_argument`; `load_session(id, cwd=...)` gives it another folder |
| Tool parameter with `x-mcp-header` (HTTP, 2026-07-28) | In the body only | Also in `Mcp-Param-<Name>`; a tool with an invalid annotation is not offered |
| `base_url` without `http://` or `https://` | Accepted; the call failed on the network | A configuration error |
| Token counts of a `generate` result | The last attempt | Every billed attempt, failed ones included |
| Chunk callback and a stream that breaks after text | The call started again, repeating the text | The call ends with an error (a cascade still repeats the member) |
| Connect timeout of a model call, when not set | 15 s | 30 s |
| `preset: "nano"` | At most 10 turns, `auto_virtualize`, `tombstone_observations` | At most 10 turns, `compaction` |
| Unknown `history`, `source_data`, `inherited_source_data` or `marker` in error details | null | Left out |
| Model reasoning | Not requested as summaries | `reasoning_display`: `summarized` (default) or `omitted` |
| Chat reply that ends with `[DONE]` and no finish reason | Kept, a tool call that was cut off included | Kept when every tool call in it is whole; with a cut-off call it is retried as a broken stream, and the call never runs |
| `details` of `cancelled`, `invalid_argument` and `invalid_request` errors | An untyped map | `CancelledDetails`, `InvalidArgumentDetails` and `InvalidRequestDetails`; every error's `details` type names all its members |
| `UnclassifiedError.details` | An untyped map | `UnclassifiedDetails`: `kind`, `message`, and `input_tokens` and `output_tokens`, which are set when a failed `model.decide` was billed |
| Result of your own tool over 12,000 characters, given to a model | Given whole | Its first 4,000 and last 8,000 characters; the rest through `ish_read_context_archive`. `max_tool_result_chars` (agent) and `max_result_chars` (tool) change the limit, 0 turns it off |
| Repeated tool call that was refused or malformed | Not noticed | Its result carries the note of the repeated-call guard |
| Message of `history` without `content`, or with null | An empty message | `invalid_argument`, except for an assistant message that calls tools |
| Unknown `preset` | Ignored | `invalid_argument` |
| Misspelled choice (mailbox `overflow_policy` and `message_class`, event bus `grammar`, exporter `preset`, `trace_export_data` and `mode`, permission and data-policy `mode`) | A default was used | `invalid_argument` that lists the accepted names |
| `context_overflow` error | Names the failure | Also names the size of the request, its fixed part, the window and the reply limit |
| Permission, question or plan that waits for the user in a session a `serve_http` client uses | — | Posted to `webhook_url`, when set, however the turn began (a prompt or the queue) and whether or not a client is connected |

- **`preset: "coding"`** gives every SDK what `ish code` gets: its prompt, the workspace's instructions (`AGENTS.md`, `CLAUDE.md`, `.agents/AGENTS.md`), its tools, shell settings and
  no turn cap of its own. Without a sandbox the agent works in the current folder: it can run commands and change files there, so pass a `Sandbox` to choose another.
- **An agent with a read-only sandbox** gets a tool of your own, a workflow or an MCP tool only when it is declared read-only (`read_only=True`; `readOnlyHint` for MCP), and no subagents
  that run in the host. A tool that is also declared to change things (`mutates=True`; `destructiveHint` for MCP) is not read-only. A read-only sandbox counts however the agent got it: as its `sandbox`, or through the sandbox's own tools.
  The declaration is your promise. The warning `tool_not_mounted` names what was left out.
- **Jobs of an isolated sandbox** outlive the session that started them: end one with `end_job` before closing the session if you do not want that.
- **`Agent.configuration()`** returns every setting a run will use, with the defaults filled in. It sends no request and starts no program, so the tools of MCP servers are not listed. The agent's own functions are named among its tools and not
  called; an agent with a `model_handler` shows no model.
- **`Trace.trajectory(run)` and `AgentSession.trajectory()`** give a run or a session as an ATIF v1.7 trajectory, and write it to `path` when given one. A run's trajectory is built from its
  result: tool results as the model saw them and no times. A session's comes from its stored log and has times and subagents.
- **The `compaction` event** carries `context_used_before` and `context_used`, ish's own estimates in tokens, and `archive_id`.
- **The tools an agent gets from a sandbox** are `bash`, `read`, `edit` and `write`. `tool_toggles` adds `grep`, `glob`, `ls`, `delete` and `eval_code`. A sandbox
  created with `read_only` gives `read`, `grep` and `glob` only, whatever is toggled. 0.2.0 gave `read_file`, `write_file`, `edit_file`, `delete`, `ls`, `glob`,
  `grep` and `execute`: an agent that searched with `grep` or `glob` needs their toggles, or uses `bash`.
  `tool_toggles.planner`, `.subagents`, `.skills` and `.context` mount the tools of those groups, except in a read-only sandbox.
- **The repeated-call guard is on by default** (`enable_circuit_breaker`; off in 0.2.0). When a model makes the same call with the same result three times in a row
  (`circuit_breaker_threshold`), the result of that call carries a note asking for a different approach. The call runs all the same; 0.2.0's guard, when it was on,
  answered in the tool's place.
- **At most 32 tool calls of one reply run at the same time**; the others start as calls finish. In 0.2.0 all parallel calls started together.
  Calls that only read run together. A call that changes something (`bash`, `write`, `edit`, `delete`) starts when the calls before it have ended, and the calls after it wait for
  it, also while it waits for the user's answer.
- **Two names for one parameter must agree:** a built-in tool accepts other spellings of its parameters (`file_path` for `path`). A call that gives both with
  different values is refused with an error the model can read; with equal values it runs.
- **Permission rules apply to the built-in tools under their 0.2.1 names.** `Permissions.check_tool_call` and `check_file_tool` map `read`, `ls`,
  `glob` and `grep` to the operation `read`, `write`, `edit` and `delete` to `write`, and `bash` and `eval_code` to `execute`, so a deny rule for one of these
  operations now stops the renamed tools. The 0.2.0 names (`read_file`, `write_file`, `edit_file`, `execute`) are no longer built-in tools. `check_tool_call`
  checks every other tool name as an operation of that name: a rule for that name or for `*` decides it, else the default mode, so with the default mode
  `deny` a tool of your own needs a rule that allows it (0.2.0 allowed it without looking at the rules). `check_file_tool` always returns the same
  decision (0.2.0 returned none for a tool that is not built in).
- **A deny rule on a path covers every call that can reach it.** `check_tool_call` takes the folder a search walks (`grep`, `glob`, `ls`) and the
  folder `delete` removes, the workspace when the call names none, and denies the call when a deny rule matches that folder or may match something under
  it, so a rule such as `**/.env` denies every folder search; name a file or a narrower folder instead. An allow rule decides such a call only when it covers
  the whole folder. Paths are compared after `.` and `..`, and `Permissions` takes a `root_dir`: with it, absolute paths and links are compared relative to the workspace.
  The command of a `bash` call is matched as text, never as a path.
  Deny rules ignore letter case on Windows and macOS, whose file systems do; allow rules never do. In 0.2.0 a deny rule for `.env` did not stop `.ENV` there.
- **A tool call can set only the parameters its tool declares.** A model argument that an operation-backed tool (the sandbox, web, skill, memory, context and plan
  tools, and your own tools with an `operation`) does not declare is refused with an error the model can read; 0.2.0 passed it to the operation, where
  `fetch_page` read `allow_private_hosts` from it. A tool of your own with an `operation` must declare its parameters (`parameters` or `schema`), and
  the tool given to `tool.operation.request` too. The built-in tools of the CLI and of a Rust host follow the same rule. `glob` declares `path` and
  `grep` declares `case_sensitive`. Of your own and MCP tools' arguments only the spellings of `path`, `command`, `old_string`, `new_string`, `content` and `cwd` that 0.2.0
  accepted are rewritten.
- **`glob` refuses a pattern that is too costly**: over 1,024 characters, braces nested more than 8 deep, or more than 256 brace combinations.
- **`sandbox.read_file` past the end of a file** answers `Error: offset N is past the end of '<path>' (M lines).` instead of `(empty file)`, and returns at most 16 MiB
  per call. `sandbox.edit_file` refuses a file over 64 MiB, and it and `sandbox.write_file` refuse a path that is not a regular file.
- **`fetch_page` limits the host name lookup** to its `timeout_seconds` too.
- **A read-only sandbox refuses its direct calls as well**: `Sandbox.write_file`, `edit_file`, `delete`, `execute` and process execution fail with `permission_denied`
  when the sandbox was created with `read_only`, like the tools.
- **`Sandbox.execute` leaves nothing running behind a closed sandbox.** Its command runs under the job supervisor, as `Sandbox.bash`'s does. It returns when the
  command ends; before, a background process that kept the output open held the call until its timeout. `Sandbox.close()` ends what a command left running (a
  process in a session of its own too, and on Windows), names what it could not end in `close_warnings()`, and ends a command that still runs, whose call then
  returns its exit code (`-9` on Unix). With `isolated`, background processes outlive the sandbox, as those of `bash` do. The form of the output is unchanged.
  On macOS a program that makes itself a session of its own and whose parent has ended can outlive the close.
  On Windows `execute` now needs the job supervisor and fails where that cannot start.
- **`sandbox.read` of an image** also returns `parts` (the description line and the image), which an agent's `read` call gives to the model. An image over
  20 MiB is refused.
- **`Sandbox.grep`** searches a file you name even when it is a dotfile, searches dotfiles in folders, skips binary files and `.git`, `.hg` and `.svn` folders, and stops at 20,000 files, 256 MiB or
  30 seconds. What was skipped or not reached is said in a last line in brackets.
- **`Sandbox.glob`** patterns match by path segment: `*` and `?` stay within one, `**` spans any number, and `[a-z]`, `[!a]` and `{a,b}` work.
- **`Sandbox.read_file`** refuses anything that is not a regular file, and cuts a very long line with a marker.
- **`Web.fetch_page`** takes a cancellation, like the other cancellable calls.
  In C# `cancellation` is the second parameter of `Web.FetchPage`, before `maxChars`: name the optional arguments, because a positional `maxChars` no longer compiles.
- **Windows:** a path to a network share or a device (`\\server\share`, `\\?\`, `\\.\`) is refused before it is opened, unless the workspace is on that share.
- **Windows:** no command is read into rules, so a permission request for a command offers no answer that allows it for the session or the project: the next
  command is asked about again.
- **`network=false` with a container that has a network, or with a `SandboxBackend`,** is refused with `invalid_argument`, at `Sandbox(...)` and at
  `Sandbox.execute`: ish cannot take the network from such a sandbox. Leave `network` out, or make the container without one (the default).
- **Rust:** `Agent::sandbox` and `LocalSandbox::agent_tools` give the same built-in tools as every SDK (`bash`, `read`, `edit`, `write`, `grep`, `glob`, `ls`, `delete`) instead of the 0.2.0 names.

- **Stores of 0.2.0 are converted when 0.2.1 opens them**, and 0.2.0 cannot use them afterwards: upgrade every instance that shares a store together. A copy of the store as it was is kept beside it first
  (see "Upgrading from 0.2.0"). Stored session messages
  keep text, images and reasoning. In Rust, `save_session_message`, `RunnerSessionMessage.content` and `SessionMessageRow` hold `MessagePart` values.
- **A database path must name a regular file**: a folder, a special file or a link to a missing file is refused, so create the target of a dangling link first. ish never changes the
  mode of a file it reaches through a symbolic link: restrict such a database yourself (`chmod 600`). A store whose files ish cannot make private still opens and reports the warning
  `store_not_private`.
  `Persistence`, `Mailbox`, `Fleet` and `ControlPlaneServer` return it from `warnings()`, and the responses of `persistence.create`, `persistence.open_connector`, `persistence.resolve`,
  `events.mailbox.create`, `control_plane.start`, `async_jobs.create` and `async_jobs.open_fleet` carry it as `warnings`.
- **`ish-server`: `POST /api/chat/stream` is removed** (404). Create a session with `POST /api/sessions`, send the prompt with
  `POST /api/sessions/{id}/prompt` and read `GET /api/sessions/{id}/events`, a Server-Sent Events stream that resumes with `Last-Event-ID`.
  `POST /api/chat` stays and keeps no history between calls. ish-studio's chat calls the removed route, so it does not work with `ish-server` 0.2.1 until Studio is updated; use Studio with 0.2.0.
- **`ish-server`: keys issued in the `default` tenant stop working.** 0.2.0 let `POST /api/auth/keys` issue a key in `default`, the administrator's own tenant. Auditors can now read
  audit entries and traces, so such a key would gain the administrator's data. 0.2.1 does not load these keys: the start returns the warning `api_keys_disabled` with their number, and
  `GET /api/auth/keys` lists them with `"active": false`. To replace one, delete it and call `POST /api/auth/keys` with a named `tenant`; `default` is refused (400).
- **`ish-server` limits:** 413 for an ingest request with more than 2,000 spans; 429 when a tenant has too many reads, decide calls or ingest requests in progress or exceeds a request
  rate; 503 when a server-wide limit or the database queue is full or a tenant's read takes too long. A span time outside 0 to 10^12 seconds is replaced by the time of the request.
- **`ish-server` database:** it is in write-ahead-log mode, so a copy of the database file alone is not a backup: use SQLite's backup, or copy the `-wal` file with it. Where the file
  system cannot provide the mode, the start returns the warning `database_not_wal`.
- **A `file:` URI is treated like a plain path** by every store: missing folders are created and, on Unix, a database opened for writing becomes readable by its owner only (mode 0600).
  With `mode=rw`, `mode=ro` or `immutable=1` a missing file is an error: use `mode=rwc`, or no `mode`, to create a store.
- **The database of asynchronous jobs** takes a path, `~` or a `file:` URI, and its files are private like those of the other stores. 0.2.0 created a database given as a URI or with `~` under a
  folder named `file:` or `~`: move it to the path the URI names, or to the home folder.
- **A mailbox path that starts with `~`** needs a home folder; without one, opening fails instead of creating a folder named `~`. All handles of one mailbox file in a process share one byte
  count, on every platform.
- **The control-plane server's `--db`** takes a path or a `file:` URI, whose query parameters are ignored; an in-memory database is refused (`--db :memory:` created a file of that name).
- **Inputs of a workflow step are compared as JSON values** when a step is retried: the order of keys does not matter.
- **The session server's write timeout bounds a whole response on every platform.** On Windows, a client that reads a large response too slowly is now disconnected at the timeout.
- **A session is open in one host at a time.** A second open of a live session is refused with `invalid_request`: close it in the first agent or process before loading it elsewhere. The
  owner check goes by process id and start time, so one store shared between machines is not supported.
- **A session never goes on past a store that refuses its events.** The turn stops and the session closes with reason `store_failed`; load it again once the store accepts writes. A turn that
  hits an internal error ends with `turn_end`, stop reason `error`.
- **A loaded session takes the agent definition's option values**, except the options the client set with `set_config`. A session imported from 0.2.0 takes the definition's values.
- **A session prompt with an image that cannot be decoded is refused at the call** with `invalid_argument` (`details.kind` `invalid_image`, `details.index`): no turn starts, nothing is stored
  and no model is called.
- **A server session names at most 16 MCP servers** (400 with `details.max_mcp_servers`): split larger sets.
- **MCP servers and a `cwd` a client chose are checked against the server's opt-ins (`allow_stdio_mcp_servers`, `allow_private_mcp_servers`, `allow_session_cwd`) at every load**: turn the opt-in on, or load with `"mcp_servers": []` (which does not clear `cwd`;
  the host can load the session with a `cwd` of its own).
  A client's MCP connections that are limited to public addresses use no proxy: allow private servers where a proxy is required.
- **`ish-server` reads `ISH_MAX_SESSIONS`** (64) and `ISH_SESSION_IDLE_SECONDS` (1800; 0 means never): raise or disable them for sessions that stay idle long.
- **ACP:** when the client refuses `terminal/create`, the command runs locally. An unknown session is error -32002 and a refused prompt image is `invalid_argument`. `session/list` returns
  the agent's own sessions, 100 per page. A message over 128 MiB is refused, and a client that reads nothing for 5 minutes while output is backed up is disconnected.
- **ACP `session/close` and `session/delete` succeed for an unknown session**, and for one already closed or deleted: both answer `{}`. Every other request about an
  unknown session answers -32002.
- **Stopping `ish-server` takes longer:** Ctrl-C or `SIGTERM` (0.2.0 did not handle `SIGTERM`) lets open requests finish for up to 10 s, then closes the live
  sessions, for up to 25 s more. 0.2.0 dropped open connections at once. Give the service manager a stop timeout of at least 45 s.
- **The `ish` command has `ish code`** (0.2.0's had none). `--trajectory FILE` writes an ATIF v1.7 trajectory; each finished subagent also gets its own file,
  `FILE.subagents/<n>-<name>.json`, which the call's result refers to, and the finished trajectory embeds them all. `/undo` restores the session's checkpoint of
  the latest turn, files and conversation, with and without a git repository and after `--resume`; the branch, the stash and the commits a turn made stay as they are.
  0.2.0 kept its checkpoints under the private Git ref `refs/ish/undo/<session>`, which ish no longer reads or removes. To delete what is left of them in a repository:
  `git for-each-ref --format='delete %(refname)' refs/ish/undo/ | git update-ref --stdin`, and remove the `ish-undo-*` files in its Git folder.
- **ACP auth methods:** the `env_var:NAME` methods no longer send `type: "env_var"` or `vars`, which the protocol does not define: they are of the protocol's `agent` kind, with the
  variable in `_meta.ish.env`. `ish code` also offers a `terminal` method (to a client with `clientCapabilities.auth.terminal`), `auth/status`, `auth/status_update` and `logout`.
- **`ish code` sign-in and model choice:** new `ish code login`, `logout` and `status`; a stored key is used when no variable is set. ACP sessions have a `model` option
  (`--models` / `ISH_MODELS`).
- **The interactive session of `ish code`** is a client of a stored session, like an editor over ACP:
  - The conversation is stored (`sessions.db`, in `--config-dir` when it is given) and `ish code --resume ID` goes on with it; before, it ended with the process. Delete it with `session/delete` over ACP.
  - `/clear` starts a new session and leaves the old one stored; before, the messages were gone.
  - In `ask` mode the answer is read from the input also when that is not a terminal: the next piped line answers. Before, such a call was always refused. A call that has no preview is shown by its arguments; before, it was refused unseen.
  - The agent can ask a question and, with the new `--mode plan`, present a plan; both are answered at the prompt.
  - A turn that failed or was cancelled stays in the conversation as far as it came; before, a failed one was left out. `/undo` still takes it out.
  - A command refuses words after it that it does not take (`/status now`); before, they were ignored. `/clear`, `/help` and `/history` still ignore them.
  - Each turn starts with a new context store and `--planner` plan, so `/context` shows what a turn starts with.
  - The log of a background job is in ish's temporary folder for jobs, not beside the `--db` database.
- **A failed ACP `session/prompt`** has the turn's events that no update carried in `data.details.ext` of its error, as an answer has them in `_meta.ish.ext`.
- **ACP config options:** a free-text option of an agent, such as `model`, is a `select` of its suggested values and the current one with `_meta.ish.freeText`; `session/set_config_option`
  takes any other text for it too.
- **Session options `model` and `effort`:** they have the same names and values in `ish code`, SDK sessions and `ish-server`. Each `ConfigOption` has a `category` (`model`, `thought_level`) by which a
  client places it. A choice stored under the earlier name `reasoning_effort` is dropped when its session is loaded: choose `effort` again.
- **An agent's own functions work in sessions and servers.** Tools, workflows, subagents, `registered_tools`, `model_handler`, `policy_handler` and `on_event` serve every turn of
  `start_session`, `load_session`, `serve_acp` and `serve_http` as they serve `run`, for as long as the session or server is open; two sessions, or two calls of one turn, may run them at once.
  A policy handler sees a path as the model wrote it: a relative one is relative to the session's `cwd`. An `on_event` that raises ends the turn with `stream_handler_failed`, not the session.
  `persistence_hooks` cannot serve a session and is refused with `invalid_argument` (it was `invalid_request`). A function that prints to standard output breaks `serve_acp`, which speaks its protocol there.
- **A function of yours is read-only in a session only when you declare it so** (`read_only`), whatever its name. Mode `ask` asks before every other one and `readonly` does not offer it to the model. Before, a
  tool, also an MCP server's, that was named like a tool of ish that reads (`read`, `grep`, `fetch`, ...) counted as read-only.
- **`requires_approval` in a session:** the tool is asked for in every mode and at every call, with the answers `allow_once` and `reject_once` and no "always", and the turn goes on with the answer (a run ends with `approval_required`).
- **`AgentSessionOptions.interactive`:** with `False`, nobody answers permission requests: a call that needs permission is refused with a result that tells the model so. It is stored with the session; absent means `False`.
- **`load_session` takes the functions of the agent that loads.** A saved call to a tool that agent does not have gets a result saying that the tool is unknown. A session that is still live keeps the functions it was first
  opened with, whichever agent loads it again.
- **Python: `async` functions of a session** run on the event loop that opened it while that loop runs, and on a worker thread's own loop after it ended. A blocking call on the thread of that
  loop that cannot end before such a function has answered (`next()` with no event left, a `result()` or `close()` that waits for the turn) fails the function with `async_handler_in_sync_call` and does not hang,
  also when the function was already waiting: use the `_async` form there. A blocking call that can end without the function leaves it alone. The same holds in TypeScript for a function that answers with a promise.
- **`cwd` of a session is where its file tools and `bash` work.** Relative paths of `read`, `write`, `edit`, `ls`, `glob`, `grep` and `delete`, the start folder of `bash` and its `cwd` argument are relative to it; the sandbox's
  root stays the boundary. Before, an agent with a `Sandbox` worked in the root whatever `cwd` said. A `cwd` that does not exist, is a file or lies outside the root of one of the agent's sandboxes (`..` and links resolved) is
  refused when the session is started or loaded: `invalid_argument`, over ACP `invalid_params`. A relative `cwd` starts at the root.
- **A session whose folder is gone is loaded with another `cwd`.** `load_session(id, cwd=...)` (over HTTP the member `cwd` of `POST /api/sessions/{id}/load`, over ACP the `cwd` every `session/load` names) is checked as the one of
  `start_session` and saved with the session; a refused load changes nothing. A session that is live moves too: its next turns work there, its MCP servers start again there, and the other handles to it see the move.
  Without `cwd` the saved folder is used. A session imported from 0.2.0 has none: it works in the folder of the host that loads it.
- **A stored choice that no longer holds:** when a session is loaded and an option no longer takes the value the client chose, such as a model that is no longer configured, the option has its
  default again and a `config_changed` event says so; over ACP the answer of `session/load` also has the value now in force.
- **Trusted roots of the `ish` binary:** it trusts the system's root certificates (on Linux beside its built-in ones) and those `SSL_CERT_FILE` / `SSL_CERT_DIR` name (on Linux in place of the system's), so calls work behind a proxy with
  a private root. A model call with root certificates that cannot be used fails with a configuration error that names the variable. In Rust, `http_client_for`,
  `shared_http_client` and `TransportOptions::client` return a `Result`.
- **A session asks only when it is `interactive`** (off by default for an SDK or HTTP session, on for an ACP client): otherwise a call that would ask is refused, with `refused` `not_interactive` on its `tool_end`.
  The answers `allow_always` and `reject_always` are gone; a stored decision about an MCP tool becomes a rule of its session, any other is dropped, so such a call is asked about again.
- **Every call has one `tool_start` and one `tool_end`**, also one that was refused: `status` is then `failed` and `refused` says who or what refused it. `tool_start` is sent when the call begins, and `tool_end` when
  it and the calls before it in the model's reply have ended. A call that a cancel kept from beginning has neither. `permission_resolved` has `outcome`, the option
  that was chosen or the reason, and names the call; it has a `request_id` only when someone was asked.
- **ish deletes no stored session on its own:** a session stays until it is deleted, over ACP with `session/delete` or over HTTP with `DELETE /api/sessions/{id}?stored=true` where the server allows it, and the storage grows until then.
  An interactive `ish code` starts its session at the first prompt, or at the first command that needs one (such as `/status`), so opening and leaving it stores
  nothing; the `session_start` hooks and MCP servers of the settings files start then.
  A session closed for being idle can be loaded again.

## 1. Agent

| Before (0.2.0) | After (0.2.1) |
|---|---|
| `Agent.run(prompt: str, *, cancellation: Cancellation \| None = None, **overrides: Unpack[types._AgentRunRequestOptions]) -> AgentRunResponse` | `Agent.run(prompt: str, *, cancellation: Cancellation \| None = None, **overrides: Unpack[types._AgentRunRequestOptions]) -> AgentRunResponse` (the response carries `warnings: list[Warning]`, `stop_reason`, `background_jobs`) |
| `Agent.stream(prompt: str, *, cancellation=None, **overrides) -> AgentStream` | `Agent.stream(prompt: str, *, cancellation=None, **overrides) -> AgentStream` (the final result carries the same three fields) |
| — | `Agent.start_session(**options: Unpack[types.AgentSessionOptions]) -> AgentSession` |
| — | `Agent.load_session(session_id: str, *, cwd: str = "", mcp_servers: list[types.McpServerSpec] \| None = None) -> AgentSession` |
| — | `Agent.sessions(**options: Unpack[types._SessionListRequestOptions]) -> types.SessionListResponse` |
| — | `Agent.search_sessions(query: str, /, **options: Unpack[types._SessionSearchRequestOptions]) -> types.SessionSearchResponse` |
| — | `Agent.delete_session(session_id: str, /) -> types.SessionDeleteResponse` |
| — | `Agent.serve_acp(*, auth_env_names: list[str] \| None = None) -> None` (replaces `AcpServer`) |
| — | `Agent.serve_http(**options: Unpack[types.SessionHttpServerOptions]) -> AgentHttpServer` |
| `Agent(compaction_turn_threshold=..., context_compaction=..., auto_virtualize=..., virtualize_threshold=..., tombstone_observations=..., tombstone_threshold=..., context_offload=...)` | removed: `Agent(compaction=True, compaction_ceiling=...)` |
| — | `Agent(compaction: bool = True, compaction_ceiling: int \| None = None, finish_gate: bool = False, tool_toggles: types.ToolToggles \| None = None, preset: str \| None = None)` |
| `ModelConfig(temperature=...)` (a default) | `ModelConfig(temperature=...)` (no default; unset is sent as unset) |
| — | `ModelConfig(preserve_thinking=..., headers_timeout=..., idle_timeout=..., images=...)` |
| — | `ModelConfig(reasoning_display=...)`: `summarized` (default) or `omitted`; sent to Anthropic with thinking and to Gemini as `includeThoughts`, no effect on OpenAI |
| `types.ChatMessage.content: str \| None` | `types.ChatMessage.content: list[ContentPart] \| None` |
| `types.AgentRunResponse.warnings: list[str]` | `types.AgentRunResponse.warnings: list[Warning]` |
| `types.ModelUsage` (2 typed fields) | `types.ModelUsage` (11 typed fields: `prompt_tokens`, `cached_prompt_tokens`, `cache_write_tokens`, `completion_tokens`, `reasoning_tokens`, `total_tokens`, `latency_ms`, `provider`, `model`, `estimated_cost_usd`, `cost_rate_provenance`) |
| `errors.ApprovalRequiredDetails.history: list[Any]` | `errors.ApprovalRequiredDetails.history: list[ChatMessage]` |
| `StreamEvent` | `StreamEvent.attempt: int \| None` (token and reasoning chunks) |
| — | `stream_retry` event `{attempt, reason, status, delay_ms}`, `attempt` counted from 1 (the first retry is 2) |

## 2. Handle construction (all six SDKs)

| Language | 0.2.0 | 0.2.1 |
|---|---|---|
| Python | `DocumentIndex(source, **options)`; created at the first call | `DocumentIndex(source, **options)`; created, and raises, at construction |
| TypeScript | `new DocumentIndex(source, options?)` | `new DocumentIndex(source, options?: DocumentIndexOptions)`; throws at construction |
| Go | `&ish.DocumentIndex{Source: source}` | `ish.NewDocumentIndex(source, ish.DocumentIndexOptions{}) (*ish.DocumentIndex, error)` |
| Rust | `DocumentIndex::new(source).format_hint(..)` | `DocumentIndex::new(source, DocumentIndexOptions::new()) -> Result<DocumentIndex, Error>` |
| Java | `new DocumentIndex(source).withFormatHint(..)` | `new DocumentIndex(source, new DocumentIndexOptions())`; the handle has no `.with<Member>` setter |
| C# | `new DocumentIndex(source, formatHint: ..)` | `new DocumentIndex(source, formatHint: ..)`; throws `IshException` at construction |
| Handle with no members | `&ish.Metrics{}` / `Metrics::new()` / `new Metrics()` | `ish.NewMetrics()` / `Metrics::new() -> Result<Metrics, Error>` / `new Metrics()` |

The answer to an approval is always given: `ApprovalSession(persistence, snapshot_id, approved, **options)` takes `approved` as a required argument in all six SDKs, and `POST /resume/{id}` and `POST /v1/approvals/{id}` answer 400 when the body has no `approved`, `null`, or a member they do not know. In 0.2.0 a missing answer approved.

## 3. Types and errors

| Before (0.2.0) | After (0.2.1) |
|---|---|
| `types.ModelUsage` | the 11 fields of the Rust struct |
| `types.ChatMessage.content` | `list[types.ContentPart]`: `types.TextPart`, `types.ImagePart`, `types.ReasoningPart`, told apart by `type` |
| — | `types.Warning` (`code`, `message`), `types.StopReason` (`end_turn`, `empty_final`, `max_turns`, `length_error`, `refusal`, `cancelled`), `types.ToolToggles` (`ls`, `eval_code`, `delete`, `planner`, `subagents`, `skills`, `grep`, `glob`, `context`) |
| — | `types.AgentSessionOptions`, `types.McpServerSpec`, `types.ConfigOption`, `types.Job`, `types.SessionEndJobResponse`, `types.SessionHttpServerOptions`, `types.SessionHttpAddressResponse`, `types.CoreEvent` |
| `errors.AcpServer...` (ACP operations) | removed with `AcpServer` |
| — | `errors.ContextOverflowError` (`context_overflow`), `errors.JobNotFoundError` (`job_not_found`) |
| — | `errors.JobNotEndedError` (`job_not_ended`, details `job_id`), `errors.ChunkRefusedError` (`chunk_refused`, details `status`, `reason`) |
| — | `errors.StructuredOutputInvalidError` (`structured_output_invalid`, details `kind`, `message`) |
| `types.McpTransportCallToolResponse` (`text`) | `types.McpTransportCallToolResponse` (`text`, `parts: list[ContentPart]`), returned by `McpClient.call_tool` |
| — | `types.JobUsage` (`total`, `in_launching_run`), `types.UsageCounts` (`prompt_tokens`, `completion_tokens`, `reasoning_tokens`, `total_tokens`, `cost_usd`, `cost_estimate_complete`), `types.AsyncJob.usage` |
| `types.DelegationState` (`depth`, `max_depth`, `chain`) | adds `usage_scope` |
| `types.FleetSubagentRequest` (`job_id`, `prompt`) | adds `delegation: DelegationState` (required) |
| — | `types.RunSpent` (`turns`, `tool_calls`, `prompt_tokens`, `completion_tokens`, `reasoning_tokens`, `cost_usd`, `cost_estimate_complete`, `duration_ms`, `max_turns`, `max_total_tokens`, `max_cost_usd`): the `spent` member of `ApprovalRequiredDetails`, `AgentResumePlanResponse`, `AgentRunRequest` and the approval resume requests |
| `types.OperationTool` | adds `schema` (the JSON Schema of the tool's parameters) and `parameters` (the short form, such as `city: string, days: integer?`); give one of them, not both |
| `Tool(...)` | adds `result_parts_field` (the operation-result member holding content parts for the model) |

- **Java: `Cancellation.wait(...)` is `Cancellation.await(...)`**, with an overload that takes no argument. `wait` is a method of every Java object, so
  `cancellation.wait()` and `cancellation.wait(5)` resolved to `Object.wait` and threw. Change the call; the other five SDKs keep `wait`.

## 4. Removed

| Before (0.2.0) | After (0.2.1) |
|---|---|
| `AcpServer` and the `acp.*` operations | removed: `Agent.serve_acp()` and `AgentSession` |
| `Sandbox.grep` request member `query` | renamed `pattern` |
| `model.supports_temperature` | removed: Rust decides whether a temperature is sent |
| `compaction_turn_threshold`, `context_compaction`, `auto_virtualize`, `virtualize_threshold`, `tombstone_observations`, `tombstone_threshold`, `context_offload` | removed: `compaction`, `compaction_ceiling` |

## 5. Facades and runtime classes (generated)


### `AgentsMd`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `AgentsMd(**options: Unpack[types._AgentsMdCreateRequestOptions])` | `AgentsMd(**options: Unpack[types._AgentsMdCreateRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `AgentsMd.append(content: str, /) -> None` | `AgentsMd.append(content: str, /) -> None` | unchanged |
| `AgentsMd.append_pitfall(pitfall: str, /, **options: Unpack[types._AgentsMdAppendPitfallRequestOptions]) -> None` | `AgentsMd.append_pitfall(pitfall: str, /, **options: Unpack[types._AgentsMdAppendPitfallRequestOptions]) -> None` | unchanged |
| `AgentsMd.close() -> None` | `AgentsMd.close() -> None` | unchanged |
| `AgentsMd.load() -> str` | `AgentsMd.load() -> str` | unchanged |
| `AgentsMd.path -> str \| None` | `AgentsMd.path() -> str \| None` | now a method (was a property) |

### `Context`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `Context(**options: Unpack[types._ContextCreateRequestOptions])` | `Context(**options: Unpack[types._ContextCreateRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `Context.append(key: str, content: str, /, **options: Unpack[types._ContextAppendRequestOptions]) -> int` | `Context.append(key: str, content: str, /, **options: Unpack[types._ContextAppendRequestOptions]) -> int` | unchanged |
| `Context.check_storage_path(filename: str, /, **options: Unpack[types._ContextCheckStoragePathRequestOptions]) -> str` | `Context.check_storage_path(filename: str, /, **options: Unpack[types._ContextCheckStoragePathRequestOptions]) -> str` | unchanged |
| `Context.clear() -> None` | `Context.clear() -> None` | unchanged |
| `Context.close() -> None` | `Context.close() -> None` | unchanged |
| `Context.compare_document(key: str, queries: list[types.DocumentQuery], /, **options: Unpack[types._ContextDocumentCompareRequestOptions]) -> str` | `Context.compare_document(key: str, queries: list[types.DocumentQuery], /, **options: Unpack[types._ContextDocumentCompareRequestOptions]) -> str` | unchanged |
| `Context.delete(key: str, /, **options: Unpack[types._ContextDeleteRequestOptions]) -> types.ContextDeleteResponse` | `Context.delete(key: str, /, **options: Unpack[types._ContextDeleteRequestOptions]) -> types.ContextDeleteResponse` | unchanged |
| `Context.document_stats(key: str, /) -> types.ContextDocumentStatsResponse` | `Context.document_stats(key: str, /) -> types.ContextDocumentStatsResponse` | unchanged |
| `Context.get(key: str, /) -> types.ContextEntry \| None` | `Context.get(key: str, /) -> types.ContextEntry \| None` | unchanged |
| `Context.grep(key: str, pattern: str, /, **options: Unpack[types._ContextGrepRequestOptions]) -> list[types.GrepMatch]` | `Context.grep(key: str, pattern: str, /, **options: Unpack[types._ContextGrepRequestOptions]) -> list[types.GrepMatch]` | unchanged |
| `Context.has(key: str, /) -> bool` | `Context.has(key: str, /) -> bool` | unchanged |
| `Context.inspect_document(key: str, /) -> str` | `Context.inspect_document(key: str, /) -> str` | unchanged |
| `Context.list() -> list[types.ContextEntry]` | `Context.list() -> list[types.ContextEntry]` | unchanged |
| `Context.list_text() -> str` | `Context.list_text() -> str` | unchanged |
| `Context.patch(key: str, path: str, content: Any, /, **options: Unpack[types._ContextPatchRequestOptions]) -> int` | `Context.patch(key: str, path: str, content: Any, /, **options: Unpack[types._ContextPatchRequestOptions]) -> int` | unchanged |
| `Context.project(key: str, path: str, /) -> str` | `Context.project(key: str, path: str, /) -> str` | unchanged |
| `Context.prompt_text(**options: Unpack[types._ContextPromptRequestOptions]) -> str` | `Context.prompt_text(**options: Unpack[types._ContextPromptRequestOptions]) -> str` | unchanged |
| `Context.read_bytes(key: str, /, **options: Unpack[types._ContextReadBytesRequestOptions]) -> types.ByteSlice \| None` | `Context.read_bytes(key: str, /, **options: Unpack[types._ContextReadBytesRequestOptions]) -> types.ByteSlice \| None` | unchanged |
| `Context.read_document(key: str, /, **options: Unpack[types._ContextDocumentReadRequestOptions]) -> str` | `Context.read_document(key: str, /, **options: Unpack[types._ContextDocumentReadRequestOptions]) -> str` | unchanged |
| `Context.read_file(filename: str, /, **options: Unpack[types._ContextFileReadRequestOptions]) -> types.ContextFileReadResponse` | `Context.read_file(filename: str, /, **options: Unpack[types._ContextFileReadRequestOptions]) -> types.ContextFileReadResponse` | unchanged |
| `Context.read_lines(key: str, /, **options: Unpack[types._ContextReadLinesRequestOptions]) -> types.LineSlice \| None` | `Context.read_lines(key: str, /, **options: Unpack[types._ContextReadLinesRequestOptions]) -> types.LineSlice \| None` | unchanged |
| `Context.read_text(key: str, /, **options: Unpack[types._ContextReadFormattedRequestOptions]) -> str` | `Context.read_text(key: str, /, **options: Unpack[types._ContextReadFormattedRequestOptions]) -> str` | unchanged |
| `Context.replace_lines(key: str, replacement: str, /, **options: Unpack[types._ContextReplaceLinesRequestOptions]) -> int` | `Context.replace_lines(key: str, replacement: str, /, **options: Unpack[types._ContextReplaceLinesRequestOptions]) -> int` | unchanged |
| `Context.search_document(key: str, query: str, /, **options: Unpack[types._ContextDocumentSearchRequestOptions]) -> str` | `Context.search_document(key: str, query: str, /, **options: Unpack[types._ContextDocumentSearchRequestOptions]) -> str` | unchanged |
| `Context.search_text(key: str, query: str, /, **options: Unpack[types._ContextSearchFormattedRequestOptions]) -> str` | `Context.search_text(key: str, query: str, /, **options: Unpack[types._ContextSearchFormattedRequestOptions]) -> str` | unchanged |
| `Context.section(key: str, /, **options: Unpack[types._ContextSectionRequestOptions]) -> str` | `Context.section(key: str, /, **options: Unpack[types._ContextSectionRequestOptions]) -> str` | unchanged |
| `Context.sections(key: str, /) -> str` | `Context.sections(key: str, /) -> str` | unchanged |
| `Context.set(key: str, value: Any, /, **options: Unpack[types._ContextSetRequestOptions]) -> types.ContextSetResponse` | `Context.set(key: str, value: Any, /, **options: Unpack[types._ContextSetRequestOptions]) -> types.ContextSetResponse` | unchanged |
| `Context.storage_directory -> str \| None` | `Context.storage_directory() -> str \| None` | now a method (was a property): `storage_directory()` in every SDK |
| `Context.write_file(filename: str, content: str, /, **options: Unpack[types._ContextFileWriteRequestOptions]) -> types.ContextFileWriteResponse` | `Context.write_file(filename: str, content: str, /, **options: Unpack[types._ContextFileWriteRequestOptions]) -> types.ContextFileWriteResponse` | unchanged |

### `EventBus`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `EventBus(**options: Unpack[types._EventsCreateRequestOptions])` | `EventBus(**options: Unpack[types._EventsCreateRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `EventBus.callback_plan(topic: str, /) -> list[types.CallbackPlan]` | `EventBus.callback_plan(topic: str, /) -> list[types.CallbackPlan]` | unchanged |
| `EventBus.clear_history() -> None` | `EventBus.clear_history() -> None` | unchanged |
| `EventBus.close() -> None` | `EventBus.close() -> None` | unchanged |
| `EventBus.history() -> list[types.BusEvent]` | `EventBus.history() -> list[types.BusEvent]` | unchanged |
| `EventBus.inbox(agent: str, /, **options: Unpack[types._EventsInboxRequestOptions]) -> list[types.BusEvent]` | `EventBus.inbox(agent: str, /, **options: Unpack[types._EventsInboxRequestOptions]) -> list[types.BusEvent]` | unchanged |
| `EventBus.matches_topic(topic: str, pattern: str, /) -> bool` | `EventBus.matches_topic(topic: str, pattern: str, /) -> bool` | unchanged |
| `EventBus.poll(subscription: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._EventsPollRequestOptions]) -> types.EventsPollResponse` | `EventBus.poll(subscription: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._EventsPollRequestOptions]) -> types.EventsPollResponse` | unchanged |
| `EventBus.publish(topic: str, payload: Any, /, **options: Unpack[types._EventsPublishRequestOptions]) -> types.EventsPublishResponse` | `EventBus.publish(topic: str, payload: Any, /, **options: Unpack[types._EventsPublishRequestOptions]) -> types.EventsPublishResponse` | unchanged |
| `EventBus.publish_batch(events: list[types.EventDraft], /, **options: Unpack[types._EventsPublishBatchRequestOptions]) -> types.EventsPublishBatchResponse` | `EventBus.publish_batch(events: list[types.EventDraft], /, **options: Unpack[types._EventsPublishBatchRequestOptions]) -> types.EventsPublishBatchResponse` | unchanged |
| `EventBus.register_callback(callback_id: str, /, **options: Unpack[types._EventsCallbackRegisterRequestOptions]) -> str` | `EventBus.register_callback(callback_id: str, /, **options: Unpack[types._EventsCallbackRegisterRequestOptions]) -> str` | unchanged |
| `EventBus.subscribe(pattern: str, /) -> str` | `EventBus.subscribe(pattern: str, /) -> str` | unchanged |
| `EventBus.topic_grammar -> types.TopicGrammar \| None` | `EventBus.topic_grammar() -> types.TopicGrammar \| None` | now a method (was a property) |
| `EventBus.unregister_callback(registration_id: str, /) -> bool` | `EventBus.unregister_callback(registration_id: str, /) -> bool` | unchanged |
| `EventBus.unsubscribe(subscription: str, /) -> bool` | `EventBus.unsubscribe(subscription: str, /) -> bool` | unchanged |

### `McpClient`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `McpClient(**options: Unpack[types._McpTransportStartRequestOptions])` | `McpClient(**options: Unpack[types._McpTransportStartRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `McpClient.call_tool(name: str, /, **options: Unpack[types._McpTransportCallToolRequestOptions]) -> str` | `McpClient.call_tool(name: str, /, **options: Unpack[types._McpTransportCallToolRequestOptions]) -> types.McpTransportCallToolResponse` | returns a record (`text`, the tool's text as before; `parts`, its content in order, images included) instead of a string, in every SDK |
| `McpClient.close() -> None` | `McpClient.close() -> None` | unchanged |
| `McpClient.notify(method: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._McpTransportNotifyRequestOptions]) -> None` | `McpClient.notify(method: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._McpTransportNotifyRequestOptions]) -> None` | unchanged |
| `McpClient.prompt(name: str, /, **options: Unpack[types._McpTransportGetPromptRequestOptions]) -> Any` | `McpClient.prompt(name: str, /, **options: Unpack[types._McpTransportGetPromptRequestOptions]) -> Any` | unchanged |
| `McpClient.prompts() -> list[Any]` | `McpClient.prompts() -> list[Any]` | unchanged |
| `McpClient.read_resource(uri: str, /) -> Any` | `McpClient.read_resource(uri: str, /) -> Any` | unchanged |
| `McpClient.request(method: str, /, **options: Unpack[types._McpTransportRequestRequestOptions]) -> Any` | `McpClient.request(method: str, /, **options: Unpack[types._McpTransportRequestRequestOptions]) -> Any` | unchanged |
| `McpClient.resources() -> list[Any]` | `McpClient.resources() -> list[Any]` | unchanged |
| `McpClient.tools() -> list[Any]` | `McpClient.tools() -> list[Any]` | unchanged |
| `McpClient.transport -> types.McpTransportKind \| None` | `McpClient.transport() -> types.McpTransportKind \| None` | now a method (was a property) |

### `OtelExporter`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `OtelExporter(**options: Unpack[types._OtelExporterCreateRequestOptions])` | `OtelExporter(**options: Unpack[types._OtelExporterCreateRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `OtelExporter.close() -> None` | `OtelExporter.close() -> None` | unchanged |
| `OtelExporter.describe() -> types.OtelExporterDescribeResponse` | `OtelExporter.describe() -> types.OtelExporterDescribeResponse` | unchanged |
| `OtelExporter.disabled -> bool \| None` | `OtelExporter.disabled() -> bool \| None` | now a method (was a property) |
| `OtelExporter.endpoint -> str \| None` | `OtelExporter.endpoint() -> str \| None` | now a method (was a property) |
| `OtelExporter.export_to_memory -> bool \| None` | `OtelExporter.export_to_memory() -> bool \| None` | now a method (was a property) |
| `OtelExporter.exported_spans() -> types.OtelExporterSpansResponse` | `OtelExporter.exported_spans() -> types.OtelExporterSpansResponse` | unchanged |
| `OtelExporter.genai_enabled -> bool \| None` | `OtelExporter.genai_enabled() -> bool \| None` | now a method (was a property) |
| `OtelExporter.observer(**options: Unpack[types._OtelExporterObserverRequestOptions]) -> types.LifecycleObserver` | `OtelExporter.observer(**options: Unpack[types._OtelExporterObserverRequestOptions]) -> types.LifecycleObserver` | unchanged |
| `OtelExporter.preset -> str \| None` | `OtelExporter.preset() -> str \| None` | now a method (was a property) |
| `OtelExporter.service_name -> str \| None` | `OtelExporter.service_name() -> str \| None` | now a method (was a property) |
| `OtelExporter.trace_export_data -> str \| None` | `OtelExporter.trace_export_data() -> str \| None` | now a method (was a property) |

### `Persistence`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `Persistence(**options: Unpack[types._PersistenceCreateRequestOptions])` | `Persistence(**options: Unpack[types._PersistenceCreateRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `Persistence.await_durable_ack(seq: int, /, **options: Unpack[types._PersistenceAwaitDurableAckRequestOptions]) -> types.PersistenceAwaitDurableAckResponse` | `Persistence.await_durable_ack(seq: int, /, **options: Unpack[types._PersistenceAwaitDurableAckRequestOptions]) -> types.PersistenceAwaitDurableAckResponse` | unchanged |
| `Persistence.close() -> None` | `Persistence.close() -> None` | unchanged |
| `Persistence.db_path -> str \| None` | `Persistence.db_path() -> str \| None` | now a method (was a property) |
| `Persistence.finish_side_effect(intent_id: str, /, **options: Unpack[types._PersistenceSideEffectFinishRequestOptions]) -> None` | `Persistence.finish_side_effect(intent_id: str, /, **options: Unpack[types._PersistenceSideEffectFinishRequestOptions]) -> None` | unchanged |
| `Persistence.finish_trace(trace_id: str, /, **options: Unpack[types._PersistenceTraceFinishRequestOptions]) -> None` | `Persistence.finish_trace(trace_id: str, /, **options: Unpack[types._PersistenceTraceFinishRequestOptions]) -> None` | unchanged |
| `Persistence.flush() -> int` | `Persistence.flush() -> int` | unchanged |
| `Persistence.intent(intent_id: str, /) -> types.StoredSideEffectIntent \| None` | `Persistence.intent(intent_id: str, /) -> types.StoredSideEffectIntent \| None` | unchanged |
| `Persistence.intent_by_idempotency_key(idempotency_key: str, /) -> types.StoredSideEffectIntent \| None` | `Persistence.intent_by_idempotency_key(idempotency_key: str, /) -> types.StoredSideEffectIntent \| None` | unchanged |
| `Persistence.journal_mode() -> types.WalMode` | `Persistence.journal_mode() -> types.WalMode` | unchanged |
| `Persistence.prepare_side_effect(intent: Any, /) -> types.PersistenceSideEffectPrepareResponse` | `Persistence.prepare_side_effect(intent: Any, /) -> types.PersistenceSideEffectPrepareResponse` | unchanged |
| `Persistence.save_intent(intent: types.SideEffectIntent, /) -> int` | `Persistence.save_intent(intent: types.SideEffectIntent, /) -> int` | unchanged |
| `Persistence.save_session_message(session_id: str, /, **options: Unpack[types._PersistenceSessionSaveMessageRequestOptions]) -> None` | `Persistence.save_session_message(session_id: str, /, **options: Unpack[types._PersistenceSessionSaveMessageRequestOptions]) -> None` | unchanged |
| `Persistence.save_snapshot(snapshot_id: str, payload: Any, /, **options: Unpack[types._PersistenceSnapshotSaveRequestOptions]) -> None` | `Persistence.save_snapshot(snapshot_id: str, payload: Any, /, **options: Unpack[types._PersistenceSnapshotSaveRequestOptions]) -> None` | unchanged |
| `Persistence.save_span(span_id: str, trace_id: str, name: str, /, **options: Unpack[types._PersistenceSpanLogRequestOptions]) -> None` | `Persistence.save_span(span_id: str, trace_id: str, name: str, /, **options: Unpack[types._PersistenceSpanLogRequestOptions]) -> None` | unchanged |
| `Persistence.save_step(workflow_id: str, step_name: str, /, **options: Unpack[types._PersistenceStepSaveRequestOptions]) -> str` | `Persistence.save_step(workflow_id: str, step_name: str, /, **options: Unpack[types._PersistenceStepSaveRequestOptions]) -> str` | unchanged |
| `Persistence.session_messages(session_id: str, /) -> list[types.StoredMessage]` | `Persistence.session_messages(session_id: str, /) -> list[types.StoredMessage]` | unchanged |
| `Persistence.snapshot(snapshot_id: str, /) -> types.PersistenceSnapshotGetResponse` | `Persistence.snapshot(snapshot_id: str, /) -> types.PersistenceSnapshotGetResponse` | unchanged |
| `Persistence.spans(trace_id: str, /) -> list[types.Span]` | `Persistence.spans(trace_id: str, /) -> list[types.Span]` | unchanged |
| `Persistence.spans_by_trace() -> list[types.TraceSpans]` | `Persistence.spans_by_trace() -> list[types.TraceSpans]` | unchanged |
| `Persistence.start_trace(trace_id: str, /, **options: Unpack[types._PersistenceTraceStartRequestOptions]) -> None` | `Persistence.start_trace(trace_id: str, /, **options: Unpack[types._PersistenceTraceStartRequestOptions]) -> None` | unchanged |
| `Persistence.step(snapshot_id: str, /) -> types.StepRecord \| None` | `Persistence.step(snapshot_id: str, /) -> types.StepRecord \| None` | unchanged |
| `Persistence.step_result(workflow_id: str, step_name: str, /, **options: Unpack[types._PersistenceStepResultRequestOptions]) -> types.StepResultRecord \| None` | `Persistence.step_result(workflow_id: str, step_name: str, /, **options: Unpack[types._PersistenceStepResultRequestOptions]) -> types.StepResultRecord \| None` | unchanged |
| `Persistence.traces(**options: Unpack[types._PersistenceTraceListRequestOptions]) -> list[types.TraceSummary]` | `Persistence.traces(**options: Unpack[types._PersistenceTraceListRequestOptions]) -> list[types.TraceSummary]` | unchanged |
| `Persistence.update_intent_status(intent_id: str, status: types.SideEffectStatus, /, **options: Unpack[types._PersistenceIntentUpdateRequestOptions]) -> int` | `Persistence.update_intent_status(intent_id: str, status: types.SideEffectStatus, /, **options: Unpack[types._PersistenceIntentUpdateRequestOptions]) -> int` | unchanged |
| `Persistence.workflows(**options: Unpack[types._PersistenceWorkflowListRequestOptions]) -> list[types.WorkflowSummary]` | `Persistence.workflows(**options: Unpack[types._PersistenceWorkflowListRequestOptions]) -> list[types.WorkflowSummary]` | unchanged |
| — | `Persistence.warnings() -> list[types.Warning] \| None` | new: what opening the store could not do to keep its files readable by their owner only (`store_not_private`); empty when nothing went wrong |

### `Sandbox`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `Sandbox(**options: Unpack[types._SandboxCreateRequestOptions])` | `Sandbox(**options: Unpack[types._SandboxCreateRequestOptions])` | new options `container` (a container on this machine) and `backend` (a `SandboxBackend`); the constructor runs the creator and raises at construction |
| `Sandbox.assess_profile(profile: Any, capabilities: Any, /) -> types.SandboxAssessResponse` | `Sandbox.assess_profile(profile: Any, capabilities: Any, /) -> types.SandboxAssessResponse` | unchanged |
| `Sandbox.close() -> None` | `Sandbox.close() -> None` | unchanged |
| — | `Sandbox.close_warnings() -> list[types.Warning] \| None` | new: what closing the sandbox could not clean up (the `warnings` of `HandleCloseResponse`, such as a process it left running); None before the close and when there is none |
| `Sandbox.delete(path: str, /, **options: Unpack[types._SandboxDeleteRequestOptions]) -> str` | `Sandbox.delete(path: str, /, **options: Unpack[types._SandboxDeleteRequestOptions]) -> str` | unchanged |
| — | `Sandbox.download_files(paths: list[str], /, **options: Unpack[types._SandboxDownloadFilesRequestOptions]) -> list[types.SandboxFile]` | new: reads files out of the sandbox as bytes, one entry per path, each with its own `error` |
| `Sandbox.edit_file(path: str, target: str, /, **options: Unpack[types._SandboxEditFileRequestOptions]) -> str` | `Sandbox.edit_file(path: str, target: str, /, **options: Unpack[types._SandboxEditFileRequestOptions]) -> str` | unchanged |
| `Sandbox.execute(command: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._SandboxExecuteRequestOptions]) -> str` | `Sandbox.execute(command: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._SandboxExecuteRequestOptions]) -> str` | new option `session_id`: whose sandbox is meant when each session has one |
| `Sandbox.glob(**options: Unpack[types._SandboxGlobRequestOptions]) -> str` | `Sandbox.glob(**options: Unpack[types._SandboxGlobRequestOptions]) -> str` | unchanged |
| `Sandbox.grep(query: str, /, **options: Unpack[types._SandboxGrepRequestOptions]) -> str` | `Sandbox.grep(pattern: str, /, **options: Unpack[types._SandboxGrepRequestOptions]) -> str` | the parameter is named `pattern` |
| `Sandbox.kernel_isolation_backend -> str \| None` | `Sandbox.kernel_isolation_backend() -> str \| None` | now a method (was a property) |
| `Sandbox.list(**options: Unpack[types._SandboxLsRequestOptions]) -> str` | `Sandbox.list(**options: Unpack[types._SandboxLsRequestOptions]) -> str` | unchanged |
| `Sandbox.process_options(**options: Unpack[types._SandboxProcessOptionsRequestOptions]) -> types.SandboxProcessOptionsResponse` | `Sandbox.process_options(**options: Unpack[types._SandboxProcessOptionsRequestOptions]) -> types.SandboxProcessOptionsResponse` | unchanged |
| `Sandbox.process_output_text(**options: Unpack[types._SandboxProcessFormatRequestOptions]) -> types.SandboxProcessFormatResponse` | `Sandbox.process_output_text(**options: Unpack[types._SandboxProcessFormatRequestOptions]) -> types.SandboxProcessFormatResponse` | unchanged |
| `Sandbox.read_file(path: str, /, **options: Unpack[types._SandboxReadFileRequestOptions]) -> str` | `Sandbox.read_file(path: str, /, **options: Unpack[types._SandboxReadFileRequestOptions]) -> str` | unchanged |
| `Sandbox.resolve(path: str, /) -> str` | `Sandbox.resolve(path: str, /) -> str` | unchanged |
| `Sandbox.root_dir -> str \| None` | `Sandbox.root_dir() -> str \| None` | now a method (was a property); None for a container and an application's sandbox |
| `Sandbox.run_wasi_module(module: bytes, /, **options: Unpack[types._SandboxWasmExecuteRequestOptions]) -> types.SandboxWasmExecuteResponse` | `Sandbox.run_wasi_module(module: bytes, /, **options: Unpack[types._SandboxWasmExecuteRequestOptions]) -> types.SandboxWasmExecuteResponse` | unchanged |
| — | `Sandbox.upload_files(files: list[types.SandboxFile], /, **options: Unpack[types._SandboxUploadFilesRequestOptions]) -> list[types.SandboxFile]` | new: writes bytes into the sandbox, with the folders they lie in, one entry per file, each with its own `error` |
| — | `Sandbox.working_dir() -> str \| None` | new: where relative paths and commands start, inside the sandbox; of a folder of this machine the same as `root_dir()` |
| `Sandbox.write_file(path: str, content: str, /) -> str` | `Sandbox.write_file(path: str, content: str, /) -> str` | unchanged |

### `Scratchpad`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `Scratchpad(**options: Unpack[types._ScratchpadCreateRequestOptions])` | `Scratchpad(**options: Unpack[types._ScratchpadCreateRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `Scratchpad.close() -> None` | `Scratchpad.close() -> None` | unchanged |
| `Scratchpad.entries() -> types.ScratchpadExportResponse` | `Scratchpad.entries() -> types.ScratchpadExportResponse` | unchanged |
| `Scratchpad.get(key: str, /) -> types.ScratchpadGetResponse` | `Scratchpad.get(key: str, /) -> types.ScratchpadGetResponse` | unchanged |
| `Scratchpad.merge(entries: Any, /, **options: Unpack[types._ScratchpadMergeRequestOptions]) -> types.ScratchpadMergeResponse` | `Scratchpad.merge(entries: Any, /, **options: Unpack[types._ScratchpadMergeRequestOptions]) -> types.ScratchpadMergeResponse` | unchanged |
| `Scratchpad.node_id -> str \| None` | `Scratchpad.node_id() -> str \| None` | now a method (was a property) |
| `Scratchpad.set(key: str, value: Any, /, **options: Unpack[types._ScratchpadSetRequestOptions]) -> None` | `Scratchpad.set(key: str, value: Any, /, **options: Unpack[types._ScratchpadSetRequestOptions]) -> None` | unchanged |

### `AcpServer` (removed)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `AcpServer()` | — | removed: `Agent.serve_acp()` and `AgentSession` |
| `AcpServer.close() -> None` | — | removed with the class |
| `AcpServer.complete_turn(response: Any, /, **options: Unpack[types._AcpCompleteTurnRequestOptions]) -> types.AcpCompleteTurnResponse` | — | removed: the session runtime in Rust completes turns |
| `AcpServer.serve_rpc(request: str, tools: list[Tool], /, *, cancellation: Cancellation \| None=None) -> Any` | — | removed: `Agent.serve_acp()` serves ACP on stdin/stdout |
| `AcpServer.session_status(session_id: str, /) -> str \| None` | — | removed: `AgentSession` |

### `SandboxBackend` (new)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| — | `SandboxBackend(**options: Unpack[types._SandboxOpenBackendRequestOptions])` | new: a sandbox the application supplies; `execute`, `upload_files` and `download_files` are required, `close`, `working_dir` and `scope` are optional |
| — | `SandboxBackend.close() -> None` | new: closes the object; a `Sandbox` made with it keeps the functions until it is closed itself |

### `AgentSession` (new)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| — | `AgentSession.id` | new: the session id |
| — | `AgentSession.prompt` | new: `prompt(text)` returns an `AgentStream`; a prompt while a turn runs raises `turn_running` |
| — | `AgentSession.prompt_parts` | new: `prompt_parts(parts: list[ContentPart])` returns an `AgentStream` |
| — | `AgentSession.cancel` | new: cancels the running turn; the turn returns a result with `stop_reason` `cancelled` |
| — | `AgentSession.answer_permission` | new: `answer_permission(request_id, option_id)` |
| — | `AgentSession.set_mode` | new |
| — | `AgentSession.set_config` | new: returns the changed `ConfigOption` |
| — | `AgentSession.config` | new: the `ConfigOption`s of the session |
| — | `AgentSession.jobs` | new: the background jobs of the session (`list[JobInfo]`) |
| — | `AgentSession.end_job` | new: `end_job(job_id)` returns a `SessionEndJobResponse` (`job_id`, `exit_code`, `signal`) or raises `job_not_found` |
| — | `AgentSession.events` | new: `events(after_sequence=None)` returns a `SessionEventStream` |
| — | `AgentSession.answer_plan(request_id: str, decision: types.PlanDecision, /, **options: Unpack[types._SessionAnswerPlanRequestOptions]) -> types.PlanOutcome` | new: answer a presented plan: `approved`, `rejected` or `changes_requested` |
| — | `AgentSession.answer_question(request_id: str, /, **options: Unpack[types._SessionAnswerQuestionRequestOptions]) -> types.QuestionOutcome` | new: answer a question of the model with selected options, a text, or `declined` |
| — | `AgentSession.changes(**options: Unpack[types._SessionChangesRequestOptions]) -> types.SessionChangesResponse` | new: the files the session changed, all or since a checkpoint, with their diffs when `diff` is set |
| — | `AgentSession.checkpoints() -> types.SessionCheckpointsResponse` | new: the points of the conversation that can be gone back to |
| — | `AgentSession.clear_checkpoint_files(**options: Unpack[types._SessionClearCheckpointFilesRequestOptions]) -> types.SessionClearCheckpointFilesResponse` | new: delete the kept file contents of the checkpoints; the conversation stays |
| — | `AgentSession.compact(**options: Unpack[types._SessionCompactRequestOptions]) -> types.SessionCompactResponse` | new: shorten the conversation now, with optional instructions |
| — | `AgentSession.delete_queued(message_id: str, /) -> None` | new: take a waiting message out of the queue |
| — | `AgentSession.delete_rule(rule_id: str, /) -> None` | new: remove a permission rule by its id |
| — | `AgentSession.enqueue(parts: list[types.ContentPart], /, **options: Unpack[types._SessionEnqueueRequestOptions]) -> types.SessionEnqueueResponse` | new: send a message while a turn runs: `steer` at the next safe point, `queue` as the next turn |
| — | `AgentSession.fork(**options: Unpack[types._SessionForkRequestOptions]) -> AgentSession` | new: a new session with a copy of this one, whole or up to a checkpoint; files stay as they are |
| — | `AgentSession.history(**options: Unpack[types._SessionHistoryRequestOptions]) -> types.SessionHistoryResponse` | new: a page of the stored conversation, the newest first |
| — | `AgentSession.info() -> types.SessionInfoResponse` | new: title, mode, options, folders, usage, queue length and open requests of the session |
| — | `AgentSession.job_output(job_id: str, /, **options: Unpack[types._SessionJobOutputRequestOptions]) -> types.SessionJobOutputResponse` | new: a part of a background job's output |
| — | `AgentSession.preview_checkpoint(checkpoint_id: str, restore: types.RestoreScope, /, **options: Unpack[types._SessionPreviewCheckpointRequestOptions]) -> types.SessionPreviewCheckpointResponse` | new: what a restore of a checkpoint would do to each file |
| — | `AgentSession.queue() -> types.SessionQueueResponse` | new: the waiting messages, and whether the queue is held |
| — | `AgentSession.register_folder(path: str, /) -> types.SessionAddFolderResponse` | new: let the session work in one more folder |
| — | `AgentSession.restore_checkpoint(checkpoint_id: str, restore: types.RestoreScope, /, **options: Unpack[types._SessionRestoreCheckpointRequestOptions]) -> types.CheckpointRestored` | new: go back to a checkpoint: files, conversation, or both |
| — | `AgentSession.resume_queue() -> types.SessionResumeQueueResponse` | new: go on with a queue that is held |
| — | `AgentSession.rules() -> list[types.SessionRule]` | new: the permission rules that apply to the session |
| — | `AgentSession.set_title(title: str, /) -> str` | new: set the session's title |
| — | `AgentSession.set_trust(path: str, decision: types.TrustDecision, content_hash: str, /) -> types.SessionSetTrustResponse` | new: trust a folder's settings, or decline; `content_hash` is the one of what was shown |
| — | `AgentSession.trust() -> list[types.FolderTrust]` | new: each folder's trust and what its settings ask for |
| — | `AgentSession.unregister_folder(path: str, /) -> types.SessionRemoveFolderResponse` | new: take an added folder away again |
| — | `AgentSession.update_queued(message_id: str, /, **options: Unpack[types._SessionUpdateQueuedRequestOptions]) -> types.SessionUpdateQueuedResponse` | new: change the text, the delivery or the position of a waiting message |
| — | `AgentSession.trajectory` | new: `trajectory(path=None)` returns the session as an ATIF v1.7 trajectory and writes it to `path` when given |
| — | `AgentSession.close` | new: idempotent; a later call raises `handle_closed` |

### `AgentHttpServer` (new)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| — | `AgentHttpServer.address` | new: the bound address, a `SessionHttpAddressResponse` (`host`, `port`, `url`) |
| — | `AgentHttpServer.close` | new: stops the server; idempotent |

### `SessionEventStream` (new)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| — | `SessionEventStream.next` | new: the next `CoreEvent`, or none when the session closes (`next_async` is its async form) |
| — | `SessionEventStream.close` | new: iterates with `for` / `async for` (Go `Events() iter.Seq2[types.CoreEvent, error]`, or `Next()` / `NextAsync()`) and closes |

## 6. Operations (generated)

The operations 0.2.1 removes. Operations that 0.2.1 adds (the session and server operations behind `AgentSession`, `serve_acp` and `serve_http`) are internal: they are reached through the classes of section 5.

| Before (0.2.0) | After (0.2.1) |
|---|---|
| `acp_complete_turn` | removed: the ACP server class is gone |
| `acp_create` | removed |
| `acp_handle_rpc` | removed |
| `acp_session_status` | removed |
| `model_supports_temperature` | removed: Rust decides whether a temperature is sent |

## 7. Every other public declaration that is gone or changed

The declarations of the 0.2.0 API locks that 0.2.1 does not have in the same form, and that no row above names. `*` is any text. A name is written
once for all six languages (`get_x`, `X`, `withX`, `x_async` and `XWith` are the member `x`; `X()` is the constructor of `X`). Text with a space is a line of that language's
lock. `sdks/conformance/check_design_surface.py` compares the six locks with those of 0.2.0 and fails on a line that no row names.

`<handle>` stands for `A2aRouter`, `AgentsMd`, `AguiStream`, `ApprovalSession`, `BlobTable`, `Context`, `ControlPlaneServer`, `CycleDetector`, `DataPolicy`, `DocumentIndex`, `EventBus`, `Fleet`, `Graph`, `Guardrail`, `HttpServer`, `Mailbox`, `McpClient`, `McpServer`, `Memory`, `Metrics`, `ObjectTable`, `OtelExporter`, `Permissions`, `Persistence`, `Plan`, `Sandbox`, `Scratchpad`, `SecretMasker`, `Skills` and `Workflow`.

| Languages | Before (0.2.0) | After (0.2.1) |
|---|---|---|
| all | `Acp*`, `Acp*.*` | removed with the ACP operations: `Agent.serve_acp()` and `AgentSession` |
| Python, TypeScript | `HandlerOperation` | the value `acp.serve_rpc` is gone |
| TypeScript, C#, Java, Rust | `HandlerOperation.acp_serve_rpc` | removed |
| Go | `HandlerOperationAcpServeRpc` | removed |
| all | `ModelSupportsTemperature*`, `ModelSupportsTemperature*.*` | removed: Rust decides whether a temperature is sent |
| all | `Agent*.auto_virtualize`, `Agent*.virtualize_threshold`, `Agent*.tombstone_observations`, `Agent*.tombstone_threshold`, `Agent*.context_compaction`, `Agent*.compaction_turn_threshold`, `Agent*.context_offload` | removed from `Agent` and `AgentRunRequest`: `compaction` and `compaction_ceiling` |
| Python, C# | `Agent()` | the constructor has no parameters for the seven removed options; new ones are `spent`, `compaction`, `compaction_ceiling`, `tool_toggles`, `finish_gate` and `max_tool_result_chars` |
| C# | `Agent.run`, `Agent.stream` | the same parameters are gone and new; name the optional arguments, because the later ones have other positions |
| C# | `Sandbox.execute` | new optional parameter `sessionId` before the cancellation token of the async form: name the optional arguments |
| C# | `Tool()`, `AsyncTool()`, `HttpServer()`, `Sandbox()`, `Permissions()`, `ApprovalSession.settle`, `Decisions.decide` | new optional parameters, for most of them between the old ones: name the optional arguments (`HttpServer` has `maxConnections` after `requestTimeoutSeconds`, `Decisions.Decide` has `headersTimeout`, `idleTimeout`, `preserveThinking` and `images` after `connectTimeout`, `Tool` has `maxResultChars` and `resultPartsField`). Code compiled against 0.2.0 must be compiled again |
| Python | `Tool()` | new keyword arguments `max_result_chars` and `result_parts_field` |
| Python, TypeScript, C# | `Tool.function` | optional, and a `Tool` may be built without it (Java has a second constructor; Go could already leave it nil, Rust has `Tool::default()`): a `Tool` with an `operation` needs none. `AsyncTool` and `Subagent` still require one |
| Go, Rust | `Agent*.enable_circuit_breaker` | optional (`*bool`, `Option<bool>`), because the guard is on when it is not set |
| Go, Rust | `ModelDecideRequest.temperature` | optional (`*float64`, `Option<f64>`), so 0 can be told from unset |
| Go, Rust | `AgentRunRequest.artifact_barrier`, `AgentRunRequest.cost_rate_provenance`, `AgentRunRequest.guardrails`, `AgentRunRequest.pass_by_reference`, `AgentRunRequest.sanitize_literal_arguments`, `AgentRunRequest.skip_rust_deref`, `AgentRunRequest.sovereign`, `AgentRunRequest.speculative_draft_model`, `AgentRunRequest.web` | optional (a pointer, `Option<…>`): a run can now give `false` or an empty object over what the agent has; the Rust setters take what they took |
| Python | `SubagentDefinition.pass_by_reference` | `bool \| None`: unset, the subagent does as the agent that delegates |
| Go, Rust | `ContextAgentToolsRequest.blackboard_only`, `SandboxCreateRequest.network`, `SandboxExecuteRequest.kernel_isolation`, `SandboxExecuteRequest.network`, `SandboxExecuteRequest.process_sandbox`, `SandboxProcessExecuteRequest.kernel_isolation`, `SandboxProcessExecuteRequest.network`, `SubagentDefinition.pass_by_reference`, `WorkflowGraphConfigureRequest.compensate_on_failure` | optional (`*bool`, `Option<bool>`): `false` replaces what the context, sandbox, graph or delegating agent has; before it was left out, so one command could not be refused the network its sandbox has; at `Sandbox(...)` an explicit `network: false` now reaches Rust, which refuses it for a sandbox with a network |
| Go | `Sandbox.Network` | optional (`*bool`): an explicit `false` reaches Rust, which refuses it for a sandbox with a network |
| Rust | `Agent.context_host_entries`, `Agent.context_keys`, `Agent.context_projections`, `Agent.context_tools`, `Agent.expected_artifacts`, `Agent.host_warnings`, `Agent.inherited_source_data`, `Agent.initial_source_data`, `Agent.known_secrets`, `Agent.lifecycle_observers`, `Agent.mcp_servers`, `Agent.registered_tools`, `Agent.skill_paths`, `Agent.subagent_definitions`, `AgentRunRequest.context_host_entries`, `AgentRunRequest.context_keys`, `AgentRunRequest.context_projections`, `AgentRunRequest.context_tools`, `AgentRunRequest.expected_artifacts`, `AgentRunRequest.host_warnings`, `AgentRunRequest.inherited_source_data`, `AgentRunRequest.initial_source_data`, `AgentRunRequest.known_secrets`, `AgentRunRequest.lifecycle_observers`, `AgentRunRequest.mcp_clients`, `AgentRunRequest.mcp_servers`, `AgentRunRequest.registered_tools`, `AgentRunRequest.skill_paths`, `AgentRunRequest.subagent_definitions`, `ApprovalResumeHistoryRequest.actions`, `ApprovalResumeSessionSettleRequest.history`, `ApprovalResumeSettleRequest.history`, `DecisionQuestion.choices`, `DecisionQuestion.levels`, `EvalAssertRequest.expected_tool_calls`, `EvalAssertRequest.expected_tool_sequence`, `EvalCaseRequest.expected_tool_calls`, `EvalCaseRequest.expected_tool_sequence`, `EvalDiffRequest.after_cases`, `EvalDiffRequest.before_cases`, `EvalRunFinishRequest.captures`, `EvalRunFinishRequest.cases`, `EvalSuiteRequest.captures`, `McpTransportStartRequest.env`, `McpTransportStartRequest.headers`, `MetricsObserverRequest.entity_types`, `MetricsObserverRequest.events`, `Model.messages`, `Model.tools`, `ModelGenerateRequest.messages`, `ModelGenerateRequest.tools`, `OtelExporterObserverRequest.entity_types`, `OtelExporterObserverRequest.events`, `PersistenceOpenConnectorRequest.connector_methods`, `SecurityMaskerUnmaskNestedHostRequest.secret_input_paths`, `SecurityMaskerUnmaskNestedRequest.secret_input_paths`, `ToolNamesValidateRequest.names`, `ToolNamesValidateRequest.tools`, `WorkflowConditionBuildRequest.conditions` | optional (`Option<Vec<…>>`, `Option<BTreeMap<…>>`): an empty list or map means something other than a missing one, so it can now be given; the setters take what they took |
| Go, Rust | `Agent.cost_rate_provenance`, `AgentRunRequest.trace_context`, `ApprovalResumeSessionSettleRequest.action`, `ApprovalResumeSettleRequest.action`, `ApprovalSnapshotPrepareRequest.action`, `EvalDiffRequest.after_artifact`, `EvalDiffRequest.before_artifact`, `HostDescription.context`, `McpServerCompleteResultRequest.action`, `McpServerCompleteToolRequest.tool_error` | optional (a pointer, `Option<…>`): an object with a required member is left out until it is given, as in the other SDKs, instead of being sent empty |
| all | `HostStateRequireResponse` | removed: `host.state.require` always fails, so it has no result |
| Java | `HostStateRequireResponse()`, `HostStateRequireResponse.toString`, `HostStateRequireResponse.equals`, `HostStateRequireResponse.hashCode` | removed with the type |
| Rust | `fn ish.types.HostStateRequireResponse::new() -> types.HostStateRequireResponse` | removed with the type |
| Go | `func ops.HostStateRequire(request any) (types.HostStateRequireResponse, error)` | returns `any`: the operation has no result |
| Python, TypeScript, Go, C#, Rust | `SandboxCreateResponse.root_dir` | null for a sandbox that is no folder of this machine |
| Go | `Sandbox.GetRootDir` | returns `*string`: nil for a sandbox that is no folder of this machine |
| Rust | `Agent.context_host_entries`, `Agent.context_keys`, `Agent.context_projections`, `Agent.context_tools`, `Agent.expected_artifacts`, `Agent.host_warnings`, `Agent.inherited_source_data`, `Agent.initial_source_data`, `Agent.known_secrets`, `Agent.lifecycle_observers`, `Agent.mcp_servers`, `Agent.registered_tools`, `Agent.skill_paths`, `Agent.subagent_definitions`, `AgentRunRequest.context_host_entries`, `AgentRunRequest.context_keys`, `AgentRunRequest.context_projections`, `AgentRunRequest.context_tools`, `AgentRunRequest.expected_artifacts`, `AgentRunRequest.host_warnings`, `AgentRunRequest.inherited_source_data`, `AgentRunRequest.initial_source_data`, `AgentRunRequest.known_secrets`, `AgentRunRequest.lifecycle_observers`, `AgentRunRequest.mcp_servers`, `AgentRunRequest.registered_tools`, `AgentRunRequest.skill_paths`, `AgentRunRequest.subagent_definitions`, `ApprovalResumeHistoryRequest.actions`, `ApprovalResumeSessionSettleRequest.history`, `ApprovalResumeSettleRequest.history`, `DecisionQuestion.choices`, `DecisionQuestion.levels`, `EvalAssertRequest.expected_tool_calls`, `EvalAssertRequest.expected_tool_sequence`, `EvalCaseRequest.expected_tool_calls`, `EvalCaseRequest.expected_tool_sequence`, `EvalDiffRequest.after_cases`, `EvalDiffRequest.before_cases`, `EvalRunFinishRequest.captures`, `EvalRunFinishRequest.cases`, `EvalSuiteRequest.captures`, `McpTransportStartRequest.env`, `McpTransportStartRequest.headers`, `MetricsObserverRequest.entity_types`, `MetricsObserverRequest.events`, `Model.messages`, `Model.tools`, `ModelGenerateRequest.messages`, `ModelGenerateRequest.tools`, `OtelExporterObserverRequest.entity_types`, `OtelExporterObserverRequest.events`, `PersistenceOpenConnectorRequest.connector_methods`, `SecurityMaskerUnmaskNestedHostRequest.secret_input_paths`, `SecurityMaskerUnmaskNestedRequest.secret_input_paths`, `ToolNamesValidateRequest.names`, `ToolNamesValidateRequest.tools`, `WorkflowConditionBuildRequest.conditions` | optional (`Option<Vec<…>>`, `Option<BTreeMap<…>>`): an empty list or map means something other than a missing one, so it can now be given; the setters take what they took |
| Go | `SubagentDefinition.Tools` | a plain slice (was `*[]string`): nil is "not given", an empty slice is no tools |
| Python | `SubagentDefinition.tools` | `list[str]` (was `list[str] \| None`): leave the member out to inherit the tools |
| all | `AgentStreamResultResponse.warnings` | a list of `Warning` (`code`, `message`), like `AgentRunResponse.warnings` |
| all | `CancelledError()`, `InvalidArgumentError()`, `UnclassifiedError()` | the constructor takes the message and a details record: `CancelledDetails`, `InvalidArgumentDetails`, `UnclassifiedDetails`. `InvalidRequestError` is new and takes `InvalidRequestDetails` |
| Go, Rust | `CancelledError.details`, `InvalidArgumentError.details`, `UnclassifiedError.details` | the field has the type of the details record (was `map[string]any`, `serde_json::Map<String, Json>`) |
| TypeScript | `ApprovalRequiredDetails`, `ModelFailureDetails` | `ApprovalRequiredDetails.history` is `ChatMessage[]` and it has `spent`; `ModelFailureDetails` has `stop_reason`, `event` and `ext` |
| all | `SandboxGrepRequest.query` | `pattern` |
| Python, TypeScript, Go, C#, Rust | `Permissions.check_file_tool` | always returns a decision, so the result is no longer optional |
| Python, TypeScript, Go, C#, Rust | `PermissionsCheckFileToolResponse.decision` | always set |
| Python, TypeScript, Go, C#, Rust | `AgentResumePlanRequest.approved`, `ApprovalResumeBeginRequest.approved`, `ApprovalResumeSaveProgressRequest.approved`, `ApprovalResumeSessionBeginRequest.approved` | required: a missing answer no longer approves |
| Rust | `fn ish.types.AgentResumePlanRequest::new() -> types.AgentResumePlanRequest`, `fn ish.types.AgentSubagentRequireExecutorRequest::new() -> types.AgentSubagentRequireExecutorRequest`, `fn ish.types.ApprovalResumeBeginRequest::new() -> types.ApprovalResumeBeginRequest`, `fn ish.types.ApprovalResumeSaveProgressRequest::new() -> types.ApprovalResumeSaveProgressRequest`, `fn ish.types.ApprovalResumeSessionBeginRequest::new() -> types.ApprovalResumeSessionBeginRequest`, `fn ish.types.ExecutorSupport::new() -> types.ExecutorSupport`, `fn ish.types.HostModelArgument::new() -> types.HostModelArgument`, `fn ish.types.McpServerRegisterRequest::new() -> types.McpServerRegisterRequest`, `fn ish.types.ModelArgumentCheckRequest::new() -> types.ModelArgumentCheckRequest`, `fn ish.types.PersistenceSnapshotReconcileResumeRequest::new() -> types.PersistenceSnapshotReconcileResumeRequest`, `impl ish.types.AgentResumePlanRequest: Default`, `impl ish.types.AgentSubagentRequireExecutorRequest: Default`, `impl ish.types.ApprovalResumeBeginRequest: Default`, `impl ish.types.ApprovalResumeSaveProgressRequest: Default`, `impl ish.types.ApprovalResumeSessionBeginRequest: Default`, `impl ish.types.ExecutorSupport: Default`, `impl ish.types.HostModelArgument: Default`, `impl ish.types.McpServerRegisterRequest: Default`, `impl ish.types.ModelArgumentCheckRequest: Default`, `impl ish.types.PersistenceSnapshotReconcileResumeRequest: Default` | removed: a required yes or no has no value that stands for "not answered", so `new(..)` takes the required members (`ApprovalResumeSessionBeginRequest::new(persistence, snapshot_id, approved)`: a required object the host keeps is the caller's too), and there is no `Default` |
| Go | `SubagentTaskPrepareRequest.Executor` | `*ExecutorSupport` (was `ExecutorSupport`): nil is not given |
| Rust | `SubagentTaskPrepareRequest.executor` | optional (`Option<ExecutorSupport>`): an `ExecutorSupport` is built with its answers or is not there; the setter takes what it took |
| Python, TypeScript, C# | `ApprovalSession()` | takes `approved` as its third parameter; it is no option any more |
| Python | `_ApprovalResumeSessionBeginRequestOptions.approved` | removed: a parameter of `ApprovalSession` |
| Go | `ApprovalSession.approved` | a `bool`, always set |
| Go | `ApprovalResumeSaveProgressRequest.UnmarshalJSON` | removed: the type needs no decoder of its own |
| Go | `PermissionsCheckFileToolResponse.UnmarshalJSON` | removed: the type needs no decoder of its own |
| Python, C# | `Web.fetch_page` | takes a `cancellation`; in C# it is the second parameter |
| Python, TypeScript, C# | `AgentStream.next` | takes a cancellation |
| Python, C# | `Fleet.drain` | takes a cancellation; in C# it is the first parameter |
| Python, TypeScript | `HostOptionKind` | new value `model_config` |
| Python, TypeScript | `HostState` | new value `stopped` |
| Python, TypeScript | `HostSubject` | new value `event_loop` |
| Python | `AgentStream.__iter__`, `AgentStream.__aiter__` | annotated `Iterator[StreamEvent]` and `AsyncIterator[StreamEvent]` |
| Go | `AgentStream.events` | `iter.Seq2[types.StreamEvent, error]` |
| Java | `Cancellation.wait` | `Cancellation.await` |
| C# | `Classes.g/<handle>: public * { get; set; }*` | the members of a handle are read-only (`{ get; internal set; }`): pass them to the constructor |
| Java | `<handle>: public <handle> with*(*)`, `<handle>: public <handle>(*)` | the constructor takes the required members and then an options value (`<handle>Options`; `HttpServerOptionsInit` for `HttpServer`), which has the setters |
| Rust | `fn ish.<handle>::*(mut self, *) -> <handle>`, `fn ish.<handle>::new(*) -> <handle>`, `field ish.<handle>.*` | `<handle>::new(required..., options)` returns a `Result`; the setters and the public fields are on the options type |
| Rust | `AgentsMd.path`, `OtelExporter.*`, `Sandbox.root_dir`, `Scratchpad.node_id` | the readers `get_path`, `get_disabled`, `get_endpoint`, `get_export_to_memory`, `get_preset`, `get_service_name`, `get_trace_export_data`, `get_root_dir` and `get_node_id` are named without `get_`, now that the setters have left the handle |
| Rust | `EvalRun()` | removed: `Evaluation::prepare_run` returns an `EvalRun` |

The workspace crates below the SDKs are not in the API locks. None of these items was in 0.2.0; the table is for code that was built against 0.2.1
before its release.

| Rust item | Earlier | In 0.2.1 |
|---|---|---|
| `ish_engine::atif` | `ish_code::atif` | the trajectory writer, moved |
| `ish_caps::coding_tools::read_only_foreign_tools`, `ish_caps::coding_tools::declares_read_only` | public functions | removed: `ToolBackend::declared_read_only` |
| `ish_engine::presets::DeclaredTool`, `ish_engine::presets::read_only_external_tools` | a public struct and function | removed: `ToolBackend::declared_read_only` |
| `ish_engine::presets::Preset::parse` | returned a `Preset` | returns `Result<Preset, String>`: an unknown name is refused |
| `ish_models::images::omitted_note` | `(media_type, data_base64)` | a third parameter, `path: Option<&str>` |
| `ish_engine::session::SessionFactory::admit` | `(agent, mcp_servers)` | also takes the session's `cwd` and answers it resolved |
| `ish_engine::session::TurnAgent`, `ish_engine::session::TurnBuild`, `ish_engine::session::FnSessionFactory` | public structs | new public fields: `host`; `cancel`; `functions` and `folder` |
| `ish_engine::session::SessionHost::load_session_held`, `ish_engine::session::SessionHost::load_session_for_client` | no `cwd` | take the `cwd` to move the session to, or `None` |

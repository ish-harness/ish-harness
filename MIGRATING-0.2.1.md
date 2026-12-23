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

The summary lists every change. Section 2 shows the construction call of each language. Section 5 lists every method of each class that changes, and section 6 the operations that are removed. Async forms follow the blocking forms. Signatures below use Python spelling.

## Summary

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
- **Typed results:** `ModelUsage` types all 11 fields; `ChatMessage.content` is `list<ContentPart>` (text, image or reasoning parts); `warnings` is `list<Warning>` (`code`, `message`) and is also on `AgentResult`;
  `stop_reason` is one of `end_turn`, `empty_final`, `max_turns`, `length_error`, `refusal`, `cancelled`; `background_jobs` lists the job id, pid, command, started_at, state and exit code of the jobs a run left.
  `ApprovalRequiredDetails.history` is `list<ChatMessage>`.
- **A cancelled agent run returns a result** with `stop_reason` `cancelled` instead of raising (`Agent.run`, `Agent.stream`, `AgentSession.prompt`); `stream_cancelled` stays for every other cancellable operation. New error codes: `context_overflow`, `job_not_found`.
- **`Sandbox.grep`**: the request member `query` is `pattern`.
- **`AcpServer` is removed**; `Agent.serve_acp()` runs the ACP server on stdin/stdout, `Agent.serve_http(options)` serves the session API over HTTP, and `Agent.start_session` / `Agent.load_session` return
  an `AgentSession` (prompt, cancel, permissions, modes, config, jobs, `events()` returning a `SessionEventStream`). The top-level public names go from 54 to 56 (`AgentSession`, `AgentHttpServer` and
  `SessionEventStream` added, `AcpServer` removed).
- **`McpClient.call_tool` returns a record**, `types.McpTransportCallToolResponse` (`text`, the text it returned before; `parts`, the tool's content
  in order, images as image parts), instead of a string. A result the server marks `isError` fails the call. MCP `http` is Streamable HTTP
  (revision 2025-11-25); an MCP server spec with transport `sse` is refused with `invalid_request`.
- **Usage and budgets cover the whole run:** compaction summaries, failed attempts, subagents, host subagents and `Fleet` jobs that pass their
  `delegation` on (jobs until the launching run returns) count toward the run's totals and its `max_total_tokens` / `max_cost_usd`. New members
  `DelegationState.usage_scope`, `FleetSubagentRequest.delegation` (required), `AsyncJob.usage` (`JobUsage`: `total`, `in_launching_run`, each a
  `UsageCounts`). Under `max_cost_usd` a call without a price fails with `model_usage_error`.
- **Streams:** `StreamEvent.attempt` on token and reasoning chunks (1 for the first attempt); the new `stream_retry` event (a model reply asked again) carries the new
  attempt's number, counted from 1, so the first retry is 2. Closing or dropping an `AgentStream` cancels its run, and `result()` on a closed stream raises
  `stream_closed`. An error from a pull closes the stream in every SDK. In Go, `AgentStream.Events()` and `SessionEventStream.Events()` are
  `iter.Seq2[event, error]` (`for event, err := range stream.Events()`): a pull error comes once, with the zero event, and ends the loop.
  Generated tool-call ids are `call_` and 24 hex digits, unique in the run.
- **Handle lifetime:** a handle that is not closed is released when its SDK object is garbage-collected (dropped in Rust), and kept while a
  session, stream, eval run, fleet, server or call uses it (the internal operation `handle.release`). `close()` is unchanged.
- **New error codes:** `job_not_ended` (HTTP 409, JSON-RPC -32603; the session error table has eleven codes) and `chunk_refused` (a host model
  function's stream chunk was refused: `reason` `unknown_request`, `request_finished` or `invalid_text`).
- **HTTP servers refuse browser requests:** `Agent.serve_http` and `HttpServer` refuse a non-loopback `Host` on a loopback bind, a foreign `Origin`,
  `Sec-Fetch-Site` `cross-site` / `same-site` (403), and a body that is not `application/json` (415). `serve_http` serves at most 256 connections.
- **Redirects are not followed** by model providers or MCP servers over HTTP. A request that sends a credential would carry it to wherever the
  redirect points, so a provider `base_url` or an MCP server `url` that answers with a redirect (for example `http://` to `https://`, another host
  name, or `/mcp` to `/mcp/`) now fails with an error that names the status and says where the redirect goes ("the same URL with a trailing `/`",
  "the same URL over https", "another path on the same host", or the other host's `scheme://host:port`). Configure the URL it redirects to.
  An MCP server URL is sent exactly as given: a trailing `/` is no longer removed.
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
  on Windows, the profile and system folders and `PATHEXT`) without ish's provider credentials, plus the spec's own `env`, which wins. Anything else a
  server needs, such as a proxy or a CA bundle, goes in the spec's `env`. On Windows a command such as `npx` or `uvx` is found through `PATH` and
  `PATHEXT`, so `.cmd` and `.bat` launchers start.
- **C ABI 6.0.** The ABI major goes from 5 to 6: the entry points `ish_ffi_agent_run_completion` and `ish_ffi_agent_stream_completion` are
  removed (`ish_ffi_agent_run_completion_v2` and `ish_ffi_agent_stream_completion_v2` stay). An SDK and a native library of different majors
  are refused at load (`library_abi_mismatch`).
- **Evaluation run claims:** closing or releasing an `EvalRun` whose claim is in a host storage connector returns without waiting for the
  store: the claim is released after the call returned (`finish` with status `failed` or `cancelled` releases it before it returns). The next
  claim of that run in the same process takes it over, also when the release failed. A claim lasts 24 hours: after that, a claim left by a
  process that ended can be claimed again, and an evaluation run that takes longer can lose its run id to another claim. A claim left by
  0.2.0 has no end: release it with the operation `eval.run.release`, which also releases any other claim at once.
- **Packages:** the bundled Linux libraries use rustls with the system's root certificates and need glibc 2.28: OpenSSL configuration and FIPS
  mode no longer apply and TLS 1.0/1.1 are not supported. Java and Go extract the library to a per-user cache folder.

| Area | 0.2.0 | 0.2.1 |
|---|---|---|
| Handle construction | Lazy: created at the first call | Eager: created, and can fail, at construction |
| Go / Rust / Java construction | Struct literal / `Type::new()` builder / required parameters and `.with<Member>` setters | `NewType(required..., opts)` / `Type::new(required..., opts)` / `new Type(required..., TypeOptions)` |
| `Context.storage_directory` | Property (Python, TypeScript) | Method in all six SDKs |
| Context management options | Seven separate options | `compaction`, `compaction_ceiling` |
| Cancelled agent run | Raises `stream_cancelled` | Returns a result with `stop_reason` `cancelled` |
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

## 1. Agent

| Before (0.2.0) | After (0.2.1) |
|---|---|
| `Agent.run(prompt: str, *, cancellation: Cancellation \| None = None, **overrides: Unpack[types._AgentRunRequestOptions]) -> AgentRunResponse` | `Agent.run(prompt: str, *, cancellation: Cancellation \| None = None, **overrides: Unpack[types._AgentRunRequestOptions]) -> AgentRunResponse` (the response carries `warnings: list[Warning]`, `stop_reason`, `background_jobs`) |
| `Agent.stream(prompt: str, *, cancellation=None, **overrides) -> AgentStream` | `Agent.stream(prompt: str, *, cancellation=None, **overrides) -> AgentStream` (the final result carries the same three fields) |
| — | `Agent.start_session(**options: Unpack[types.AgentSessionOptions]) -> AgentSession` |
| — | `Agent.load_session(session_id: str, mcp_servers: list[types.McpServerSpec] \| None = None) -> AgentSession` |
| — | `Agent.serve_acp() -> None` (replaces `AcpServer`) |
| — | `Agent.serve_http(**options: Unpack[types.HttpServerOptions]) -> AgentHttpServer` |
| `Agent(compaction_turn_threshold=..., context_compaction=..., auto_virtualize=..., virtualize_threshold=..., tombstone_observations=..., tombstone_threshold=..., context_offload=...)` | removed: `Agent(compaction=True, compaction_ceiling=...)` |
| — | `Agent(compaction: bool = True, compaction_ceiling: int \| None = None, finish_gate: bool = False, tool_toggles: types.ToolToggles \| None = None, preset: str \| None = None)` |
| `ModelConfig(temperature=...)` (a default) | `ModelConfig(temperature=...)` (no default; unset is sent as unset) |
| — | `ModelConfig(preserve_thinking=..., headers_timeout=..., idle_timeout=..., images=...)` |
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

## 3. Types and errors

| Before (0.2.0) | After (0.2.1) |
|---|---|
| `types.ModelUsage` | the 11 fields of the Rust struct |
| `types.ChatMessage.content` | `list[types.ContentPart]`: `types.TextPart`, `types.ImagePart`, `types.ReasoningPart`, told apart by `type` |
| — | `types.Warning` (`code`, `message`), `types.StopReason` (`end_turn`, `empty_final`, `max_turns`, `length_error`, `refusal`, `cancelled`), `types.ToolToggles` (`ls`, `eval_code`, `delete`, `planner`, `subagents`, `skills`, `grep`, `glob`, `context`) |
| — | `types.AgentSessionOptions`, `types.McpServerSpec`, `types.ConfigOption`, `types.JobInfo`, `types.JobEnd`, `types.CoreEvent` |
| `errors.AcpServer...` (ACP operations) | removed with `AcpServer` |
| — | `errors.ContextOverflowError` (`context_overflow`), `errors.JobNotFoundError` (`job_not_found`) |
| — | `errors.JobNotEndedError` (`job_not_ended`, details `job_id`), `errors.ChunkRefusedError` (`chunk_refused`, details `status`, `reason`) |
| `types.McpTransportCallToolResponse` (`text`) | `types.McpTransportCallToolResponse` (`text`, `parts: list[ContentPart]`), returned by `McpClient.call_tool` |
| — | `types.JobUsage` (`total`, `in_launching_run`), `types.UsageCounts` (`prompt_tokens`, `completion_tokens`, `reasoning_tokens`, `total_tokens`, `cost_usd`, `cost_estimate_complete`), `types.AsyncJob.usage` |
| `types.DelegationState` (`depth`, `max_depth`, `chain`) | adds `usage_scope` |
| `types.FleetSubagentRequest` (`job_id`, `prompt`) | adds `delegation: DelegationState` (required) |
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

### `Sandbox`

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| `Sandbox(**options: Unpack[types._SandboxCreateRequestOptions])` | `Sandbox(**options: Unpack[types._SandboxCreateRequestOptions])` | unchanged signature; the constructor runs the creator and raises at construction |
| `Sandbox.assess_profile(profile: Any, capabilities: Any, /) -> types.SandboxAssessResponse` | `Sandbox.assess_profile(profile: Any, capabilities: Any, /) -> types.SandboxAssessResponse` | unchanged |
| `Sandbox.close() -> None` | `Sandbox.close() -> None` | unchanged |
| `Sandbox.delete(path: str, /, **options: Unpack[types._SandboxDeleteRequestOptions]) -> str` | `Sandbox.delete(path: str, /, **options: Unpack[types._SandboxDeleteRequestOptions]) -> str` | unchanged |
| `Sandbox.edit_file(path: str, target: str, /, **options: Unpack[types._SandboxEditFileRequestOptions]) -> str` | `Sandbox.edit_file(path: str, target: str, /, **options: Unpack[types._SandboxEditFileRequestOptions]) -> str` | unchanged |
| `Sandbox.execute(command: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._SandboxExecuteRequestOptions]) -> str` | `Sandbox.execute(command: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._SandboxExecuteRequestOptions]) -> str` | unchanged |
| `Sandbox.glob(**options: Unpack[types._SandboxGlobRequestOptions]) -> str` | `Sandbox.glob(**options: Unpack[types._SandboxGlobRequestOptions]) -> str` | unchanged |
| `Sandbox.grep(query: str, /, **options: Unpack[types._SandboxGrepRequestOptions]) -> str` | `Sandbox.grep(pattern: str, /, **options: Unpack[types._SandboxGrepRequestOptions]) -> str` | unchanged |
| `Sandbox.kernel_isolation_backend -> str \| None` | `Sandbox.kernel_isolation_backend() -> str \| None` | now a method (was a property) |
| `Sandbox.list(**options: Unpack[types._SandboxLsRequestOptions]) -> str` | `Sandbox.list(**options: Unpack[types._SandboxLsRequestOptions]) -> str` | unchanged |
| `Sandbox.process_options(**options: Unpack[types._SandboxProcessOptionsRequestOptions]) -> types.SandboxProcessOptionsResponse` | `Sandbox.process_options(**options: Unpack[types._SandboxProcessOptionsRequestOptions]) -> types.SandboxProcessOptionsResponse` | unchanged |
| `Sandbox.process_output_text(**options: Unpack[types._SandboxProcessFormatRequestOptions]) -> types.SandboxProcessFormatResponse` | `Sandbox.process_output_text(**options: Unpack[types._SandboxProcessFormatRequestOptions]) -> types.SandboxProcessFormatResponse` | unchanged |
| `Sandbox.read_file(path: str, /, **options: Unpack[types._SandboxReadFileRequestOptions]) -> str` | `Sandbox.read_file(path: str, /, **options: Unpack[types._SandboxReadFileRequestOptions]) -> str` | unchanged |
| `Sandbox.resolve(path: str, /) -> str` | `Sandbox.resolve(path: str, /) -> str` | unchanged |
| `Sandbox.root_dir -> str \| None` | `Sandbox.root_dir() -> str \| None` | now a method (was a property) |
| `Sandbox.run_wasi_module(module: bytes, /, **options: Unpack[types._SandboxWasmExecuteRequestOptions]) -> types.SandboxWasmExecuteResponse` | `Sandbox.run_wasi_module(module: bytes, /, **options: Unpack[types._SandboxWasmExecuteRequestOptions]) -> types.SandboxWasmExecuteResponse` | unchanged |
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

### `AgentSession` (new)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| — | `AgentSession.id` | new: the session id |
| — | `AgentSession.prompt` | new: `prompt(text)` returns an `AgentStream`; a prompt while a turn runs raises `invalid_request` |
| — | `AgentSession.prompt_parts` | new: `prompt_parts(parts: list[ContentPart])` returns an `AgentStream` |
| — | `AgentSession.cancel` | new: cancels the running turn; the turn returns a result with `stop_reason` `cancelled` |
| — | `AgentSession.answer_permission` | new: `answer_permission(request_id, option_id)` |
| — | `AgentSession.set_mode` | new |
| — | `AgentSession.set_config` | new: returns the changed `ConfigOption` |
| — | `AgentSession.config` | new: the `ConfigOption`s of the session |
| — | `AgentSession.jobs` | new: the background jobs of the session (`JobInfo`) |
| — | `AgentSession.end_job` | new: `end_job(job_id)` returns a `JobEnd` or raises `job_not_found` |
| — | `AgentSession.events` | new: `events(after_sequence=None)` returns a `SessionEventStream` |
| — | `AgentSession.close` | new: idempotent; a later call raises `handle_closed` |

### `AgentHttpServer` (new)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| — | `AgentHttpServer.address` | new: the bound address, as `HttpServer.address()` |
| — | `AgentHttpServer.close` | new: stops the server; idempotent |

### `SessionEventStream` (new)

| Before (0.2.0) | After (0.2.1) | Change |
|---|---|---|
| — | `SessionEventStream.next` | new: the next `CoreEvent`, or none when the session closes (`next_async` is its async form) |
| — | `SessionEventStream.close` | new: iterates with `for` / `async for` (Go `Next()` / `NextAsync()`) and closes |

## 6. Operations (generated)

The operations 0.2.1 removes. Operations that 0.2.1 adds (the session and server operations behind `AgentSession`, `serve_acp` and `serve_http`) are internal: they are reached through the classes of section 5.

| Before (0.2.0) | After (0.2.1) |
|---|---|
| `acp_complete_turn` | removed: the ACP server class is gone |
| `acp_create` | removed |
| `acp_handle_rpc` | removed |
| `acp_session_status` | removed |
| `model_supports_temperature` | removed: Rust decides whether a temperature is sent |

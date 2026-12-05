# Language bindings

`ish-core` is the shared implementation. Python binds it through PyO3;
TypeScript, C#, Java, and Go bind it through the C ABI. The ABI uses UTF-8 JSON
operations and opaque process-local handles. Language wrappers own value
conversion, ergonomic constructors, and host-language callbacks; portable
policy and state transitions stay in Rust.

CI builds the C shared library and exercises the ABI on Linux x86-64, Linux
ARM64 (AArch64), macOS ARM64, and Windows x86-64. Build locally with
`cargo build -p ish-core --release --locked`.
The shared library is written to `target/release`
(`libish_core.so`, `libish_core.dylib`, or `ish_core.dll`, depending on the
platform). Use the matching native library and `include/ish.h`; do not load a
library built for a different OS or CPU. Linux ARM64 containers use the
`aarch64-unknown-linux-gnu` build; the Rust shared library is architecture
specific even though the C ABI is the same.

[`examples/c/abi_smoke.c`](examples/c/abi_smoke.c) is a minimal dynamic-loading
client. It checks ABI major-version compatibility, retrieves the `agent.run`
schema through the Rust ABI, calls Rust SHA-256 and W3C trace-context operations,
validates success and error envelopes, and frees each response through ISH. CI
compiles and runs this client against each platform library.
On Linux, build and run it with:

```sh
cc -std=c11 -Wall -Wextra -Werror -I sdks/c/include \
  sdks/c/examples/c/abi_smoke.c -ldl -o target/release/ish_abi_smoke
target/release/ish_abi_smoke target/release/libish_core.so
```

## ABI contract

Include `include/ish.h`. `ish_ffi_abi_version()` returns `0x00010064` for ABI
1.100. The high 16 bits are the ABI major and the low 16 bits are the minor;
wrappers should reject an incompatible major. New operations and optional JSON
fields may be added within an ABI major. Call `ish_ffi_call(operation,
payload_json)` with NUL-terminated UTF-8 strings. A null payload pointer means
`{}`; any non-null input pointer must stay valid and NUL-terminated until the
call returns. Every response is a JSON envelope of the form
`{"ok":true,"data":...}` or `{"ok":false,"error":"..."}`; error responses
may also carry `code` and `details`. A non-null response is allocated by the
loaded ISH library and must be released exactly once with that same library's
`ish_ffi_free`. Do not call the host allocator's `free` on it. Handles are
opaque strings, valid only within that loaded library process, and should be
released with `handle.close`.

For incremental output, call `ish_ffi_agent_stream(payload, callback,
user_data)`. The callback receives one JSON `StreamEvent` at a time on the
calling thread; the event string is borrowed and must be copied before the
callback returns. The callback and its `user_data` must remain valid until the
call returns. Do not unwind or throw across the native callback boundary. The
call returns the same final `AgentResult` envelope as `agent.run`. A callback
must not re-enter the ISH library.

Use `ish_ffi_agent_stream_cancelable` for cancellation, or
`ish_ffi_agent_stream_with_policy_cancelable` when the run also uses host
authorization. Create a token with
`ish_ffi_cancellation_token_new`, pass it to the stream call, and call
`ish_ffi_cancellation_token_cancel` from another thread to request cancellation.
Keep the token allocated until the stream call returns, then release it with
`ish_ffi_cancellation_token_free`. Cancellation prevents subsequent model and
tool dispatch; a host callback already executing cannot be forcibly interrupted.

The `*_callbacks_v2` run and stream entry points combine policy decisions,
host tools, and lifecycle hooks in one Rust-owned invocation. Lifecycle callback
requests carry `{event, context, chunk}`; return status 0 with a serialized
`LifecycleContext` to apply edits, status 1 to leave it unchanged, and any other
status to fail the invocation. Model hooks may replace messages and assistant
content/tool calls; usage and provider accounting remain measured values. Tool
hooks may replace arguments before Rust re-applies secret handling and
guardrails, and may replace the output before Rust's output guardrails.

The ABI entry points are `ish_ffi_abi_version`, `ish_ffi_call`,
`ish_ffi_agent_stream`, `ish_ffi_agent_stream_cancelable`, the three
`ish_ffi_cancellation_token_*` functions, `ish_ffi_agent_run_with_policy`,
`ish_ffi_agent_stream_with_policy`,
`ish_ffi_agent_stream_with_policy_cancelable`,
`ish_ffi_agent_run_with_policy_decision` and its cancelable and streaming
variants,
`ish_ffi_agent_run_with_tools`, `ish_ffi_agent_stream_with_tools`,
`ish_ffi_agent_stream_with_tools_cancelable`, the combined policy-decision and
tool callback run/stream variants, and `ish_ffi_free`.
`ish_ffi_workflow_callback_step_run` executes one callback step while Rust
owns replay, approval, retry/backoff, elapsed timing, and terminal persistence.
`ish_ffi_persistence_open_connector` registers a host-owned storage backend as
a normal WAL persistence handle. The C ABI workflow execution function runs a validated durable control-flow
specification through that handle and invokes named host step
callbacks; callbacks may be called concurrently from Tokio worker threads.
The `ish_ffi_agent_{run,stream}_callbacks_v2` families (including cancelable
forms) combine lifecycle callbacks with policy decisions and host tools.
The policy callback receives a borrowed JSON object with `calling_agent`,
`source_tool`, `target_tool`, and `payload_length`; it returns 1 to allow, 0 to
deny, and any other value to fail closed. The callback and `user_data` must
remain valid for the duration of the call and be safe for concurrent
invocation. The callback must not unwind or re-enter ISH. Keep the library loaded while any
returned response pointer or process-local handle is still in use.
The additive `*_with_policy_decision` entry points accept a callback returning
JSON `bool` or a decision object with `allowed`, optional `reason`, and optional
`sanitized_payload`; Rust validates the decision and applies sanitized
replacements while resolving referenced data. The paired release callback
frees the JSON result after Rust copies it. Existing integer callbacks remain
supported for authorization-only integrations. Combined
`*_with_policy_decision_and_tools` entry points let a run use the same Rust
policy pipeline and host-language tool dispatch together.
Use `ish_ffi_agent_stream_with_policy` when both streaming events and host
authorization are needed; the stream and policy callbacks share the same
`user_data` pointer.

## Operations

The [machine-readable operation inventory](abi/operations.json) records the
current ABI version and accepted operation names. The
[operation schema catalog](../../crates/ish-core/schemas/operation-schemas.json)
is embedded in `ish-core` and retrievable through `abi.schema`; it currently
covers 219 of 372 operations, including approval-resume inspection and planning, evaluation
aggregation and quality gates, checkpoint/recovery operations, async-job and
mailbox leases, W3C trace-context propagation and parent-linked spans, prompt
assembly, structural document retrieval (`context.document.inspect`,
`context.document.search`, `context.document.compare`, `context.document.read`,
`context.document.stats`, `context.read_formatted`, `context.search_formatted`,
`context.list_formatted`), evaluation case validation, server checks, and the
bounded WASI module runner.
`abi.validate` asks the
Rust validator to check a payload against a published request schema; ordinary
calls retain their existing defaulting behavior. CI checks schema field reads
and ensures the catalog uses only validator-supported keywords. Coverage is
partial. When changing the dispatcher, update this reference and its count,
regenerate the operation inventory with
`python sdks/c/scripts/check_abi_manifest.py --write`, then run the checker
without `--write`.

Approval resume claims are revision-bound. `persistence.snapshot.get` returns
the current `revision`; pass that value to `persistence.snapshot.claim_resume`
with a unique claim token. A changed snapshot cannot be claimed from a stale
plan. While claimed, generic `persistence.snapshot.save` cannot replace the
snapshot. Persist the claimed result with `persistence.snapshot.save_claimed`,
passing the expected revision and claim token. After a crash, inspect
`persistence.snapshot.get_resume_claim` and use
`persistence.snapshot.reconcile_resume` only after confirming the old process
stopped and checking external effects. `resolution="retry"` also requires
`safe_to_retry=true`; `resolution="completed"` permanently consumes the
snapshot. These flags are caller attestations, not proof about the external
system.

For MCP catalog pagination, `mcp.client.catalog_page` extracts normalized
items and the opaque `nextCursor`. `mcp.client.catalog_continue` checks whether
the client may request another page, rejecting repeated cursors and requests
that would exceed the 64-page safety limit. This keeps cursor and limit rules
in Rust while host bindings perform their own asynchronous transport calls.

The Rust-owned `mcp.transport` client also provides stdio and HTTP connections,
tool/resource/prompt catalog access, requests, notifications, and explicit
close through opaque handles. Python, TypeScript, C#, Java, and Go expose typed
wrappers over these shared operations; server socket/event-loop adapters remain
host-language integrations.

### Agent execution

- `abi.schema`: return the full operation schema catalog, or pass `operation`
  to retrieve one published request/response schema.
- `abi.validate`: validate a payload against a published Rust-owned request
  schema. The response reports whether a schema exists, whether the payload is
  valid, and any path-specific errors; validation does not execute the operation.
- `agent.run`: Rust-owned model/tool loop. Model providers: `openai_chat`,
  `anthropic`, `gemini`, `openai_responses`. Tool declarations name another
  Rust JSON operation and may include `parameters`, `base_payload`,
  `requires_approval`, `secret_inputs`, `raw_handles`, and `exposed_to_model`.
  To resume after an approval response, pass its `details.action` in the next
  call's `approved_actions` array; each exact argument grant is consumed once.
  With a `persistence_handle`, optional `session_id` asks Rust to hydrate stored
  conversation messages and append new non-system messages after successful
  runs and streams. The same field is available through PyO3 `NativeRunner`.
  Portable `subagents` are recursive declarative child-agent definitions;
  Rust owns their `task` schema, tool allowlists, context scoping, recursion
  checks, and child-run lifecycle. Child tool names refer to tools declared on
  the parent request. This contract is also exposed by each language SDK.
- `agent.run` may include `guardrails.input`, `guardrails.tool_input`,
  `guardrails.tool_output`, and `guardrails.output` arrays of objects with
  `denied_commands` and `blocked_keywords`. Input checks run before model
  requests; tool input checks run before tool calls; tool output checks run
  before results enter model history; output checks run before assistant text
  is emitted. Stream token chunks are buffered until output checks pass.
  Invalid guardrail fields fail closed. Python `Agent(guardrails=...)` accepts
  the same JSON shape and uses the Rust checker after resolving host-owned
  values.
- `prompt.assemble`, `plan.create`, `plan.update`, `plan.markdown`.
- `cycle_detector.create|record|record_event|history`, `guardrail.create`,
  `guardrail.check`.
  `cycle_detector.record_event` accepts the full JSON payload and retains
  detected cycle records; `cycle_detector.record` remains the hash-only
  compatibility operation.
- `metrics.create|record_call|record_error|snapshot` stores interceptor
  counters and duration totals in Rust.
- `eval.assert`, `eval.case`, `eval.aggregate`, `eval.aggregate_by_tag`, `eval.suite`, and
  `eval.run.save|get|list`: required/forbidden tools, deterministic artifacts,
  and durable, replayable evaluation runs stored in the Rust SQLite logger.
  output substring or regex, optional JSON Schema validation for structured
  output, turn/token limits, per-case metrics, and suite totals. Structured
  output is parsed and validated by Rust using the shared ABI schema subset;
  unsupported keywords fail the case rather than being silently ignored.

### Workspace data plane

- `sandbox.wasm.execute` runs WASI Preview 1 modules in Rust with bounded memory, fuel, wall time, output, and explicit filesystem preopens; it has no inherited environment or network.
- `sandbox.create`, `sandbox.read_file`, `sandbox.write_file`,
  `sandbox.edit_file`, `sandbox.delete`, `sandbox.ls`, `sandbox.glob`,
  `sandbox.grep`, `sandbox.execute`, `sandbox.tools`. The latter returns the
  shared Rust descriptors used by each SDK's sandbox agent-tool helper.
- `web.fetch_page` and `web.tools` fetch HTTP(S) pages through Rust, extract
  readable text, limit requests to 15 seconds and 4 MiB of response data, and
  return 10,000 characters by default (up to 1,000,000 when requested).
- `context.check_storage_path`, `context.offload_output`.
- `context.compact_messages` applies the shared Rust history-compaction policy.
- `context.file.read|write` performs storage-root-checked artifact I/O in Rust.
- `context.create|set|get|has|delete|list|clear|prompt` stores JSON context in
  the shared Rust core; Python-only objects remain in Python's object table.
- `data.object.create|store|get|delete` and `data.blob.create|store|get|delete|metadata`.
  Payload bytes are JSON arrays of integers 0–255; `text` is a UTF-8 shortcut.
- `security.sanitize`, `security.check_domain`, and
  `security.masker.create|register|mask|unmask|revoke`.
- `permissions.create|check|remove` and `data_policy.create|check|sanitize`.

### Shared state, messaging

- Event routing, append-only event history, and unread inbox cursors live in
  Rust. `events.history`, `events.inbox`, and `events.clear_history` expose the
  same state to non-Python bindings; Python retains only callback registration
  and scheduling.
- `a2a.create|endpoint.register|endpoint.unregister|message.create|message.append|message.route|history|clear`
  stores A2A endpoint metadata, routing decisions, message identity, timestamps,
  correlation data, and bounded history in Rust. Host SDKs retain callback
  registration and callback invocation only.
- `mcp.client.request|notification|result|route_response|tools|catalog|catalog_page|catalog_continue|tool_text`
  and `mcp.server.dispatch|complete_tool|complete_result|error` share MCP
  JSON-RPC framing, protocol version handling, tool/resource/prompt dispatch,
  catalog normalization, and response shaping. Host runtimes invoke callbacks
  and own stdio/HTTP transports.
- `async_jobs.create|launch|get|list|update|complete|fail|cancel|reconcile` stores
  shared background job lifecycle and SQLite-backed recoverable state; host runtimes
  own task handles and reconcile interrupted work only after verifying external effects.

- `memory.create|store|get|search|clear` and `agents_md.create|load|append|append_pitfall`.
- `persistence.create`, `persistence.snapshot.save|get|claim_resume|save_claimed|finish_resume|reconcile_resume|get_resume_claim`,
  `persistence.trace.start|finish|list`, `persistence.span.log`,
  `persistence.span.list`,
  `persistence.step.save|get`, `persistence.workflow.steps|list`,
  `persistence.session.save_message|get_messages`,
  `persistence.intent.claim_irreversible|save|get|get_by_key|update`,
  `persistence.side_effect.prepare|resolve_status|finish`, `persistence.flush`.
  `persistence.intent.claim_irreversible` accepts a `CapabilityTier::Neither`
  intent and atomically claims it in SQLite before a host-language callback
  runs. It returns `claimed: true` for the first claimant or the stored result
  for an already completed intent; uncertain/in-flight claims return an error
  requiring reconciliation. After running the callback, store its JSON result
  with `persistence.intent.update` and status `Completed`.
  `persistence.side_effect.prepare`, `resolve_status`, and `finish` provide the
  shared Rust state machine for `StableIdempotency`, `StatusLookup`, and
  `Neither`. SDKs run host callbacks between these stages; Rust commits the
  decisions and callback outcomes before retry or recovery.
- `workflow.step_key`, `workflow.step_decision`, `workflow.retry_policy`,
  `workflow.approve`, and `workflow.run_step` use Rust-owned input-sensitive
  replay, approval state, retry/backoff policy, and SQLite snapshots.
- `skills.create|register|get|list|search|prompt|agent_tools|activate|active|deactivate|list_files|read_reference`
  and `skills.parse_markdown`.
- `bm25.create|add|search` and `scratchpad.create|set|get|export|merge`.
- `events.create|publish|publish_batch|subscribe|poll|unsubscribe`.
- `events.mailbox.create|send|pop|stats|delivery_gaps`.
- `events.durable_mailbox.open|send|pop|claim|ack|stats|close` provides a persistent FIFO
  mailbox backed by SQLite. Enqueue, claims, and acknowledgements are committed
  transactionally. `claim` leases a message until its bounded lease expires; a
  worker crash makes it available for reclamation, while `ack` deletes only the
  current lease. `pop` remains a destructive compatibility operation.
- `acp.create|handle_rpc|session_status`.
- `server.validate_bind|validate_request|route` applies shared bind, auth,
  body-size, and route planning. `server.response_plan` constructs normalized
  HTTP status/body responses. `server.stream_plan` returns shared streaming
  status and header values. `server.sse_frame|stream_record` encode SSE,
  keepalive, NDJSON records, and stream errors in the Rust core.

### Diagnostics, cleanup

- `crypto.sha256`, `crypto.info`, `env.fingerprint`, `env.verify`,
  `otel.project`, `otel.build_span`.
- `handle.close` releases process-local handles created by stateful operations.

Payload fields are read from the operation implementation in
`crates/ish-core/src/ffi.rs`; unknown operations return an error envelope.
The ABI does not expose Python objects. Host-language tools can use the
explicit `ish_tool_callback` contract; callbacks execute under Rust-owned
scheduling and must obey the documented lifetime and thread-safety rules.

`subagent.task.schema`, `subagent.task.normalize`, and `subagent.task.prepare`
share the canonical delegation tool contract. The preparation operation
selects related parent source data in stable input order and produces either a
shared-context reference note or a source-data prompt block. SDKs remain
responsible for invoking their configured child agent and adapting host-owned
blob virtualization.
`subagent.guard.check` applies the common cycle and maximum-depth decision to
an explicit delegation chain; language SDKs retain only async scope lifecycle.

## Complete operation name reference

This list contains all 372 operation names currently accepted by the Rust C ABI dispatcher.
- **a2a:** `a2a.clear`, `a2a.create`, `a2a.endpoint.register`, `a2a.endpoint.unregister`, `a2a.history`, `a2a.message.append`, `a2a.message.create`, `a2a.message.route`
- **abi:** `abi.schema`, `abi.validate`
- **acp:** `acp.complete_turn`, `acp.create`, `acp.handle_rpc`, `acp.session_status`
- **agent:** `agent.request.plan`, `agent.resume.plan`, `agent.run`
- **agents_md:** `agents_md.append`, `agents_md.append_pitfall`, `agents_md.create`, `agents_md.load`
- **agui:** `agui.event.sse`, `agui.event.validate`, `agui.stream.close`, `agui.stream.create`, `agui.stream.emit`, `agui.stream.receive`
- **approval:** `approval.resume.begin`, `approval.resume.finish`, `approval.resume.history`, `approval.resume.inspect`, `approval.resume.persist_reapproval`, `approval.resume.save_progress`, `approval.resume.settle`, `approval.snapshot.prepare`
- **async_job:** `async_job.format`, `async_job.tool_definitions`
- **async_jobs:** `async_jobs.callback_result`, `async_jobs.cancel`, `async_jobs.cancel_claimed`, `async_jobs.claim`, `async_jobs.complete`, `async_jobs.complete_claimed`, `async_jobs.create`, `async_jobs.fail`, `async_jobs.fail_claimed`, `async_jobs.get`, `async_jobs.launch`, `async_jobs.list`, `async_jobs.reconcile`, `async_jobs.release`, `async_jobs.renew`, `async_jobs.tool_action`, `async_jobs.update`, `async_jobs.update_claimed`
- **bm25:** `bm25.add`, `bm25.create`, `bm25.num_docs`, `bm25.search`, `bm25.tokenize`
- **context:** `context.agent_tools`, `context.append`, `context.blackboard.action`, `context.check_storage_path`, `context.clear`, `context.compact_messages`, `context.create`, `context.delete`, `context.document.compare`, `context.document.inspect`, `context.document.read`, `context.document.search`, `context.document.stats`, `context.file.read`, `context.file.write`, `context.format_host_entries`, `context.get`, `context.grep`, `context.has`, `context.list`, `context.list_formatted`, `context.offload_output`, `context.patch`, `context.project`, `context.prompt`, `context.prompt_projection`, `context.read_bytes`, `context.read_formatted`, `context.read_lines`, `context.replace_lines`, `context.search_formatted`, `context.section`, `context.sections`, `context.set`, `context.storage.create`, `context.tool_action`
- **crypto:** `crypto.info`, `crypto.sha256`
- **cycle_detector:** `cycle_detector.before_tool`, `cycle_detector.create`, `cycle_detector.history`, `cycle_detector.record`, `cycle_detector.record_event`
- **data:** `data.blob.cache_stats`, `data.blob.clear`, `data.blob.contains`, `data.blob.create`, `data.blob.delete`, `data.blob.get`, `data.blob.metadata`, `data.blob.path`, `data.blob.store`, `data.object.clear`, `data.object.contains`, `data.object.create`, `data.object.delete`, `data.object.get`, `data.object.get_str`, `data.object.len`, `data.object.store`
- **data_policy:** `data_policy.check`, `data_policy.create`, `data_policy.normalize_callback_result`, `data_policy.payload_length`, `data_policy.sanitize`
- **document_index:** `document_index.compare`, `document_index.create`, `document_index.inspect`, `document_index.read`, `document_index.search`, `document_index.stats`
- **env:** `env.fingerprint`, `env.verify`
- **eval:** `eval.aggregate`, `eval.aggregate_by_tag`, `eval.assert`, `eval.case`, `eval.case_id`, `eval.diff`, `eval.format_scoreboard`, `eval.normalize_concurrency`, `eval.parse_jsonl`, `eval.quality_gate`, `eval.replay_artifact`, `eval.run.claim`, `eval.run.finish`, `eval.run.get`, `eval.run.list`, `eval.run.prepare`, `eval.run.record_case`, `eval.run.release`, `eval.run.save`, `eval.run.save_claimed`, `eval.suite`, `eval.validate_cases`
- **events:** `events.agent_tools`, `events.callback.failure`, `events.callback.plan`, `events.callback.register`, `events.callback.unregister`, `events.clear_failures`, `events.clear_history`, `events.create`, `events.durable_mailbox.ack`, `events.durable_mailbox.claim`, `events.durable_mailbox.close`, `events.durable_mailbox.open`, `events.durable_mailbox.pop`, `events.durable_mailbox.send`, `events.durable_mailbox.stats`, `events.failures`, `events.history`, `events.inbox`, `events.mailbox.create`, `events.mailbox.delivery_gaps`, `events.mailbox.pop`, `events.mailbox.send`, `events.mailbox.stats`, `events.mailbox.telemetry_tags`, `events.matches_topic`, `events.poll`, `events.publish`, `events.publish_batch`, `events.record_failure`, `events.subscribe`, `events.tool_action`, `events.unsubscribe`
- **guardrail:** `guardrail.check`, `guardrail.create`
- **handle:** `handle.close`
- **id:** `id.generate`
- **mcp:** `mcp.client.catalog`, `mcp.client.catalog_continue`, `mcp.client.catalog_page`, `mcp.client.notification`, `mcp.client.request`, `mcp.client.result`, `mcp.client.route_response`, `mcp.client.tool_text`, `mcp.client.tools`, `mcp.server.complete_result`, `mcp.server.complete_tool`, `mcp.server.dispatch`, `mcp.server.error`, `mcp.transport.call`, `mcp.transport.close`, `mcp.transport.notify`, `mcp.transport.start_http`, `mcp.transport.start_stdio`
- **memory:** `memory.agent_tools`, `memory.clear`, `memory.create`, `memory.get`, `memory.prompt`, `memory.recall`, `memory.search`, `memory.store`
- **metrics:** `metrics.create`, `metrics.on_lifecycle`, `metrics.record_call`, `metrics.record_error`, `metrics.snapshot`
- **model:** `model.cacheable_text`, `model.cascade.normalize`, `model.decide`, `model.provider.normalize`, `model.supports_temperature`
- **otel:** `otel.build_span`, `otel.export_payload`, `otel.exporter.create`, `otel.exporter.on_lifecycle`, `otel.exporter.spans`, `otel.lifecycle_span`, `otel.project`, `otel.resolve_exporter`
- **permissions:** `permissions.check`, `permissions.check_file_tool`, `permissions.check_tool_call`, `permissions.create`, `permissions.explain_file_tool`, `permissions.remove`
- **persistence:** `persistence.await_durable_ack`, `persistence.create`, `persistence.flush`, `persistence.intent.claim_irreversible`, `persistence.intent.get`, `persistence.intent.get_by_key`, `persistence.intent.save`, `persistence.intent.update`, `persistence.plan_run_spans`, `persistence.ring_buffer_stats`, `persistence.session.get_messages`, `persistence.session.save_message`, `persistence.side_effect.finish`, `persistence.side_effect.prepare`, `persistence.side_effect.resolve_status`, `persistence.snapshot.claim_resume`, `persistence.snapshot.finish_resume`, `persistence.snapshot.get`, `persistence.snapshot.get_resume_claim`, `persistence.snapshot.reconcile_resume`, `persistence.snapshot.save`, `persistence.snapshot.save_claimed`, `persistence.span.list`, `persistence.span.log`, `persistence.step.get`, `persistence.step.save`, `persistence.telemetry`, `persistence.trace.finish`, `persistence.trace.list`, `persistence.trace.start`, `persistence.workflow.list`, `persistence.workflow.steps`
- **plan:** `plan.create`, `plan.markdown`, `plan.steps`, `plan.update`
- **prompt:** `prompt.assemble`
- **remote_agent:** `remote_agent.run`
- **runner:** `runner.checkpoint.get`, `runner.checkpoint.reconcile`
- **sandbox:** `sandbox.assess`, `sandbox.create`, `sandbox.delete`, `sandbox.edit_file`, `sandbox.eval_expression`, `sandbox.execute`, `sandbox.glob`, `sandbox.grep`, `sandbox.ls`, `sandbox.process.execute`, `sandbox.process.format`, `sandbox.process.options`, `sandbox.read_file`, `sandbox.tools`, `sandbox.wasm.execute`, `sandbox.write_file`
- **schema:** `schema.provider.normalize`
- **scratchpad:** `scratchpad.create`, `scratchpad.export`, `scratchpad.get`, `scratchpad.merge`, `scratchpad.normalize_entries`, `scratchpad.set`
- **security:** `security.check_domain`, `security.masker.create`, `security.masker.has`, `security.masker.info`, `security.masker.mask`, `security.masker.register`, `security.masker.register_capability`, `security.masker.resolve`, `security.masker.revoke`, `security.masker.unmask`, `security.masker.unmask_nested`, `security.masker.valid`, `security.sanitize`
- **server:** `server.json_body`, `server.notify_webhook`, `server.response_plan`, `server.route`, `server.sse_frame`, `server.stream_plan`, `server.stream_record`, `server.validate_bind`, `server.validate_request`
- **skills:** `skills.activate`, `skills.activate_stateless`, `skills.activation.format`, `skills.activation.transition`, `skills.active`, `skills.add_search_path`, `skills.agent_tools`, `skills.attach_prompt`, `skills.create`, `skills.deactivate`, `skills.get`, `skills.list`, `skills.list_files`, `skills.parse_markdown`, `skills.prompt`, `skills.read_reference`, `skills.register`, `skills.remove`, `skills.search`
- **sqlite:** `sqlite.dsn.parse`
- **statistics:** `statistics.percentiles`
- **subagent:** `subagent.guard.check`, `subagent.task.format_report`, `subagent.task.normalize`, `subagent.task.prepare`, `subagent.task.schema`, `subagent.task.virtualization_plan`, `subagent.task.virtualized_reference`
- **tool:** `tool.accepts_secret_path`
- **trace:** `trace.context.child`, `trace.context.format`, `trace.context.parse`
- **web:** `web.fetch_page`, `web.tools`
- **workflow:** `workflow.approve`, `workflow.callback_step.finish`, `workflow.callback_step.prepare`, `workflow.graph.validate`, `workflow.positions.create`, `workflow.positions.next`, `workflow.reconcile_claim`, `workflow.reject`, `workflow.retry_policy`, `workflow.run_step`, `workflow.step_decision`, `workflow.step_key`

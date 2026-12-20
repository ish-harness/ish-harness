# Required-member audit

Generated from the Rust handlers in `crates/ish-core/src` (paths below are relative to it unless they name another crate). Each row is one public method whose request had no required member besides `handle`. REQUIRE: the call does nothing useful or always fails without the members, so they become positional (rule 20). EITHER-OF: exactly one form must be given; the first is positional, the other stays a named option. NONE: every member is a genuine option.

| Method | Operation | Decision | Members (in order) | Evidence |
|---|---|---|---|---|
| `A2aRouter.append_message` | `a2a.message.append` | REQUIRE | message | ffi.rs:5830 passes `message` or Null to `validate_a2a_message` (an error when it is missing) |
| `A2aRouter.create_message` | `a2a.message.create` | REQUIRE | sender, recipient, payload | ffi.rs:5790-5795: sender and recipient default to `""` and payload to Null; `action` defaults to "query" and `correlation_id` is optional |
| `A2aRouter.history` | `a2a.history` | NONE | - | ffi.rs:5839-5841: filter and limit are optional; without them it returns the full history |
| `AcpServer.handle_rpc` | `acp.handle_rpc` | REQUIRE | request | ffi.rs:5867 `request` defaults to `""`, so it handles an empty JSON-RPC string |
| `AcpServer.session_status` | `acp.session_status` | REQUIRE | session_id | ffi.rs:5884 `session_id` defaults to `""` (status of no session) |
| `AguiStream.receive` | `agui.stream.receive` | NONE | - | ffi/agui.rs:163-164 timeout defaults to 0 |
| `HttpServer.stop` | `http_server.stop` | NONE | - | ffi/http_listener.rs:335 timeout has a default (close() uses it, :1261) |
| `AgentsMd.append` | `agents_md.append` | REQUIRE | content | ffi/context_memory.rs:1583 `content` defaults to `""` and is appended anyway |
| `AgentsMd.append_pitfall` | `agents_md.append_pitfall` | REQUIRE | pitfall | ffi/context_memory.rs:1593 `pitfall` defaults to `""`; `context` (:1594) is a real option |
| `ApprovalSession.finish` | `approval.resume.session.finish` | NONE | - | ffi/persistence_snapshots.rs:274-277 status defaults to "completed" |
| `ApprovalSession.inspect` | `approval.resume.session.inspect` | NONE | - | ffi/persistence_snapshots.rs:296-302 defaults: true, "warn", "." |
| `Fleet.drain` | `async_fleet.drain` | NONE | - | ffi/async_fleet.rs:635 defaults to `DEFAULT_DRAIN_SECONDS` |
| `BlobTable.store` | `data.blob.store` | EITHER-OF | bytes \| text (positional: bytes); mime_type and filename stay optional | ffi.rs:5156-5172: `bytes`, otherwise `text`, otherwise `""` (stores an empty blob) |
| `Mailbox.send` | `events.mailbox.send` | REQUIRE | topic, payload | ffi.rs:5325-5326: topic defaults to `""` and payload to Null; message_class defaults to BestEffortTelemetry |
| `Context.prompt` | `context.prompt` | NONE | - | ffi/context_memory.rs:683-686 include_context defaults to true; storage_dir is optional |
| `ControlPlaneServer.stop` | `control_plane.stop` | NONE | - | ffi/control_plane.rs:33 timeout_ms only |
| `CycleDetector.before_tool` | `cycle_detector.before_tool` | REQUIRE | tool_name, payload | ffi.rs:5630-5635: `tool_name` defaults to `""` and payload to Null (records a nameless call); `action` defaults to "raise" (:5636) |
| `DataPolicy.check` | `data_policy.check` | REQUIRE | source_tool, target_tool | ffi/permissions.rs:620-624 default `""`; ish-data-plane/src/guardrails.rs:458 returns false for an empty target, so the result is always "denied"; agent_name defaults to "agent" |
| `DataPolicy.check` | `data_policy.engine.check` | REQUIRE | source_tool, target_tool | ffi/host_ops.rs:340-341 default `""` (same always-false fallback); payload (:342) is only a length hint, so it stays optional |
| `DataPolicy.payload_length` | `data_policy.payload_length` | REQUIRE | payload | ffi/permissions.rs:628-630: Null becomes `""`, so the length is 0 |
| `DataPolicy.sanitize` | `data_policy.sanitize` | REQUIRE | payload | ffi/permissions.rs:641-645: Null becomes `""` |
| `DataPolicy.sanitize_nested` | `data_policy.sanitize_nested` | REQUIRE | value | ffi/permissions.rs:654 defaults to Null; opaque_paths is optional |
| `DataPolicy.sanitize` | `data_policy.engine.sanitize` | REQUIRE | payload | ffi/host_ops.rs:410 defaults to `""`; the parties default to "agent", "unknown", "*" (:415-417) |
| `DocumentIndex.read` | `document_index.read` | NONE | - | ffi/context_memory.rs:391-394: start_line defaults to 1, full to false, path is optional |
| `Mailbox.claim` | `events.durable_mailbox.claim` | NONE | - | ffi.rs:5459 `DEFAULT_LEASE_SECONDS` |
| `Workflow.decide_step` | `workflow.step_decision` | NONE | - | ffi/workflow.rs:117-125: no status means no stored record; input defaults to Null and requires_approval to false |
| `Workflow.retry_policy` | `workflow.retry_policy` | NONE | - | ffi/workflow.rs:131-142 defaults: 0, 0.5, 2.0 |
| `Workflow.validate_graph` | `workflow.graph.validate` | REQUIRE | graph | ffi/workflow.rs:106 without `graph` (and without a handle) it validates the whole args object as the graph |
| `Evaluation.aggregate` | `eval.aggregate` | REQUIRE | results | ffi/eval.rs:589-593 defaults to `[]` (aggregates nothing) |
| `Evaluation.assert_case` | `eval.assert` | REQUIRE | content | ffi/eval.rs:1246 content defaults to `""`; the rest are expectations or limits |
| `Evaluation.case_id` | `eval.case_id` | EITHER-OF | input \| id (positional: input) | ffi/eval.rs:387-395: a non-empty id is returned as is; otherwise the id is derived from input (default `""`) |
| `Evaluation.diff` | `eval.diff` | EITHER-OF | before_cases+after_cases \| before_artifact+after_artifact (positional: the cases pair) | ffi/eval.rs:737-761 errors unless one complete pair is given |
| `Evaluation.evaluate_case` | `eval.case` | EITHER-OF | case+agent_result (alias result) \| flat content (positional: case, agent_result) | ffi/eval.rs:406-409 structured mode; the flat fallback (~:520) defaults content to `""` |
| `Evaluation.finish_run` | `eval.run.finish` | EITHER-OF | run_handle \| cases+captures (positional: run_handle) | ffi/eval.rs:1093 run_handle mode; :1185-1186 otherwise errors "requires cases"/"requires captures"; status defaults to "completed" |
| `Evaluation.list_runs` | `eval.run.list` | NONE | - | ffi/eval.rs:1228 limit defaults to 100 |
| `Evaluation.record_run_case` | `eval.run.record_case` | REQUIRE | agent_result (assignment_id also when run_handle is set) | ffi/eval.rs:1002 errors "requires agent_result"; :1011 errors "requires assignment_id"; only start_timer=true bypasses both (:983) |
| `EventBus.inbox` | `events.inbox` | REQUIRE | agent | ffi/events.rs:446 agent defaults to `""` (no agent's inbox) |
| `EventBus.matches_topic` | `events.matches_topic` | REQUIRE | topic, pattern | ffi/events.rs:483-487: topic defaults to `""` and pattern to the subscribe-all default, so the test is trivial |
| `EventBus.poll` | `events.poll` | REQUIRE | subscription | ffi/events.rs:365-372: `""` gives "Invalid event subscription"; limit and wait_ms are options |
| `EventBus.publish` | `events.publish` | REQUIRE | topic (payload \| payload_text stays optional) | ffi/events.rs:299 topic defaults to `""`; payload defaults to "null" (:8) |
| `EventBus.subscribe` | `events.subscribe` | NONE | - | ffi/events.rs:348-351 pattern defaults to the subscribe-all pattern |
| `EventBus.unsubscribe` | `events.unsubscribe` | REQUIRE | subscription | ffi/events.rs:461-465 `""` removes nothing |
| `McpServer.configure` | `mcp.server.configure` | NONE | - | ffi/mcp.rs:529-536 a partial update; every field is optional |
| `McpServer.serve_stdio` | `mcp.server.serve_stdio` | NONE | - | ffi/host_ops.rs:119 handlers and line limit are options |
| `Metrics.observer` | `metrics.observer` | NONE | - | ffi/lifecycle.rs:172-176 events and entity_types are optional filters |
| `Metrics.record_call` | `metrics.record_call` | REQUIRE | entity_type | ffi.rs:5662-5665 entity_type defaults to `""`; duration_ms is optional |
| `Otel.observer` | `otel.exporter.observer` | NONE | - | ffi.rs:6404 leads to ffi/lifecycle.rs:172 (optional filters) |
| `ObjectTable.store` | `data.object.store` | EITHER-OF | bytes \| text (positional: bytes) | ffi.rs:5052-5064: bytes, otherwise text, otherwise `""` |
| `Permissions.check_tool_call` | `permissions.check_tool_call` | REQUIRE | tool_name, input_payload | ffi/permissions.rs:473-478: tool_name `""` is not a file tool and is allowed by default (:489); payload defaults to `{}`, leaving an empty target |
| `Permissions.explain` | `permissions.check` | REQUIRE | path | ffi/permissions.rs:449 path defaults to `""`; operation defaults to "read" (:445-448) |
| `Persistence.finish_trace` | `persistence.trace.finish` | REQUIRE | trace_id | ffi/persistence.rs:173 defaults to `""`; end_time and status have defaults |
| `Persistence.intent` | `persistence.intent.get` | REQUIRE | intent_id | ffi/persistence.rs:520 defaults to `""` |
| `Persistence.intent_by_idempotency_key` | `persistence.intent.get_by_key` | REQUIRE | idempotency_key | ffi/persistence.rs:530-533 defaults to `""` |
| `Persistence.session_messages` | `persistence.session.get_messages` | REQUIRE | session_id | ffi/persistence.rs:352 defaults to `""` |
| `Persistence.step` | `persistence.step.get` | REQUIRE | snapshot_id | ffi/persistence.rs:251-254 defaults to `""` |
| `Persistence.workflow_steps` | `persistence.workflow.steps` | REQUIRE | workflow_id | ffi/persistence.rs:267-270 defaults to `""` |
| `Persistence.list_traces` | `persistence.trace.list` | NONE | - | ffi/persistence.rs:190 limit defaults to 100 |
| `Persistence.list_workflows` | `persistence.workflow.list` | NONE | - | ffi/persistence.rs:281 limit defaults to 100 |
| `Persistence.save_session_message` | `persistence.session.save_message` | REQUIRE | session_id | ffi/persistence.rs:334 defaults to `""`; role defaults to "user" (:335); content may be null for tool-call messages (:330) |
| `Persistence.save_snapshot` | `persistence.snapshot.save` | REQUIRE | snapshot_id, payload (or payload_text) | ffi/persistence_snapshots.rs:418-421 id defaults to `""`; payload defaults to "null" (:21) |
| `Persistence.save_step` | `persistence.step.save` | REQUIRE | workflow_id, step_name | ffi/persistence.rs:205-212 use placeholder defaults "default" and "step"; snapshot_id is generated and status, input and output are options |
| `Persistence.start_trace` | `persistence.trace.start` | REQUIRE | trace_id | ffi/persistence.rs:151 defaults to `""`; agent_name defaults to "agent"; input_prompt and start_time are options |
| `Persistence.update_intent_status` | `persistence.intent.update` | REQUIRE | intent_id, status | ffi/persistence.rs:545 id defaults to `""`; status falls back to ManualReconciliationRequired (:546-555), and a status update without a status is meaningless |
| `Sandbox.process_output_text` | `sandbox.process.format` | NONE | - | ffi/sandbox_fs.rs:397-415: every field is a formatter input with a default |
| `Sandbox.glob` | `sandbox.glob` | NONE | - | ffi/sandbox_fs.rs:596-597 defaults: pattern "*", path "." |
| `Sandbox.list` | `sandbox.ls` | NONE | - | ffi/sandbox_fs.rs:590 path defaults to "." |
| `Sandbox.process_options` | `sandbox.process.options` | NONE | - | ffi/sandbox_fs.rs:362-375 all limits have defaults |
| `SecretMasker.has_token` | `security.masker.has` | REQUIRE | token | ffi/permissions.rs:725 defaults to `""` |
| `SecretMasker.is_valid_token` | `security.masker.valid` | REQUIRE | token | ffi/permissions.rs:734 defaults to `""` |
| `SecretMasker.mask` | `security.masker.mask` | REQUIRE | text | ffi/permissions.rs:787 defaults to `""`; provenance defaults to "unknown" |
| `SecretMasker.register` | `security.masker.register` | REQUIRE | secret | ffi/permissions.rs:743 defaults to `""` (registers an empty secret); provenance defaults to "system" |
| `SecretMasker.register_capability` | `security.masker.register_capability` | REQUIRE | secret | ffi/permissions.rs:765 defaults to `""`; the rest are scoping options with defaults ("*", [], no TTL) |
| `SecretMasker.resolve_secret_reference` | `security.masker.resolve` | REQUIRE | token | ffi/permissions.rs:823 defaults to `""`; principal, target and path default to "agent" and "*" |
| `SecretMasker.revoke_token` | `security.masker.revoke` | REQUIRE | token | ffi/permissions.rs:887 defaults to `""` |
| `SecretMasker.unmask_nested` | `security.masker.unmask_nested` | REQUIRE | value | ffi/permissions.rs:142 (unmask_nested_value) defaults to Null; the rest are policy options |
| `SecretMasker.unmask_nested_host` | `security.masker.unmask_nested_host` | REQUIRE | value | ffi/permissions.rs:142 defaults to Null; host_sanitize defaults to false (:861) |
| `SecretMasker.unmask_text` | `security.masker.unmask` | REQUIRE | text | ffi/permissions.rs:800 defaults to `""` |
| `Security.check_domain` | `security.check_domain` | REQUIRE | url, allowed_domains | ffi/permissions.rs:903-916: url defaults to `""`; with no allow-list and default_allow=false the answer is always "denied" |
| `Security.find_forged_secret` | `security.find_forged_secret` | REQUIRE | value | ffi/permissions.rs:661 defaults to Null |
| `Security.sanitize` | `security.sanitize` | REQUIRE | payload | ffi/permissions.rs:891 defaults to `""`; both mask flags default to true |
| `Skills.add_search_path` | `skills.add_search_path` | REQUIRE | path | ffi/context_memory.rs:1235 defaults to `""` |
| `Skills.attach_prompt` | `skills.attach_prompt` | REQUIRE | prompt, catalog_prompt | ffi.rs:5991-5999: an empty catalog_prompt returns the prompt unchanged and an empty prompt returns the block, so the call is a no-op without both |
| `Skills.activation_text` | `skills.activation.format` | REQUIRE | name, content | ffi/context_memory.rs:1432-1433 default to `""`; an empty content gives an empty block (:1449); the rest are options |
| `Skills.prompt_text` | `skills.prompt` | NONE | - | ffi/context_memory.rs:1308-1312 defaults: 40, "standard" |
| `Skills.list` | `skills.list` | NONE | - | ffi/context_memory.rs:1281 records is an opt-in flag |
| `Skills.list_files` | `skills.list_files` | REQUIRE | skill_dir | ffi/context_memory.rs:1664 defaults to `""`; subdir defaults to "references" |
| `Skills.parse_markdown` | `skills.parse_markdown` | REQUIRE | content | ffi/context_memory.rs:1692 defaults to `""` |
| `Skills.read_reference` | `skills.read_reference` | REQUIRE | skill_dir, skill_name, relative_path | ffi/context_memory.rs:1673-1678 all default to `""`, which leads to a file_not_found or permission_denied error |
| `Skills.register` | `skills.register` | REQUIRE | name, content | ffi/context_memory.rs:1212-1217 all default to `""` (registers a nameless, empty skill); description is a real option |
| `Skills.remove` | `skills.remove` | REQUIRE | name | ffi/context_memory.rs:1226 defaults to `""` |
| `Skills.search` | `skills.search` | REQUIRE | query | ffi/context_memory.rs:1293 defaults to `""`; limit defaults to 10 and records is a flag |
| `Graph.configure` | `workflow.graph.configure` | NONE | - | ffi/workflow_graph.rs:90-110 a partial update: absent fields keep their current values |
| `Graph.validate` | `workflow.graph.validate` | NONE | - (and `graph` must NOT be sent) | ffi/workflow.rs:93-96 errors "takes a graph or a handle, not both"; the handle method validates the draft (:98-99), so `graph` should be dropped from this request |

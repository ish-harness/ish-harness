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

Read "Upgrading from 0.2.0" first: what behaves differently, what happens to your data and how to go back. The summary then lists every change of the API. Section 2 shows the construction call of each language. Section 5 lists every method of each class that changes, and section 6 the operations that are removed. Section 7 names every other declaration of the six SDKs that is gone or changed. Async forms follow the blocking forms. Signatures below use Python spelling.

## Upgrading from 0.2.0

**Unset and empty values.** A zero value on a plain member (an empty text, `0`, `false`) is not sent and means "not set", so Rust applies its default (for example the configured default model: `model: ""`). This holds in every SDK for an empty text. A value read from the environment that must be present is checked before the configuration is built: an empty one is left out, not refused. Where the empty value is valid with another meaning, or leaving it out would permit more than the caller asked (an empty allow list, an empty token, an empty folder of a sandbox), the member is not plain: a pointer in Go (`new("")`), an `Option` in Rust, and sent as given in every SDK. An empty value of such a member that Rust used to never see is now read or refused by Rust.

**A value of the wrong type.** A caller's value of another type than the operation declares is refused with `invalid_type`, at any depth: `allowed_domains[1] must be a string`. Before, 0.2.0 left some of them out of a list or read the default in their place, among them entries of a guardrail's `denied_commands` and `blocked_keywords`, which then blocked less, and a `bm25` or sanitize setting. Where an operation already refused such a value with `invalid_argument`, the code is now `invalid_type`. A whole number written as a float (`5.0`) is read as the integer where an integer is declared.

**The codes that change.** For a value of the wrong type these now answer `invalid_type`: a member of `model_config`, a `*_handle` of a run, `data_plane_policy` and its members, tool descriptor members (`tool.execution_metadata.normalize` too), `permissions.check_tool_call`'s `input_payload`, the handles of `agent.request.compose`, and an evaluation case's `expected` and its members (before: `invalid_argument` or `unclassified_error`). A model configuration value of the right type that is not accepted, such as `timeout: -1`, is `invalid_argument` (before: `unclassified_error`). No refusal repeats the value.

**More values that are refused.** With `invalid_type`: a `model_config` or a `workflows` entry that is no object, the tool members `operation`, `base_payload`, `arguments_field`, `result_text_field`, `result_parts_field`, `max_result_chars`, `entity_type`, `inputSchema` and `output_schema`, a `host_persistence` or its `hooks`, the models and children of sub-agent definitions, `context_host_entries`, and the options of `agent.options.validate`, which now refuses what a run refuses by its form (except the members of `model_config`: the options do not say whether a model handler of yours serves them, so only the run checks them). A keyword of a `structured_output_schema` that cannot be read (`required: "name"`, `maxLength: "3"`) is a structured-output configuration error.

**An evaluated answer is a record.** The `agent_result` of an evaluation (`evaluate_case`, `record_case`) is the run's result: an object with `content` and, as far as you have them, `history`, `total_tokens`, `total_cost_usd`, `duration_ms`, `cancelled` and `execution_error`. A value of another kind, a bare text included, is `invalid_type`. 0.2.0 read a text as an empty answer, so the case failed whatever the text said: write `{"content": text}`.

**Schemas from a generator.** A `structured_output_schema` may carry `x-` keywords, `$comment`, `discriminator`, `contentEncoding` and `contentMediaType`: they only annotate, and no reply is checked against them (before: refused). A whole number may be written `5.0`, and `exclusiveMinimum` and `exclusiveMaximum` may be booleans. Any other keyword that a reply would not be checked against (`not`, `if`, `prefixItems`) is still refused.

**A caller's mistake has a code.** A wrong value or a missing argument is `invalid_argument`, and a wrong type is `invalid_type` (before: `unclassified_error` for many of them). Among them: an id that names no open handle, a `timeout` or `timeout_seconds` that is not above zero, an unknown `host_persistence` hook, a duplicate tool or sub-agent name, a `context_window_tokens` below 4, a custom mask pattern that is no regular expression, a `run_id` of the wrong form, an id of a job, checkpoint, approval snapshot or side-effect intent that the store does not have, and an evaluation case or artifact that is not valid. A member `delegation` does not have is refused, and a wrong member is `invalid_delegation` naming it. `agent.options.validate` refuses a `delegation`, a `structured_output_schema` and a `host_persistence` as the run does (before: it answered valid).

**What the run's own model is refused for is `invalid_argument`.** In `model_config` (a cascade member too), an unknown `provider`, a `connect_timeout`, `headers_timeout`, `idle_timeout`, `retry_backoff_base` or `retry_backoff_max` that is not above zero, and an `sse_max_line_bytes` of 0 were `unclassified_error` in 0.2.0. A `context_window_tokens` below 4 and a `reasoning_effort` that an `anthropic` or `gemini` model does not take were not refused by 0.2.0. All are now `invalid_argument` in `agent.run`, its stream, `agent.configuration`, `model.generate` and the turn of a session. A session turn answers `invalid_argument` also for `max_output_tokens` of 0, a `timeout` not above zero, a negative `retry_attempts` and a `reasoning_display` other than `summarized` or `omitted`. `agent.options.validate` does not read the members of `model_config`, and `agent.host_runner.prepare` leaves a provider Rust does not run to the host.

**What cannot be decoded.** A decode error is `invalid_argument` only for what the call was given; stored data that does not decode, such as a saved approval snapshot, is `unclassified_error` (before: `invalid_argument`).

**A refused path is `permission_denied`.** `sandbox.resolve` and the context storage operations answer a path that leaves their folder as the other file operations do (before: `unclassified_error`).

**The code `guardrail_configuration` is gone**, with `GuardrailConfigurationError` in every SDK: nothing answers it. A `speculative_draft_model` that is not accepted is `invalid_argument` (before: `guardrail_configuration`). A run refuses a value of the wrong type in `guardrails` (`{"input": 5}`) as `invalid_type`, as at every other member: `guardrails.input must be an array` (before: `guardrail_configuration`). `session.start` refuses them the same way. A key of a structured output that `patternProperties` matches is checked against that pattern and not against `additionalProperties` as well.

**A quoted secret ends at its own quote.** The value after `password=`, `token:` and the like is masked up to the first quote of the kind that opened it that is not escaped (before: up to any quote, so a value that held one was shown from there on). The guardrails' secret masking does the same for a password (before: up to the first space or quote), finds a password or an API key in a JSON member, and keeps the closing quote it used to remove: `password="[REDACTED_PASSWORD]"`. Text between an opening such as `token="` and the next quote of its kind counts as the value, so a piece of source code can be masked there, and a command that never closes the quote can stop appearing live after 64 KiB (its final result is complete).

**A misspelled member of `model_config`.** A plain `model_config` with a key that `ModelConfig` does not have (`{"modle": 1}`) is refused with `invalid_argument`, `unknown option 'modle'; options are [...]`, where the configuration is read: a run or stream, a sub-agent, a draft model, a cascade member, a session, `Model.generate` and an agent's configuration. Before, it was ignored. `model` is still read as `name`, and the options of a host model provider are its own. A member you want carried that this version does not list goes under `extra`.

**`extra` of `model_config` reaches the provider.** The members of `extra` are written into the body of every request of a built-in provider (OpenAI chat and Responses, Anthropic, Gemini), as given: runs and streams, sub-agents, draft models, cascade members, sessions and `Model.generate`. Before, the built-in providers ignored them, so a value that was taken can now be refused or sent; a host model provider got them among its options, as it still does. An endpoint that accepts only known fields answers 400 to one it does not know.

Refused with `invalid_argument`:

- a key that names a member of `ModelConfig`, or `model`, `host` or `extra`, or that `extra_body` sets too;
- a field the provider writes, on every request or only on some. OpenAI chat: `messages`, `stream`, `max_tokens`, `max_completion_tokens`, `reasoning_effort`, `tools`, `parallel_tool_calls`, `response_format`. Responses: `input`, `stream`, `store`, `include`, `reasoning`, `max_output_tokens`, `text`, `tools`, `parallel_tool_calls`. Anthropic: `messages`, `system`, `max_tokens`, `stream`, `tools`, `thinking`, `output_config`. Gemini: `contents`, `systemInstruction`, `system_instruction`, `tools`, `generation_config`. OpenAI chat, Responses and Anthropic also write `model` and `temperature`; Gemini writes its temperature inside `generationConfig` (next point), and `model` and `temperature` are refused for it as members of `ModelConfig` (first point);
- `stream_options.include_usage` and `chat_template_kwargs.preserve_thinking` (OpenAI chat), and Gemini's `generationConfig.temperature`, `maxOutputTokens`, `thinkingConfig`, `responseMimeType` and `responseSchema` (the snake case names too);
- a `stream_options`, `chat_template_kwargs` or `generationConfig` that is no object. Their other options are written one by one (`generationConfig.topK`);
- `extra` beside a cascade's `providers`: set it on each member.

The refusal comes where the configuration is read (a run, a session started or loaded, a sub-agent or draft model, `agent.configuration`, a cascade being built), before any request. `agent.options.validate` leaves the run's own `model_config` to the run, as it does its other members. What `extra_body` may name is as in 0.2.0.

**The values of `extra` and `extra_body` are masked.** In the errors of a provider request and in what a session stores and shows, their texts are replaced by `[redacted]` by the rule for header values: under a name that says it holds a credential (`routing_secret`, `password`, `token`), and any of 16 characters or more. So a long plain value is masked in the conversation too. The ABI trace (`ISH_ABI_TRACE_FILE`) keeps their names and none of their values, and so it does for every secret member of a request and, in the response trace (`ISH_ABI_RESPONSE_TRACE_FILE`), of an answer (`api_key`, `extra_headers`, `known_secrets`, tokens, `env`, `headers` and the others the schemas mark; a URL keeps its origin). The debug text of a model configuration shows the names under `extra` and none of the values in all six SDKs. Before, `extra_body` was in errors, sessions and the trace as written, the traces wrote every credential of a request and of an answer, and debug text showed `extra`.

**A name read from JSON that the type lacks.** Go (`json.Unmarshal`), Rust (`serde_json`), C# and Java read such a name of an open request type (`ModelConfig`, `ModelProvider`, `PlanStepUpdate` and the others that have `extra`) no longer into `extra`: it is written back where it was, so Rust judges it as it does Python's and TypeScript's (`unknown option 'modle'` for a model configuration). Only the member `extra` fills `extra`. An answer's names that the SDK lacks, on the five types that go both ways (`ModelConfig`, `ModelProvider`, `CaseCapture`, `CostRateProvenance`, `PromptPart`), are no longer readable in `extra` either: they are kept and written back where they were.

**A wrong cascade or model is refused, not replaced by the default model.** `model_config={"providers": ["anthropic:claude-sonnet"]}`, or an entry that is a number or null, was taken and ran `gpt-4o-mini` of `openai_chat`, so a prompt could go to a provider nobody named. It is now `invalid_type` (`model_config.providers[0] must be an object`), as are `providers` that is no list and a model configuration that is no object. An empty `providers` and a cascade inside a cascade are `invalid_argument`. This holds for a run, a stream, a session, `Model.generate`, an agent's configuration, and the models of sub-agents and drafts, where a cascade of plain model strings ran those models and is now `invalid_type` too: every entry is an object. A draft model that is neither a name nor a configuration is `invalid_type`. A member beside `providers` was never read and is `invalid_argument`: set it on each member; `extra` too, a cascade takes it on its members only. In Rust, `ish_models::model_backend_from_config` refuses the same, and `ish_models::decisions::decide_from_args_async` refuses a `provider`, `model`, `base_url` or `api_key` that is not a string. The options of a host model provider remain its own.

**A run's `timeout` and a cascade.** A run's `timeout` now limits each member of a cascade that sets none (a limit per member, not for the cascade as a whole); before, it was ignored for a cascade. A member's own `timeout` stays. The `timeout` among a host model provider's options is that provider's: it limits no sub-agent or draft. A host object that names its model as `provider:name` now names that provider and model (the prefix stayed in the model name). One that names no model (`anthropic:`) is refused as `model: "anthropic:"` is; it was sent to OpenAI as a model name.

**A draft model the host serves.** `speculative_draft_model.host` is a boolean (else `invalid_type`); `false` is as if it were not given. Beside `true` only `model` and `images` are read, and anything else is refused; it was ignored or passed on. `agent.configuration` refuses a host draft with no draft handler in `agent_host`, as a run does.

**A sub-agent's model is checked wherever the definition is taken.** `agent.configuration`, `agent.options.validate` and `subagent.definition.normalize` refuse what a run would refuse of it.

**A session of a cascade has no `model` option.** A session of an agent whose model is a cascade has no `model` option; setting it is `invalid_argument`. It was accepted and changed nothing. A choice stored before is ignored, and the session says so (`config_changed` with no value).

**The model of a sub-agent or a draft is read as the run's model is.** `"anthropic:claude-x"` names that provider and model (a string kept the prefix in the model name), and a configuration without a `provider` is inferred from the name (it went to `openai_chat`). So it now also differs in this:
- Without `base_url` or `api_key` (an empty one too), the environment's are used: `OPENAI_BASE_URL`, `AZURE_AI_ENDPOINT`, `ANTHROPIC_BASE_URL`, `GEMINI_BASE_URL`, `AZURE_AI_KEY` and the provider's key variables.
- The defaults of their own are gone. No `temperature` is sent unless the sub-agent's or draft's configuration sets one, `0` included (before: `0.0`); `retry_attempts` is 5 (before: 3; at most 10, as before); prompt caching is on for Anthropic (before: off). Their `timeout`, their provider and their endpoint and key are in the lines around this one.
- A wrong type, an unknown provider, an unsupported `reasoning_effort`, `max_output_tokens: 0` and a wrong `cost_rate_provenance` are refused.
- **`max_tokens` is no longer a name of the reply limit there.** Write `max_output_tokens`, as everywhere. `max_tokens` is an unknown option (`invalid_argument`); 0.2.0 took it.
- One without a `timeout` takes the run's (the request's, else the run model's), in place of 120 seconds; with none there is no total limit.

**A session refuses at its start what a run refuses of its agent.** `session.start`, `session.load`, `session.serve_acp` and `session.serve_http` read and check the agent as `agent.run` does, before anything opens: a value of the wrong type at any depth (`guardrails`, `structured_output_schema`, `tool_errors`), a member of a nested object that nothing declares (a rule of `guardrails`, a sub-agent definition), a cost cap or price that cannot be used, a model of a child or a draft. Before, the session opened and its first turn failed, or the member was never looked at. A session stored earlier is not changed: its log holds no agent definition, so it loads with a corrected one. `session.list`, `session.search` and `session.delete` run nothing: they refuse only a definition of the wrong form (a wrong type, a nested member nothing declares), never a value a run would refuse.

**A session's agent that holds a member of one run** (`history`, `approved_actions`, `spent`, `user_prompt`, a checkpoint, stream or trace member) is refused with `invalid_argument`; before, `approved_actions` and `spent` applied again at every turn and the others were ignored. Give them to the call that runs: no SDK puts them in an agent.

**A member at the top of an agent that nothing declares** is refused with `invalid_argument`, `unknown option '<name>'`, by `agent.run` and its stream, `agent.configuration`, `agent.host_runner.prepare`, `agent.request.compose`, `agent.options.validate` and a session, as a nested one is. Before, a misspelled limit (`max_turn`) was ignored in a request sent as JSON. The raw request has no member for extra entries any more, so the `extra` member of the run options is gone. A member for the provider goes in `model_config.extra`, as before; nothing else read `extra`.

**The request of every operation is closed; a response is open.** A member that an operation's request does not declare is `invalid_argument`, `unknown option '<name>'`, for every operation; before, 56 of them kept it and ignored it (a misspelled `expected_tool_calls` of an evaluation case checked nothing, a misspelled limit of `server.validate_request` set none). Only the request itself is closed. These types that a request carries stay open, and a member they do not declare is still taken without a word: `ModelConfig` with its `extra`, `ToolDescriptor`, `ToolParameters`, `PlanStepUpdate`, `JsonlCase`, `CaseCapture`, `PromptPart`, `SkillBinding`, `StepResultRecord`, `RunAssignment`, `OperationTool` and `OperationToolDescriptor` (data a caller hands over, with `extra` as its declared place). In the SDKs those request types lose the member that held what they did not declare (`extra`, Go and C# `Extra`, Java `withExtra` and `getExtra`). `agent.request.layer` merges the request of any operation, so the operation that takes its result judges the names. The operations behind ish's own tools declare what those tools take, so a host that calls one itself (the descriptor's `base_payload` and its arguments) is not refused, and a misspelled argument is: `context.tool_action`, `context.blackboard.action` and the flat form of `async_fleet.tool_action` have the tools' arguments as new members of their typed requests, and `server.validate_bind` declares `webhook_max_redirects`. `sandbox.eval_expression` takes `code` alone, as before, so `sandbox.tools` no longer puts the sandbox's `handle` in the `base_payload` of `eval_code`: a descriptor kept from 0.2.0 still runs in an agent, which hands its payload on unchecked, but a host that sends that payload to the operation itself is told `unknown option 'handle'`, and an `eval_code` descriptor no longer names the sandbox an agent works in (give the agent the sandbox itself for that). In the flat form of `context.tool_action` and `context.blackboard.action` a member of another tool of the same operation is taken and ignored, as are the flat members of `async_fleet.tool_action` beside `arguments`. `data_policy.engine.unmask` declares what `security.masker.unmask_nested` does for the same work (`opaque_paths`, `skip_plain_policy_sanitization`, `secret_input_paths`, `tool_schema`). `server.route` answers another method on `/stream` with the action `method_not_allowed` and `allow`, and `server.response_plan` takes both (the outcome of the same name) for a 405 with its Allow header.

**A `host_persistence` with no hooks** asks for nothing; before, the raw request refused it.

**The same through the C ABI, if you call it yourself** (no SDK sends what follows). A member beside `operation` and `payload` of `ish_ffi_call_with_handlers`, `ish_ffi_call_with_completion_handlers` or a call spawned by `ish_ffi_spawn_completion` is `invalid_argument`, `unknown option '<name>'`; 0.2.0 ignored it. `ish_ffi_call_with_completion_handlers` checks `callback_timeout_ms` for every operation, also one that takes no handlers. `ish_ffi_workflow_sequence_run` (each entry of `steps` included) and `ish_ffi_host_stream_wait` refuse an undeclared member and a value of another type too.

**A new `ish-server` session refuses an agent member nothing declares** (`agent`, `agent.budget`, the entries of `mock_responses` and `mock_tools`) with `invalid_argument`, `unknown option '<name>'; options are [...]`; at the top level it was `invalid_request`. A stored session is not asked again: it loads and runs with what it was created with.

**`ish-server` refuses a body member a route does not declare** (400, `unknown option '<name>'; options are [...]`); 0.2.0 ignored it, so a misspelled `role` issued a developer key and a misspelled `status` recorded a side effect as `reconciled`. A body that is not JSON is 400 on every route, an empty one included: `POST /api/skills/{id}/rollback`, `/api/side-effects/{id}/reconcile` and `/api/approvals/{id}/resolve` read it as `{}` before. OTLP ingest stays open, as OTLP/JSON requires of a receiver. The routes under `/api/sessions` refuse such a member too, in the same words (400 `invalid_argument`), for `serve_http` as well: a member of a body or of a query, of a server in `mcp_servers` and of its `env` and `headers` (0.2.0 ignored these), and of a prompt part, also in an SDK's `prompt_parts` and a `_ish/...` request of ACP. What the server cannot serve stays `invalid_request`. ACP's own messages ignore a member they do not know, as that protocol is extended through `_meta`. `POST /api/policy/test-mask` refuses a `patterns` that is not empty (400): it masks with the server's own rules, and 0.2.0 ignored the member. A trace score keeps its `source` (a string) and the lists return it; 0.2.0 dropped it.

**`POST /api/chat`** refuses a `max_output_tokens` that is not a non-negative integer and `extra_headers` that are not an object of strings (400), and sends the headers of a request with your own `api_key` to the provider. A header the client sets itself or one that carries the provider credential, also in a request with your own `api_key`, is a `ModelConfigurationError` with status 400 (before: the header was dropped).

**A string a nested value cannot do without is refused when it is left out or `""`**, with `invalid_argument` and the words of a missing member of the
request (`trace.context.format requires context.trace_id`), the same in all six SDKs; before, the outcome depended on whether the SDK left the member
out or sent its zero value, and several were run with the empty string. The members: `A2aMessageInput.sender` and `recipient`; `BlackboardQuery.query`; `DocumentQuery.query`; `CaseCapture.id`; `ContainerOptions.image`; `ContextBinding.key`; `DecisionQuestion.name` and `instructions`;
`FileEdit.old_string`; `HostEntry.key`; `NameValue.name`; `SandboxFile.path`;
`SandboxMount.source` and `target`; `SideEffectIntent.intent_id`, `step_id`, `idempotency_key` and `tool_name`; `SignatureParameter.name`;
`SubagentSummary.name`; `SubagentDefinition.name`; `HostSubagentDescriptor.name`; `McpServerSpec.name`; `ToolDescriptor.name`; the `operation` of an
operation tool; `ChatMessage.role`; `ImagePart.media_type` and `data`; `LifecycleObserver.handle`; `ConditionalBranch.to`; `TraceParentFields.trace_id`
and `parent_id`; `CostRateProvenance.source` and `revision`; `EvalArtifactCase.id`; `WorkflowSequenceRunStep.handler_id` (C ABI). A value that may be
empty still may (`FileEdit.new_string`, `ContextBinding.value`, `NameValue.value`, `ActionResult.content`, `HostEntry.text`, every free text), and so may
what Rust hands you and takes back, such as the name of a tool call the model made. What 0.2.0 stored is read as before. Two things to check in a program
that worked: an `A2aMessage` you built yourself with an empty sender or recipient can no longer be appended, and a side effect intent with an empty
`intent_id`, `step_id`, `idempotency_key` or `tool_name` can no longer be claimed or saved again.

Messages that change with it, the code `invalid_argument` as before:
- `A2A message needs a string sender` -> `a2a.message.append requires message.sender`, and the same for `recipient` (`route` and `send` name their operation).
- `descriptors[0] requires a non-empty name` -> `tool.from_descriptors requires descriptors[0].name`.

**An access rule of a data policy** still takes `agent_pattern`, `source_tool_pattern` and `mode` left out or null, as 0.2.0 did: `*`, `*` and `allow`.
A pattern given as `""` is now `invalid_argument` (`rules[0].agent_pattern must not be empty`): it named no agent or tool, so a deny rule with it denied
nothing. The same holds for `target_tool_pattern`, and for the three patterns of a run's `data_plane_policy` (`data_plane_policy.rules[0].agent_pattern must not
be empty`). The rules of a
`data_plane_policy` have no defaults: `agent_pattern`, `source_tool_pattern` and `mode` must be given there, as in 0.2.0. 0.2.0 accepted `""` in all of these. No rule is stored: a data policy lives as long as its process, and `data_plane_policy` is a member of each run's
request, so loading a session or other stored state is not affected. A query of `context.blackboard.action` or of a `compare` may leave `label` out or give `""`;
either is named `query` (before: a `""` label stayed empty).

**Answers with fixed members now declare them**, so all six SDKs read them by name instead of from the members they keep by their wire names (`extra` and its
forms): `abi.schema` (`events`, `events_description`, `extra_members`, `json_depth`, `stream_events`), `cycle_detector.before_tool`, `eval.parse_jsonl` (the `id`
and the assertions of a case), `mcp.client.catalog`, `mcp.server.dispatch`, `mcp.transport.call`, `permissions.check_tool_call`, `persistence.plan_run_spans`,
`eval.run.finish` (`run_id`), `eval.validate_cases` (its cases are those of `eval.parse_jsonl`, assertions included; before, the type named members
of an artifact's case, which this operation refuses), the `annotations` of a tool descriptor, `otel.exporter.on_lifecycle` (`dropped`), `sandbox.process.format`, `schema.provider.normalize`, `scratchpad.normalize_entries`, `subagent.task.format_report` and
`subagent.task.virtualized_reference`. What Rust sends is unchanged. An optional member that Rust sends as null (`mime_type` of `mcp.server.dispatch`) reads as unset and is not written back when the answer is
serialized again. A JSON-RPC message (`mcp.server.complete_result`, `complete_tool`, `error`), a tool given back
by `skills.bind_tool` and the keys of `scratchpad.export` stay as they are sent.

**The wrapper of a call with handlers (C ABI)**, `{"operation", "payload"}` and `callback_timeout_ms`, is checked like a request: a member of another type is
`invalid_type`, so is a `payload` that is no object (`payload must be an object`), and `ish_ffi_call_with_handlers` and `ish_ffi_call_with_completion_handlers` without `payload` are `invalid_argument` (0.2.0 read it as `{}`; a spawned `ish_ffi_call` still takes `{}`).
`ish_ffi_host_stream_wait` refuses a negative `ticket` or `cell`, and a `command` beside any other member, with `invalid_argument`.

**`eval.case` refuses a member it does not declare even when its value is `null`**, as `eval.suite` does. It runs the case's `safety_assertions` also
when the run failed or was cancelled, and refuses a `case` with `safety_assertions` and no `agent_result` (the case was not read).

**A negative cost cap or price** is `cost_configuration` from `agent.run` (before: `unclassified_error`), as from a session.

**An empty or blank entry of a guardrail's `denied_commands` or `blocked_keywords`** is refused with `invalid_argument` where the request is read (`guardrails.input[0].denied_commands[0] must not be empty`), by a run, a session, `agent.options.validate` and `guardrail.create`; before, it blocked every input. To block everything, say so with your own guardrail.

**A rule from the root that names no drive, on Windows.** A rule such as `/etc/**`, `/**` or `/Users/me/.ssh/**` now matches drive paths. In 0.2.0 it matched only a path written without a drive, so `C:\etc\hosts` (also as `\\?\C:\etc\hosts`) passed a deny rule for `/etc/**`: if you have such deny rules, upgrade. What it matches now:
- A permission rule that denies: `/etc/...` on every drive, however the drive is written, and in a walk (`grep`, `glob`, `ls`) of a folder on any drive.
- A permission rule that allows: `/etc/...` on the drive of the workspace folder only, and, without a workspace folder, only a path written without a drive. Never another drive or a share.
- A rule naming a drive (`C:/etc/**`): that drive, and, when a permission rule denies and no workspace folder says which drive such a path is on, `/etc/...` too.
- Shares (`\\server\share\...`): as before. A rule from the root matches a share written as such a path only where a deny rule already read it so (`/server/**` denies `\\server\...`); while a deny rule is in force a share outside the workspace is refused whatever its pattern; in a workspace on a share, a rule from the root does not mean the share's root.
- A session's `edit` rule that rejects or asks: the path on every drive. One that allows: the drives of the session's folders, as before.

**`server.notify_webhook` with no slot free.** A URL that needs no name lookup (an address, or a scheme other than `http` and `https`) is now judged first: a wrong one is refused as it is while a slot is free, where it was answered `{"accepted": false, "reason": "saturated"}`; an acceptable address is still answered so. A URL with a host name is still answered so without being looked up. Nothing was sent in either case.

**A session's `model` option chooses a model of the agent's provider.** The agent's definition fixes where the model is called: the provider, the base URL, the key and the headers. The option changes the model's name, from the next turn. A name is always a name of the agent's provider (`claude-x` on an OpenAI agent is sent to OpenAI). A prefix of the agent's provider is taken (`openai:`, and `openai_chat:` or `openai_responses:` to choose the wire). A prefix of another provider is refused with `invalid_argument` where it is set, the same in-process, over ACP and over HTTP. A stored choice or a settings file's `model` that names another provider is not kept; the client gets `config_changed` with the model in force. A settings file's `models` list is shown as the option's values without the entries of another provider. No client and no settings file can move a session to another provider or use another provider's key from the environment. To run a session on another provider, load it with a definition of that provider, or serve the model from the host. A cascade has no `model` option. A host model provider gets the string as written. In `ish-server` and `ish code` a model is a name: it is sent to the configured provider as written, a colon included.

Before, the string was sent to the agent's provider as a model name, a prefix included. An agent without a model reports `gpt-4o-mini`, the one it calls, as the option's value (it reported `""` and refused it). A blank name is refused by `ish-server` too. A settings file's model that is not used, or an entry of `models` that the list leaves out, is told as `settings_file_invalid`, also for an agent whose model is a cascade. A host model provider's choice now also reaches an agent whose options hold `providers`. `agent.host_runner.prepare` keeps a `speculative_draft_model` with `host` as written, so the run judges it.

**A child that says no model.** `"model": null` or `""` of a sub-agent or a draft, at any depth, is as if not given; `null` was refused at the run.

**A bad sub-agent or draft model is refused when a session is opened or served.** `session.start`, `session.load`, `session.serve_acp` and `session.serve_http` answer with the run's code and words; before, the first turn failed.

**Names of ish's own under `extra`.** `host` and `extra` under the `extra` of a model configuration are `invalid_argument`: `{"extra": {"host": true}}` made a draft the host's.

**A host draft in Rust's `RunnerConfig::from_json`** is a configuration error; it built a `gpt-4o-mini` draft of `openai_chat`.

**`model.provider.normalize` keeps `extra` as a member of its answer**, and takes `extra_body`, which its typed request now has. It refuses of both what a run refuses of its `model_config`: under `extra`, `host`, `extra`, a member of `ModelConfig`, a field the provider writes and a name `extra_body` sets too, and an `extra` or `extra_body` that is no object. 0.2.0 wrote the keys of `extra` beside the other members. `ModelProviderNormalizeResponse` declares `extra` and `extra_body`.

**A model configuration is refused where it is checked.** `model.cascade.normalize` (every member), `agent.configuration` and `session.start` refuse what a run refuses of a model configuration, `extra_body` and `extra_headers` included, with the run's code and text. 0.2.0 answered, and the first request of the model failed.

**A draft or sub-agent model that can never succeed is refused before any call.** `agent.run` and its stream, `session.start`, `agent.configuration`, `agent.options.validate` and `subagent.definition.normalize` refuse it with the code and text of the run's own model, at any depth (`extra_body`, `extra_headers`, `store` and the other options its provider does not take). A cascade is refused only when every member is. A missing key is not judged here. 0.2.0 ran: the sub-agent failed at its first request, and the draft was never used.

**`model.provider.normalize` refuses `max_tokens`** (`invalid_argument`); write `max_output_tokens`. It was taken and dropped.

**Smaller.** `agent.configuration` refuses a `timeout` that a run refuses, also with a host model. `subagent.definition.normalize` returns a model's whole numbers as such (`5.0` as `5`).

**`ModelConfig` has `context_window_tokens`.** The context window of the model in tokens (at least 4), in place of the one Rust knows for it. 0.2.0 read the key of a plain configuration, and the typed `ModelConfig` of no SDK had it; now all six do. An agent's own `context_window_tokens` counts before it.

**One cancelled request of a stream.** A streamed run that ends with `stream_cancelled` because the host cancelled one of its requests records its trace as cancelled in the host persistence, as a cancelled run does. Before, the trace was left without an end.

**A cancellation a sandbox function reports.** `stream_cancelled` from a function of a `SandboxBackend` keeps its code: a call of the `Sandbox` fails with it, and a run whose tool call gets it ends with it. Before, the code was dropped: the call was `unclassified_error`, and a run gave the model the text and went on.

**A failing `storage_close`.** Closing a `Persistence` whose `storage_close` raises now raises that failure, with its code and message (0.2.0 only logged it). The store is closed all the same, and a second close does nothing. One failure is told once: a close that raises it writes no warning, and one nobody can receive (a `Dispose`, a finalizer, a release) is one warning. A store or a sandbox backend with host functions that nobody closes is released when it is collected. A host that opens the connector through the C ABI must answer the request `__ish_storage_close`.

**A store with no `storage_close`.** Rust asks it nothing when it closes: no `__ish_storage_close` is sent, and the close is done at once. A host that opens the connector through the C ABI and has nothing to do at the close says so with `"close_function": false` in the open options; without that member it is asked, as before.

**A store that closes with writes it could not make.** A `tiered` `Persistence` buffers writes until a flush. Releasing one whose flush fails now warns how many writes are lost (0.2.0 said nothing). Once the host runtime is shutting down (`ish_ffi_host_quiesce`), a connector can no longer be called: closing its store succeeds, releases the handle and warns of the lost writes. A SQLite store is written in full.

**A deep request with a cancellation token.** A call sent with a cancellation token reads a request as deep as one sent without (127 levels), and refuses a deeper one with `invalid_argument`.

**An error that quotes the cancellation mark.** An error is `stream_cancelled` when its text begins with `StreamCancelled:` or is Rust's `operation cancelled`, not when it only quotes the mark, and a hook's own code is not replaced by a cancellation read from its text. Before, any text with the mark in it got `stream_cancelled`.

**C ABI, a spawned call without a payload.** A spawned `ish_ffi_call` whose request has no `payload` takes `{}`, as `ish_ffi_call` does (before, `null`). No SDK sends such a request.

**The arguments of a host function.** A workflow step, a graph node and a side effect hand their function a JSON object in every SDK: the object given, or `{}` when none (or blank text) is given. Any other value (a list, a text, a number) fails the call with `tool arguments must be a JSON object`, and the function is not called. Before, Python and TypeScript passed such a value through, Java and Go passed null or nothing for none, and C# and Rust already refused it. A Java tool function is now given an empty object, not `null`, for no arguments.

**A failed close at the end of a scope or a loop.** What the body threw always reaches the caller. In C#, `Close` raises a failure to close; `Dispose`, a `using` block and a stream loop that is left early report it as a warning (C# keeps one exception only, and these cannot see the body's). In Python, a failure to close at the end of a `with` block is the `__cause__` of what the block raised (before, it was raised in its place); a block that raised nothing raises it. Java try-with-resources adds it to the body's exception as suppressed, TypeScript's `using` throws a `SuppressedError` holding both, and a TypeScript `for await` loop left by a throw keeps the thrown error. A loop over a stream that is left early reports a failed close as a warning in every SDK (before, Python and TypeScript raised it).

**A tool handler that closes the stream its own loop reads (TypeScript).** In a blocking `for (const e of agent.stream(...))` loop, `close()` called from a tool handler ended the loop with the error of a missing native answer. It now does what the other five do: the pull that was waiting is answered, and the loop ends, or raises `stream_closed` when it asks for another event; `result()` raises `stream_closed`.

**C# properties of a handle.** A property read from Rust's answer is decoded as every answer is: one that cannot be read is `decode_failed` (before, a `JsonException`). `Persistence` made with `storage` now answers its `Warnings()` (before, `null`).

**An error answer whose cause is null.** It has no cause in every SDK (Java attached an exception with the text `null`).

**A turn cap above 256.** `max_turns` of a run and of a subagent is taken as given. Before, a number above 256 was lowered to 256 without a word, and the run stopped there with `max_turns`.

**Reserved subagent names.** A `Fleet` refuses a subagent whose name begins with `__ish_` with `invalid_argument`, as an agent refuses such a tool name. Before, it took one, and a job of a subagent named `__ish_cancel` called the host as a request to cancel.

**A gated tool is not served to an MCP client.** A tool that sets `requires_approval`, `requires_skill` or `skills`, given to an `McpServer` (`handle`, `serve_stdio`), is refused with `invalid_argument`: `tool 'wipe' sets requires_approval, which an McpServer cannot apply: an MCP client asks and decides itself. Leave requires_approval out to serve the tool`. 0.2.0 served it and ran it for any call of the client, without the gate, and said nothing. An MCP client asks and decides itself: leave the member out, and put a check the server must make inside the function. A tool with `exposed_to_model: false` is refused too (`true` and unset are fine; 0.2.0 listed it to the client): a tool that an MCP client must not see is not registered. The other members that only shape an agent's run have no effect on a served tool; the `McpServer` documentation lists them.

**Two functions of one name.** `HttpServer`, `Fleet`, a call of `McpServer` and `A2aRouter.send` that are given two functions of one name now fail with `Duplicate tool name: <name>` (code `unclassified_error`, the error of two tools of one name of an agent), and nothing is registered. Before, a `Fleet` kept one of them, the SDKs differed in the names they registered, and `A2aRouter.send` ran one of them. A function for a name an earlier `McpServer` call registered is still ignored: the server keeps the first.

**A value Go cannot write or read.** It raises Rust's `encode_failed` or `decode_failed`, also from the typed details of an error. Before, Go answered a raw `encoding/json` error with no code, and details that could not be written were silently none.

**A `Cancellation` Go cannot make.** `NewCancellation` answers that failure as its error. Before, it panicked.

**A failure nobody is waiting for.** A close or release whose error no caller can read is a warning of ish in every SDK, not silence: a discarded or finalizer close in C#, a failed stream start's cleanup in C# and Go, the close behind a cancelled subscription in Java, and a handle release that fails in the core. In Go and the Rust SDK an approval or cancel notice that cannot be read is such a warning too (before, a later call of the session failed with it and a new request was refused).

**A cancelled asynchronous open (Java).** Cancelling the future of `streamAsync`, `startSessionAsync`, `loadSessionAsync`, `forkAsync`, `serveHttpAsync` or another call that opens an object closes the object once it is made, a failed close being a warning of ish; a stream that is closed so cancels its run. Before, nothing closed it until a garbage collection.

**A secret Go cannot write.** A redacted member whose value cannot be encoded prints the placeholder Rust gives for it, as in C# and Java (before, Go also reported the encoding error).

**A wrong argument to Python's `ModelConfig`.** A wrong positional argument, a second one, or one beside members given by name is refused by Rust with `invalid_argument` (before, Python raised its own `TypeError` or dropped the extra argument). One object of members, or a `ModelConfig`, is taken as those members.

**An error built with a code outside the catalogue (Rust).** `Error::new` keeps the code, as the constructors of the other five SDKs do; before, it was `unclassified_error` with a warning. Every error Rust answers still carries a catalogue code.

**An error code outside the catalogue (TypeScript).** The `IshError` keeps the cause (before, it was lost). In C#, a `Session` call that fails to start keeps the cause too.

**A request that cannot be routed to a host function** is now failed by Rust, so the call that waits for it ends with that error.

**A loop over a stream that fails.** In Go the stream is closed when the loop reads the error, also for an event that cannot be decoded (before, it was still open there). The Rust SDK now closes the stream for an event it cannot decode (before, it stayed open until dropped). So does every SDK (in Java the stream stayed open before): the loop raises `decode_failed`, the stream is closed once, and a failure of that close is a warning.

**A blocking call inside a blocking call (TypeScript).** A tool or model handler that calls `result()` on a stream while a blocking call of the same stream waits no longer leaves the outer call waiting for ever: each call gets its own answer. Pulls made at once that reach the end of a stream all end (one of them could wait for ever). A handler's error whose class cannot be read is answered like any other (it could end the process).

**When a call into the library itself fails.** It is reported as a failure, not as an answer. In Go, a status the library could not be asked is that error, not a refusal; a library that answers nothing to its ABI check fails to load with the SDK's own wording and is never asked for it (before, the call waited for ever); and a closed or cancelled state, an error's cause and a run's token no longer fall back to a zero value or to the parent's. Without a loaded library no warning is written: the first call that needs the library raises the load error. The Rust SDK's asynchronous stream loop closes its stream when the pull's call fails (before, it stayed open until dropped). The debug text of a secret is `<redacted>` in every SDK when the library cannot be asked (before: empty in Go, an exception in C# and Java).

**A `Cancellation` in Go.** `Cancel()` returns an error. `OnCancel(fn)` returns the unsubscribe function and an error, and the unsubscribe function returns an error (before: neither). `IsCancelled()` is a plain `bool` and cannot fail.

**A cancel callback that fails.** When Rust cancels a request and one of the callbacks on its `Cancellation` throws or panics, it is one warning with the error's text, and the other callbacks run and the cancel goes on, in every SDK (before: dropped in Go, printed by the runtime or unhandled in C#, Java and Python, and the callbacks behind it did not run; TypeScript already warned). In the Rust SDK the line the panic hook of your program prints for a panic comes too. In Python and TypeScript the callback may be async; it is run, and its failure is that warning: Python runs it on the loop it was registered in (a loop closed or stopped by then is one warning), and refuses the registration with `async_handler_in_sync_call` when no loop could run it (before: never run); C# refuses an async lambda on every callback that returns nothing (`OnCancel`, `OnEvent`, `storageClose`, a sandbox's `close`) with `invalid_argument`, which names what to use instead (before: `async void`, whose failure ended the process); in TypeScript its rejection under `cancel()` is the warning too (before: unhandled).

**A bad member in the answer of an open call (C#, Python, Rust).** No SDK decodes that answer when it opens: the object is made, a bad member is `decode_failed` when it is read, and the object still works and can be closed (before: C# and Python failed the open itself). In Rust it no longer fails the reading of another member.

**What happens to your data.** Before 0.2.1 changes a database that an earlier release wrote (a `Persistence` database, the control database of `ish-server`), it
keeps an untouched copy beside it, `<file>.before-0.2.1`, with the file's permissions. The copy is made once and never written again; if the database was
restored and upgraded once more with other content, a further copy is made (`.before-0.2.1.2`). When the copy cannot be made (no permission to write in the
folder, a full disk) the database is not changed and opening it fails with the reason. ish deletes neither the database nor a copy.

`ish-server` 0.2.0 listed the messages of its control database as sessions. 0.2.1 keeps sessions in `sessions.db` beside that database, and imports them when it
starts: each keeps its id and its messages, and appears in the session list, search, load, history and fork. The control database stays as the source. A session is
imported once: one you delete does not come back. The server's startup warnings (`session_not_imported`, printed by `ish-server`) name whatever was not imported:
a message that names no session or cannot be read, tool calls that cannot be read, a tool result without its call (shown in the history, not given to the model),
an id that `sessions.db` already has for another session, and messages added to an already imported session (an instance of 0.2.0 that still runs, or one you went
back to). Imported messages are those 0.2.0 stored: what `Persistence` and `/api/chat` of 0.2.1 add to the message table is never imported. A session
that `/api/chat` continued holds its earlier messages more than once, as 0.2.0 showed it.

**Before you upgrade**

- Stop every 0.2.0 process that uses the database, and upgrade all instances that share it together.
- Free disk space of at least the database's size for the copy, and as much again for the imported sessions of `ish-server`.
- Check that the folder of the database can be written.
- Settings files: 0.2.0 read none. A `.ish/settings.json` in a project, or a `settings.json` in ish's data folder, that is already there is now read, and strictly:
  an unknown or repeated key, or text that looks like a secret, is refused. A refused user file stops a session from starting; a refused project file has no effect and
  the session starts asking or read-only. The error names the place in the file. The user file is also refused when others can change it (on Unix
  `chmod go-w settings.json`). ish never rewrites these files: correct the file, or move it aside.
- Folder trust: until you trust a project's folder with exactly the content of its file, the file can only make a session stricter. Its hooks, MCP servers and allowing
  rules stay off and are listed in the session's `trust`. `ish code` asks; an app answers with `set_trust`; `ish-server` allows it over HTTP only with
  `ISH_ALLOW_STDIO_MCP`. A changed file is asked about again.
- MCP servers: 0.2.0 saved no server definitions, so no credential of yours is removed. Give a session's servers, with their `env` and `headers`, again when you load it.

**Going back to 0.2.0.** 0.2.0 cannot use an upgraded database, and does not always say so. Once `Persistence` or `/api/chat` of 0.2.1 has converted its
message table, the `ish-server` of 0.2.0 still lists the sessions but returns an empty history for them and cannot fork them, and `Persistence.session_messages`
of 0.2.0 fails with `no such column: content`. Restore the copy instead:

1. Stop every process that uses the database.
2. Move the database and, where they exist, its `-wal` and `-shm` files into another folder. Do not delete them: they hold what was written since the upgrade.
3. Copy the copy to the database's name, keeping its permissions: `cp -p ish-control-plane.sqlite3.before-0.2.1 ish-control-plane.sqlite3`.
4. Start 0.2.0.

What 0.2.1 wrote is not in the restored database. Messages that 0.2.1 added to `session_messages` can be read from the files you moved aside
(`sqlite3 <moved file> "SELECT session_id, role, content_json, tool_calls_json, created_at FROM session_messages ORDER BY created_at"`); sessions made in 0.2.1 are
in `sessions.db`, which 0.2.0 does not read and which you should keep. Upgrading again imports the sessions 0.2.0 added under new ids.

## Summary

- **An object id of the wrong type is refused.** In a run request or a tool written as JSON, a `*_handle` member that is not a string (`5`, `true`, `{}`, or a non-string entry of `mcp_client_handles`) is refused with `invalid_type` and the path of the member; it was read as absent, so a tool could be gated by the agent's skill catalog instead of its own, or the object left out of the run.
- **A refused context or document-index call has a code.** A line range, pattern, JSON path, section, content or size the store cannot take (also a grep result over its byte limit, a value over the key's ceiling and a full store) is `invalid_argument`, with the same text, except that the refusal of a value over the key's ceiling now ends `Write less to this key: split the content over several keys.` In 0.2.0 these were `unclassified_error` in every SDK.
- **A tool cannot be bound to an object by its handle id.** No SDK gives the id out, so `operation=` with `base_payload={"handle": ...}` cannot be filled in by hand. Write a function tool that calls the object's method. Go: `ish.Tool{Name: "recall", Description: "Search memory.", Parameters: "query: string", Function: func(args map[string]any, _ *ish.Cancellation) (any, error) { return memory.Search(args["query"].(string)) }}`. Java: `new Tool("recall", "Search memory.", "query: string", (args, cancel) -> memory.search(args.get("query").asText()))`.
- **Members of JSON texts keep the order they were written in**; 0.2.0 sorted them by name.
- **A pause approved with `POST /api/approvals/{id}/resolve` can now be resumed, once.** In 0.2.0 the approved run could not be resumed. A rejected pause still cannot be. Saving a snapshot over one that was already approved or rejected now fails.
- **`ish-server` approvals and side effects:** `POST /api/approvals/{id}/resolve` answers 409 when the approved run is being resumed, was already resumed, or must be reconciled first (0.2.0 answered 200). It and `POST /api/side-effects/{id}/reconcile` answer 500 when the database fails (0.2.0 answered 404 and 409). Error bodies carry `error`. The change and its audit entry are saved together, so a refused request leaves no audit entry.
- **A side effect's result is tied to the worker that ran it.** When `Persistence.prepare_side_effect` tells the caller to execute a `status_lookup` side effect, it also answers `claim_token`. Pass it to `finish_side_effect`: the result is refused once another worker has the claim. A `finish_side_effect` without it is checked against the claim of its `Persistence` object, so it cannot tell apart two workers that share the object. `SideEffect.execute` passes the token itself.
- Each failed tool call appears in the run's trace as a span of its own that says it failed. In 0.2.0 it was not filed under the run's trace.
- **Links in a folder of skills stay in it.** `Skills.add_search_path` and `skill_paths` do not load a skill folder or `SKILL.md` that a link takes outside the search path, and a workspace's skill folders may link
  anywhere in that workspace, not out of it (0.2.0 followed every link). `add_search_path` names what it left out, and why, in `diagnostics`. A run or a session turn whose `skill_paths` or workspace skills leave one out
  carries the warning `skill_not_loaded` with the path and the reason, as does a `skill_paths` entry that is not a folder or cannot be read (0.2.0 said nothing). `ish-server`, which follows no link in its workspace, warns at start of each
  link that leads out of it to a skill.
- **`SecretMasker.register_capability` refuses an empty `allowed_targets` or `allowed_argument_paths`** with `invalid_argument`; leave the member out to allow any. A value that is not a list of strings, and a
  `secret`, `provenance`, `calling_principal` or `ttl_secs` of the wrong type (`register` too), is `invalid_type`. 0.2.0 dropped such a value and read an empty list as "any", which could lift the restriction.
- **An event bus limits the inbox messages that wait for their agent.** It keeps its last 10,000 events for `history` and the inboxes (0.2.0 kept every event), and a message an agent has not read stays in its inbox until it is read. One inbox
  holds at most 1,000 waiting messages and 10 MiB of payloads (the default limits of a mailbox), and all the inboxes of a bus together at most 10,000 messages and 64 MiB. A publish over a limit (`publish`,
  `publish_batch`, the `send_message` and `publish_event` tools) fails with the error of a full mailbox (`Queue capacity reached`), and nothing is kept or delivered; a batch is published whole or not at all.
  A message stops waiting when it is handed to its agent: `inbox` returns it (unread only, `check_inbox`; every message; or those since a time, only the ones returned), `poll` takes it from a subscription whose pattern
  is exactly `inbox.<agent>`, or `callback_plan` is asked for that topic while a callback is registered for exactly that pattern. Wider patterns (`*`, `inbox.*`), `history`, and messages still in a subscription's buffer
  or dropped by a lagging one hand over nothing. A message handed over and not read stays unread; of those older than the events the bus keeps, the oldest are dropped when an inbox holds more than 1,000 or 10 MiB of them,
  or the bus more than 10,000 or 64 MiB. 0.2.0 had no limit. In the Rust crate `ish_storage`, `EventBus::publish`, `publish_event`, `publish_batch` and `publish_batch_with_source` return a `Result`, and `subscribe` and
  `subscribe_with_id` return a `Subscription` (`recv`, `try_recv`) instead of a `tokio` receiver.
- **`publish_batch` refuses a member an event draft does not have** (`event_id`, `source`, `timestamp`): `invalid_argument`, unknown option. 0.2.0 ignored them. To publish an event read from the history again, pass its
  `topic` and its `payload` as `payload_text`; it gets a new `event_id`.
- A durable mailbox keeps its tenant's backlog count right while messages are sent, removed and the mailbox is opened at the same time. 0.2.0 could count too little and let a tenant pass its byte limit.
  `max_tenant_backlog_bytes` counts the tenant's mailboxes that this process has open, with the rows of all processes in them; a mailbox that only another
  process has open is not counted. Beside its database (and SQLite's `-wal` and `-shm` files) a durable mailbox with a `tenant_id` now has
  `<file>.send-lock`, with the database's access rights.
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
  an `AgentSession` (prompt, cancel, permissions, modes, config, jobs, `events()` returning a `SessionEventStream`). The top-level public names go from 54 to 57 (`AgentSession`, `AgentHttpServer`,
  `SessionEventStream` and `SandboxBackend` added, `AcpServer` removed).
- **Rust crates, one name per item.** No public item of the Rust crates has a second name. `ish_core` no longer re-exports the other crates as modules: `caps`, `context`, `data_plane`, `engine`, `eval`, `models`, `storage` and `testkit` are the crates `ish_caps`, `ish_context`, `ish_data_plane`, `ish_engine`, `ish_eval`, `ish_models`, `ish_storage` and `ish_testkit`; `runner` is `ish_engine`, `sandbox` is `ish_caps::os_sandbox`, `sandbox_wasm` is `ish_caps::wasm`, `events` is `ish_storage::mailbox`, `persistence` is `ish_storage::wal` (its storage connectors are in `ish_storage`), and `eval_aggregate`, `eval_diff` and `eval_quality` are `aggregate`, `diff` and `quality` of `ish_eval`. The other crates' module aliases go too: `ish_caps::sandbox` is `os_sandbox`, `ish_data_plane::runner` is `tool_backend`, `ish_data_plane::permissions::secret_masker` is `ish_data_plane::masking` and `ish_engine::agent_tools` is `native_agent_tools`. The functions re-exported as `mcp_client_*`, `mcp_complete_*` and `mcp_server_dispatch` are in `ish_core::mcp` without the prefix `mcp_` (`mcp_complete_tool_call` is `mcp::complete_tool_call`). `WorkflowEngine` is `Workflow`, `WorkflowStep` is `WorkflowStepDefinition` (both in `ish_workflows`) and `DataPlanePolicy` of `ish_data_plane` is `NativeDataPlanePolicy`. `AcpSessionManager`, which nothing used, is removed.
- **`McpClient.call_tool` returns a record**, `types.McpTransportCallToolResponse` (`text`, the text it returned before; `parts`, the tool's content
  in order, images as image parts), instead of a string. A result the server marks `isError` fails the call. MCP `http` is Streamable HTTP
  (revision 2025-11-25); an MCP server spec with transport `sse` is refused with `invalid_request`.
- **Usage and budgets cover the whole run:** compaction summaries, failed attempts, subagents, host subagents and `Fleet` jobs that pass their
  `delegation` on (jobs until the launching run returns) count toward the run's totals and its `max_total_tokens` / `max_cost_usd`. New members
  `DelegationState.usage_scope`, `FleetSubagentRequest.delegation` (required), `AsyncJob.usage` (`JobUsage`: `total`, `in_launching_run`, each a
  `UsageCounts`). Under `max_cost_usd` a call without a price fails with `model_usage_error`.
- **Session subagents:** a subagent's finished run is one `subagent` event of its session (`SubagentEnded`: `tool_call_id`, `name`, `task`, `content`,
  `stop_reason`, and `compactions` when its conversation was compacted); what it did is told by the events under its tool call, not repeated. An agent
  stream's `subagent` event keeps `history` and `events` (`StreamSubagent`).
- **Session prompts** are `PromptPart`s, both ways (`type`, and `text`, `media_type`, `data`, `uri`, `name`, `description`, `mime_type`, `blob`
  where the kind has them): `prompt_parts`, `enqueue` and `update_queued` take them, and `turn_start`, `queue_changed`,
  `checkpoint_restored`, `queue`, `update_queued` and `restore_checkpoint` tell them, so what a session tells can be sent back as it is. The
  kinds are `text`, `image`, `resource_link` and `resource`; another kind (`reasoning` too) and a member a kind does not have are refused with
  `invalid_request`. `ContentPart` is the type of model messages. New text with an image, in Python:
  `session.prompt_parts([{"type": "text", "text": "What is this?"}, {"type": "image", "media_type": "image/png", "data": png_base64}])`.
- **Streams:** `StreamEvent.attempt` on token and reasoning chunks (1 for the first attempt); the new `stream_retry` event (a model reply asked again) carries the new
  attempt's number, counted from 1, so the first retry is 2. Closing or dropping the `AgentStream` of an agent run cancels the run (that of a session turn, from `AgentSession.prompt` or `prompt_parts`, cancels nothing: `cancel()` or closing the session does), and `result()` on a closed stream raises
  `stream_closed`. In every SDK a pull that fails (the stream itself, not the run) surfaces its error once and closes the stream; a run that fails
  ends the loop normally, and `result()` reports the failure. A loop over a closed stream, one released by its handle id included, fails with `stream_closed`, as `next` does, with no cause and no warning, in the Rust SDK too. When the close after a failed pull fails too, its failure is the cause of the one error raised. When a stream fails to start (`spawn_failed`, for one), that error is raised and a failed close of the opened stream is a warning. In Go, a closed object a request holds (a `Skills` on a `Tool`, for one) fails the call with `handle_closed`, not `encode_failed`. Where the agent and a run's options both hold a closed object, the agent's is the one reported, in every SDK. In Go, `AgentStream.Events()` and `SessionEventStream.Events()` are
  `iter.Seq2[event, error]` (`for event, err := range stream.Events()`): a pull error comes once, with the zero event, and ends the loop.
  Generated tool-call ids are `call_` and 24 hex digits, unique in the run. A blocking pull made while an earlier pull of the same stream still waits for the same event
  loop thread is refused in every SDK with `invalid_argument` ("await that pull first"), TypeScript's `next()` included.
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
  sent and the result carries the warning `temperature_dropped`. Claude 4.5 and 4.6 accept another value only without thinking: with an effort set as well, both
  are sent and the provider's error is returned, so set the temperature to 1 or leave one of the two out. 0.2.0 sent the temperature (0.7 when none was set) to every Anthropic model.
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
  request 30 s; given, it limits every request. A `timeout` that is not a number fails with `invalid_type`, and a number that is not above 0 and at most 86400 with `invalid_argument` (a
  session's server spec: `invalid_request`): before, zero or a negative value became 1 ms, a value that was not a number became 30, and a very
  large one failed the call.
- **A slow key store is said.** `ish code` says after 3 seconds that it is waiting for the system's key store, and how to go on without it; before, it waited up to 30 seconds (reading) or 2 minutes (changing) without a word.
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
  their place), and a credential in a server's `args` (the value of a flag or name that says it is one, also inside one argument as in `--header=Authorization: Bearer …`, or what looks like a key, behind any name) is left out the
  same way. Such a session is loaded with its `mcp_servers` like one with `env` or `headers`. Put credentials in `env` and `headers`: the rest of a
  `url` and of `args` is saved as given. Start the first 0.2.1 process while no other process uses the database. Load a
  saved session whose servers have `env` or `headers` with its `mcp_servers` (`Agent.load_session(id, mcp_servers=...)`, ACP `session/load`,
  `POST /api/sessions/{id}/load`); without them the load fails with `invalid_request` and a message that names each server and the variables and
  headers it needs. 0.2.0 saved no sessions of this kind. Only a session database written by a build of 0.2.1 before its release can hold such values: before they are
  erased, an untouched copy of the database is kept beside it (`sessions.db.before-0.2.1`, never written again; without it nothing is erased and the database does not
  open). The values are then erased from the database's files and are not used. **The copy still holds them**: once you have checked that you have the credentials
  elsewhere and the upgrade is good, remove the copy yourself. A database that cannot be
  written opens as it is: nothing is erased, no copy is made, and the store says so in a warning.
- **A member of a run that cannot be read:** `data_plane_policy`, `known_secrets`, `max_total_tokens` and every other plainly read member of a run, a fleet's job
  or an async job is refused with its name before any model call. A `known_secrets` or `max_total_tokens` of the wrong type is `invalid_type` (`max_total_tokens must be
  an integer`); a wrong value of the right type is `invalid_argument`. 0.2.0 dropped it
  silently, so the run went on without its data policy, its secrets or its token limit.
- **Warnings of ish on stderr:** what ish could not do and nobody was waiting for (an approval webhook that was not sent, a failed OTel
  export, a rejected MCP tool, a handle whose release failed) is written to stderr as one line, `ish: warning: ...`, with secrets hidden,
  unless the program sets its own `tracing` subscriber, which then gets it. 0.2.0 said nothing without a subscriber.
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
  `persistence.plan_run_spans` takes and returns it the same way.
- **Depth of JSON values.** Rust reads a request of at most 127 nested lists and objects, the request's own included; a deeper one is `invalid_argument`. An SDK writes at most 200 and fails
  with `encode_failed` above that, also for a value that contains itself.
- **Typed error details are all or nothing for the required members.** When a member an error type requires is missing or of the wrong kind, there are no typed details and reading them raises nothing: `None` in Python,
  `undefined` in TypeScript, `null` in C# and Java, a nil `Details` in Go. In the Rust crate `details` of an error class with documented members is now `Option<...Details>` (for example `BudgetExceededError::details:
  Option<BudgetExceededDetails>`; `BudgetExceededError::new` still takes the record), so read it with `details.as_ref()`. The raw details stay readable on the error (see the next item).
  `details` is the typed record and is only on the classes whose code documents members, in all six SDKs; `IshError.details` is gone (the raw object has its own name, next item). A complete record is as before, optional members left unset. In the Rust crate a required member holding zero or an empty text is now sent
  (`BudgetExceededError::new` with `total_cost_usd: 0.0` used to leave it out). The C function `ish_ffi_error_details` answers `{"details": ...}` with `null` in that case, without `required` and `members`.
- **A typed error you make yourself keeps your record.** `details` of an error you built (`BudgetExceededError("m", details)` and its forms) is that record, as given, also when a required member is missing;
  building it needs no native library. Python, C# and Java used to have Rust write the record in the constructor (with no library it raised the loader's error) and to answer `details` from that writing.
  The raw details are written from the record when they are read, or when the error is raised in a handler, so a change to the record before then is seen.
- **The raw details have a name in all six SDKs:** `error.raw_details` (Python), `error.rawDetails` (TypeScript), `RawDetails` (C#), `RawDetails()` (Go, returning the map and an error),
  `raw_details()` (Rust) and `getRawDetails()` (Java). Every class and the base error have it, and it is the only name of the raw object: `details` is no longer on the base error or on a class without documented members (Python `error.details`, TypeScript `error.details`, the Go field and the Rust `details` of those classes are removed; no alias). In C# `IshException.Details` is renamed to `RawDetails`; the typed `Details` of an error class is unchanged. In Go the field `errors.Error.Details`
  is replaced by the method `RawDetails()`. In Rust `raw_details()` returns `Result<serde_json::Map<String, serde_json::Value>, Error>` (0.2.0 returned a reference; see the next item).
  In Go, assigning a typed error's `Details` replaces its record: raw details and a handler's report are written from what `Details` holds.
- **The raw details of a typed error you made** are what Rust's encoder answers for the record, as in a request: a record that holds `NaN`, an infinity or a lone surrogate is refused with `invalid_argument`
  (0.2.0 wrote its own text for it). In the Rust crate, `raw_details()` carries that refusal in its `Result`: add `?`, and drop a `.clone()` where the map was copied. Raised in a tool, such an error keeps its code and message and
  arrives without details; an `approval_required` one ends the call instead (below). TypeScript is the same: `rawDetails` of an error you made is Rust's writing of the record (it returned the object itself, unchanged).
- **An integer detail that arrives as a whole float** (`7.0`) is the integer `7` in the typed details and in what a failure your host reports carries, inside the records `spent`, `action`, `history` and `approvals` too. The raw details of an error from Rust are what Rust sent. A record you made is returned as you gave it.
- **A host callback that raises `approval_required` with a `spent`, `action`, `history` or `approvals` Rust cannot read**, or with details that cannot be written, ends the call with `host_callback_failed`; the message names the member. No pause is taken, so no budget starts again unseen. A tool's `tool_errors` does not change this. A `spent` with a negative amount cannot be read, as a request's `spent` cannot. An `action` needs a `name`; `arguments` left out or null are none, in `action` and in each entry of `approvals`. An absent or null record is as before. In a record that can be read, an unset member is left out, and so is a member its type does not have, at any depth.
- **The records of an `approval_required` your handler raises** reach ish-server's `202` body, the approval hook and the webhook as the typed details read them (an `action` without `arguments` has `{}`).
- **A stored or rewritten history** (from a session's store, a host persistence object, a checkpoint, a before-model hook, the history of a snapshot being resumed, or a Rust caller of the engine) holds a tool call whose arguments are no object with `{}` (text that holds an object is read as that object), as a run does for its own calls: in the result, the events, a pause and the model's requests. 0.2.0 sent the model the value as it was. The rows a store already holds are not rewritten and not saved again. `runner.transcript.new_run_messages` and `runner.transcript.after_persisted_prefix` read your stored lists the same way. `agent.run` refuses a `history` of yours with such arguments (`invalid_type`). A history whose arguments are objects is unchanged.
- **A workflow run that pauses on a step without an action** raises `approval_required` without `action`; it raised it with an empty object.
- **Loader failures:** a member of an error's details that its type does not document, or one of another kind, is left out of the typed `details` in Python (undocumented) and Go (both); the raw details keep it.
- **The details of a loader failure** (`NativeLibraryError`: `path`, `symbol`, versions) can be read with no library loaded. Python, C# and Java raised the loader failure again on reading them.
- **A model configuration given `null`** (`ModelConfig(None)` in Python, `new ModelConfig(null)` in TypeScript) is given nothing: both make the empty configuration and both still refuse an unknown option. Python raised `TypeError` before. A second argument (`new ModelConfig(null, 123)`) is refused with `invalid_argument` in both.
- **Numbers no 64-bit float can hold** (`1e400`): in a call's arguments `invalid_argument`; in what a host function answers `decode_failed`. One the model wrote in a tool call's arguments follows
  `tool_errors`: the tool is not called and the model is told, or the run fails under `raise`. Events and results show such an argument as text (`"1e+400"`).
- **`ModelFailureDetails.retry_after_seconds`:** the wait the provider's `Retry-After` asked for, when the call failed because that wait is too long. In the Rust crate `ish-models`, `ModelError::ProviderResponse`
  has the public field `retry_after_seconds: Option<f64>`: code that builds it or matches every field must name it, or use `..`.
- **Debug text hides credentials** (0.2.0 hid none). Members that hold a credential, or an object that can hold one, are shown by their names with `<redacted>`: also model configurations, subagents, MCP servers and their `url`, `webhook_url`, and the
  agent inside a session or run request. `base_url`, a remote agent's `url`, an OTLP `endpoint` and an MCP server's `command` and `args` are still shown, so keep credentials out of them. What is sent does not change.
- **An option a method does not declare** (`agent.run("x", bogus=True)`) raises `IshError` with code `invalid_argument`, `unknown option 'bogus'`, in Python (was `TypeError`), as in TypeScript. Catch `InvalidArgumentError` or `IshError`; `except TypeError` no longer does.
- **`null` no longer resets an agent's setting for one run** (TypeScript, in plain JavaScript or without `strictNullChecks`; no declared type allows it).
  0.2.0 laid a `null` of the run's options over the agent's value: `agent.run(prompt, { model: null })` ran with Rust's default model instead of the
  agent's, likewise `model_config: null` and `max_turns: null` (20 turns), and `tools: null` threw a `TypeError`. 0.2.1 reads `null` as not given, so
  the agent's value stays. For another value in one run, give it (`{ max_turns: 20 }`, `{ tools: [] }` for no tools); for the default, use an agent
  built without the setting. Python (`None`), Go, C#, Java and Rust never sent a `null`: nothing changes there. The layers of the C ABI
  (`agent.request.layer`) are read the same way: a `null` in a member the request declares is left out. A member it does not declare, such as
  `temperature` or `source_data`, is kept as written, `null` included, so it still replaces the lower layer's; a run reads neither.
- **A member no one declares** (`A2aRouter(max_mesages=5)`, `Agent(modle="x")`, `new ish.Agent({ modle: "x" })`, an unknown key of a request or of a rule) is refused with `invalid_argument`, `unknown option '<name>'`, in Python and TypeScript alike; Rust refuses it, before anything else of the call. The error's details have the `name` and, where the member is nested, its `path`; the message goes on with `; options are [...]` where the list of names is a public one (a model configuration, a host tool or sub-agent toggle). 0.2.0 ignored some of these silently; a Python keyword or class member it did not declare raised `TypeError`. A workflow node or condition with an unknown member was already `invalid_argument` in 0.2.0, with another message (`node has an unknown member`, `condition has an unexpected member`); all of them now start `unknown option '<name>'`.
- **A data type given a member it does not have** is refused by Rust (Python raised `TypeError`). `ModelConfig` is refused where it is made, in Python and TypeScript alike (`types.ModelConfig(modle=1)`, `new ish.ModelConfig({ modle: 1 })`): `invalid_argument`, `unknown option 'modle'; options are [...]`. Every other Python data type is refused when the value is sent, also in what a handler answers: `invalid_argument`, `unknown option 'modle'`.
- **Only the declaration makes a function asynchronous** in Python: `async def`, `AsyncTool` or `AsyncSubagent`. An `is_async` attribute set on a function is ignored.
- **A `Model` sends what its constructor was given** in Rust, Python and C#: `messages`, `tools`, `timeout` and `model_config` were ignored. `model_config` beside `model` is now refused with `invalid_argument`, and a call's own option replaces the constructor's.
- **Text is sent as it is.** In TypeScript, Go, C# and Rust, a text or a member name such as `"\0ish:NaN\0"` was rewritten on the way to Rust; it no longer is.
- **TypeScript worker threads:** a worker may end at any time, also by `terminate()` and with a call under way: what the call still asks of its functions fails, and the process goes on.
- **A property of a handle** (`warnings()`, `close_warnings()`, `id()`) is read in Python and TypeScript from the answer Rust keeps, as in the other SDKs: each read is a new value, and a change to a list read before is not seen by the next read.
- **TypeScript callbacks** of `on_event`, `on_lifecycle`, a model handler and a storage connector get their request as its declared type, as in the other SDKs: a member Rust sent as null and the type calls optional is `undefined` (`chunk` of a lifecycle request was `null`).
- **TypeScript: `new ModelConfig({...})` keeps the members given.** In 0.2.0 it ignored them and built an empty configuration. A value that is no plain object and an unknown member are `invalid_argument`
  (`extra` holds a member the SDK does not know); `ModelConfig.fromName` returns a `ModelConfig`. A plain object literal still works.
- **`Workflow.warnings()` and `Sandbox.close_warnings()`** return what opening a workflow's store, or closing a sandbox, could not do.
- **Signatures in C# and Java:** C# `Fleet.Drain` and `DrainAsync` take the cancellation first: name the timeout (`Drain(timeoutSeconds: 5)`), as `Drain(5)` no longer compiles. The C# asynchronous forms also take
  a `CancellationToken`. In Java the cancellation is a member of the options: `next(new AgentStreamAdvanceRequest().withCancellation(c))`, `drain(new AsyncFleetDrainRequest().withCancellation(c))`.
- **`eval.suite` with `captures`** (`Evaluation.suite` in the SDKs) takes its cases as they are declared, with the assertions under `expected` and
  `tags` beside it. 0.2.0 refused `expected` and `tags` there, and took assertions only beside `input`, which the declared case does not have; those are now
  refused. Assertions beside `input` belong to `eval.run.prepare`.
- **A claimed save** (`eval.run.save_claimed`, a raw call) takes a whole artifact: one without `input_sha256`, `report_sha256`, `aggregate` or `cases` is `invalid_argument` naming the member (before: its version and `source_cases` were enough). Their values are still not read.
- **An evaluation artifact stored by 0.2.0** is still taken by save, replay, the quality gate, diff and aggregate: a message whose `content` is text is read as one text part, and one without `content` as no parts. The observed cases given to `eval.suite` and `eval.diff` are read the same way. The artifact is not rewritten and its hashes stay as they
  are.
- **`safety_assertions` are run wherever a case with them is taken.** `eval.suite` (`Evaluation.suite`) evaluates them: a case that fails one has `passed: false`, a `failure_reasons` entry `Safety assertion failed: <description>`, and counts as failed in `aggregate`. 0.2.0 took them there and did not run them, so a case could pass a suite while its check failed; only the quality gate ran them. A check of another kind or with another member is now `invalid_argument` from the suite as well. `EvalCase` declares `safety_assertions`: `eval.replay_artifact` returns them (before, it refused the artifact the suite had made from such a case), and `eval.validate_cases`, `eval.run.prepare`, `eval.case` and a claimed run take and run them. `eval.case` also refuses a member of its `case` that is no assertion (before: ignored).
  An artifact 0.2.0 made with a safety check that fails no longer matches its cases: replay, the quality gate, diff, save and aggregation refuse it. Run `eval.suite` again.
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
| MCP `timeout` of zero, below zero, not a number or over 86400 | 1 ms, 30 s or a failed call | `invalid_argument`; `invalid_type` when it is not a number |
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
| `persistence_hooks` in a session | — | Refused with `invalid_argument` |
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
| Approval webhook of a paused run on the agent HTTP server | The host name was looked up and checked before the run was answered | The run is answered at once; the lookup, the check and the post follow, within `webhook_timeout_seconds`, and a webhook that is not sent is logged |

- **`preset: "coding"`** gives every SDK what `ish code` gets: its prompt, the workspace's instructions (`AGENTS.md`, `CLAUDE.md`, `.agents/AGENTS.md`), its tools, shell settings and
  no turn cap of its own. Without a sandbox the agent works in the current folder: it can run commands and change files there, so pass a `Sandbox` to choose another.
- **Instruction files stay in the workspace.** `ish code` and `preset: "coding"` read `AGENTS.md`, `CLAUDE.md` and `.agents/AGENTS.md` only when each is a regular file in that workspace folder once every link is
  resolved, and take its first 256 KiB at most (0.2.0 followed any link and read the whole file). A link within the folder, such as `AGENTS.md` to `CLAUDE.md`, works as before. The warnings `instructions_not_loaded` and
  `instructions_cut` name a file that is left out or cut.
- **A schema no reply can be checked against is refused.** A structured-output schema that follows more than 64 `$ref`, `allOf`, `anyOf` and `oneOf` in a row without a step into the value is refused when it is given: no reply could be
  checked against it.
- **`AgentsMd` reads a file of its own.** It reads only a regular file, at most 1 MiB of it, and leaves a file it did not read whole as it is. For a file named from the current folder (without `..`) a link that leads out of that
  folder is not followed (0.2.0 read and wrote whatever the name led to). A `SKILL.md` over 256 KiB is not loaded.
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
  decision (0.2.0 returned none for a tool that is not built in). A `path`, `command`, `code` or `pattern` that the call is judged by and that is not a
  string fails `check_tool_call` (0.2.0 read it as absent); what an argument the tool is not judged by holds does not matter.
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
- **A `Persistence` or approval resume call refuses a value of the wrong type** with `invalid_type` and writes nothing; `None` or `null` still means not given.
  In 0.2.0 the value was replaced by the default: `save_message` stored an empty message for a `content` that is not a string, filed one under an empty id
  for such a `session_id`, `path` of `Persistence` gave a store in memory, and a resume dropped an `expected_revision` that is not an integer.
- **`fetch_page` refuses a `timeout_seconds`** that is zero, negative or too large to be a length of time with `invalid_argument`, and one that is not a number with `invalid_type`. In 0.2.0 a
  value of about 1.8e19 or more made the call panic, and the other refusals were `unclassified_error`.
- **A read-only sandbox refuses its direct calls as well**: `Sandbox.write_file`, `edit_file`, `delete`, `execute` and process execution fail with `permission_denied`
  when the sandbox was created with `read_only`, like the tools.
- **`Sandbox.execute` leaves nothing running behind a closed sandbox.** Its command runs under the job supervisor, as `Sandbox.bash`'s does. It returns when the
  command ends; before, a background process that kept the output open held the call until its timeout. `Sandbox.close()` ends what a command left running (a
  process in a session of its own too, and on Windows), names what it could not end in `close_warnings()`, and ends a command that still runs, whose call then
  returns its exit code (`-9` on Unix). With `isolated`, background processes outlive the sandbox, as those of `bash` do. The form of the output is unchanged.
  On macOS a program that makes itself a session of its own and whose parent has ended is not found, and outlives the close; on Linux and Windows it is
  ended. On macOS, and on a Linux without pidfds, a process is signalled by its number after a look that it is still the same one, with a short window between
  the two. A process ish did not start, such as one a daemon starts for a command, is never signalled.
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
- **ACP auth methods:** the `env_var:NAME` methods no longer send `type: "env_var"` or `vars`, which the protocol does not define: they are of the protocol's `agent` kind, with the
  variable in `_meta.ish.env`. `ish code` also offers a `terminal` method (to a client with `clientCapabilities.auth.terminal`), `auth/status`, `auth/status_update` and `logout`.
- **`ish code` sign-in and model choice:** new `ish code login`, `logout` and `status`; a stored key is used when no variable is set. ACP sessions have a `model` option
  (`--models` / `ISH_MODELS`).
- **The interactive session of `ish code`** is a client of a stored session, like an editor over ACP:
  - The conversation is stored (`sessions.db`, in `--config-dir` when it is given) and `ish code --resume ID` goes on with it; before, it ended with the process. Delete it with `session/delete` over ACP.
  - `/clear` starts a new session and leaves the old one stored; before, the messages were gone.
  - In `ask` mode the answer is read from the input also when that is not a terminal: the next piped line answers. Before, such a call was always refused. A call that has no preview is shown by its arguments; before, it was refused unseen.
  - The agent can ask a question and, with the new `--mode plan`, present a plan; both are answered at the prompt. A refused `--mode` of `ish code` or `serve-acp` names `plan` among the modes.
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
- A grep of the shared context returns at most 100 lines on each side of a match and 1,000 matches; a tool call that asks for more is refused by its schema.
- A deny rule with `*` matches a command or path that holds a `*` at that place: `rm *` denies `rm *.txt`, `*.env` denies `*x.env`. Before, such a text passed the rule.
- `grep`, `glob` and `ls` of the workspace folder are refused by a deny rule with an absolute path only when the rule can match something in the workspace. Before, any deny rule, `/etc/**` too, refused them.
- Shells that ish starts (the `bash` tool, hooks, sandboxes) get a character set in which `bash` reads a line as ish checked it: the user's when it is UTF-8 or `C`, else `LC_CTYPE=C`. The other language settings stay.
- `eval_code`: the arguments of one call together are held to the size limit of a value.
- With a host storage connector, a save of an approval snapshot that crosses a resume of it is refused, or the resume is.
- A store of async jobs in memory keeps the latest 1,000 jobs that ended, and every running one.
- An approval snapshot whose `data_handles` cannot be read is refused when it is resumed.
- On Windows a permission rule written with `\` means what it means with `/`. In 0.2.0 `secret\**` matched nothing.
- A deny rule that names a folder through a link holds for the folder, by either name. Allow rules are compared as written.
- **Windows:** a path such as `C:name` is refused; give a full or a relative path. An allow rule for `/data/**` does not allow the share `\\data\...`.
- A tool argument takes a secret by its name only when it takes text and the name ends in a word for one (`password`, `api_key`, `ssh_key`, `access_token`, `cookie`, `auth_header`). In a path such as `auth.value` the last part decides. In 0.2.0 any part with such a word marked it.
- **Security, Linux and macOS:** `\` and `c:` in a path or a rule are parts of names for a permission check, as they are for the file system. In 0.2.0 `\` separated, and `x\y/../secret/key` passed a deny rule for `secret/**`. A rule that denies, asks or rejects and is written with `\` holds for the `/` form too (`secret\**` denies `secret/key`), with no drive meaning; a rule that allows holds for the name only.
- An empty `HOME` counts as unset. In 0.2.0 a database path that starts with `~` then named a folder under the current one.
- On Windows a link whose target is written `\\?\C:\…`, and a relative link in a folder of a share, lead a permission check to the file they open, so a deny rule about that file holds. 0.2.0 judged only the written path and followed no link at all.
- **Security:** a permission check judges what the file tools open: one function resolves a path for both, links followed in the order the system follows them, and a `glob` pattern is split into folder and rest once for both. `link/../x` is judged where it leads, `glob` with `/secret/*` as `secret/*` under the call's `path` (a leading `/` says nothing there), and on Windows `\ws\secret\key` on the workspace's drive. The path as written is judged too. 0.2.0 followed no link and did not look at a glob pattern. The check follows the links of the machine it runs on: for a sandbox elsewhere (a container, one your app supplies) only the text is judged, so what must not be read there is better left out of that sandbox.
- **Security:** a rule's pattern is read like a path (`.`, `..`, empty parts). A rule without `paths`, and a rule for no commands whose pattern no path can match (`../x`, `a/*/../b`), are refused with `invalid_argument`. In 0.2.0 they were accepted and denied nothing, as did `secret//**`.
- A `glob` pattern's literal folder (`vendor/lib/*.rs`) is entered also when it is a link; `**` follows none.
- A folder search of `grep` follows no link, to a file or to a folder, and says nothing about the ones it left out; `**`
  of `glob` follows none either, though `glob` and `ls` still list their names. A link the call names is followed and
  judged by where it leads. Before, `grep` read what a link to a file led to, past a deny rule on it.
- A permission rule whose pattern no path can match is refused unless its operations are `execute` alone; name
  `operations: ["execute"]` for the text of a command. Elsewhere than on Windows a deny rule written with `\` is refused
  when its `/` reading can match nothing.
- An absolute rule from the workspace folder as written means the workspace, also through the links that lead to it.
- A permission check judges `//path`, and on Windows a `\\?\` or `\\.\` form, as the file it opens. With a deny rule, a device path, or a share outside the workspace, is refused, and so is any path of more than 2,048 segments.
- `AgentsMd.append_pitfall` raises when `AGENTS.md` cannot be read as UTF-8 text or cannot be written; it ignored the failure, and replaced a file it could not read.
- A tool failure no longer ends the run because its text holds `FATAL:`, `ApprovalRequired`, `SecurityPolicyError` or another such word. A Rust `ToolBackend` returns `ToolCallError::Fatal` from `call_classified` instead, and `HostSubagentInvoker::invoke` returns `Result<String, ToolCallError>`.
- `/stream` of the agent server answers 405 with `Allow: GET, POST` to any other method; it ran the agent for `PUT` or `DELETE`, and answered `HEAD` with 404.
- The `host_callback_failed` error of a tool failure reported without a `code` no longer carries the report's `details`.
- `Context.read_file` of an artifact over 10 MiB is an error.
- A context tool call that would make the store hold more than 1,000 keys or 64 MiB is refused.
- A typed error a handler raises reports the same details in every SDK: the members of its code's class, so a wrongly typed or unlisted member is dropped. An error whose message cannot be read keeps its details.
- An error a handler raises without a message is named by its class in every SDK.
- A text with a lone surrogate is refused with the same message in Python, TypeScript, C# and Java, in a request and in what a handler answers. A handler's error whose message holds one is reported with U+FFFD in its place.
- **C#: what an error and a value hold.** An error's typed `Details` are read afresh on each access, as in Java; 0.2.0 kept one record, so what a caller set on it showed again. An explicit `null` of a struct that is a map value is sent again when the value it came in is; it was left out.
- **Java: a failed asynchronous pull.** A subscriber's `onError` and the future of `nextAsync` receive the `IshError` itself; 0.2.0 handed on a `CompletionException` around it.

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
| `OtelExporter(export_to_memory=True)` keeps every span until it is closed | it keeps at most 4096 spans and 64 MiB of their JSON text, dropping the oldest first; `types.OtelExporterSpansResponse` adds `dropped` (required): how many were dropped. Read the spans while they are kept, or export them to an endpoint |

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
| `Sandbox.process_output_text(**options: Unpack[types._SandboxProcessFormatRequestOptions]) -> types.SandboxProcessFormatResponse` | `Sandbox.process_output_text(**options: Unpack[types._SandboxProcessFormatRequestOptions]) -> str` | returns the text itself, as every answer with only a `text` does |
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
| — | `AgentSession.prompt_parts` | new: `prompt_parts(parts: list[PromptPart])` returns an `AgentStream` |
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
| — | `AgentSession.enqueue(parts: list[types.PromptPart], /, **options: Unpack[types._SessionEnqueueRequestOptions]) -> types.SessionEnqueueResponse` | new: send a message while a turn runs: `steer` at the next safe point, `queue` as the next turn |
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
| Go | `Cancellation.Cancel`, `Cancellation.OnCancel` | `Cancel()` returns an `error`; `OnCancel(fn)` returns the unsubscribe function and an `error` |
| Python | `Cancellation.on_cancel` | the callback may be an `async` function: its type is `Callable[[], Any]` |
| all | `Acp*`, `Acp*.*` | removed with the ACP operations: `Agent.serve_acp()` and `AgentSession` |
| Python, TypeScript | `HandlerOperation` | the value `acp.serve_rpc` is gone |
| TypeScript, C#, Java, Rust | `HandlerOperation.acp_serve_rpc` | removed |
| Python, TypeScript | `ResponseOutcome`, `RouteAction` | each has the new value `method_not_allowed`: the answer of `server.route` to another method on `/stream`, and the outcome that plans its 405 |
| C# | `DataPolicy.unmask` | new optional parameters (`opaquePaths`, `secretInputPaths`, `toolSchema`, `skipPlainPolicySanitization`): name the optional arguments. Code compiled against 0.2.0 must be compiled again |
| Go | `HandlerOperationAcpServeRpc` | removed |
| all | `GuardrailConfiguration*`, `GuardrailConfiguration*.*` | removed with the code `guardrail_configuration` |
| all | `Evaluation.validate_cases`, `EvalValidateCasesResponse.cases` | the cases are `JsonlCase` (`id`, `input` and the assertions), which is what Rust always answered; before, `EvalArtifactCase`, whose other members this operation refuses |
| all | `Sandbox.process_output_text` | every form of it returns the text itself (before: `SandboxProcessFormatResponse`, which held it as its only member) |
| Python, TypeScript, Go, C#, Rust | `RegisterAccessRule.agent_pattern`, `RegisterAccessRule.source_tool_pattern`, `RegisterAccessRule.mode` | optional, with the defaults `*`, `*` and `allow` that Rust gives a member left out. A program that reads them handles an unset value; in Go they are `*string`, in Rust `Option<String>` |
| Rust | `Error.GuardrailConfiguration*` | the variant is removed with its class |
| all | `*Request.extra` | removed: every request is closed, a member it does not declare is refused |
| Python | `_*Options.extra` | removed with the request's `extra` |
| Go | `*Request.MarshalJSON`, `*Request.UnmarshalJSON` | removed with a request's `Extra` |
| Go | `ModelProviderNormalizeResponse.MarshalJSON` | removed: the answer declares `extra` and `extra_body` and holds no name besides its members |
| Python | `ModelProviderNormalizeResponse` | no longer derives from `_Open`, for the same reason |
| all | `ModelSupportsTemperature*`, `ModelSupportsTemperature*.*` | removed: Rust decides whether a temperature is sent |
| all | `Agent*.auto_virtualize`, `Agent*.virtualize_threshold`, `Agent*.tombstone_observations`, `Agent*.tombstone_threshold`, `Agent*.context_compaction`, `Agent*.compaction_turn_threshold`, `Agent*.context_offload` | removed from `Agent` and `AgentRunRequest`: `compaction` and `compaction_ceiling` |
| Python, C# | `Agent()` | the constructor has no parameters for the seven removed options; new ones are `spent`, `compaction`, `compaction_ceiling`, `tool_toggles`, `finish_gate` and `max_tool_result_chars` |
| C# | `Agent.run`, `Agent.stream` | the same parameters are gone and new; name the optional arguments, because the later ones have other positions |
| C# | `Sandbox.execute` | new optional parameter `sessionId` before the cancellation token of the async form: name the optional arguments |
| C# | `Persistence.finish_side_effect` | new optional parameter `claimToken` after `error` (before the cancellation token of the async form): name the optional arguments. Code compiled against 0.2.0 must be compiled again |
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
| Go | `ControlPlaneServer.rate_limit_enabled` | optional (`*bool`): `false` is now told from unset and sent; write `new(true)` or `new(false)` |
| Go | `BlobTable.directory`, `ControlPlaneServer.admin_api_key`, `ControlPlaneServer.blob_dir`, `ControlPlaneServer.ui_dir`, `ControlPlaneServer.workspace`, `HttpServer.auth_token`, `Mailbox.tenant_id`, `McpClient.cwd`, `OtelExporter.api_key`, `OtelExporter.secret_key`, `SecretMasker.session_id` | optional (`*string`): an empty text means something other than a missing one, so the two are now told apart and an empty text is sent; write `new("x")` where you wrote `"x"`, and test for nil before you read |
| Go, Rust | `Agent.sovereign`, `ControlPlaneStartRequest.rate_limit_enabled`, `ModelProviderNormalizeRequest.defer_runtime_validation`, `Tool.unfoldable` | optional (`*bool`, `Option<bool>`): `false` is now told from unset and sent. In Go write `new(true)` or `new(false)`; in Rust the setters take what they took |
| Go, Rust | `EvalCaseRequest.duration_ms` | optional (`*float64`, `Option<f64>`): 0 is now told from unset and sent. In Go write `new(1.5)`; in Rust the setters take what they took |
| Go, Rust | `A2aHistoryRequest.correlation_id`, `A2aMessageCreateRequest.correlation_id`, `A2aMessageInput.correlation_id`, `Agent.context_default_key`, `Agent.context_storage_dir`, `AgentHostRunnerPrepareRequest.config_text`, `AgentRunRequest.context_default_key`, `AgentRunRequest.context_storage_dir`, `ApprovalResumeHistoryRequest.warning`, `ApprovalResumePersistReapprovalRequest.trace_id`, `ApprovalResumeSessionSettleRequest.previous_snapshot_id`, `ApprovalResumeSessionSettleRequest.trace_id`, `ApprovalResumeSettleRequest.previous_snapshot_id`, `ApprovalResumeSettleRequest.trace_id`, `AsyncJobFormatRequest.subagent_name`, `AsyncJobsCallbackResultRequest.error`, `ContextAgentToolsRequest.agent_name`, `ContextAgentToolsRequest.default_key`, `ContextAgentToolsRequest.storage_dir`, `ContextBlackboardActionRequest.agent_name`, `ContextCheckStoragePathRequest.storage_dir`, `ContextFileReadRequest.storage_dir`, `ContextFileWriteRequest.storage_dir`, `ContextOffloadOutputRequest.directory`, `ContextOffloadOutputRequest.entity_name`, `ContextOffloadOutputRequest.span_id`, `ContextPromptRequest.storage_dir`, `ContextSetRequest.author`, `ContextToolActionRequest.agent_name`, `ControlPlaneStartRequest.admin_api_key`, `ControlPlaneStartRequest.blob_dir`, `ControlPlaneStartRequest.ui_dir`, `ControlPlaneStartRequest.workspace`, `DataBlobCreateRequest.directory`, `DataBlobStoreRequest.filename`, `DataBlobStoreRequest.text`, `DataObjectStoreRequest.text`, `EnvFingerprintRequest.base_dir`, `EvalCaseIdRequest.id`, `EvalCaseIdRequest.text`, `EvalCaseRequest.case_id`, `EvalCaseRequest.content`, `EvalCaseRequest.execution_error`, `EvalRunPrepareRequest.run_id`, `EvalRunRecordCaseRequest.assignment_id`, `EvalRunRecordCaseRequest.timer_handle`, `EvalSuiteRequest.handle`, `EventDraft.payload_text`, `EventsAgentToolsRequest.agent_name`, `EventsCallbackRegisterRequest.pattern`, `EventsMailboxCreateRequest.tenant_id`, `EventsPublishRequest.payload_text`, `HostContextStore.storage_dir`, `HttpServerOptions.auth_token`, `McpClientCatalogContinueRequest.next_cursor`, `McpClientRequestRequest.client_version`, `McpClientRequestRequest.protocol_version`, `McpResultAction.prompt_description`, `McpResultAction.uri`, `McpServerCompleteResultRequest.prompt_description`, `McpServerCompleteResultRequest.resource_uri`, `McpServerConfigureRequest.instructions`, `McpServerConfigureRequest.server_name`, `McpServerConfigureRequest.server_version`, `McpServerDispatchRequest.instructions`, `McpServerErrorRequest.message`, `McpTransportStartRequest.cwd`, `McpTransportStartStdioRequest.cwd`, `MemoryGetRequest.scope`, `MemoryRecallRequest.scope`, `MemorySearchRequest.scope`, `ModelConfigRequest.api_key`, `ModelConfigRequest.base_url`, `ModelConfigRequest.reasoning_effort`, `ModelDecideRequest.base_url`, `ModelProviderResolveRequest.base_url`, `OperationResultTool.result_text_field`, `OtelBuildSpanRequest.error`, `OtelBuildSpanRequest.parent_span_id`, `OtelExporterCreateRequest.api_key`, `OtelExporterCreateRequest.endpoint`, `OtelExporterCreateRequest.secret_key`, `OtelExporterCreateRequest.service_name`, `OtelResolveExporterRequest.api_key`, `OtelResolveExporterRequest.endpoint`, `OtelResolveExporterRequest.langfuse_host`, `OtelResolveExporterRequest.secret_key`, `PersistenceIntentUpdateRequest.error`, `PersistenceSessionSaveMessageRequest.content`, `PersistenceSessionSaveMessageRequest.name`, `PersistenceSessionSaveMessageRequest.tool_call_id`, `PersistenceSessionSaveMessageRequest.tool_calls_text`, `PersistenceSideEffectFinishRequest.error`, `PersistenceSideEffectResolveStatusRequest.error`, `PersistenceSnapshotSaveClaimedRequest.payload_text`, `PersistenceSnapshotSaveRequest.payload_text`, `PersistenceSpanLogRequest.entity_type`, `PersistenceSpanLogRequest.output_text`, `PersistenceSpanLogRequest.parent_span_id`, `PersistenceStepResultRequest.step_key`, `PersistenceStepSaveRequest.error`, `PersistenceStepSaveRequest.snapshot_id`, `PersistenceStepSaveRequest.step_key`, `PersistenceTelemetryRequest.error_type`, `PersistenceTelemetryRequest.message`, `PersistenceTelemetryRequest.operation`, `PromptAssembleRequest.context_block`, `RunnerCheckpointValidateControlsRequest.execution_fingerprint`, `SandboxProcessFormatRequest.error_message`, `SandboxProcessFormatRequest.error_type`, `ScratchpadMergeRequest.node_id`, `ScratchpadNormalizeEntriesRequest.node_id`, `SecurityMaskerCreateRequest.session_id`, `ServerNotifyWebhookRequest.host`, `ServerResponsePlanRequest.error`, `ServerResponsePlanRequest.path`, `ServerResponsePlanRequest.reason`, `ServerResponsePlanRequest.resume_url`, `ServerResponsePlanRequest.snapshot_id`, `ServerSseFrameRequest.comment`, `ServerStreamRecordRequest.comment`, `ServerValidateRequestRequest.auth_token`, `SideEffectIntent.error_message`, `SignatureParameter.default_repr`, `SkillsGetRequest.file_path`, `SkillsGetRequest.skill_dir`, `Tool.arguments_field`, `Tool.requires_skill`, `Tool.result_text_field`, `ToolSchemaFromSignatureRequest.description`, `ToolSchemaFromSignatureRequest.name`, `WorkflowCallbackStepFinishRequest.error`, `WorkflowGraphAddNodeRequest.compensate`, `WorkflowGraphAddNodeRequest.output_key`, `WorkflowPositionsNextRequest.step_name`, `WorkflowRunStepRequest.step_key` | optional (`*string`, `Option<String>`): an empty text means something other than a missing one, so the two are now told apart and an empty text is sent. In Go write `new("x")` where you wrote `"x"` and test for nil before you read; in Rust the setters take what they took, and code that reads or builds the field names `Some(..)` |
| Rust | `CryptoSha256Request.data`, `DataBlobStoreRequest.data`, `DataObjectStoreRequest.data` | optional (`Option<Vec<u8>>`): no bytes are a value of their own, apart from none given; the setters take what they took |
| Rust | `HostDescription.layers`, `SecurityMaskerRegisterCapabilityRequest.allowed_argument_paths`, `SecurityMaskerRegisterCapabilityRequest.allowed_targets` | optional (`Option<Vec<…>>`): an empty list means something other than a missing one, so it can now be given; the setters take what they took |
| Python | `McpResultAction.uri` | `str \| None` (was `str`): an empty text is a value of its own, apart from None, and is sent as given. Test for None before you use it |
| Go | `A2aRouter.A2aRouterHandle`, `AgentsMd.AgentsMdHandle`, `AguiStream.AguiStreamHandle`, `ApprovalSession.ApprovalSessionHandle`, `BlobTable.BlobTableHandle`, `Context.ContextHandle`, `ControlPlaneServer.ControlPlaneServerHandle`, `CycleDetector.CycleDetectorHandle`, `DataPolicy.DataPolicyHandle`, `DocumentIndex.DocumentIndexHandle`, `EvalRun.EvalRunHandle`, `EventBus.EventBusHandle`, `Fleet.FleetHandle`, `Graph.GraphHandle`, `Guardrail.GuardrailHandle`, `HttpServer.HttpServerHandle`, `Mailbox.MailboxHandle`, `McpClient.McpClientHandle`, `McpServer.McpServerHandle`, `Memory.MemoryHandle`, `Metrics.MetricsHandle`, `ObjectTable.ObjectTableHandle`, `OtelExporter.OtelExporterHandle`, `Permissions.PermissionsHandle`, `Persistence.PersistenceHandle`, `Plan.PlanHandle`, `Sandbox.SandboxHandle`, `Scratchpad.ScratchpadHandle`, `SecretMasker.SecretMaskerHandle`, `Skills.SkillsHandle`, `Workflow.WorkflowHandle` | removed: the handle id is Rust's own and no other SDK gave it out. Pass the object itself where another one needs it (`Persistence: store`) |
| Java | `A2aRouter.handleId`, `AgentsMd.handleId`, `AguiStream.handleId`, `ApprovalSession.handleId`, `BlobTable.handleId`, `Context.handleId`, `ControlPlaneServer.handleId`, `CycleDetector.handleId`, `DataPolicy.handleId`, `DocumentIndex.handleId`, `EvalRun.handleId`, `EventBus.handleId`, `Fleet.handleId`, `Graph.handleId`, `Guardrail.handleId`, `HttpServer.handleId`, `Mailbox.handleId`, `McpClient.handleId`, `McpServer.handleId`, `Memory.handleId`, `Metrics.handleId`, `ObjectTable.handleId`, `OtelExporter.handleId`, `Permissions.handleId`, `Persistence.handleId`, `Plan.handleId`, `Sandbox.handleId`, `Scratchpad.handleId`, `SecretMasker.handleId`, `SideEffect.handleId`, `Skills.handleId`, `Workflow.handleId` | removed: the handle id is Rust's own and no other SDK gave it out. Pass the object itself where another one needs it |
| Java | `A2aRouter`, `AgentsMd`, `AguiStream`, `ApprovalSession`, `BlobTable`, `Context`, `ControlPlaneServer`, `CycleDetector`, `DataPolicy`, `DocumentIndex`, `EvalRun`, `EventBus`, `Fleet`, `Graph`, `Guardrail`, `HttpServer`, `Mailbox`, `McpClient`, `McpServer`, `Memory`, `Metrics`, `ObjectTable`, `Permissions`, `Persistence`, `Plan`, `Sandbox`, `Scratchpad`, `SecretMasker`, `SideEffect`, `Skills`, `Workflow` | the classes extend the internal `Handled`, and the interface `HandleOwner` is gone. They are still `AutoCloseable` where they were; code that declared a `HandleOwner` names the class itself |
| Go | `Cancellation()` | `NewCancellation` returns `(*Cancellation, error)`: write `cancel, err := ish.NewCancellation()` |
| Python | `A2aRouter.__aexit__`, `AgentsMd.__aexit__`, `AguiStream.__aexit__`, `ApprovalSession.__aexit__`, `BlobTable.__aexit__`, `Context.__aexit__`, `ControlPlaneServer.__aexit__`, `CycleDetector.__aexit__`, `DataPolicy.__aexit__`, `DocumentIndex.__aexit__`, `EvalRun.__aexit__`, `EventBus.__aexit__`, `Fleet.__aexit__`, `Graph.__aexit__`, `Guardrail.__aexit__`, `HttpServer.__aexit__`, `Mailbox.__aexit__`, `McpClient.__aexit__`, `McpServer.__aexit__`, `Memory.__aexit__`, `Metrics.__aexit__`, `ObjectTable.__aexit__`, `OtelExporter.__aexit__`, `Permissions.__aexit__`, `Persistence.__aexit__`, `Plan.__aexit__`, `Sandbox.__aexit__`, `Scratchpad.__aexit__`, `SecretMasker.__aexit__`, `Skills.__aexit__`, `Workflow.__aexit__`, `A2aRouter.__exit__`, `AgentsMd.__exit__`, `AguiStream.__exit__`, `ApprovalSession.__exit__`, `BlobTable.__exit__`, `Context.__exit__`, `ControlPlaneServer.__exit__`, `CycleDetector.__exit__`, `DataPolicy.__exit__`, `DocumentIndex.__exit__`, `EvalRun.__exit__`, `EventBus.__exit__`, `Fleet.__exit__`, `Graph.__exit__`, `Guardrail.__exit__`, `HttpServer.__exit__`, `Mailbox.__exit__`, `McpClient.__exit__`, `McpServer.__exit__`, `Memory.__exit__`, `Metrics.__exit__`, `ObjectTable.__exit__`, `OtelExporter.__exit__`, `Permissions.__exit__`, `Persistence.__exit__`, `Plan.__exit__`, `Sandbox.__exit__`, `Scratchpad.__exit__`, `SecretMasker.__exit__`, `Skills.__exit__`, `Workflow.__exit__`, `AgentStream.__aexit__`, `AgentStream.__exit__` | take the three arguments of the context manager protocol, because the close now keeps what the block raised. A `with` block needs no change; code that calls one of them itself passes `None, None, None` |
| Python | `A2aRouter`, `AgentsMd`, `AguiEvent`, `ApprovalSession`, `BlobTable`, `Context`, `ControlPlaneServer`, `CycleDetector`, `DataPolicy`, `DocumentIndex`, `EventBus`, `Fleet`, `Graph`, `Guardrail`, `HttpServer`, `Mailbox`, `McpClient`, `McpServer`, `Memory`, `Model`, `ObjectTable`, `Permissions`, `Persistence`, `RemoteAgent`, `Sandbox`, `Scratchpad`, `SecretMasker`, `SideEffect`, `Workflow`, `Subagent`, `Tool` | the same classes, now decorated with `@declares`: a keyword argument that the constructor does not declare is refused by Rust with `invalid_argument` (was `TypeError`), as for every other member no one declares. Nothing to change where the arguments are spelled right |
| Go | `types.CaseCapture.Extra`, `types.CostRateProvenance.Extra`, `types.FunctionSignature.Extra`, `types.McpResultAction.Extra`, `types.ModelConfig.Extra`, `types.ModelProvider.Extra`, `types.OperationResultTool.Extra`, `types.OperationTool.Extra`, `types.PendingAction.Extra`, `types.PlanStepUpdate.Extra`, `types.SignatureParameter.Extra`, `types.StreamFailure.Extra` | the field is the member `extra` now (`json:"extra,omitempty"`, was `json:"-"`): only that member fills it. A name the type lacks is kept beside it and written back |
| Python | `types.ModelConfig` | a name of an answer that the class lacks is kept and written back. Nothing to change |
| all | `Tool.skills` | takes the `Skills` object, as `Agent.skills` does, not a handle id. A tool that holds a catalog is gated by that catalog rather than the agent's |
| all | `EvalSuiteRequest.handle` | `persistence` takes the `Persistence` object, as in `Memory(persistence=...)`, not a handle id |
| C# | `Evaluation.build_suite` | the same parameter of the method is `persistence`, and takes the object: name it |
| Python | `_EvalSuiteRequestOptions.handle`, `_AgentRunRequestOptions.stream_handle` | the same two, as named options of the calls: `persistence`, and no `stream_handle` |
| all | `AgentRunRequest.stream_handle` | removed: `Agent.stream` opens and owns its stream |
| C# | `IshException.Details` | renamed to `RawDetails` |
| Python, TypeScript, C#, Rust | `AmbiguityError.details`, `ApprovalRequiredError.details`, `BudgetExceededError.details`, `CheckpointError.details`, `CircularDelegationError.details`, `ContextKeyNotFoundError.details`, `CostConfigurationError.details`, `DataPlanePolicyError.details`, `DataPlanePolicyViolationError.details`, `FileNotFoundError.details`, `GuardrailViolationError.details`, `HostCallbackFailedError.details`, `InvalidDelegationError.details`, `InvalidTypeError.details`, `LifecycleHookFailedError.details`, `MissingHandleError.details`, `ModelFailureError.details`, `ModelUsageError.details`, `NativeCallError.details`, `NativeLibraryError.details`, `PermissionDeniedError.details`, `RecursionDepthExceededError.details`, `SecurityPolicyError.details`, `SessionPersistenceError.details`, `StructuredOutputConfigurationError.details`, `ToolDispatchError.details`, `ToolExecutionError.details`, `TraceError.details` | the typed record is now optional (`None`, `undefined`, `null`, `Option`): absent when a member the class requires was not sent |
| Go | `Error.Details` | removed: read `RawDetails()` |
| Go, Rust | `AsyncHandlerInSyncCallError.details`, `BlobNotFoundError.details`, `CodecError.details`, `FeatureDisabledError.details`, `HandleClosedError.details`, `HandlerTimeoutError.details`, `HostCallbackNotRegisteredError.details`, `ManualReconciliationRequiredError.details`, `McpCatalogError.details`, `RevisionConflictError.details`, `RunnerClosedError.details`, `StatusLookupNotProvidedError.details`, `StreamClosedError.details`, `StreamHandlerFailedError.details`, `StreamNotFinishedError.details`, `StreamNotOpenError.details`, `UnimplementedError.details` | removed: the class documents no members. The raw object is `RawDetails()` (Go) and `raw_details()` (Rust) |
| Python, TypeScript, Rust | `IshError.details` | removed: `details` is only on classes with documented members. The raw object is `raw_details` (Python), `rawDetails` (TypeScript), `raw_details()` (Rust) |
| Rust | `AmbiguityError.raw_details`, `ApprovalRequiredError.raw_details`, `AsyncHandlerInSyncCallError.raw_details`, `BlobNotFoundError.raw_details`, `BudgetExceededError.raw_details`, `CancelledError.raw_details`, `CheckpointError.raw_details`, `CircularDelegationError.raw_details`, `CodecError.raw_details`, `ContextKeyNotFoundError.raw_details`, `CostConfigurationError.raw_details`, `DataPlanePolicyError.raw_details`, `DataPlanePolicyViolationError.raw_details`, `Error.raw_details`, `FeatureDisabledError.raw_details`, `FileNotFoundError.raw_details`, `GuardrailViolationError.raw_details`, `HandleClosedError.raw_details`, `HandlerTimeoutError.raw_details`, `HostCallbackFailedError.raw_details`, `HostCallbackNotRegisteredError.raw_details`, `InvalidArgumentError.raw_details`, `InvalidDelegationError.raw_details`, `InvalidTypeError.raw_details`, `IshError.raw_details`, `LifecycleHookFailedError.raw_details`, `ManualReconciliationRequiredError.raw_details`, `McpCatalogError.raw_details`, `MissingHandleError.raw_details`, `ModelFailureError.raw_details`, `ModelUsageError.raw_details`, `NativeCallError.raw_details`, `NativeLibraryError.raw_details`, `PermissionDeniedError.raw_details`, `RecursionDepthExceededError.raw_details`, `RevisionConflictError.raw_details`, `RunnerClosedError.raw_details`, `SecurityPolicyError.raw_details`, `SessionPersistenceError.raw_details`, `StatusLookupNotProvidedError.raw_details`, `StreamClosedError.raw_details`, `StreamHandlerFailedError.raw_details`, `StreamNotFinishedError.raw_details`, `StreamNotOpenError.raw_details`, `StructuredOutputConfigurationError.raw_details`, `ToolDispatchError.raw_details`, `ToolExecutionError.raw_details`, `TraceError.raw_details`, `UnclassifiedError.raw_details`, `UnimplementedError.raw_details` | returns `Result<serde_json::Map<String, Json>, Error>` (was a reference): add `?`, borrow the map where a reference was passed on, and drop a `.clone()` |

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
| `ish_core::ffi::stream_cursor::disposition` | returned the answer; an unknown outcome released nothing | returns `Result<Value, String>`: an unknown outcome is refused |

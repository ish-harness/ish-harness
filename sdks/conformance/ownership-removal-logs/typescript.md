# TypeScript SDK ownership record

**Scope:** TypeScript SDK source at Rust workspace HEAD `8390787`. This phase is removal-only: no Rust feature was added. The record separates current public wrappers from SDK capabilities already removed, so historical removals are not mistaken for current symbols.

## Current public surface reviewed

| Current TypeScript symbols | Rust owner / call path | Disposition |
|---|---|---|
| `IshClient`, `Agent`, `planAgentRequest`, `ToolDefinition`, host model/tool/policy/lifecycle callback adapters | The planner and runner execute through the native addon and Rust `agent.request.plan` / runner path. Rust selects callbacks; TypeScript serializes requests and invokes the registered host callback. | Keep FFI/DTO conversion, callback invocation, async-runtime adaptation, and cancellation bridging. |
| `ModelCascade` | `model.cascade.normalize`; model execution/fallback is Rust-owned. | Keep as a typed DTO wrapper. |
| `SkillCatalog`, `SubagentSupport`, `HostSubagent` | `skills.*` and `subagent.task.*` operations own catalog state, normalization, and tool descriptors; host subagent functions run only when requested by Rust. | Keep direct wrappers and host callback bridge. |
| `MemoryStore`, `ContextStore`, `ContextCompactor`, `ContextOffloader`, `PromptAssembler`, `BM25Index`, `Plan`, `CycleDetector`, `Metrics`, `MetricsInterceptor`, `GuardrailChecker`, `ObjectTable`, `BlobTable`, `LwwScratchpad` | Each public method forwards to the corresponding Rust `memory.*`, `context.*`, `prompt.*`, `search.*`, `plan.*`, `cycle_detector.*`, `metrics.*`, `guardrails.*`, `object.*`, `data.*`, and `scratchpad.*` operation. Context handle lookup uses a `WeakMap` only to bridge an SDK object to its Rust handle. | Keep typed argument/result projection and handle bridging. No local state/policy implementation was found in the reviewed methods. |
| `AsyncJobStore`, `DurableWorkflow`, `workflowCondition` | `async_jobs.*`, `workflow.graph.*`, `workflow.run_step`, and callback-step ABI execute in Rust. | Keep graph DTO construction, host callback invocation requested by Rust, async/cancellation adapters, and result parsing. |
| `EvaluationClient` | `eval.*` operations own validation, scoring, aggregation, run/artifact state, and formatting. | Keep direct operation wrappers and DTO conversion; the high-level evaluator coordinator is absent. |
| `EventBus`, `DurableMailbox`, `BoundedMailbox` | `events.*` and mailbox operations own event/message state and transitions. | Keep direct Rust operations. Callback-driven EventBus subscription/delivery was removed. |
| `PersistenceStore`, `RunnerCheckpointStore`, `WorkflowPersistenceAdapter` | Rust persistence operations own WAL, trace/span/session/workflow/checkpoint state. `StorageConnector` and workflow adapter callbacks are invoked from Rust through the registered native callback. | Keep persistence wrappers, host storage callback bridge, JSON conversion, and handle lifecycle. |
| `HttpServerPolicy`, `Sandbox`, `DecisionsClient`, `RemoteAgent`, `fetchPage`, `webAgentTools`, `PermissionsManager`, `DataPlanePolicy`, `SecretMasker`, `SecurityClient` | These APIs call existing `server.*`, `sandbox.*`, `model.decide`, `remote_agent.run`, web, permissions, data-policy, secret-masker, and security Rust operations. | Keep direct wrappers. `DataPlanePolicy.evaluateHostCallback` remains a host function invoked by the Rust runner; its `check` signature now contains only inputs accepted by `data_policy.check` (the unused `payload` parameter was removed). |
| `McpProtocol`, `McpServer`, `McpTransportClient`, `A2ARouter`, `ACPServer`, `AGUIEvent` | MCP dispatch/completion, transport lifecycle, A2A routing/message creation, ACP RPC/session completion, and AG-UI validation/encoding call Rust operations. Rust returns action/status data; SDK code invokes the corresponding registered host callback or performs native stdio I/O. | Keep callback lookup/invocation, transport I/O, DTO conversion, and direct Rust operation wrappers. No separate local routing/state policy was found in the reviewed paths. |
| `OTelInterceptor`, `OTelGenAIInterceptor`, environment and tracing/crypto helpers (`captureEnvironmentFingerprint`, trace-context functions, `generateId`, `cryptoInfo`, `sha256`, `modelSupportsTemperature`) | Each helper delegates to an existing Rust operation, including `otel.exporter.*`, environment fingerprint/integrity, trace-context, ID, crypto, and model capability operations. | Keep thin operation wrappers and language-native types. Export timeout milliseconds are converted to the Rust timeout unit in DTO marshalling. |

## Removed TypeScript-only capabilities (historical, absent from the current public surface)

| Removed symbol/capability | Why removed | Existing Rust replacement |
|---|---|---|
| `AGUIStream` local async queue | TypeScript implemented its own queue lifecycle; Rust owned event validation/encoding but not this coordinator. | None. `AGUIEvent` operations remain. |
| `AgentEvaluator`, `AsyncDelegationFleet`, high-level approval-resume coordinator | SDK-side scheduling and state-transition coordinators were not shared Rust-owned capabilities. | Direct `EvaluationClient`, `AsyncJobStore`, and approval-resume operations remain where exposed; the deleted coordinators have no direct replacement. |
| `AgentHttpServer` | The SDK selected routes/status/outcomes around Rust policy helpers. | `HttpServerPolicy` and native transport primitives remain; no SDK listener wrapper is retained. |
| `DocumentIndex` | TypeScript-only fixed-key multi-call convenience with no Rust `DocumentIndex` API. | Callers may use direct `ContextStore` document operations. |
| `ProgressiveContext` / `blackboardTool` convenience | Selected a fixed Blackboard mode/result locally. | Rust `context.agent_tools` descriptor operations remain. |
| `HostObjectTable`, `ContextStore.hostEntries`, `setHostValue`, `getHostValue` | Process-local opaque-object store was not shared with Rust. | JSON context operations and Rust `ObjectTable`/`BlobTable` remain. |
| `RemoteAgent.call`, `RemoteAgent.name` | Local content projection and unused wrapper-only name had no Rust operation. | Use `RemoteAgent.run` and inspect its Rust result DTO. |
| Hidden implicit ContextStore creation for pass-by-reference | Added SDK-owned state and lifecycle absent from the Rust contract. | Pass an explicit `ContextStore` handle. |
| `BlobTable.isBlobHandle` | Exposed Rust's private blob-reference encoding as a TypeScript predicate. | Pass references to Rust-backed blob operations. |
| TypeScript constructor options/precedence on `Agent` | Created hidden request precedence outside Rust planning. | Pass the complete options to `run`/`stream`; Rust plans that request. `Agent.close()` is a compatibility no-op. |
| Per-operation closed-handle prechecks | Duplicated Rust invalid-handle behavior. | Calls reach Rust; idempotent `close()` release guards remain as host resource-lifecycle glue. |
| `DataPlanePolicy.authorize` and local callback normalization/error policy | Duplicated policy-result interpretation outside Rust. | Rust direct `data_policy.*` operations and Rust-requested callback dispatch remain. |
| Extra `duplicateContentLength` argument on `HttpServerPolicy.validateRequest` | The Rust operation at this checkout has no such input. | The public wrapper forwards only the Rust operation's supported request fields. |
| `DataPlanePolicy.check(..., payload?)` unused parameter | `data_policy.check` accepts agent/source/target tool fields only; the parameter was silently ignored. | Removed from `sdks/typescript/src/index.ts`; Go's typed check likewise has no payload. |

## Verification at this checkout

- Rust crate source is unchanged from HEAD `8390787` (`git diff --quiet HEAD -- crates`).
- `npm test` passed: 121 tests, including the TypeScript build.
- The public declaration inventory is regenerated separately by the integrator; removal of the unused `DataPlanePolicy.check` parameter changes the TypeScript declaration surface and must be reflected there.
- This log is an ownership review, not proof that every conditional runtime path is identical. The source-ownership checker and conformance matrix are separate required gates.

## Fresh focused re-review (2026-12-04)

Reviewed the current exported runtime paths for `IshClient`/`Agent`, `SkillCatalog`, `MemoryStore`/`ContextStore`, persistence and `StorageConnector`, `DurableWorkflow`, evaluator, EventBus/mailboxes, sandbox/security, MCP/A2A/ACP/AG-UI, telemetry, and HTTP policy against Rust HEAD `8390787`. No additional high-confidence removal-only issue was found in that slice. Retained implementation is DTO conversion, host callback lookup/invocation, promise/cancellation and connector integer bridging, or native transport I/O. This is a bounded source review, not a zero-ownership proof. No TypeScript files changed in this re-review.

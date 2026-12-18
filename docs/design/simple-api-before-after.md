# Before and after: every public symbol (Python)

Companion to [simple-agent-api.md](simple-agent-api.md). It lists every public symbol of the 0.1.8 Python SDK and what it
becomes with **all fifteen rules** applied (rules 1–7 in section 3 of the proposal, rules 8–15 in section 6.5). Python is
shown; the other five SDKs change identically, spelled per the host-ergonomics table. Rule 14 (short call forms) applies
only to Go and Rust, so it does not show here.

Sections 1–4 are written by hand. Sections 5 and 6 are generated from `sdks/generator/describe/api.json` and the Python API
lock `sdks/generator/api/python.txt`: they cover every facade method and every `IshClient` method of 0.1.8. Async forms
(`*_async`) and context-manager methods are left out; each `_async` method changes exactly like its blocking twin. The
internal list (rule 9) is the first cut from section 6.5 and is the owner's to confirm.

## Summary

| Area | 0.1.8 | Proposed |
|---|---|---|
| Top-level names | 1,375 exports (506 requests, 486 responses, 52 errors, the rest classes and enums) | about 60: `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `Trace`, the public facades, `Cancellation`, `AgentStream`, `AgentRunResponse`, `StreamEvent`, `ModelConfig`, `ProviderKind`; no `IshClient`, no `ClientOptions` |
| Request, response and data types | 1,220 types, exported at the top level | the same 1,220 in `ish.types` (shown as `types.X` below) |
| Errors | 52 at the top level | the same in `ish.errors` |
| `IshClient`, `ClientOptions` | `open`, `close`, `is_closed`, `abi_version`, 5 entry points (`agent_run`, `open_http_server`, …) and 477 operation methods; `ClientOptions.native_library` | removed: there is no client (rule 1) |
| Facades and runtime classes | 55 classes (52 facades, `AgentStream`, `AgentHttpServer`, `AsyncDelegationFleet`) | 45 public classes, plus `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `Trace`; 7 classes are static-only (rule 17) |
| Low-level agent API | `AgentRunRequest`, `AgentHandlers`, `HostTool`, `HostWorkflow`, `HostSubagent`, `ToolDescriptor`, `client.agent_run` | `AgentRunRequest` stays as the per-run override, in `types`; the rest is internal |
| Handler types | `ToolHandler`, `ModelHandler`, `StreamHandler`, `LifecycleHandler`, `PolicyCheckHandler`, `PolicyDecisionHandler`, `StorageHandler`, `StorageCloseHandler`, each with `blocking` / `asynchronous` | internal: plain functions everywhere |

Where the 485 `IshClient` methods go (section 6):

| Destination | Count |
|---|---|
| Moved to an existing facade method | 317 |
| Moved to a new or renamed home (`Agent`, `Fleet`, `HttpServer`, `Trace`, `McpClient.call`, `Model.generate`) | 17 |
| Entry points that become constructors (`agent_run`, `agent_stream`, `open_async_fleet`, `open_http_server`, `open_persistence_connector`) | 5 |
| Internal | 144 |
| Removed with the client (`close`, `is_closed`; `open` is a class method, listed in section 3) | 2 |

What happens to the 600 methods and constructors of the 55 classes (section 5):

| Change | Count |
|---|---|
| Constructors | 69 (the 6 of stateless classes go: rule 17) |
| Operation methods that stay public (optional members as keyword arguments, rule 16; 37 static, rule 17) | 312: 161 with no required member, 109 with 1, 35 with 2, 5 with 3, 2 with 4 |
| … of which return a single-member result bare | 164 |
| … of which are renamed (`get_`, `_text`, `to_`, merged `_with_engine`) | 26 |
| Methods without a request (`close`, properties, stream pulls) | 64 |
| Internal (helper facades, claim protocols, diagnostics, normalisers) | 87 |
| `agent_tools`, replaced by an `Agent` member | 9 |
| Removed (`handle_id`, `opened`, `with_engine`: objects are passed, not ids; `close` of stateless classes) | 53 |

## 1. Agent

| Before (0.1.8) | After (proposed) |
|---|---|
| `IshClient.agent_run(request: AgentRunRequest, handlers: AgentHandlers, cancellation=None) -> AgentRunResponse` | `Agent.run(prompt: str, cancellation: Cancellation \| None = None, **overrides: Unpack[types.AgentRunRequest]) -> AgentRunResponse` |
| `IshClient.agent_stream(request, handlers, cancellation=None) -> AgentStream` | `Agent.stream(prompt: str, cancellation=None, **overrides) -> AgentStream` |
| `IshClient.agent_options_validate(request) -> AgentOptionsValidateResponse` | `Agent.validate() -> None` |
| `AgentRunRequest(agent_name=..., system_prompt=..., ...)` | `Agent(name=..., model=..., instructions=..., tools=[...], ...)` |
| `AgentRunRequest.agent_name` | `Agent.name` |
| `AgentRunRequest.system_prompt`, `.instructions` (alias) | `Agent.instructions` |
| `AgentRunRequest.model: ModelConfig` | `Agent.model: str`, `Agent.model_config: ModelConfig` |
| `AgentRunRequest.context_handle: str` | `Agent.context: Context` |
| `AgentRunRequest.skill_catalog_handle: str` | `Agent.skills: Skills`, `Agent.skill_paths: list[str]` |
| `AgentRunRequest.persistence_handle`, `data_policy_handle`, `secret_masker_handle`, `object_table_handle`, `blob_table_handle` | `Agent.persistence: Persistence`, `Agent.data_policy: DataPolicy`, `Agent.secret_masker: SecretMasker`, `Agent.object_table: ObjectTable`, `Agent.blob_table: BlobTable` |
| `McpClient.create(client, McpTransportStartRequest(command=c)).agent_tools()` passed as tools | `Agent.mcp_servers: list[str]` (rule 18), or `Agent.mcp: list[McpClient]` |
| `ContextStore.agent_tools()`, `MemoryStore.agent_tools()`, `Sandbox.agent_tools()`, `EventBus.agent_tools()`, `Plan.agent_tools()`, `WebTools.agent_tools()`, `McpClient.agent_tools()`, … passed as tools | `Agent.memory: Memory`, `Agent.sandbox: Sandbox`, `Agent.events: EventBus`, `Agent.plan: Plan`, `Agent.web: bool`, `Agent.mcp: list[McpClient]` |
| `AgentHandlers.tools: list[HostTool]` | `Agent.tools: list[Tool]` |
| `AgentHandlers.workflows: list[HostWorkflow]` | `Agent.workflows: list[Tool]` |
| `AgentHandlers.host_subagents: list[HostSubagent]` | `Agent.subagents: list[Subagent]` |
| `AgentHandlers.model: ModelHandler` | `Agent.model_handler: Callable`, `Agent.async_model_handler: Callable` |
| `AgentHandlers.stream: StreamHandler` | `Agent.on_event: Callable` |
| `AgentHandlers.lifecycle: LifecycleHandler` | `Agent.on_lifecycle: Callable` |
| `AgentHandlers.policy_decision: PolicyDecisionHandler` | `Agent.policy: Callable` |
| `AgentHandlers.tool_stages`, `host_persistence`, `draft_model` | `Agent.on_tool_stage: Callable`, `Agent.persistence_hooks: dict[str, Callable]`, `Agent.draft_model_handler: Callable` |
| `AgentRunResponse`, `AgentStream`, `StreamEvent` | unchanged, top level (Q16 proposes `RunResult`) |
| `RemoteAgent(client, RemoteAgentOptions(url=..., ...)).run(...)` | `RemoteAgent(url=None, api_key=None, timeout=None).run(...)` |
| `IshClient.model_generate(ModelGenerateRequest(...))` | `Model(model="openai:gpt-4o").generate(...)`: a value like `Agent` |

## 2. Tools and subagents

| Before (0.1.8) | After (proposed) |
|---|---|
| `HostTool(descriptor=ToolDescriptor(name=n, description=d, parameters=schema), handler=ToolHandler.blocking(f))` | `Tool(n, d, "city: string, days: integer?", f)` |
| `HostTool(descriptor=..., handler=ToolHandler.asynchronous(f))` | `AsyncTool(n, d, "city: string", f)` |
| `ToolDescriptor.parameters` (JSON Schema) | `Tool.parameters: str` (short form, parsed by Rust) or `Tool.schema` (JSON Schema) |
| tool function `f(name: str, arguments: Any, cancellation: Cancellation)` | `f(arguments: dict[str, Any], cancellation: Cancellation)` |
| `ToolDescriptor(read_only=..., requires_approval=..., ...)` | `Tool(n, d, p, f, read_only=..., requires_approval=..., ...)` |
| — | `Tool.asynchronous: bool` |
| `HostSubagent(descriptor=HostSubagentDescriptor(...), handler=ToolHandler.blocking(f))` | `Subagent(name, description, f)` |
| `HostSubagent(..., handler=ToolHandler.asynchronous(f))` | `AsyncSubagent(name, description, f)` |
| `handlers: dict[str, ToolHandler]` on `A2ARouter.send`, `ACPServer.serve_rpc`, `McpServer.handle`, `McpServer.serve_stdio`, `open_http_server`, `open_async_fleet` | `tools: list[Tool]` |
| `policy_engine: ToolHandler`, `handler: ToolHandler`, `fallback: ToolHandler`, `storage: StorageHandler` | `engine: Callable`, `function: Callable`, `fallback: Callable`, `storage: Callable` |
| `DurableWorkflow.run_graph(request, handlers: dict[str, ToolHandler], ...)` | `Graph().add_node("plan", plan_step)`; `Workflow.run_graph(graph: Graph, initial_state, ...)` takes the `Graph` and no handler map (rule 18) |

## 3. Client

| Before (0.1.8) | After (proposed) |
|---|---|
In Rust a client is only an id with an open/closed flag (`ish_ffi_client_open` in `crates/ish-core/src/ffi/c_api.rs`): it
owns no handles and no state, and isolates nothing, because every handle is process-wide. `ClientOptions` has one member,
`native_library`, which the `ISH_NATIVE_LIBRARY` environment variable already sets. So the client goes (rule 1).

| Before (0.1.8) | After (proposed) |
|---|---|
| `IshClient.open(options: ClientOptions) -> IshClient` | removed |
| `ClientOptions(native_library=...)` | removed: set `ISH_NATIVE_LIBRARY` (Rust ignores it, as today) |
| creating any object: `X.create(client, ...)` | `X(...)`; no constructor takes a client |
| `IshClient.close()`, `is_closed()`, `with IshClient.open(...)` | removed; each object still has its own `close` |
| `IshClient.abi_version()` | internal (the kernels check it when they load the library) |
| 477 operation methods and 5 entry points | see section 6 for where each one goes |
| errors with code `client_closed` | gone from the public surface; the code stays in Rust for the kernels |

## 4. Types and namespaces

| Before (0.1.8) | After (proposed) |
|---|---|
| `from ish import ContextSetRequest, ContextEntry, ...` | `from ish import types`, then `types.ContextSetRequest`, `types.ContextEntry` |
| `from ish import ApprovalRequiredError, ...` | `from ish.errors import ApprovalRequiredError` |
| `AgentRunRequest` (85 members, aliases) | `types.AgentRunRequest`: `name`, `instructions` (no aliases), `model` + `model_config`, `skill_paths`, the new handle members of section 1 |
| `AGUIEventOptions`, `DecisionsClientOptions`, `DurableWorkflowOptions`, `ProgressiveContextOptions`, `RemoteAgentOptions` | removed: their members are constructor parameters |
| `HostTool`, `HostWorkflow`, `HostSubagent`, `HostSubagentDescriptor`, `ToolDescriptor`, `AgentHandlers` and the eight handler types | internal |
| — | new: `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `Trace` |

## 5. Facades and runtime classes (generated)

Renames (rule 11): `ContextStore` → `Context`, `MemoryStore` → `Memory`, `SkillCatalog` → `Skills`, `PersistenceStore` →
`Persistence`, `PermissionsManager` → `Permissions`, `GuardrailChecker` → `Guardrail`, `A2ARouter` → `A2aRouter`,
`ACPServer` → `AcpServer`, `AGUIEvent` → `AguiEvent`, `AGUIStream` → `AguiStream`, `BM25Index` → `Bm25Index`,
`OTelInterceptor` → `Otel`, `DataPlanePolicy` → `DataPolicy`, `DurableWorkflow` → `Workflow`, `WorkflowGraphBuilder` →
`Graph`, `MetricsInterceptor` → `Metrics`, `AgentsMdMemory` → `AgentsMd`, `ApprovalResumeSession` → `ApprovalSession`,
`TransactionalSideEffect` → `SideEffect`, `EvaluationClient` → `Evaluation`, `SecurityClient` → `Security`,
`DecisionsClient` → `Decisions`, `AsyncDelegationFleet` → `Fleet`, `AgentHttpServer` → `HttpServer`.

Internal (rule 9): `SubagentSupport`, `PromptAssembler`, `PromptCache`, `ToolDefinitions`, `ContextOffloader`,
`ContextCompactor`, `RunnerRegisters`, `RunnerCheckpointStore`, `ModelProviders`, `ProgressiveContext`.

How to read a row: "N positional" means N required request members became parameters; "no request object" means none did;
`**options: Unpack[types.X]` means the optional members of `X` are keyword arguments (rule 16); "static" means the class
holds no state and the method is called on the class (rule 17);
"bare result" means the response had one member and the method returns it; "—" means the method is not public any more.
`Callable` is a plain function: `(arguments, cancellation) -> result` for tools and engines.

### `A2ARouter` → `A2aRouter`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `A2ARouter.create(client: IshClient, request: A2aCreateRequest) -> A2ARouter` | `A2aRouter(**options: Unpack[types.A2aCreateRequest])` | constructor |
| `A2ARouter.attach(client: IshClient, handle: str) -> A2ARouter` | `A2aRouter.attach(handle: str) -> A2aRouter` | constructor |
| `A2ARouter.append_message(request: A2aMessageAppendRequest) -> A2aMessageAppendResponse` | `A2aRouter.append_message(**options: Unpack[types.A2aMessageAppendRequest]) -> bool` | no request object, bare result |
| `A2ARouter.clear(request: A2aClearRequest) -> A2aClearResponse` | `A2aRouter.clear() -> bool` | no request object, bare result |
| `A2ARouter.close() -> None` | `A2aRouter.close() -> None` | renamed class |
| `A2ARouter.create_message(request: A2aMessageCreateRequest) -> A2aMessageCreateResponse` | `A2aRouter.create_message(**options: Unpack[types.A2aMessageCreateRequest]) -> types.A2aMessage` | no request object, bare result |
| `A2ARouter.handle_id() -> str` | — | removed: plumbing |
| `A2ARouter.history(request: A2aHistoryRequest) -> A2aHistoryResponse` | `A2aRouter.history(**options: Unpack[types.A2aHistoryRequest]) -> list[types.A2aMessage]` | no request object, bare result |
| `A2ARouter.limits(request: A2aLimitsRequest) -> A2aLimitsResponse` | `A2aRouter.limits() -> types.A2aLimitsResponse` | no request object |
| `A2ARouter.register_endpoint(request: A2aEndpointRegisterRequest) -> A2aEndpointRegisterResponse` | `A2aRouter.register_endpoint(name: str, **options: Unpack[types.A2aEndpointRegisterRequest]) -> bool` | 1 positional, bare result |
| `A2ARouter.route_message(request: A2aMessageRouteRequest) -> A2aMessageRouteResponse` | `A2aRouter.route_message(message: types.A2aMessage) -> types.A2aMessageRouteResponse` | 1 positional |
| `A2ARouter.send(request: A2aMessageSendRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> A2aMessageSendResponse` | `A2aRouter.send(message: types.A2aMessage, tools: list[Tool], cancellation: Cancellation \| None=None, **options: Unpack[types.A2aMessageSendRequest]) -> types.A2aMessageSendResponse` | functions, no wrappers, 1 positional |
| `A2ARouter.stats(request: A2aStatsRequest) -> A2aStatsResponse` | `A2aRouter.stats() -> types.A2aStatsResponse` | no request object |
| `A2ARouter.unregister_endpoint(request: A2aEndpointUnregisterRequest) -> A2aEndpointUnregisterResponse` | `A2aRouter.unregister_endpoint(name: str) -> bool` | 1 positional, bare result |

### `ACPServer` → `AcpServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ACPServer.create(client: IshClient, request: AcpCreateRequest) -> ACPServer` | `AcpServer()` | constructor |
| `ACPServer.attach(client: IshClient, handle: str) -> ACPServer` | `AcpServer.attach(handle: str) -> AcpServer` | constructor |
| `ACPServer.close() -> None` | `AcpServer.close() -> None` | renamed class |
| `ACPServer.complete_turn(request: AcpCompleteTurnRequest) -> AcpCompleteTurnResponse` | `AcpServer.complete_turn(response: Any, **options: Unpack[types.AcpCompleteTurnRequest]) -> types.AcpCompleteTurnResponse` | 1 positional |
| `ACPServer.handle_id() -> str` | — | removed: plumbing |
| `ACPServer.handle_rpc(request: AcpHandleRpcRequest) -> AcpHandleRpcResponse` | `AcpServer.handle_rpc(**options: Unpack[types.AcpHandleRpcRequest]) -> types.AcpHandleRpcResponse` | no request object |
| `ACPServer.serve_rpc(request: AcpServeRpcRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> AcpServeRpcResponse` | `AcpServer.serve_rpc(request: str, tools: list[Tool], cancellation: Cancellation \| None=None, **options: Unpack[types.AcpServeRpcRequest]) -> Any` | functions, no wrappers, 1 positional, bare result |
| `ACPServer.session_status(request: AcpSessionStatusRequest) -> AcpSessionStatusResponse` | `AcpServer.session_status(**options: Unpack[types.AcpSessionStatusRequest]) -> str \| None` | no request object, bare result |

### `AGUIEvent` → `AguiEvent`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AGUIEvent.__init__(client: IshClient, options: AGUIEventOptions) -> None` | `AguiEvent(event_type: types.AguiEventType \| None = None, data: Any \| None = None, timestamp: float \| None = None)` | constructor |
| `AGUIEvent.close() -> None` | `AguiEvent.close() -> None` | renamed class |
| `AGUIEvent.handle_id() -> str` | — | removed: plumbing |
| `AGUIEvent.to_sse(request: AguiEventSseRequest) -> AguiEventSseResponse` | `AguiEvent.sse() -> types.AguiEventSseResponse` | renamed (`_text` / no `to_`), no request object |
| `AGUIEvent.validate(request: AguiEventValidateRequest) -> AguiEventValidateResponse` | `AguiEvent.validate() -> types.AguiEventValidateResponse` | no request object |

### `AGUIStream` → `AguiStream`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AGUIStream.create(client: IshClient, request: AguiStreamCreateRequest) -> AGUIStream` | `AguiStream()` | constructor |
| `AGUIStream.attach(client: IshClient, handle: str) -> AGUIStream` | `AguiStream.attach(handle: str) -> AguiStream` | constructor |
| `AGUIStream.close() -> None` | `AguiStream.close() -> None` | renamed class |
| `AGUIStream.close_stream(request: AguiStreamCloseRequest) -> AguiStreamCloseResponse` | `AguiStream.close_stream() -> bool` | no request object, bare result |
| `AGUIStream.emit(request: AguiStreamEmitRequest) -> AguiStreamEmitResponse` | `AguiStream.emit(event_type: types.AguiEventType, **options: Unpack[types.AguiStreamEmitRequest]) -> float` | 1 positional, bare result |
| `AGUIStream.handle_id() -> str` | — | removed: plumbing |
| `AGUIStream.receive(request: AguiStreamReceiveRequest) -> AguiStreamReceiveResponse` | `AguiStream.receive(**options: Unpack[types.AguiStreamReceiveRequest]) -> types.AguiStreamReceiveResponse` | no request object |

### `AgentHttpServer` → `HttpServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AgentHttpServer.address(request: HttpServerAddressRequest) -> HttpServerAddressResponse` | `HttpServer.address() -> types.HttpServerAddressResponse` | no request object |
| `AgentHttpServer.close() -> None` | `HttpServer.close() -> None` | renamed class |
| `AgentHttpServer.handle_id() -> str` | — | removed: plumbing |
| `AgentHttpServer.opened() -> HttpServerOpenResponse` | — | removed: plumbing |
| `AgentHttpServer.start(request: HttpServerStartRequest) -> HttpServerStartResponse` | `HttpServer.start() -> types.HttpServerStartResponse` | no request object |
| `AgentHttpServer.stop(request: HttpServerStopRequest) -> HttpServerStopResponse` | `HttpServer.stop(**options: Unpack[types.HttpServerStopRequest]) -> types.HttpServerStopResponse` | no request object |

### `AgentStream`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AgentStream.close() -> None` | `AgentStream.close() -> None` | unchanged |
| `AgentStream.next() -> StreamEvent \| None` | `AgentStream.next() -> StreamEvent \| None` | unchanged |
| `AgentStream.request(n: int) -> AgentStreamDemandResponse` | `AgentStream.request(n: int) -> types.AgentStreamDemandResponse` | unchanged |
| `AgentStream.result() -> AgentRunResponse \| None` | `AgentStream.result() -> AgentRunResponse \| None` | unchanged |

### `AgentsMdMemory` → `AgentsMd`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AgentsMdMemory.create(client: IshClient, request: AgentsMdCreateRequest) -> AgentsMdMemory` | `AgentsMd(**options: Unpack[types.AgentsMdCreateRequest])` | constructor |
| `AgentsMdMemory.attach(client: IshClient, handle: str) -> AgentsMdMemory` | `AgentsMd.attach(handle: str) -> AgentsMd` | constructor |
| `AgentsMdMemory.append(request: AgentsMdAppendRequest) -> None` | `AgentsMd.append(**options: Unpack[types.AgentsMdAppendRequest]) -> None` | no request object |
| `AgentsMdMemory.append_pitfall(request: AgentsMdAppendPitfallRequest) -> None` | `AgentsMd.append_pitfall(**options: Unpack[types.AgentsMdAppendPitfallRequest]) -> None` | no request object |
| `AgentsMdMemory.close() -> None` | `AgentsMd.close() -> None` | renamed class |
| `AgentsMdMemory.handle_id() -> str` | — | removed: plumbing |
| `AgentsMdMemory.load(request: AgentsMdLoadRequest) -> AgentsMdLoadResponse` | `AgentsMd.load() -> str` | no request object, bare result |
| `AgentsMdMemory.path() -> str \| None` | `AgentsMd.path() -> str \| None` | renamed class |

### `ApprovalResumeSession` → `ApprovalSession`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ApprovalResumeSession.create(client: IshClient, request: ApprovalResumeSessionBeginRequest) -> ApprovalResumeSession` | `ApprovalSession(persistence: Persistence, snapshot_id: str, **options: Unpack[types.ApprovalResumeSessionBeginRequest])` | constructor |
| `ApprovalResumeSession.attach(client: IshClient, handle: str) -> ApprovalResumeSession` | `ApprovalSession.attach(handle: str) -> ApprovalSession` | constructor |
| `ApprovalResumeSession.close() -> None` | `ApprovalSession.close() -> None` | renamed class |
| `ApprovalResumeSession.finish(request: ApprovalResumeSessionFinishRequest) -> ApprovalResumeSessionFinishResponse` | `ApprovalSession.finish(**options: Unpack[types.ApprovalResumeSessionFinishRequest]) -> bool` | no request object, bare result |
| `ApprovalResumeSession.handle_id() -> str` | — | removed: plumbing |
| `ApprovalResumeSession.history(request: ApprovalResumeHistoryRequest) -> ApprovalResumeHistoryResponse` | `ApprovalSession.history(history: list[types.ChatMessage], action_results: list[types.ActionResult], **options: Unpack[types.ApprovalResumeHistoryRequest]) -> list[types.ChatMessage]` | 2 positional, bare result |
| `ApprovalResumeSession.inspect(request: ApprovalResumeSessionInspectRequest) -> ApprovalResumeSessionInspectResponse` | `ApprovalSession.inspect(**options: Unpack[types.ApprovalResumeSessionInspectRequest]) -> types.ApprovalResumeSessionInspectResponse` | no request object |
| `ApprovalResumeSession.save_progress(request: ApprovalResumeSessionSaveProgressRequest) -> ApprovalResumeSessionSaveProgressResponse` | `ApprovalSession.save_progress(history: list[types.ChatMessage]) -> types.ApprovalResumeSessionSaveProgressResponse` | 1 positional |
| `ApprovalResumeSession.settle(request: ApprovalResumeSessionSettleRequest) -> ApprovalResumeSessionSettleResponse` | `ApprovalSession.settle(outcome: types.ResumeOutcome, **options: Unpack[types.ApprovalResumeSessionSettleRequest]) -> types.ApprovalResumeSessionSettleResponse` | 1 positional |
| `ApprovalResumeSession.state(request: ApprovalResumeSessionStateRequest) -> ApprovalResumeSessionStateResponse` | `ApprovalSession.state() -> types.ApprovalResumeSessionStateResponse` | no request object |

### `AsyncDelegationFleet` → `Fleet`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AsyncDelegationFleet.cancel(request: AsyncFleetCancelRequest) -> AsyncFleetCancelResponse` | `Fleet.cancel(job_id: str) -> types.AsyncFleetCancelResponse` | 1 positional |
| `AsyncDelegationFleet.close() -> None` | `Fleet.close() -> None` | renamed class |
| `AsyncDelegationFleet.drain(request: AsyncFleetDrainRequest) -> AsyncFleetDrainResponse` | `Fleet.drain(**options: Unpack[types.AsyncFleetDrainRequest]) -> types.AsyncFleetDrainResponse` | no request object |
| `AsyncDelegationFleet.get(request: AsyncFleetGetRequest) -> AsyncFleetGetResponse` | `Fleet.get(job_id: str) -> types.AsyncJob \| None` | 1 positional, bare result |
| `AsyncDelegationFleet.handle_id() -> str` | — | removed: plumbing |
| `AsyncDelegationFleet.launch(request: AsyncFleetLaunchRequest) -> AsyncFleetLaunchResponse` | `Fleet.launch(subagent_name: str, **options: Unpack[types.AsyncFleetLaunchRequest]) -> types.AsyncFleetLaunchResponse` | 1 positional |
| `AsyncDelegationFleet.list(request: AsyncFleetListRequest) -> AsyncFleetListResponse` | `Fleet.list() -> list[types.AsyncJob]` | no request object, bare result |
| `AsyncDelegationFleet.opened() -> AsyncJobsOpenFleetResponse` | — | removed: plumbing |
| `AsyncDelegationFleet.register_subagent(request: AsyncFleetRegisterSubagentRequest) -> AsyncFleetRegisterSubagentResponse` | `Fleet.register_subagent(name: str) -> types.AsyncFleetRegisterSubagentResponse` | 1 positional |
| `AsyncDelegationFleet.tool_action(request: AsyncFleetToolActionRequest) -> AsyncFleetToolActionResponse` | — | internal |
| `AsyncDelegationFleet.tool_definitions(request: AsyncFleetToolDefinitionsRequest) -> AsyncFleetToolDefinitionsResponse` | — | internal |

### `AsyncJobStore`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AsyncJobStore.create(client: IshClient, request: AsyncJobsCreateRequest) -> AsyncJobStore` | `AsyncJobStore(**options: Unpack[types.AsyncJobsCreateRequest])` | constructor |
| `AsyncJobStore.attach(client: IshClient, handle: str) -> AsyncJobStore` | `AsyncJobStore.attach(handle: str) -> AsyncJobStore` | constructor |
| `AsyncJobStore.callback_result(request: AsyncJobsCallbackResultRequest) -> AsyncJobsCallbackResultResponse` | `AsyncJobStore.callback_result(job_id: str, **options: Unpack[types.AsyncJobsCallbackResultRequest]) -> types.AsyncJobsCallbackResultResponse` | 1 positional |
| `AsyncJobStore.cancel(request: AsyncJobsCancelRequest) -> AsyncJobsCancelResponse` | `AsyncJobStore.cancel(**options: Unpack[types.AsyncJobsCancelRequest]) -> types.AsyncJob \| None` | no request object, bare result |
| `AsyncJobStore.cancel_claimed(request: AsyncJobsCancelClaimedRequest) -> AsyncJobsCancelClaimedResponse` | — | internal |
| `AsyncJobStore.claim(request: AsyncJobsClaimRequest) -> AsyncJobsClaimResponse` | `AsyncJobStore.claim(worker_id: str, lease_seconds: float) -> Any \| None` | 2 positional, bare result |
| `AsyncJobStore.close() -> None` | `AsyncJobStore.close() -> None` | unchanged |
| `AsyncJobStore.complete(request: AsyncJobsCompleteRequest) -> AsyncJobsCompleteResponse` | `AsyncJobStore.complete(**options: Unpack[types.AsyncJobsCompleteRequest]) -> types.AsyncJob \| None` | no request object, bare result |
| `AsyncJobStore.complete_claimed(request: AsyncJobsCompleteClaimedRequest) -> AsyncJobsCompleteClaimedResponse` | — | internal |
| `AsyncJobStore.fail(request: AsyncJobsFailRequest) -> AsyncJobsFailResponse` | `AsyncJobStore.fail(**options: Unpack[types.AsyncJobsFailRequest]) -> types.AsyncJob \| None` | no request object, bare result |
| `AsyncJobStore.fail_claimed(request: AsyncJobsFailClaimedRequest) -> AsyncJobsFailClaimedResponse` | — | internal |
| `AsyncJobStore.get(request: AsyncJobsGetRequest) -> AsyncJobsGetResponse` | `AsyncJobStore.get(**options: Unpack[types.AsyncJobsGetRequest]) -> types.AsyncJob \| None` | no request object, bare result |
| `AsyncJobStore.handle_id() -> str` | — | removed: plumbing |
| `AsyncJobStore.launch(request: AsyncJobsLaunchRequest) -> AsyncJobsLaunchResponse` | `AsyncJobStore.launch(**options: Unpack[types.AsyncJobsLaunchRequest]) -> types.AsyncJob \| None` | no request object, bare result |
| `AsyncJobStore.list(request: AsyncJobsListRequest) -> AsyncJobsListResponse` | `AsyncJobStore.list() -> list[types.AsyncJob]` | no request object, bare result |
| `AsyncJobStore.reconcile(request: AsyncJobsReconcileRequest) -> AsyncJobsReconcileResponse` | — | internal |
| `AsyncJobStore.release_claim(request: AsyncJobsReleaseRequest) -> AsyncJobsReleaseResponse` | — | internal |
| `AsyncJobStore.renew(request: AsyncJobsRenewRequest) -> AsyncJobsRenewResponse` | — | internal |
| `AsyncJobStore.tool_action(request: AsyncJobsToolActionRequest) -> AsyncJobsToolActionResponse` | `AsyncJobStore.tool_action(tool_name: types.SubagentToolName, arguments: Any, **options: Unpack[types.AsyncJobsToolActionRequest]) -> types.AsyncJobsToolActionResponse` | 2 positional |
| `AsyncJobStore.update(request: AsyncJobsUpdateRequest) -> AsyncJobsUpdateResponse` | `AsyncJobStore.update(**options: Unpack[types.AsyncJobsUpdateRequest]) -> types.AsyncJob \| None` | no request object, bare result |
| `AsyncJobStore.update_claimed(request: AsyncJobsUpdateClaimedRequest) -> AsyncJobsUpdateClaimedResponse` | — | internal |

### `BM25Index` → `Bm25Index`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BM25Index.create(client: IshClient, request: Bm25CreateRequest) -> BM25Index` | `Bm25Index(**options: Unpack[types.Bm25CreateRequest])` | constructor |
| `BM25Index.attach(client: IshClient, handle: str) -> BM25Index` | `Bm25Index.attach(handle: str) -> Bm25Index` | constructor |
| `BM25Index.add_document(request: Bm25AddRequest) -> Bm25AddResponse` | `Bm25Index.add_document(text: str, **options: Unpack[types.Bm25AddRequest]) -> int` | 1 positional, bare result |
| `BM25Index.close() -> None` | `Bm25Index.close() -> None` | renamed class |
| `BM25Index.handle_id() -> str` | — | removed: plumbing |
| `BM25Index.num_docs(request: Bm25NumDocsRequest) -> Bm25NumDocsResponse` | `Bm25Index.num_docs() -> int` | no request object, bare result |
| `BM25Index.search(request: Bm25SearchRequest) -> Bm25SearchResponse` | `Bm25Index.search(query: str, **options: Unpack[types.Bm25SearchRequest]) -> list[types.Bm25Hit]` | 1 positional, bare result |
| `BM25Index.tokenize(request: Bm25TokenizeRequest) -> Bm25TokenizeResponse` | `Bm25Index.tokenize(text: str) -> list[str]` | 1 positional, bare result |

### `BlobTable`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BlobTable.create(client: IshClient, request: DataBlobCreateRequest) -> BlobTable` | `BlobTable(**options: Unpack[types.DataBlobCreateRequest])` | constructor |
| `BlobTable.attach(client: IshClient, handle: str) -> BlobTable` | `BlobTable.attach(handle: str) -> BlobTable` | constructor |
| `BlobTable.cache_stats(request: DataBlobCacheStatsRequest) -> DataBlobCacheStatsResponse` | `BlobTable.cache_stats() -> types.DataBlobCacheStatsResponse` | no request object |
| `BlobTable.clear(request: DataBlobClearRequest) -> None` | `BlobTable.clear() -> None` | no request object |
| `BlobTable.clear_cache(request: DataBlobClearCacheRequest) -> None` | `BlobTable.clear_cache() -> None` | no request object |
| `BlobTable.close() -> None` | `BlobTable.close() -> None` | unchanged |
| `BlobTable.contains(request: DataBlobContainsRequest) -> DataBlobContainsResponse` | `BlobTable.contains(reference: str) -> bool` | 1 positional, bare result |
| `BlobTable.delete(request: DataBlobDeleteRequest) -> DataBlobDeleteResponse` | `BlobTable.delete(reference: str) -> bool` | 1 positional, bare result |
| `BlobTable.get(request: DataBlobGetRequest) -> DataBlobGetResponse` | `BlobTable.get(reference: str) -> types.DataBlobGetResponse` | 1 positional |
| `BlobTable.get_path(request: DataBlobPathRequest) -> DataBlobPathResponse` | `BlobTable.path(reference: str) -> str` | renamed (no `get_`), 1 positional, bare result |
| `BlobTable.handle_id() -> str` | — | removed: plumbing |
| `BlobTable.len(request: DataBlobLenRequest) -> DataBlobLenResponse` | `BlobTable.len() -> types.DataBlobLenResponse` | no request object |
| `BlobTable.metadata(request: DataBlobMetadataRequest) -> DataBlobMetadataResponse` | `BlobTable.metadata(reference: str) -> types.BlobMetadata \| None` | 1 positional, bare result |
| `BlobTable.purge(request: DataBlobPurgeRequest) -> None` | `BlobTable.purge() -> None` | no request object |
| `BlobTable.store(request: DataBlobStoreRequest) -> DataBlobStoreResponse` | `BlobTable.store(**options: Unpack[types.DataBlobStoreRequest]) -> types.DataBlobStoreResponse` | no request object |

### `BoundedMailbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BoundedMailbox.create(client: IshClient, request: EventsMailboxCreateRequest) -> BoundedMailbox` | `BoundedMailbox(**options: Unpack[types.EventsMailboxCreateRequest])` | constructor |
| `BoundedMailbox.attach(client: IshClient, handle: str) -> BoundedMailbox` | `BoundedMailbox.attach(handle: str) -> BoundedMailbox` | constructor |
| `BoundedMailbox.close() -> None` | `BoundedMailbox.close() -> None` | unchanged |
| `BoundedMailbox.drain_delivery_gaps(request: EventsMailboxDeliveryGapsRequest) -> EventsMailboxDeliveryGapsResponse` | `BoundedMailbox.drain_delivery_gaps() -> list[types.DeliveryGap]` | no request object, bare result |
| `BoundedMailbox.handle_id() -> str` | — | removed: plumbing |
| `BoundedMailbox.pop(request: EventsMailboxPopRequest) -> EventsMailboxPopResponse` | `BoundedMailbox.pop() -> types.MailboxMessage \| None` | no request object, bare result |
| `BoundedMailbox.send(request: EventsMailboxSendRequest) -> EventsMailboxSendResponse` | `BoundedMailbox.send(**options: Unpack[types.EventsMailboxSendRequest]) -> int` | no request object, bare result |
| `BoundedMailbox.static_telemetry_tags(request: EventsMailboxTelemetryTagsRequest) -> EventsMailboxTelemetryTagsResponse` | — | internal |
| `BoundedMailbox.stats(request: EventsMailboxStatsRequest) -> EventsMailboxStatsResponse` | `BoundedMailbox.stats() -> types.EventsMailboxStatsResponse` | no request object |

### `CodeEvaluator`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `CodeEvaluator.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `CodeEvaluator.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | `Agent(sandbox=)` | internal: pass the object to `Agent` |
| `CodeEvaluator.close() -> None` | — | removed: a static class holds nothing to close |
| `CodeEvaluator.eval_code(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | `CodeEvaluator.eval_code(code: str) -> str` | 1 positional, static, bare result |
| `CodeEvaluator.handle_id() -> str` | — | removed: plumbing |

### `ContextCompactor` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ContextCompactor.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `ContextCompactor.close() -> None` | — | internal (helper facade) |
| `ContextCompactor.compact(request: ContextCompactMessagesRequest) -> Any` | — | internal (helper facade) |
| `ContextCompactor.handle_id() -> str` | — | internal (helper facade) |

### `ContextOffloader` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ContextOffloader.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `ContextOffloader.close() -> None` | — | internal (helper facade) |
| `ContextOffloader.handle_id() -> str` | — | internal (helper facade) |
| `ContextOffloader.offload(request: ContextOffloadOutputRequest) -> ContextOffloadOutputResponse` | — | internal (helper facade) |

### `ContextStore` → `Context`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ContextStore.create(client: IshClient, request: ContextCreateRequest) -> ContextStore` | `Context(**options: Unpack[types.ContextCreateRequest])` | constructor |
| `ContextStore.attach(client: IshClient, handle: str) -> ContextStore` | `Context.attach(handle: str) -> Context` | constructor |
| `ContextStore.agent_tools(request: ContextAgentToolsRequest) -> ContextAgentToolsResponse` | `Agent(context=)` | internal: pass the object to `Agent` |
| `ContextStore.append(request: ContextAppendRequest) -> ContextAppendResponse` | `Context.append(key: str, content: str, **options: Unpack[types.ContextAppendRequest]) -> int` | 2 positional, bare result |
| `ContextStore.blackboard_action(request: ContextBlackboardActionRequest) -> ContextBlackboardActionResponse` | `Context.blackboard_action(action: types.BlackboardAction, **options: Unpack[types.ContextBlackboardActionRequest]) -> str` | 1 positional, bare result |
| `ContextStore.check_storage_path(request: ContextCheckStoragePathRequest) -> ContextCheckStoragePathResponse` | `Context.check_storage_path(filename: str, **options: Unpack[types.ContextCheckStoragePathRequest]) -> str` | 1 positional, bare result |
| `ContextStore.clear(request: ContextClearRequest) -> None` | `Context.clear() -> None` | no request object |
| `ContextStore.close() -> None` | `Context.close() -> None` | renamed class |
| `ContextStore.compare_document(request: ContextDocumentCompareRequest) -> ContextDocumentCompareResponse` | `Context.compare_document(key: str, queries: list[types.DocumentQuery], **options: Unpack[types.ContextDocumentCompareRequest]) -> str` | 2 positional, bare result |
| `ContextStore.delete(request: ContextDeleteRequest) -> ContextDeleteResponse` | `Context.delete(key: str, **options: Unpack[types.ContextDeleteRequest]) -> types.ContextDeleteResponse` | 1 positional |
| `ContextStore.document_stats(request: ContextDocumentStatsRequest) -> ContextDocumentStatsResponse` | `Context.document_stats(key: str) -> types.ContextDocumentStatsResponse` | 1 positional |
| `ContextStore.get(request: ContextGetRequest) -> ContextGetResponse` | `Context.get(key: str) -> types.ContextEntry \| None` | 1 positional, bare result |
| `ContextStore.grep(request: ContextGrepRequest) -> ContextGrepResponse` | `Context.grep(key: str, pattern: str, **options: Unpack[types.ContextGrepRequest]) -> list[types.GrepMatch]` | 2 positional, bare result |
| `ContextStore.handle_id() -> str` | — | removed: plumbing |
| `ContextStore.has(request: ContextHasRequest) -> ContextHasResponse` | `Context.has(key: str) -> bool` | 1 positional, bare result |
| `ContextStore.inspect_document(request: ContextDocumentInspectRequest) -> ContextDocumentInspectResponse` | `Context.inspect_document(key: str) -> str` | 1 positional, bare result |
| `ContextStore.list(request: ContextListRequest) -> ContextListResponse` | `Context.list() -> list[types.ContextEntry]` | no request object, bare result |
| `ContextStore.list_formatted(request: ContextListFormattedRequest) -> ContextListFormattedResponse` | `Context.list_text() -> str` | renamed (`_text` / no `to_`), no request object, bare result |
| `ContextStore.list_sections(request: ContextSectionsRequest) -> ContextSectionsResponse` | `Context.list_sections(key: str) -> str` | 1 positional, bare result |
| `ContextStore.patch(request: ContextPatchRequest) -> ContextPatchResponse` | `Context.patch(key: str, path: str, content: Any, **options: Unpack[types.ContextPatchRequest]) -> int` | 3 positional, bare result |
| `ContextStore.project(request: ContextProjectRequest) -> ContextProjectResponse` | `Context.project(key: str, path: str) -> str` | 2 positional, bare result |
| `ContextStore.prompt(request: ContextPromptRequest) -> ContextPromptResponse` | `Context.prompt(**options: Unpack[types.ContextPromptRequest]) -> str` | no request object, bare result |
| `ContextStore.read_bytes(request: ContextReadBytesRequest) -> ContextReadBytesResponse` | `Context.read_bytes(key: str, **options: Unpack[types.ContextReadBytesRequest]) -> types.ByteSlice \| None` | 1 positional, bare result |
| `ContextStore.read_document(request: ContextDocumentReadRequest) -> ContextDocumentReadResponse` | `Context.read_document(key: str, **options: Unpack[types.ContextDocumentReadRequest]) -> str` | 1 positional, bare result |
| `ContextStore.read_file(request: ContextFileReadRequest) -> ContextFileReadResponse` | `Context.read_file(filename: str, **options: Unpack[types.ContextFileReadRequest]) -> types.ContextFileReadResponse` | 1 positional |
| `ContextStore.read_formatted_slice(request: ContextReadFormattedRequest) -> ContextReadFormattedResponse` | `Context.read_text(key: str, **options: Unpack[types.ContextReadFormattedRequest]) -> str` | renamed (`_text` / no `to_`), 1 positional, bare result |
| `ContextStore.read_lines(request: ContextReadLinesRequest) -> ContextReadLinesResponse` | `Context.read_lines(key: str, **options: Unpack[types.ContextReadLinesRequest]) -> types.LineSlice \| None` | 1 positional, bare result |
| `ContextStore.replace_lines(request: ContextReplaceLinesRequest) -> ContextReplaceLinesResponse` | `Context.replace_lines(key: str, replacement: str, **options: Unpack[types.ContextReplaceLinesRequest]) -> int` | 2 positional, bare result |
| `ContextStore.search_document(request: ContextDocumentSearchRequest) -> ContextDocumentSearchResponse` | `Context.search_document(key: str, query: str, **options: Unpack[types.ContextDocumentSearchRequest]) -> str` | 2 positional, bare result |
| `ContextStore.search_formatted(request: ContextSearchFormattedRequest) -> ContextSearchFormattedResponse` | `Context.search_text(key: str, query: str, **options: Unpack[types.ContextSearchFormattedRequest]) -> str` | renamed (`_text` / no `to_`), 2 positional, bare result |
| `ContextStore.section(request: ContextSectionRequest) -> ContextSectionResponse` | `Context.section(key: str, **options: Unpack[types.ContextSectionRequest]) -> str` | 1 positional, bare result |
| `ContextStore.set(request: ContextSetRequest) -> ContextSetResponse` | `Context.set(key: str, value: Any, **options: Unpack[types.ContextSetRequest]) -> types.ContextSetResponse` | 2 positional |
| `ContextStore.storage_directory() -> str \| None` | `Context.storage_directory() -> str \| None` | renamed class |
| `ContextStore.tool_action(request: ContextToolActionRequest) -> ContextToolActionResponse` | `Context.tool_action(tool: types.ContextToolName, **options: Unpack[types.ContextToolActionRequest]) -> str` | 1 positional, bare result |
| `ContextStore.write_file(request: ContextFileWriteRequest) -> ContextFileWriteResponse` | `Context.write_file(filename: str, content: str, **options: Unpack[types.ContextFileWriteRequest]) -> types.ContextFileWriteResponse` | 2 positional |

### `ControlPlaneServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ControlPlaneServer.create(client: IshClient, request: ControlPlaneStartRequest) -> ControlPlaneServer` | `ControlPlaneServer(**options: Unpack[types.ControlPlaneStartRequest])` | constructor |
| `ControlPlaneServer.attach(client: IshClient, handle: str) -> ControlPlaneServer` | `ControlPlaneServer.attach(handle: str) -> ControlPlaneServer` | constructor |
| `ControlPlaneServer.address() -> str \| None` | `ControlPlaneServer.address() -> str \| None` | unchanged |
| `ControlPlaneServer.admin_api_key() -> str \| None` | `ControlPlaneServer.admin_api_key() -> str \| None` | unchanged |
| `ControlPlaneServer.close() -> None` | `ControlPlaneServer.close() -> None` | unchanged |
| `ControlPlaneServer.database_path() -> str \| None` | `ControlPlaneServer.database_path() -> str \| None` | unchanged |
| `ControlPlaneServer.handle_id() -> str` | — | removed: plumbing |
| `ControlPlaneServer.host() -> str \| None` | `ControlPlaneServer.host() -> str \| None` | unchanged |
| `ControlPlaneServer.port() -> int \| None` | `ControlPlaneServer.port() -> int \| None` | unchanged |
| `ControlPlaneServer.status(request: ControlPlaneStatusRequest) -> ControlPlaneStatus` | `ControlPlaneServer.status() -> types.ControlPlaneStatus` | no request object |
| `ControlPlaneServer.stop(request: ControlPlaneStopRequest) -> ControlPlaneStopResult` | `ControlPlaneServer.stop(**options: Unpack[types.ControlPlaneStopRequest]) -> types.ControlPlaneStopResult` | no request object |
| `ControlPlaneServer.url() -> str \| None` | `ControlPlaneServer.url() -> str \| None` | unchanged |
| `ControlPlaneServer.workspace() -> str \| None` | `ControlPlaneServer.workspace() -> str \| None` | unchanged |

### `CycleDetector`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `CycleDetector.create(client: IshClient, request: CycleDetectorCreateRequest) -> CycleDetector` | `CycleDetector(**options: Unpack[types.CycleDetectorCreateRequest])` | constructor |
| `CycleDetector.attach(client: IshClient, handle: str) -> CycleDetector` | `CycleDetector.attach(handle: str) -> CycleDetector` | constructor |
| `CycleDetector.before_tool(request: CycleDetectorBeforeToolRequest) -> CycleDetectorBeforeToolResponse` | `CycleDetector.before_tool(**options: Unpack[types.CycleDetectorBeforeToolRequest]) -> types.CycleDetectorBeforeToolResponse` | no request object |
| `CycleDetector.close() -> None` | `CycleDetector.close() -> None` | unchanged |
| `CycleDetector.handle_id() -> str` | — | removed: plumbing |
| `CycleDetector.history(request: CycleDetectorHistoryRequest) -> CycleDetectorHistoryResponse` | `CycleDetector.history() -> list[types.CycleRecord]` | no request object, bare result |
| `CycleDetector.record(request: CycleDetectorRecordRequest) -> CycleDetectorRecordResponse` | `CycleDetector.record(tool_name: str, **options: Unpack[types.CycleDetectorRecordRequest]) -> types.CycleDetectorRecordResponse` | 1 positional |
| `CycleDetector.record_event(request: CycleDetectorRecordEventRequest) -> CycleDetectorRecordEventResponse` | `CycleDetector.record_event(tool_name: str, **options: Unpack[types.CycleDetectorRecordEventRequest]) -> types.CycleDetectorRecordEventResponse` | 1 positional |

### `DataPlanePolicy` → `DataPolicy`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DataPlanePolicy.create(client: IshClient, request: DataPolicyCreateRequest) -> DataPlanePolicy` | `DataPolicy(**options: Unpack[types.DataPolicyCreateRequest])` | constructor |
| `DataPlanePolicy.attach(client: IshClient, handle: str) -> DataPlanePolicy` | `DataPolicy.attach(handle: str) -> DataPolicy` | constructor |
| `DataPlanePolicy.check(request: DataPolicyCheckRequest) -> DataPolicyCheckResponse` | `DataPolicy.check(**options: Unpack[types.DataPolicyCheckRequest]) -> bool` | no request object, bare result |
| `DataPlanePolicy.check_with_engine(request: DataPolicyEngineCheckRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineCheckResponse` | `DataPolicy.check(engine: Callable \| None = None, cancellation: Cancellation \| None=None, **options: Unpack[types.DataPolicyEngineCheckRequest]) -> types.DataPolicyEngineCheckResponse` | merged, functions, no wrappers, no request object |
| `DataPlanePolicy.close() -> None` | `DataPolicy.close() -> None` | renamed class |
| `DataPlanePolicy.describe(request: DataPolicyDescribeRequest) -> DataPolicyDescribeResponse` | `DataPolicy.describe() -> types.DataPolicyDescribeResponse` | no request object |
| `DataPlanePolicy.handle_id() -> str` | — | removed: plumbing |
| `DataPlanePolicy.normalize_callback_result(request: DataPolicyNormalizeCallbackResultRequest) -> PolicyDecision` | — | internal |
| `DataPlanePolicy.payload_length(request: DataPolicyPayloadLengthRequest) -> DataPolicyPayloadLengthResponse` | `DataPolicy.payload_length(**options: Unpack[types.DataPolicyPayloadLengthRequest]) -> int` | no request object, bare result |
| `DataPlanePolicy.sanitize(request: DataPolicySanitizeRequest) -> DataPolicySanitizeResponse` | `DataPolicy.sanitize(**options: Unpack[types.DataPolicySanitizeRequest]) -> str` | no request object, bare result |
| `DataPlanePolicy.sanitize_nested(request: DataPolicySanitizeNestedRequest) -> DataPolicySanitizeNestedResponse` | `DataPolicy.sanitize_nested(**options: Unpack[types.DataPolicySanitizeNestedRequest]) -> Any` | no request object, bare result |
| `DataPlanePolicy.sanitize_with_engine(request: DataPolicyEngineSanitizeRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineSanitizeResponse` | `DataPolicy.sanitize(engine: Callable \| None = None, cancellation: Cancellation \| None=None, **options: Unpack[types.DataPolicyEngineSanitizeRequest]) -> str` | merged, functions, no wrappers, no request object, bare result |
| `DataPlanePolicy.unmask_with_engine(request: DataPolicyEngineUnmaskRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineUnmaskResponse` | `DataPolicy.unmask(masker: Masker, engine: Callable \| None = None, cancellation: Cancellation \| None=None, **options: Unpack[types.DataPolicyEngineUnmaskRequest]) -> Any` | merged, functions, no wrappers, 1 positional, bare result |
| `DataPlanePolicy.with_engine(engine: ToolHandler) -> DataPlanePolicy` | — | removed: pass `engine=` to the method |

### `DecisionsClient` → `Decisions`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DecisionsClient.__init__(client: IshClient, options: DecisionsClientOptions) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `DecisionsClient.close() -> None` | — | removed: a static class holds nothing to close |
| `DecisionsClient.decide(request: ModelDecideRequest) -> ModelDecideResponse` | `Decisions.decide(input: str, questions: list[types.DecisionQuestion], **options: Unpack[types.ModelDecideRequest]) -> types.ModelDecideResponse` | 2 positional, static |
| `DecisionsClient.handle_id() -> str` | — | removed: plumbing |

### `DocumentIndex`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DocumentIndex.create(client: IshClient, request: DocumentIndexCreateRequest) -> DocumentIndex` | `DocumentIndex(source: str, **options: Unpack[types.DocumentIndexCreateRequest])` | constructor |
| `DocumentIndex.attach(client: IshClient, handle: str) -> DocumentIndex` | `DocumentIndex.attach(handle: str) -> DocumentIndex` | constructor |
| `DocumentIndex.close() -> None` | `DocumentIndex.close() -> None` | unchanged |
| `DocumentIndex.compare(request: DocumentIndexCompareRequest) -> DocumentIndexCompareResponse` | `DocumentIndex.compare(queries: list[types.DocumentQuery], **options: Unpack[types.DocumentIndexCompareRequest]) -> str` | 1 positional, bare result |
| `DocumentIndex.handle_id() -> str` | — | removed: plumbing |
| `DocumentIndex.inspect(request: DocumentIndexInspectRequest) -> DocumentIndexInspectResponse` | `DocumentIndex.inspect() -> str` | no request object, bare result |
| `DocumentIndex.read(request: DocumentIndexReadRequest) -> DocumentIndexReadResponse` | `DocumentIndex.read(**options: Unpack[types.DocumentIndexReadRequest]) -> str` | no request object, bare result |
| `DocumentIndex.search(request: DocumentIndexSearchRequest) -> DocumentIndexSearchResponse` | `DocumentIndex.search(query: str, **options: Unpack[types.DocumentIndexSearchRequest]) -> str` | 1 positional, bare result |
| `DocumentIndex.stats(request: DocumentIndexStatsRequest) -> DocumentIndexStatsResponse` | `DocumentIndex.stats() -> types.DocumentIndexStatsResponse` | no request object |

### `DurableMailbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DurableMailbox.create(client: IshClient, request: EventsDurableMailboxOpenRequest) -> DurableMailbox` | `DurableMailbox(path: str, **options: Unpack[types.EventsDurableMailboxOpenRequest])` | constructor |
| `DurableMailbox.attach(client: IshClient, handle: str) -> DurableMailbox` | `DurableMailbox.attach(handle: str) -> DurableMailbox` | constructor |
| `DurableMailbox.ack(request: EventsDurableMailboxAckRequest) -> EventsDurableMailboxAckResponse` | `DurableMailbox.ack(seq: int, lease_token: str) -> bool` | 2 positional, bare result |
| `DurableMailbox.claim(request: EventsDurableMailboxClaimRequest) -> EventsDurableMailboxClaimResponse` | `DurableMailbox.claim(**options: Unpack[types.EventsDurableMailboxClaimRequest]) -> types.MailboxClaim \| None` | no request object, bare result |
| `DurableMailbox.close() -> None` | `DurableMailbox.close() -> None` | unchanged |
| `DurableMailbox.handle_id() -> str` | — | removed: plumbing |
| `DurableMailbox.pop(request: EventsDurableMailboxPopRequest) -> EventsDurableMailboxPopResponse` | `DurableMailbox.pop() -> types.MailboxMessage \| None` | no request object, bare result |
| `DurableMailbox.send(request: EventsDurableMailboxSendRequest) -> EventsDurableMailboxSendResponse` | `DurableMailbox.send(topic: str, payload: Any) -> int` | 2 positional, bare result |
| `DurableMailbox.stats(request: EventsDurableMailboxStatsRequest) -> EventsDurableMailboxStatsResponse` | `DurableMailbox.stats() -> types.EventsDurableMailboxStatsResponse` | no request object |

### `DurableWorkflow` → `Workflow`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DurableWorkflow.create(client: IshClient, request: PersistenceCreateRequest, options: DurableWorkflowOptions) -> DurableWorkflow` | `Workflow(workflow_id: str \| None = None, **options: Unpack[types.PersistenceCreateRequest])` | constructor |
| `DurableWorkflow.borrow(client: IshClient, handle: str, options: DurableWorkflowOptions) -> DurableWorkflow` | `Workflow.borrow(handle: str, workflow_id: str \| None = None) -> Workflow` | constructor |
| `DurableWorkflow.approve(request: WorkflowApproveRequest) -> None` | `Workflow.approve(snapshot_id: str) -> None` | 1 positional |
| `DurableWorkflow.close() -> None` | `Workflow.close() -> None` | renamed class |
| `DurableWorkflow.decide_step(request: WorkflowStepDecisionRequest) -> WorkflowStepDecisionResponse` | `Workflow.decide_step(**options: Unpack[types.WorkflowStepDecisionRequest]) -> types.WorkflowStepDecisionResponse` | no request object |
| `DurableWorkflow.handle_id() -> str` | — | removed: plumbing |
| `DurableWorkflow.reconcile_claim(request: WorkflowReconcileClaimRequest) -> WorkflowReconcileClaimResponse` | — | internal |
| `DurableWorkflow.reject(request: WorkflowRejectRequest) -> None` | `Workflow.reject(snapshot_id: str, **options: Unpack[types.WorkflowRejectRequest]) -> None` | 1 positional |
| `DurableWorkflow.retry_policy(request: WorkflowRetryPolicyRequest) -> WorkflowRetryPolicyResponse` | `Workflow.retry_policy(**options: Unpack[types.WorkflowRetryPolicyRequest]) -> types.WorkflowRetryPolicyResponse` | no request object |
| `DurableWorkflow.run_graph(request: WorkflowGraphRunRequest, handlers: dict[str, ToolHandler], fallback: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> WorkflowGraphRunResponse` | `Workflow.run_graph(graph: types.WorkflowGraph, initial_state: Any, fallback: Callable \| None = None, cancellation: Cancellation \| None=None, **options: Unpack[types.WorkflowGraphRunRequest]) -> types.WorkflowGraphRunResponse` | node functions come from the graph, functions, no wrappers, 2 positional |
| `DurableWorkflow.run_host_step(request: WorkflowCallbackStepRunRequest, handler: ToolHandler, cancellation: Cancellation \| None=None) -> WorkflowCallbackStepRunResponse` | `Workflow.run_host_step(step_name: str, step_key: str, function: Callable, cancellation: Cancellation \| None=None, **options: Unpack[types.WorkflowCallbackStepRunRequest]) -> types.WorkflowCallbackStepRunResponse` | functions, no wrappers, 2 positional |
| `DurableWorkflow.run_step(request: WorkflowRunStepRequest, cancellation: Cancellation \| None=None) -> WorkflowRunStepResponse` | `Workflow.run_step(operation: str, cancellation: Cancellation \| None=None, **options: Unpack[types.WorkflowRunStepRequest]) -> types.WorkflowRunStepResponse` | 1 positional |
| `DurableWorkflow.step_key(request: WorkflowStepKeyRequest) -> WorkflowStepKeyResponse` | `Workflow.step_key(step_name: str, **options: Unpack[types.WorkflowStepKeyRequest]) -> str` | 1 positional, bare result |
| `DurableWorkflow.steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | `Workflow.steps() -> types.PersistenceWorkflowStepsResponse` | no request object |
| `DurableWorkflow.validate_graph(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | `Workflow.validate_graph(**options: Unpack[types.WorkflowGraphValidateRequest]) -> types.WorkflowGraphValidateResponse` | no request object |

### `EvaluationClient` → `Evaluation`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `EvaluationClient.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `EvaluationClient.aggregate(request: EvalAggregateRequest) -> EvalAggregateResponse` | `Evaluation.aggregate(**options: Unpack[types.EvalAggregateRequest]) -> types.EvalAggregateResponse` | no request object, static |
| `EvaluationClient.aggregate_by_tag(request: EvalAggregateByTagRequest) -> EvalAggregateByTagResponse` | `Evaluation.aggregate_by_tag(artifact: types.EvalArtifact) -> types.EvalAggregateByTagResponse` | 1 positional, static |
| `EvaluationClient.assert_case(request: EvalAssertRequest) -> EvalAssertResponse` | `Evaluation.assert_case(**options: Unpack[types.EvalAssertRequest]) -> types.EvalAssertResponse` | no request object, static |
| `EvaluationClient.build_suite(request: EvalSuiteRequest) -> EvalSuiteResponse` | `Evaluation.build_suite(cases: list[types.EvalArtifactCase], **options: Unpack[types.EvalSuiteRequest]) -> types.EvalSuiteResponse` | 1 positional, static |
| `EvaluationClient.case_id(request: EvalCaseIdRequest) -> EvalCaseIdResponse` | `Evaluation.case_id(**options: Unpack[types.EvalCaseIdRequest]) -> str` | no request object, static, bare result |
| `EvaluationClient.claim_run(request: EvalRunClaimRequest) -> EvalRunClaimResponse` | `Evaluation.claim_run(run_id: str, **options: Unpack[types.EvalRunClaimRequest]) -> types.EvalRunClaimResponse` | 1 positional, static |
| `EvaluationClient.close() -> None` | — | removed: a static class holds nothing to close |
| `EvaluationClient.diff(request: EvalDiffRequest) -> EvalDiffResponse` | `Evaluation.diff(**options: Unpack[types.EvalDiffRequest]) -> types.EvalDiffResponse` | no request object, static |
| `EvaluationClient.evaluate_case(request: EvalCaseRequest) -> EvalCaseResponse` | `Evaluation.evaluate_case(**options: Unpack[types.EvalCaseRequest]) -> types.EvalCaseResponse` | no request object, static |
| `EvaluationClient.finish_run(request: EvalRunFinishRequest) -> EvalRunFinishResponse` | `Evaluation.finish_run(**options: Unpack[types.EvalRunFinishRequest]) -> types.EvalRunFinishResponse` | no request object, static |
| `EvaluationClient.format_scoreboard(request: EvalFormatScoreboardRequest) -> EvalFormatScoreboardResponse` | `Evaluation.scoreboard_text(suite: Any) -> str` | renamed (`_text` / no `to_`), 1 positional, static, bare result |
| `EvaluationClient.get_run(request: EvalRunGetRequest) -> EvalRunGetResponse` | `Evaluation.run(run_id: str) -> types.EvalArtifact \| None` | renamed (no `get_`), 1 positional, static, bare result |
| `EvaluationClient.handle_id() -> str` | — | removed: plumbing |
| `EvaluationClient.list_runs(request: EvalRunListRequest) -> EvalRunListResponse` | `Evaluation.list_runs(**options: Unpack[types.EvalRunListRequest]) -> list[types.EvalRunSummary]` | no request object, static, bare result |
| `EvaluationClient.normalize_concurrency(request: EvalNormalizeConcurrencyRequest) -> EvalNormalizeConcurrencyResponse` | — | internal |
| `EvaluationClient.parse_jsonl(request: EvalParseJsonlRequest) -> EvalParseJsonlResponse` | `Evaluation.parse_jsonl(text: str) -> list[types.JsonlCase]` | 1 positional, static, bare result |
| `EvaluationClient.prepare_run(request: EvalRunPrepareRequest) -> EvalRunPrepareResponse` | `Evaluation.prepare_run(cases: list[types.EvalCase], **options: Unpack[types.EvalRunPrepareRequest]) -> types.EvalRunPrepareResponse` | 1 positional, static |
| `EvaluationClient.quality_gate(request: EvalQualityGateRequest) -> EvalQualityGateResponse` | `Evaluation.quality_gate(artifact: types.EvalArtifact, policy: Any) -> types.EvalQualityGateResponse` | 2 positional, static |
| `EvaluationClient.record_run_case(request: EvalRunRecordCaseRequest) -> EvalRunRecordCaseResponse` | `Evaluation.record_run_case(**options: Unpack[types.EvalRunRecordCaseRequest]) -> types.EvalRunRecordCaseResponse` | no request object, static |
| `EvaluationClient.release_run_claim(request: EvalRunReleaseRequest) -> EvalRunReleaseResponse` | `Evaluation.release_run_claim(run_id: str) -> types.EvalRunReleaseResponse` | 1 positional, static |
| `EvaluationClient.replay_artifact(request: EvalReplayArtifactRequest) -> EvalReplayArtifactResponse` | `Evaluation.replay_artifact(artifact: types.EvalArtifact, **options: Unpack[types.EvalReplayArtifactRequest]) -> types.EvalReplayArtifactResponse` | 1 positional, static |
| `EvaluationClient.save_claimed_run(request: EvalRunSaveClaimedRequest) -> EvalRunSaveClaimedResponse` | `Evaluation.save_claimed_run(run_id: str, artifact: types.EvalArtifact, **options: Unpack[types.EvalRunSaveClaimedRequest]) -> types.EvalRunSaveClaimedResponse` | 2 positional, static |
| `EvaluationClient.save_run(request: EvalRunSaveRequest) -> EvalRunSaveResponse` | `Evaluation.save_run(run_id: str, artifact: types.EvalArtifact, **options: Unpack[types.EvalRunSaveRequest]) -> types.EvalRunSaveResponse` | 2 positional, static |
| `EvaluationClient.validate_cases(request: EvalValidateCasesRequest) -> EvalValidateCasesResponse` | `Evaluation.validate_cases(cases: list[Any]) -> list[types.EvalArtifactCase]` | 1 positional, static, bare result |

### `EventBus`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `EventBus.create(client: IshClient, request: EventsCreateRequest) -> EventBus` | `EventBus(**options: Unpack[types.EventsCreateRequest])` | constructor |
| `EventBus.attach(client: IshClient, handle: str) -> EventBus` | `EventBus.attach(handle: str) -> EventBus` | constructor |
| `EventBus.agent_tools(request: EventsAgentToolsRequest) -> EventsAgentToolsResponse` | `Agent(events=)` | internal: pass the object to `Agent` |
| `EventBus.callback_plan(request: EventsCallbackPlanRequest) -> EventsCallbackPlanResponse` | `EventBus.callback_plan(topic: str) -> list[types.CallbackPlan]` | 1 positional, bare result |
| `EventBus.clear_delivery_failures(request: EventsClearFailuresRequest) -> None` | — | internal |
| `EventBus.clear_history(request: EventsClearHistoryRequest) -> None` | `EventBus.clear_history() -> None` | no request object |
| `EventBus.close() -> None` | `EventBus.close() -> None` | unchanged |
| `EventBus.delivery_failures(request: EventsFailuresRequest) -> EventsFailuresResponse` | `EventBus.delivery_failures() -> list[Any]` | no request object, bare result |
| `EventBus.handle_id() -> str` | — | removed: plumbing |
| `EventBus.history(request: EventsHistoryRequest) -> EventsHistoryResponse` | `EventBus.history() -> list[types.BusEvent]` | no request object, bare result |
| `EventBus.inbox(request: EventsInboxRequest) -> EventsInboxResponse` | `EventBus.inbox(**options: Unpack[types.EventsInboxRequest]) -> list[types.BusEvent]` | no request object, bare result |
| `EventBus.matches_topic(request: EventsMatchesTopicRequest) -> EventsMatchesTopicResponse` | `EventBus.matches_topic(**options: Unpack[types.EventsMatchesTopicRequest]) -> bool` | no request object, bare result |
| `EventBus.poll(request: EventsPollRequest, cancellation: Cancellation \| None=None) -> EventsPollResponse` | `EventBus.poll(cancellation: Cancellation \| None=None, **options: Unpack[types.EventsPollRequest]) -> types.EventsPollResponse` | no request object |
| `EventBus.publish(request: EventsPublishRequest) -> EventsPublishResponse` | `EventBus.publish(**options: Unpack[types.EventsPublishRequest]) -> types.EventsPublishResponse` | no request object |
| `EventBus.publish_batch(request: EventsPublishBatchRequest) -> EventsPublishBatchResponse` | `EventBus.publish_batch(events: list[types.EventDraft], **options: Unpack[types.EventsPublishBatchRequest]) -> types.EventsPublishBatchResponse` | 1 positional |
| `EventBus.record_callback_failure(request: EventsCallbackFailureRequest) -> None` | — | internal |
| `EventBus.record_failure(request: EventsRecordFailureRequest) -> None` | `EventBus.record_failure(failure: Any) -> None` | 1 positional |
| `EventBus.register_callback(request: EventsCallbackRegisterRequest) -> EventsCallbackRegisterResponse` | `EventBus.register_callback(callback_id: str, **options: Unpack[types.EventsCallbackRegisterRequest]) -> str` | 1 positional, bare result |
| `EventBus.run_tool(request: EventsToolActionRequest) -> EventsToolActionResponse` | `EventBus.run_tool(name: str, **options: Unpack[types.EventsToolActionRequest]) -> types.EventsToolActionResponse` | 1 positional |
| `EventBus.subscribe(request: EventsSubscribeRequest) -> EventsSubscribeResponse` | `EventBus.subscribe(**options: Unpack[types.EventsSubscribeRequest]) -> str \| None` | no request object, bare result |
| `EventBus.topic_grammar() -> TopicGrammar \| None` | `EventBus.topic_grammar() -> types.TopicGrammar \| None` | unchanged |
| `EventBus.unregister_callback(request: EventsCallbackUnregisterRequest) -> EventsCallbackUnregisterResponse` | `EventBus.unregister_callback(registration_id: str) -> bool` | 1 positional, bare result |
| `EventBus.unsubscribe(request: EventsUnsubscribeRequest) -> EventsUnsubscribeResponse` | `EventBus.unsubscribe(**options: Unpack[types.EventsUnsubscribeRequest]) -> bool` | no request object, bare result |

### `GuardrailChecker` → `Guardrail`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `GuardrailChecker.create(client: IshClient, request: GuardrailCreateRequest) -> GuardrailChecker` | `Guardrail(**options: Unpack[types.GuardrailCreateRequest])` | constructor |
| `GuardrailChecker.attach(client: IshClient, handle: str) -> GuardrailChecker` | `Guardrail.attach(handle: str) -> Guardrail` | constructor |
| `GuardrailChecker.check(request: GuardrailCheckRequest) -> GuardrailCheckResponse` | `Guardrail.check(payload: str) -> types.GuardrailViolation \| None` | 1 positional, bare result |
| `GuardrailChecker.check_all(request: GuardrailCheckAllRequest) -> GuardrailCheckAllResponse` | `Guardrail.check_all(handles: list[str], stage: types.GuardrailStage, payload: str) -> types.StageViolation \| None` | 3 positional, bare result |
| `GuardrailChecker.close() -> None` | `Guardrail.close() -> None` | renamed class |
| `GuardrailChecker.handle_id() -> str` | — | removed: plumbing |

### `HttpServerPolicy`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `HttpServerPolicy.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `HttpServerPolicy.close() -> None` | — | removed: a static class holds nothing to close |
| `HttpServerPolicy.configure_webhooks(request: ServerConfigureWebhooksRequest) -> ServerConfigureWebhooksResponse` | `HttpServerPolicy.configure_webhooks(**options: Unpack[types.ServerConfigureWebhooksRequest]) -> types.ServerConfigureWebhooksResponse` | no request object, static |
| `HttpServerPolicy.handle_id() -> str` | — | removed: plumbing |
| `HttpServerPolicy.json_body(request: ServerJsonBodyRequest) -> ServerJsonBodyResponse` | `HttpServerPolicy.json_body(data: Any) -> types.ServerJsonBodyResponse` | 1 positional, static |
| `HttpServerPolicy.notify_webhook(request: ServerNotifyWebhookRequest) -> ServerNotifyWebhookResponse` | `HttpServerPolicy.notify_webhook(url: str, snapshot_id: str, reason: str, action: Any, **options: Unpack[types.ServerNotifyWebhookRequest]) -> types.ServerNotifyWebhookResponse` | 4 positional, static |
| `HttpServerPolicy.plan_route(request: ServerRouteRequest) -> HttpRoutePlan` | `HttpServerPolicy.plan_route(method: str, target: str, **options: Unpack[types.ServerRouteRequest]) -> types.HttpRoutePlan` | 2 positional, static |
| `HttpServerPolicy.response_plan(request: ServerResponsePlanRequest) -> ServerResponsePlanResponse` | `HttpServerPolicy.response_plan(**options: Unpack[types.ServerResponsePlanRequest]) -> types.ServerResponsePlanResponse` | no request object, static |
| `HttpServerPolicy.sse_frame(request: ServerSseFrameRequest) -> ServerSseFrameResponse` | `HttpServerPolicy.sse_frame(**options: Unpack[types.ServerSseFrameRequest]) -> str` | no request object, static, bare result |
| `HttpServerPolicy.stream_plan(request: ServerStreamPlanRequest) -> ServerStreamPlanResponse` | `HttpServerPolicy.stream_plan(format: types.StreamFormat) -> types.ServerStreamPlanResponse` | 1 positional, static |
| `HttpServerPolicy.stream_record(request: ServerStreamRecordRequest) -> ServerStreamRecordResponse` | `HttpServerPolicy.stream_record(format: types.StreamFormat, data: Any, **options: Unpack[types.ServerStreamRecordRequest]) -> str` | 2 positional, static, bare result |
| `HttpServerPolicy.validate_bind(request: ServerValidateBindRequest) -> ServerValidateBindResponse` | `HttpServerPolicy.validate_bind(**options: Unpack[types.ServerValidateBindRequest]) -> types.ServerValidateBindResponse` | no request object, static |
| `HttpServerPolicy.validate_request(request: ServerValidateRequestRequest) -> ServerValidateRequestResponse` | `HttpServerPolicy.validate_request(**options: Unpack[types.ServerValidateRequestRequest]) -> types.ServerValidateRequestResponse` | no request object, static |

### `McpClient`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpClient.create(client: IshClient, request: McpTransportStartRequest) -> McpClient` | `McpClient(**options: Unpack[types.McpTransportStartRequest])` | constructor |
| `McpClient.attach(client: IshClient, handle: str) -> McpClient` | `McpClient.attach(handle: str) -> McpClient` | constructor |
| `McpClient.agent_tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | `Agent(mcp=[...])` | internal: pass the object to `Agent` |
| `McpClient.call_tool(request: McpTransportCallToolRequest) -> McpTransportCallToolResponse` | `McpClient.call_tool(name: str, **options: Unpack[types.McpTransportCallToolRequest]) -> str` | 1 positional, bare result |
| `McpClient.close() -> None` | `McpClient.close() -> None` | unchanged |
| `McpClient.get_prompt(request: McpTransportGetPromptRequest) -> McpTransportGetPromptResponse` | `McpClient.prompt(name: str, **options: Unpack[types.McpTransportGetPromptRequest]) -> Any` | renamed (no `get_`), 1 positional, bare result |
| `McpClient.handle_id() -> str` | — | removed: plumbing |
| `McpClient.list_prompts(request: McpTransportListPromptsRequest) -> McpTransportListPromptsResponse` | `McpClient.list_prompts() -> list[Any]` | no request object, bare result |
| `McpClient.list_resources(request: McpTransportListResourcesRequest) -> McpTransportListResourcesResponse` | `McpClient.list_resources() -> list[Any]` | no request object, bare result |
| `McpClient.list_tools(request: McpTransportListToolsRequest) -> McpTransportListToolsResponse` | `McpClient.list_tools() -> list[Any]` | no request object, bare result |
| `McpClient.notify(request: McpTransportNotifyRequest, cancellation: Cancellation \| None=None) -> None` | `McpClient.notify(method: str, cancellation: Cancellation \| None=None, **options: Unpack[types.McpTransportNotifyRequest]) -> None` | 1 positional |
| `McpClient.read_resource(request: McpTransportReadResourceRequest) -> McpTransportReadResourceResponse` | `McpClient.read_resource(uri: str) -> Any` | 1 positional, bare result |
| `McpClient.request(request: McpTransportRequestRequest) -> McpTransportRequestResponse` | `McpClient.request(method: str, **options: Unpack[types.McpTransportRequestRequest]) -> Any` | 1 positional, bare result |
| `McpClient.transport() -> McpTransportKind \| None` | `McpClient.transport() -> types.McpTransportKind \| None` | unchanged |

### `McpServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpServer.create(client: IshClient, request: McpServerCreateRequest) -> McpServer` | `McpServer(**options: Unpack[types.McpServerCreateRequest])` | constructor |
| `McpServer.attach(client: IshClient, handle: str) -> McpServer` | `McpServer.attach(handle: str) -> McpServer` | constructor |
| `McpServer.close() -> None` | `McpServer.close() -> None` | unchanged |
| `McpServer.configure(request: McpServerConfigureRequest) -> None` | `McpServer.configure(**options: Unpack[types.McpServerConfigureRequest]) -> None` | no request object |
| `McpServer.handle(request: McpServerHandleRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerHandleResponse` | `McpServer.handle(request: Any, tools: list[Tool], cancellation: Cancellation \| None=None, **options: Unpack[types.McpServerHandleRequest]) -> Any \| None` | functions, no wrappers, 1 positional, bare result |
| `McpServer.handle_id() -> str` | — | removed: plumbing |
| `McpServer.register(request: McpServerRegisterRequest) -> McpServerRegisterResponse` | `McpServer.register(kind: str, descriptor: Any, has_handler: bool) -> types.McpServerRegisterResponse` | 3 positional |
| `McpServer.serve_stdio(request: McpServerServeStdioRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerServeStdioResponse` | `McpServer.serve_stdio(tools: list[Tool], cancellation: Cancellation \| None=None, **options: Unpack[types.McpServerServeStdioRequest]) -> int` | functions, no wrappers, no request object, bare result |

### `McpToolSet`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpToolSet.create(client: IshClient, request: McpTransportStartRequest) -> McpToolSet` | `McpToolSet(**options: Unpack[types.McpTransportStartRequest])` | constructor |
| `McpToolSet.borrow(client: IshClient, handle: str) -> McpToolSet` | `McpToolSet.borrow(handle: str) -> McpToolSet` | constructor |
| `McpToolSet.close() -> None` | `McpToolSet.close() -> None` | unchanged |
| `McpToolSet.handle_id() -> str` | — | removed: plumbing |
| `McpToolSet.tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | `McpToolSet.tools(cancellation: Cancellation \| None=None) -> list[types.ToolDescriptor]` | no request object, bare result |

### `MemoryStore` → `Memory`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `MemoryStore.create(client: IshClient, request: MemoryCreateRequest) -> MemoryStore` | `Memory(**options: Unpack[types.MemoryCreateRequest])` | constructor |
| `MemoryStore.attach(client: IshClient, handle: str) -> MemoryStore` | `Memory.attach(handle: str) -> Memory` | constructor |
| `MemoryStore.agent_tools(request: MemoryAgentToolsRequest) -> MemoryAgentToolsResponse` | `Agent(memory=)` | internal: pass the object to `Agent` |
| `MemoryStore.clear(request: MemoryClearRequest) -> None` | `Memory.clear() -> None` | no request object |
| `MemoryStore.close() -> None` | `Memory.close() -> None` | renamed class |
| `MemoryStore.get(request: MemoryGetRequest) -> MemoryGetResponse` | `Memory.get(key: str, **options: Unpack[types.MemoryGetRequest]) -> str \| None` | 1 positional, bare result |
| `MemoryStore.get_system_prompt_block(request: MemoryPromptRequest) -> MemoryPromptResponse` | `Memory.prompt_text() -> str` | renamed (`_text` / no `to_`), no request object, bare result |
| `MemoryStore.handle_id() -> str` | — | removed: plumbing |
| `MemoryStore.recall_formatted(request: MemoryRecallRequest) -> MemoryRecallResponse` | `Memory.recall_text(query: str, **options: Unpack[types.MemoryRecallRequest]) -> str` | renamed (`_text` / no `to_`), 1 positional, bare result |
| `MemoryStore.search(request: MemorySearchRequest) -> MemorySearchResponse` | `Memory.search(query: str, **options: Unpack[types.MemorySearchRequest]) -> types.MemorySearchResponse` | 1 positional |
| `MemoryStore.store(request: MemoryStoreRequest) -> None` | `Memory.store(key: str, content: str, **options: Unpack[types.MemoryStoreRequest]) -> None` | 2 positional |

### `MetricsInterceptor` → `Metrics`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `MetricsInterceptor.create(client: IshClient, request: MetricsCreateRequest) -> MetricsInterceptor` | `Metrics()` | constructor |
| `MetricsInterceptor.attach(client: IshClient, handle: str) -> MetricsInterceptor` | `Metrics.attach(handle: str) -> Metrics` | constructor |
| `MetricsInterceptor.close() -> None` | `Metrics.close() -> None` | renamed class |
| `MetricsInterceptor.handle_id() -> str` | — | removed: plumbing |
| `MetricsInterceptor.observer(request: MetricsObserverRequest) -> MetricsObserverResponse` | `Metrics.observer(**options: Unpack[types.MetricsObserverRequest]) -> types.LifecycleObserver` | no request object, bare result |
| `MetricsInterceptor.on_lifecycle(request: MetricsOnLifecycleRequest) -> None` | `Metrics.on_lifecycle(request: Any) -> None` | 1 positional |
| `MetricsInterceptor.record_call(request: MetricsRecordCallRequest) -> None` | `Metrics.record_call(**options: Unpack[types.MetricsRecordCallRequest]) -> None` | no request object |
| `MetricsInterceptor.record_error(request: MetricsRecordErrorRequest) -> None` | `Metrics.record_error() -> None` | no request object |
| `MetricsInterceptor.snapshot(request: MetricsSnapshotRequest) -> MetricsSnapshotResponse` | `Metrics.snapshot() -> types.MetricsSnapshotResponse` | no request object |

### `ModelProviders` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ModelProviders.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `ModelProviders.anthropic(request: ModelConfigRequest) -> ModelConfigResponse` | — | internal (helper facade) |
| `ModelProviders.close() -> None` | — | internal (helper facade) |
| `ModelProviders.gemini(request: ModelConfigRequest) -> ModelConfigResponse` | — | internal (helper facade) |
| `ModelProviders.handle_id() -> str` | — | internal (helper facade) |
| `ModelProviders.openai_chat(request: ModelConfigRequest) -> ModelConfigResponse` | — | internal (helper facade) |
| `ModelProviders.openai_compatible(request: ModelConfigRequest) -> ModelConfigResponse` | — | internal (helper facade) |
| `ModelProviders.openai_responses(request: ModelConfigRequest) -> ModelConfigResponse` | — | internal (helper facade) |
| `ModelProviders.resolve(request: ModelConfigRequest) -> ModelConfigResponse` | — | internal (helper facade) |

### `OTelInterceptor` → `Otel`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `OTelInterceptor.create(client: IshClient, request: OtelExporterCreateRequest) -> OTelInterceptor` | `Otel(**options: Unpack[types.OtelExporterCreateRequest])` | constructor |
| `OTelInterceptor.attach(client: IshClient, handle: str) -> OTelInterceptor` | `Otel.attach(handle: str) -> Otel` | constructor |
| `OTelInterceptor.close() -> None` | `Otel.close() -> None` | renamed class |
| `OTelInterceptor.describe(request: OtelExporterDescribeRequest) -> OtelExporterDescribeResponse` | `Otel.describe() -> types.OtelExporterDescribeResponse` | no request object |
| `OTelInterceptor.disabled() -> bool \| None` | `Otel.disabled() -> bool \| None` | renamed class |
| `OTelInterceptor.endpoint() -> str \| None` | `Otel.endpoint() -> str \| None` | renamed class |
| `OTelInterceptor.export_to_memory() -> bool \| None` | `Otel.export_to_memory() -> bool \| None` | renamed class |
| `OTelInterceptor.exported_spans(request: OtelExporterSpansRequest) -> OtelExporterSpansResponse` | `Otel.exported_spans() -> types.OtelExporterSpansResponse` | no request object |
| `OTelInterceptor.genai() -> bool \| None` | `Otel.genai() -> bool \| None` | renamed class |
| `OTelInterceptor.handle_id() -> str` | — | removed: plumbing |
| `OTelInterceptor.observer(request: OtelExporterObserverRequest) -> OtelExporterObserverResponse` | `Otel.observer(**options: Unpack[types.OtelExporterObserverRequest]) -> types.LifecycleObserver` | no request object, bare result |
| `OTelInterceptor.on_lifecycle(request: OtelExporterOnLifecycleRequest) -> None` | `Otel.on_lifecycle(request: Any) -> None` | 1 positional |
| `OTelInterceptor.preset() -> str \| None` | `Otel.preset() -> str \| None` | renamed class |
| `OTelInterceptor.service_name() -> str \| None` | `Otel.service_name() -> str \| None` | renamed class |
| `OTelInterceptor.trace_export_data() -> str \| None` | `Otel.trace_export_data() -> str \| None` | renamed class |

### `ObjectTable`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ObjectTable.create(client: IshClient, request: DataObjectCreateRequest) -> ObjectTable` | `ObjectTable(**options: Unpack[types.DataObjectCreateRequest])` | constructor |
| `ObjectTable.attach(client: IshClient, handle: str) -> ObjectTable` | `ObjectTable.attach(handle: str) -> ObjectTable` | constructor |
| `ObjectTable.clear(request: DataObjectClearRequest) -> None` | `ObjectTable.clear() -> None` | no request object |
| `ObjectTable.close() -> None` | `ObjectTable.close() -> None` | unchanged |
| `ObjectTable.contains(request: DataObjectContainsRequest) -> DataObjectContainsResponse` | `ObjectTable.contains(reference: str) -> bool` | 1 positional, bare result |
| `ObjectTable.delete(request: DataObjectDeleteRequest) -> DataObjectDeleteResponse` | `ObjectTable.delete(reference: str) -> bool` | 1 positional, bare result |
| `ObjectTable.get(request: DataObjectGetRequest) -> DataObjectGetResponse` | `ObjectTable.get(reference: str) -> types.DataObjectGetResponse` | 1 positional |
| `ObjectTable.get_string(request: DataObjectGetStrRequest) -> DataObjectGetStrResponse` | `ObjectTable.string(reference: str) -> str \| None` | renamed (no `get_`), 1 positional, bare result |
| `ObjectTable.handle_id() -> str` | — | removed: plumbing |
| `ObjectTable.len(request: DataObjectLenRequest) -> DataObjectLenResponse` | `ObjectTable.len() -> int` | no request object, bare result |
| `ObjectTable.store(request: DataObjectStoreRequest) -> DataObjectStoreResponse` | `ObjectTable.store(**options: Unpack[types.DataObjectStoreRequest]) -> str` | no request object, bare result |

### `PermissionsManager` → `Permissions`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PermissionsManager.create(client: IshClient, request: PermissionsCreateRequest) -> PermissionsManager` | `Permissions(**options: Unpack[types.PermissionsCreateRequest])` | constructor |
| `PermissionsManager.attach(client: IshClient, handle: str) -> PermissionsManager` | `Permissions.attach(handle: str) -> Permissions` | constructor |
| `PermissionsManager.check_file_tool(request: PermissionsCheckFileToolRequest) -> PermissionsCheckFileToolResponse` | `Permissions.check_file_tool(tool_name: str, path: str) -> bool \| None` | 2 positional, bare result |
| `PermissionsManager.check_tool_call(request: PermissionsCheckToolCallRequest) -> PermissionsCheckToolCallResponse` | `Permissions.check_tool_call(**options: Unpack[types.PermissionsCheckToolCallRequest]) -> types.PermissionsCheckToolCallResponse` | no request object |
| `PermissionsManager.close() -> None` | `Permissions.close() -> None` | renamed class |
| `PermissionsManager.describe(request: PermissionsDescribeRequest) -> PermissionsDescribeResponse` | `Permissions.describe() -> types.PermissionsDescribeResponse` | no request object |
| `PermissionsManager.explain(request: PermissionsCheckRequest) -> PermissionsCheckResponse` | `Permissions.explain(**options: Unpack[types.PermissionsCheckRequest]) -> types.PermissionsCheckResponse` | no request object |
| `PermissionsManager.explain_file_tool(request: PermissionsExplainFileToolRequest) -> PermissionsExplainFileToolResponse` | `Permissions.explain_file_tool(tool_name: str, path: str) -> Any \| None` | 2 positional, bare result |
| `PermissionsManager.handle_id() -> str` | — | removed: plumbing |

### `PersistenceStore` → `Persistence`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PersistenceStore.create(client: IshClient, request: PersistenceCreateRequest) -> PersistenceStore` | `Persistence(**options: Unpack[types.PersistenceCreateRequest])` | constructor |
| `PersistenceStore.attach(client: IshClient, handle: str) -> PersistenceStore` | `Persistence.attach(handle: str) -> Persistence` | constructor |
| `PersistenceStore.await_durable_ack(request: PersistenceAwaitDurableAckRequest) -> PersistenceAwaitDurableAckResponse` | `Persistence.await_durable_ack(seq: int, **options: Unpack[types.PersistenceAwaitDurableAckRequest]) -> types.PersistenceAwaitDurableAckResponse` | 1 positional |
| `PersistenceStore.claim_irreversible_intent(request: PersistenceIntentClaimIrreversibleRequest) -> PersistenceIntentClaimIrreversibleResponse` | — | internal |
| `PersistenceStore.claim_resume(request: PersistenceSnapshotClaimResumeRequest) -> PersistenceSnapshotClaimResumeResponse` | — | internal |
| `PersistenceStore.clear_diagnostics(request: PersistenceTelemetryRequest) -> None` | `Persistence.clear_diagnostics(action: types.TelemetryAction, **options: Unpack[types.PersistenceTelemetryRequest]) -> None` | 1 positional |
| `PersistenceStore.close() -> None` | `Persistence.close() -> None` | renamed class |
| `PersistenceStore.commit_latency_samples(request: PersistenceLatencySamplesRequest) -> PersistenceLatencySamplesResponse` | — | internal |
| `PersistenceStore.db_path() -> str \| None` | `Persistence.db_path() -> str \| None` | renamed class |
| `PersistenceStore.diagnostics(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | `Persistence.diagnostics(action: types.TelemetryAction, **options: Unpack[types.PersistenceTelemetryRequest]) -> types.PersistenceTelemetryResponse` | 1 positional |
| `PersistenceStore.finish_resume(request: PersistenceSnapshotFinishResumeRequest) -> PersistenceSnapshotFinishResumeResponse` | — | internal |
| `PersistenceStore.finish_side_effect(request: PersistenceSideEffectFinishRequest) -> None` | `Persistence.finish_side_effect(intent_id: str, **options: Unpack[types.PersistenceSideEffectFinishRequest]) -> None` | 1 positional |
| `PersistenceStore.finish_trace(request: PersistenceTraceFinishRequest) -> None` | `Persistence.finish_trace(**options: Unpack[types.PersistenceTraceFinishRequest]) -> None` | no request object |
| `PersistenceStore.flush(request: PersistenceFlushRequest) -> PersistenceFlushResponse` | `Persistence.flush() -> int` | no request object, bare result |
| `PersistenceStore.get_commit_latency_percentiles(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | — | internal |
| `PersistenceStore.get_intent(request: PersistenceIntentGetRequest) -> PersistenceIntentGetResponse` | `Persistence.intent(**options: Unpack[types.PersistenceIntentGetRequest]) -> types.StoredSideEffectIntent \| None` | renamed (no `get_`), no request object, bare result |
| `PersistenceStore.get_intent_by_idempotency_key(request: PersistenceIntentGetByKeyRequest) -> PersistenceIntentGetByKeyResponse` | `Persistence.intent_by_idempotency_key(**options: Unpack[types.PersistenceIntentGetByKeyRequest]) -> types.StoredSideEffectIntent \| None` | renamed (no `get_`), no request object, bare result |
| `PersistenceStore.get_resume_claim(request: PersistenceSnapshotGetResumeClaimRequest) -> PersistenceSnapshotGetResumeClaimResponse` | `Persistence.resume_claim(snapshot_id: str) -> types.ResumeClaim \| None` | renamed (no `get_`), 1 positional, bare result |
| `PersistenceStore.get_ring_buffer_stats(request: PersistenceRingBufferStatsRequest) -> PersistenceRingBufferStatsResponse` | — | internal |
| `PersistenceStore.get_session_messages(request: PersistenceSessionGetMessagesRequest) -> PersistenceSessionGetMessagesResponse` | `Persistence.session_messages(**options: Unpack[types.PersistenceSessionGetMessagesRequest]) -> list[types.StoredMessage]` | renamed (no `get_`), no request object, bare result |
| `PersistenceStore.get_snapshot(request: PersistenceSnapshotGetRequest) -> PersistenceSnapshotGetResponse` | `Persistence.snapshot(snapshot_id: str) -> types.PersistenceSnapshotGetResponse` | renamed (no `get_`), 1 positional |
| `PersistenceStore.get_step(request: PersistenceStepGetRequest) -> PersistenceStepGetResponse` | `Persistence.step(**options: Unpack[types.PersistenceStepGetRequest]) -> types.StepRecord \| None` | renamed (no `get_`), no request object, bare result |
| `PersistenceStore.get_step_result(request: PersistenceStepResultRequest) -> PersistenceStepResultResponse` | `Persistence.step_result(workflow_id: str, step_name: str, **options: Unpack[types.PersistenceStepResultRequest]) -> types.StepResultRecord \| None` | renamed (no `get_`), 2 positional, bare result |
| `PersistenceStore.get_workflow_steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | `Persistence.workflow_steps(**options: Unpack[types.PersistenceWorkflowStepsRequest]) -> types.PersistenceWorkflowStepsResponse` | renamed (no `get_`), no request object |
| `PersistenceStore.handle_id() -> str` | — | removed: plumbing |
| `PersistenceStore.list_spans(request: PersistenceSpanListRequest) -> PersistenceSpanListResponse` | `Persistence.list_spans(trace_id: str) -> list[types.Span]` | 1 positional, bare result |
| `PersistenceStore.list_spans_by_trace(request: PersistenceSpanListAllRequest) -> PersistenceSpanListAllResponse` | `Persistence.list_spans_by_trace() -> list[types.TraceSpans]` | no request object, bare result |
| `PersistenceStore.list_traces(request: PersistenceTraceListRequest) -> PersistenceTraceListResponse` | `Persistence.list_traces(**options: Unpack[types.PersistenceTraceListRequest]) -> list[types.TraceSummary]` | no request object, bare result |
| `PersistenceStore.list_workflows(request: PersistenceWorkflowListRequest) -> PersistenceWorkflowListResponse` | `Persistence.list_workflows(**options: Unpack[types.PersistenceWorkflowListRequest]) -> list[types.WorkflowSummary]` | no request object, bare result |
| `PersistenceStore.log_span(request: PersistenceSpanLogRequest) -> None` | `Persistence.log_span(span_id: str, trace_id: str, name: str, **options: Unpack[types.PersistenceSpanLogRequest]) -> None` | 3 positional |
| `PersistenceStore.prepare_side_effect(request: PersistenceSideEffectPrepareRequest) -> PersistenceSideEffectPrepareResponse` | `Persistence.prepare_side_effect(intent: Any) -> types.PersistenceSideEffectPrepareResponse` | 1 positional |
| `PersistenceStore.reconcile_resume(request: PersistenceSnapshotReconcileResumeRequest) -> PersistenceSnapshotReconcileResumeResponse` | — | internal |
| `PersistenceStore.record_commit_latency(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.record_diagnostic(request: PersistenceTelemetryRequest) -> None` | `Persistence.record_diagnostic(action: types.TelemetryAction, **options: Unpack[types.PersistenceTelemetryRequest]) -> None` | 1 positional |
| `PersistenceStore.resolve_side_effect_status(request: PersistenceSideEffectResolveStatusRequest) -> PersistenceSideEffectResolveStatusResponse` | — | internal |
| `PersistenceStore.save_intent(request: PersistenceIntentSaveRequest) -> PersistenceIntentSaveResponse` | `Persistence.save_intent(intent: types.SideEffectIntent) -> int` | 1 positional, bare result |
| `PersistenceStore.save_session_message(request: PersistenceSessionSaveMessageRequest) -> None` | `Persistence.save_session_message(**options: Unpack[types.PersistenceSessionSaveMessageRequest]) -> None` | no request object |
| `PersistenceStore.save_snapshot(request: PersistenceSnapshotSaveRequest) -> None` | `Persistence.save_snapshot(**options: Unpack[types.PersistenceSnapshotSaveRequest]) -> None` | no request object |
| `PersistenceStore.save_snapshot_claimed(request: PersistenceSnapshotSaveClaimedRequest) -> PersistenceSnapshotSaveClaimedResponse` | — | internal |
| `PersistenceStore.save_step(request: PersistenceStepSaveRequest) -> PersistenceStepSaveResponse` | `Persistence.save_step(**options: Unpack[types.PersistenceStepSaveRequest]) -> str` | no request object, bare result |
| `PersistenceStore.set_diagnostic_capacity(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.start_trace(request: PersistenceTraceStartRequest) -> None` | `Persistence.start_trace(**options: Unpack[types.PersistenceTraceStartRequest]) -> None` | no request object |
| `PersistenceStore.update_intent_status(request: PersistenceIntentUpdateRequest) -> PersistenceIntentUpdateResponse` | `Persistence.update_intent_status(**options: Unpack[types.PersistenceIntentUpdateRequest]) -> int` | no request object, bare result |
| `PersistenceStore.wal_mode(request: PersistenceInfoRequest) -> PersistenceInfoResponse` | `Persistence.wal_mode() -> types.WalMode` | no request object, bare result |

### `Plan`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Plan.create(client: IshClient, request: PlanCreateRequest) -> Plan` | `Plan()` | constructor |
| `Plan.attach(client: IshClient, handle: str) -> Plan` | `Plan.attach(handle: str) -> Plan` | constructor |
| `Plan.agent_tools(request: PlanAgentToolsRequest) -> PlanAgentToolsResponse` | `Agent(plan=)` | internal: pass the object to `Agent` |
| `Plan.close() -> None` | `Plan.close() -> None` | unchanged |
| `Plan.handle_id() -> str` | — | removed: plumbing |
| `Plan.steps(request: PlanStepsRequest) -> PlanStepsResponse` | `Plan.steps() -> list[types.PlanStep]` | no request object, bare result |
| `Plan.to_markdown(request: PlanMarkdownRequest) -> PlanMarkdownResponse` | `Plan.markdown() -> types.PlanMarkdownResponse` | renamed (`_text` / no `to_`), no request object |
| `Plan.update_steps(request: PlanUpdateRequest) -> PlanUpdateResponse` | `Plan.update_steps(steps: list[types.PlanStepUpdate]) -> str` | 1 positional, bare result |

### `ProgressiveContext` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ProgressiveContext.borrow(client: IshClient, handle: str, options: ProgressiveContextOptions) -> ProgressiveContext` | — | internal (helper facade) |
| `ProgressiveContext.agent_tools(request: ContextAgentToolsRequest) -> ContextAgentToolsResponse` | — | internal (helper facade) |
| `ProgressiveContext.close() -> None` | — | internal (helper facade) |
| `ProgressiveContext.handle_id() -> str` | — | internal (helper facade) |

### `PromptAssembler` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PromptAssembler.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `PromptAssembler.assemble(request: PromptAssembleRequest) -> PromptAssembleResponse` | — | internal (helper facade) |
| `PromptAssembler.close() -> None` | — | internal (helper facade) |
| `PromptAssembler.handle_id() -> str` | — | internal (helper facade) |

### `PromptCache` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PromptCache.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `PromptCache.close() -> None` | — | internal (helper facade) |
| `PromptCache.handle_id() -> str` | — | internal (helper facade) |
| `PromptCache.mark_cacheable_text(request: ModelCacheableTextRequest) -> ModelCacheableTextResponse` | — | internal (helper facade) |

### `RemoteAgent`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `RemoteAgent.__init__(client: IshClient, options: RemoteAgentOptions) -> None` | `RemoteAgent(url: str \| None = None, api_key: str \| None = None, timeout: float \| None = None)` | constructor |
| `RemoteAgent.close() -> None` | `RemoteAgent.close() -> None` | unchanged |
| `RemoteAgent.handle_id() -> str` | — | removed: plumbing |
| `RemoteAgent.run(request: RemoteAgentRunRequest, cancellation: Cancellation \| None=None) -> RemoteAgentRunResponse` | `RemoteAgent.run(prompt: str, cancellation: Cancellation \| None=None) -> Any` | 1 positional, bare result |

### `RunnerCheckpointStore` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `RunnerCheckpointStore.create(client: IshClient, request: PersistenceCreateRequest) -> RunnerCheckpointStore` | — | internal (helper facade) |
| `RunnerCheckpointStore.borrow(client: IshClient, handle: str) -> RunnerCheckpointStore` | — | internal (helper facade) |
| `RunnerCheckpointStore.close() -> None` | — | internal (helper facade) |
| `RunnerCheckpointStore.flush(request: PersistenceFlushRequest) -> None` | — | internal (helper facade) |
| `RunnerCheckpointStore.get(request: RunnerCheckpointGetRequest) -> RunnerCheckpointGetResponse` | — | internal (helper facade) |
| `RunnerCheckpointStore.handle_id() -> str` | — | internal (helper facade) |
| `RunnerCheckpointStore.reconcile(request: RunnerCheckpointReconcileRequest) -> RunnerCheckpointReconcileResponse` | — | internal (helper facade) |

### `RunnerRegisters` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `RunnerRegisters.create(client: IshClient, request: RunnerRegistersCreateRequest) -> RunnerRegisters` | — | internal (helper facade) |
| `RunnerRegisters.attach(client: IshClient, handle: str) -> RunnerRegisters` | — | internal (helper facade) |
| `RunnerRegisters.close() -> None` | — | internal (helper facade) |
| `RunnerRegisters.copy(request: RunnerRegistersCloneRequest) -> RunnerRegistersCloneResponse` | — | internal (helper facade) |
| `RunnerRegisters.defer(request: RunnerRegistersDeferRequest) -> RunnerRegistersDeferResponse` | — | internal (helper facade) |
| `RunnerRegisters.finish(request: RunnerRegistersFinishRequest) -> RunnerRegistersFinishResponse` | — | internal (helper facade) |
| `RunnerRegisters.get(request: RunnerRegistersGetRequest) -> RunnerRegistersGetResponse` | — | internal (helper facade) |
| `RunnerRegisters.handle_id() -> str` | — | internal (helper facade) |
| `RunnerRegisters.publish(request: RunnerRegistersPublishRequest) -> RunnerRegistersPublishResponse` | — | internal (helper facade) |
| `RunnerRegisters.set(request: RunnerRegistersSetRequest) -> None` | — | internal (helper facade) |

### `Sandbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Sandbox.create(client: IshClient, request: SandboxCreateRequest) -> Sandbox` | `Sandbox(**options: Unpack[types.SandboxCreateRequest])` | constructor |
| `Sandbox.attach(client: IshClient, handle: str) -> Sandbox` | `Sandbox.attach(handle: str) -> Sandbox` | constructor |
| `Sandbox.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | `Agent(sandbox=)` | internal: pass the object to `Agent` |
| `Sandbox.assess_profile(request: SandboxAssessRequest) -> SandboxAssessResponse` | `Sandbox.assess_profile(profile: Any, capabilities: Any) -> types.SandboxAssessResponse` | 2 positional |
| `Sandbox.close() -> None` | `Sandbox.close() -> None` | unchanged |
| `Sandbox.delete(request: SandboxDeleteRequest) -> SandboxDeleteResponse` | `Sandbox.delete(path: str, **options: Unpack[types.SandboxDeleteRequest]) -> str` | 1 positional, bare result |
| `Sandbox.edit_file(request: SandboxEditFileRequest) -> SandboxEditFileResponse` | `Sandbox.edit_file(path: str, target: str, **options: Unpack[types.SandboxEditFileRequest]) -> str` | 2 positional, bare result |
| `Sandbox.evaluate_expression(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | `Sandbox.evaluate_expression(code: str) -> str` | 1 positional, bare result |
| `Sandbox.execute(request: SandboxExecuteRequest, cancellation: Cancellation \| None=None) -> SandboxExecuteResponse` | `Sandbox.execute(command: str, cancellation: Cancellation \| None=None, **options: Unpack[types.SandboxExecuteRequest]) -> str` | 1 positional, bare result |
| `Sandbox.execute_process(request: SandboxProcessExecuteRequest) -> ProcessExecution` | `Sandbox.execute_process(command: str, **options: Unpack[types.SandboxProcessExecuteRequest]) -> types.ProcessExecution` | 1 positional |
| `Sandbox.format_process_output(request: SandboxProcessFormatRequest) -> SandboxProcessFormatResponse` | `Sandbox.process_output_text(**options: Unpack[types.SandboxProcessFormatRequest]) -> types.SandboxProcessFormatResponse` | renamed (`_text` / no `to_`), no request object |
| `Sandbox.glob(request: SandboxGlobRequest) -> SandboxGlobResponse` | `Sandbox.glob(**options: Unpack[types.SandboxGlobRequest]) -> str` | no request object, bare result |
| `Sandbox.grep(request: SandboxGrepRequest) -> SandboxGrepResponse` | `Sandbox.grep(query: str, **options: Unpack[types.SandboxGrepRequest]) -> str` | 1 positional, bare result |
| `Sandbox.handle_id() -> str` | — | removed: plumbing |
| `Sandbox.kernel_isolation_backend() -> str \| None` | `Sandbox.kernel_isolation_backend() -> str \| None` | unchanged |
| `Sandbox.list(request: SandboxLsRequest) -> SandboxLsResponse` | `Sandbox.list(**options: Unpack[types.SandboxLsRequest]) -> str` | no request object, bare result |
| `Sandbox.process_options(request: SandboxProcessOptionsRequest) -> SandboxProcessOptionsResponse` | `Sandbox.process_options(**options: Unpack[types.SandboxProcessOptionsRequest]) -> types.SandboxProcessOptionsResponse` | no request object |
| `Sandbox.read_file(request: SandboxReadFileRequest) -> SandboxReadFileResponse` | `Sandbox.read_file(path: str, **options: Unpack[types.SandboxReadFileRequest]) -> str` | 1 positional, bare result |
| `Sandbox.resolve(request: SandboxResolveRequest) -> SandboxResolveResponse` | `Sandbox.resolve(path: str) -> str` | 1 positional, bare result |
| `Sandbox.root_dir() -> str \| None` | `Sandbox.root_dir() -> str \| None` | unchanged |
| `Sandbox.run_wasi_module(request: SandboxWasmExecuteRequest) -> SandboxWasmExecuteResponse` | `Sandbox.run_wasi_module(module_b64: str, **options: Unpack[types.SandboxWasmExecuteRequest]) -> types.SandboxWasmExecuteResponse` | 1 positional |
| `Sandbox.write_file(request: SandboxWriteFileRequest) -> SandboxWriteFileResponse` | `Sandbox.write_file(path: str, **options: Unpack[types.SandboxWriteFileRequest]) -> str` | 1 positional, bare result |

### `Scratchpad`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Scratchpad.create(client: IshClient, request: ScratchpadCreateRequest) -> Scratchpad` | `Scratchpad(**options: Unpack[types.ScratchpadCreateRequest])` | constructor |
| `Scratchpad.attach(client: IshClient, handle: str) -> Scratchpad` | `Scratchpad.attach(handle: str) -> Scratchpad` | constructor |
| `Scratchpad.close() -> None` | `Scratchpad.close() -> None` | unchanged |
| `Scratchpad.export(request: ScratchpadExportRequest) -> ScratchpadExportResponse` | `Scratchpad.export() -> types.ScratchpadExportResponse` | no request object |
| `Scratchpad.get(request: ScratchpadGetRequest) -> ScratchpadGetResponse` | `Scratchpad.get(key: str) -> types.ScratchpadGetResponse` | 1 positional |
| `Scratchpad.handle_id() -> str` | — | removed: plumbing |
| `Scratchpad.merge(request: ScratchpadMergeRequest) -> ScratchpadMergeResponse` | `Scratchpad.merge(entries: Any, **options: Unpack[types.ScratchpadMergeRequest]) -> types.ScratchpadMergeResponse` | 1 positional |
| `Scratchpad.node_id() -> str \| None` | `Scratchpad.node_id() -> str \| None` | unchanged |
| `Scratchpad.normalize_entries(request: ScratchpadNormalizeEntriesRequest) -> ScratchpadNormalizeEntriesResponse` | — | internal |
| `Scratchpad.set(request: ScratchpadSetRequest) -> None` | `Scratchpad.set(key: str, value: Any, **options: Unpack[types.ScratchpadSetRequest]) -> None` | 2 positional |

### `SecretMasker`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SecretMasker.create(client: IshClient, request: SecurityMaskerCreateRequest) -> SecretMasker` | `SecretMasker(**options: Unpack[types.SecurityMaskerCreateRequest])` | constructor |
| `SecretMasker.attach(client: IshClient, handle: str) -> SecretMasker` | `SecretMasker.attach(handle: str) -> SecretMasker` | constructor |
| `SecretMasker.close() -> None` | `SecretMasker.close() -> None` | unchanged |
| `SecretMasker.handle_id() -> str` | — | removed: plumbing |
| `SecretMasker.has_token(request: SecurityMaskerHasRequest) -> SecurityMaskerHasResponse` | `SecretMasker.has_token(**options: Unpack[types.SecurityMaskerHasRequest]) -> bool` | no request object, bare result |
| `SecretMasker.info(request: SecurityMaskerInfoRequest) -> SecurityMaskerInfoResponse` | `SecretMasker.info() -> types.SecurityMaskerInfoResponse` | no request object |
| `SecretMasker.is_valid_token(request: SecurityMaskerValidRequest) -> SecurityMaskerValidResponse` | `SecretMasker.is_valid_token(**options: Unpack[types.SecurityMaskerValidRequest]) -> bool` | no request object, bare result |
| `SecretMasker.mask(request: SecurityMaskerMaskRequest) -> SecurityMaskerMaskResponse` | `SecretMasker.mask(**options: Unpack[types.SecurityMaskerMaskRequest]) -> str` | no request object, bare result |
| `SecretMasker.register(request: SecurityMaskerRegisterRequest) -> SecurityMaskerRegisterResponse` | `SecretMasker.register(**options: Unpack[types.SecurityMaskerRegisterRequest]) -> str` | no request object, bare result |
| `SecretMasker.register_capability(request: SecurityMaskerRegisterCapabilityRequest) -> SecurityMaskerRegisterCapabilityResponse` | `SecretMasker.register_capability(**options: Unpack[types.SecurityMaskerRegisterCapabilityRequest]) -> str` | no request object, bare result |
| `SecretMasker.resolve_secret_reference(request: SecurityMaskerResolveRequest) -> SecurityMaskerResolveResponse` | `SecretMasker.resolve_secret_reference(**options: Unpack[types.SecurityMaskerResolveRequest]) -> str` | no request object, bare result |
| `SecretMasker.revoke_token(request: SecurityMaskerRevokeRequest) -> SecurityMaskerRevokeResponse` | `SecretMasker.revoke_token(**options: Unpack[types.SecurityMaskerRevokeRequest]) -> bool` | no request object, bare result |
| `SecretMasker.unmask_nested(request: SecurityMaskerUnmaskNestedRequest) -> Any` | `SecretMasker.unmask_nested(**options: Unpack[types.SecurityMaskerUnmaskNestedRequest]) -> Any` | no request object |
| `SecretMasker.unmask_nested_host(request: SecurityMaskerUnmaskNestedHostRequest) -> SecurityMaskerUnmaskNestedHostResponse` | `SecretMasker.unmask_nested_host(**options: Unpack[types.SecurityMaskerUnmaskNestedHostRequest]) -> types.SecurityMaskerUnmaskNestedHostResponse` | no request object |
| `SecretMasker.unmask_text(request: SecurityMaskerUnmaskRequest) -> SecurityMaskerUnmaskResponse` | `SecretMasker.unmask_text(**options: Unpack[types.SecurityMaskerUnmaskRequest]) -> str` | no request object, bare result |

### `SecurityClient` → `Security`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SecurityClient.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `SecurityClient.check_domain(request: SecurityCheckDomainRequest) -> SecurityCheckDomainResponse` | `Security.check_domain(**options: Unpack[types.SecurityCheckDomainRequest]) -> bool` | no request object, static, bare result |
| `SecurityClient.close() -> None` | — | removed: a static class holds nothing to close |
| `SecurityClient.find_forged_secret(request: SecurityFindForgedSecretRequest) -> SecurityFindForgedSecretResponse` | `Security.find_forged_secret(**options: Unpack[types.SecurityFindForgedSecretRequest]) -> str \| None` | no request object, static, bare result |
| `SecurityClient.handle_id() -> str` | — | removed: plumbing |
| `SecurityClient.sanitize(request: SecuritySanitizeRequest) -> SecuritySanitizeResponse` | `Security.sanitize(**options: Unpack[types.SecuritySanitizeRequest]) -> str` | no request object, static, bare result |

### `SkillCatalog` → `Skills`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SkillCatalog.create(client: IshClient, request: SkillsCreateRequest) -> SkillCatalog` | `Skills()` | constructor |
| `SkillCatalog.attach(client: IshClient, handle: str) -> SkillCatalog` | `Skills.attach(handle: str) -> Skills` | constructor |
| `SkillCatalog.activate(request: SkillsActivateRequest) -> SkillActivation` | `Skills.activate(name: str, **options: Unpack[types.SkillsActivateRequest]) -> types.SkillActivation` | 1 positional |
| `SkillCatalog.activate_stateless(request: SkillsActivateStatelessRequest) -> SkillsActivateStatelessResponse` | `Skills.activate_stateless(name: str, active_skills: list[str], **options: Unpack[types.SkillsActivateStatelessRequest]) -> types.SkillsActivateStatelessResponse` | 2 positional |
| `SkillCatalog.activation_transition(request: SkillsActivationTransitionRequest) -> SkillsActivationTransitionResponse` | `Skills.activation_transition(active_skills: list[str], skill_name: str, **options: Unpack[types.SkillsActivationTransitionRequest]) -> types.SkillsActivationTransitionResponse` | 2 positional |
| `SkillCatalog.active_skills(request: SkillsActiveRequest) -> SkillsActiveResponse` | `Skills.active_skills() -> list[str]` | no request object, bare result |
| `SkillCatalog.add_search_path(request: SkillsAddSearchPathRequest) -> SkillLoadResult` | `Skills.add_search_path(**options: Unpack[types.SkillsAddSearchPathRequest]) -> types.SkillLoadResult` | no request object |
| `SkillCatalog.agent_tools(request: SkillsAgentToolsRequest) -> SkillsAgentToolsResponse` | `Agent(skills=)` | internal: pass the object to `Agent` |
| `SkillCatalog.attach_prompt(request: SkillsAttachPromptRequest) -> SkillsAttachPromptResponse` | `Skills.attach_prompt(**options: Unpack[types.SkillsAttachPromptRequest]) -> str` | no request object, bare result |
| `SkillCatalog.bind_tool(request: SkillsBindToolRequest) -> SkillsBindToolResponse` | `Skills.bind_tool(tool: Any, skill_name: str) -> types.SkillBinding` | 2 positional, bare result |
| `SkillCatalog.close() -> None` | `Skills.close() -> None` | renamed class |
| `SkillCatalog.deactivate(request: SkillsDeactivateRequest) -> SkillsDeactivateResponse` | `Skills.deactivate(name: str) -> list[str]` | 1 positional, bare result |
| `SkillCatalog.format_activation(request: SkillsActivationFormatRequest) -> SkillsActivationFormatResponse` | `Skills.activation_text(**options: Unpack[types.SkillsActivationFormatRequest]) -> types.SkillsActivationFormatResponse` | renamed (`_text` / no `to_`), no request object |
| `SkillCatalog.get(request: SkillsGetRequest) -> SkillsGetResponse` | `Skills.get(name: str, **options: Unpack[types.SkillsGetRequest]) -> types.SkillsGetResponse` | 1 positional |
| `SkillCatalog.get_catalog_prompt(request: SkillsPromptRequest) -> SkillsPromptResponse` | `Skills.prompt_text(**options: Unpack[types.SkillsPromptRequest]) -> str` | renamed (`_text` / no `to_`), no request object, bare result |
| `SkillCatalog.handle_id() -> str` | — | removed: plumbing |
| `SkillCatalog.list(request: SkillsListRequest) -> SkillsListResponse` | `Skills.list(**options: Unpack[types.SkillsListRequest]) -> types.SkillsListResponse` | no request object |
| `SkillCatalog.list_files(request: SkillsListFilesRequest) -> SkillsListFilesResponse` | `Skills.list_files(**options: Unpack[types.SkillsListFilesRequest]) -> types.SkillsListFilesResponse` | no request object |
| `SkillCatalog.parse_markdown(request: SkillsParseMarkdownRequest) -> SkillsParseMarkdownResponse` | `Skills.parse_markdown(**options: Unpack[types.SkillsParseMarkdownRequest]) -> types.SkillsParseMarkdownResponse` | no request object |
| `SkillCatalog.read_reference(request: SkillsReadReferenceRequest) -> SkillsReadReferenceResponse` | `Skills.read_reference(**options: Unpack[types.SkillsReadReferenceRequest]) -> str` | no request object, bare result |
| `SkillCatalog.register(request: SkillsRegisterRequest) -> None` | `Skills.register(**options: Unpack[types.SkillsRegisterRequest]) -> None` | no request object |
| `SkillCatalog.remove(request: SkillsRemoveRequest) -> SkillsRemoveResponse` | `Skills.remove(**options: Unpack[types.SkillsRemoveRequest]) -> bool` | no request object, bare result |
| `SkillCatalog.search(request: SkillsSearchRequest) -> SkillsSearchResponse` | `Skills.search(**options: Unpack[types.SkillsSearchRequest]) -> types.SkillsSearchResponse` | no request object |

### `SubagentSupport` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SubagentSupport.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `SubagentSupport.check_recursion(request: SubagentGuardCheckRequest) -> SubagentGuardCheckResponse` | — | internal (helper facade) |
| `SubagentSupport.close() -> None` | — | internal (helper facade) |
| `SubagentSupport.format_report(request: SubagentTaskFormatReportRequest) -> SubagentTaskFormatReportResponse` | — | internal (helper facade) |
| `SubagentSupport.handle_id() -> str` | — | internal (helper facade) |
| `SubagentSupport.normalize_task(request: SubagentTaskNormalizeRequest) -> SubagentTaskNormalizeResponse` | — | internal (helper facade) |
| `SubagentSupport.prepare_task(request: SubagentTaskPrepareRequest) -> SubagentTaskPrepareResponse` | — | internal (helper facade) |
| `SubagentSupport.task_schema(request: SubagentTaskSchemaRequest) -> SubagentTaskSchemaResponse` | — | internal (helper facade) |
| `SubagentSupport.virtualization_plan(request: SubagentTaskVirtualizationPlanRequest) -> SubagentTaskVirtualizationPlanResponse` | — | internal (helper facade) |
| `SubagentSupport.virtualized_reference(request: SubagentTaskVirtualizedReferenceRequest) -> SubagentTaskVirtualizedReferenceResponse` | — | internal (helper facade) |

### `ToolDefinitions` (internal)

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ToolDefinitions.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `ToolDefinitions.close() -> None` | — | internal (helper facade) |
| `ToolDefinitions.handle_id() -> str` | — | internal (helper facade) |
| `ToolDefinitions.to_openai_tool(request: ToolOpenaiToolRequest) -> ToolOpenaiToolResponse` | — | internal (helper facade) |

### `TransactionalSideEffect` → `SideEffect`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `TransactionalSideEffect.borrow(client: IshClient, handle: str) -> TransactionalSideEffect` | `SideEffect.borrow(handle: str) -> SideEffect` | constructor |
| `TransactionalSideEffect.close() -> None` | `SideEffect.close() -> None` | renamed class |
| `TransactionalSideEffect.execute(request: TransactionalSideEffectRunRequest, handler: ToolHandler, status_lookup: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> Any` | `SideEffect.execute(intent_id: str, step_id: str, idempotency_key: str, tool_name: str, capability_tier: types.SideEffectCapabilityTier, function: Callable, status_lookup: Callable \| None = None, cancellation: Cancellation \| None=None, **options: Unpack[types.TransactionalSideEffectRunRequest]) -> Any` | functions, no wrappers, 5 positional |
| `TransactionalSideEffect.handle_id() -> str` | — | removed: plumbing |

### `WebTools`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `WebTools.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `WebTools.agent_tools(request: WebToolsRequest) -> WebToolsResponse` | `Agent(web=True)` | internal: pass the object to `Agent` |
| `WebTools.close() -> None` | — | removed: a static class holds nothing to close |
| `WebTools.fetch_page(request: WebFetchPageRequest) -> WebFetchPageResponse` | `WebTools.fetch_page(url: str, **options: Unpack[types.WebFetchPageRequest]) -> str` | 1 positional, static, bare result |
| `WebTools.handle_id() -> str` | — | removed: plumbing |

### `WorkflowGraphBuilder` → `Graph`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `WorkflowGraphBuilder.create(client: IshClient, request: WorkflowGraphCreateRequest) -> WorkflowGraphBuilder` | `Graph(**options: Unpack[types.WorkflowGraphCreateRequest])` | constructor |
| `WorkflowGraphBuilder.attach(client: IshClient, handle: str) -> WorkflowGraphBuilder` | `Graph.attach(handle: str) -> Graph` | constructor |
| `WorkflowGraphBuilder.add_conditional(request: WorkflowGraphAddConditionalRequest) -> WorkflowGraphAddConditionalResponse` | `Graph.add_conditional(from: str, branches: list[types.ConditionalBranch], default: str) -> int` | 3 positional, bare result |
| `WorkflowGraphBuilder.add_edge(request: WorkflowGraphAddEdgeRequest) -> WorkflowGraphAddEdgeResponse` | `Graph.add_edge(from: str, to: str) -> int` | 2 positional, bare result |
| `WorkflowGraphBuilder.add_node(request: WorkflowGraphAddNodeRequest) -> WorkflowGraphAddNodeResponse` | `Graph.add_node(node: types.GraphNode) -> types.WorkflowGraphAddNodeResponse` | 1 positional |
| `WorkflowGraphBuilder.add_parallel(request: WorkflowGraphAddParallelRequest) -> None` | `Graph.add_parallel(from: str, targets: list[str]) -> None` | 2 positional |
| `WorkflowGraphBuilder.build(request: WorkflowGraphBuildRequest) -> WorkflowGraphBuildResponse` | `Graph.build() -> types.WorkflowGraphBuildResponse` | no request object |
| `WorkflowGraphBuilder.close() -> None` | `Graph.close() -> None` | renamed class |
| `WorkflowGraphBuilder.configure(request: WorkflowGraphConfigureRequest) -> None` | `Graph.configure(**options: Unpack[types.WorkflowGraphConfigureRequest]) -> None` | no request object |
| `WorkflowGraphBuilder.handle_id() -> str` | — | removed: plumbing |
| `WorkflowGraphBuilder.set_reducer(request: WorkflowGraphSetReducerRequest) -> None` | `Graph.set_reducer(field: str, reducer: types.StateReducer) -> None` | 2 positional |
| `WorkflowGraphBuilder.validate(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | `Graph.validate(**options: Unpack[types.WorkflowGraphValidateRequest]) -> types.WorkflowGraphValidateResponse` | no request object |

## 6. IshClient methods (generated)

Where each of the 485 operation and entry methods of `IshClient` goes, now that `IshClient` itself is removed. "internal" means the operation is still in Rust and reachable from the SDK kernels and conformance runners, but not part of the public SDK surface.

| `IshClient` method (0.1.8) | After (proposed) |
|---|---|
| `a2a_clear` | `A2aRouter.clear` |
| `a2a_create` | `A2aRouter(…)` |
| `a2a_endpoint_register` | `A2aRouter.register_endpoint` |
| `a2a_endpoint_unregister` | `A2aRouter.unregister_endpoint` |
| `a2a_history` | `A2aRouter.history` |
| `a2a_limits` | `A2aRouter.limits` |
| `a2a_message_append` | `A2aRouter.append_message` |
| `a2a_message_create` | `A2aRouter.create_message` |
| `a2a_message_route` | `A2aRouter.route_message` |
| `a2a_stats` | `A2aRouter.stats` |
| `abi_schema` | internal |
| `abi_validate` | internal |
| `abi_version` | internal |
| `acp_complete_turn` | `AcpServer.complete_turn` |
| `acp_create` | `AcpServer(…)` |
| `acp_handle_rpc` | `AcpServer.handle_rpc` |
| `acp_session_status` | `AcpServer.session_status` |
| `agent_host_runner_prepare` | internal |
| `agent_options_validate` | `Agent.validate` |
| `agent_request_compose` | internal |
| `agent_request_layer` | internal |
| `agent_resume_plan` | internal |
| `agent_run` | `Agent.run` (with `AgentHandlers` members on `Agent`) |
| `agent_stream` | `Agent.stream` |
| `agent_stream_advance` | internal |
| `agent_stream_close` | internal |
| `agent_stream_demand` | internal |
| `agent_stream_event` | internal |
| `agent_stream_open` | internal |
| `agent_stream_result` | internal |
| `agent_subagent_require_executor` | internal |
| `agents_md_append` | `AgentsMd.append` |
| `agents_md_append_pitfall` | `AgentsMd.append_pitfall` |
| `agents_md_create` | `AgentsMd(…)` |
| `agents_md_load` | `AgentsMd.load` |
| `agui_event_sse` | `AguiEvent.sse` |
| `agui_event_validate` | `AguiEvent.validate` |
| `agui_stream_close` | `AguiStream.close_stream` |
| `agui_stream_create` | `AguiStream(…)` |
| `agui_stream_emit` | `AguiStream.emit` |
| `agui_stream_receive` | `AguiStream.receive` |
| `approval_actions_index` | internal |
| `approval_actions_validate` | internal |
| `approval_resume_begin` | internal |
| `approval_resume_finish` | internal |
| `approval_resume_history` | `ApprovalSession.history` |
| `approval_resume_inspect` | internal |
| `approval_resume_persist_reapproval` | internal |
| `approval_resume_save_progress` | internal |
| `approval_resume_session_begin` | `ApprovalSession(…)` |
| `approval_resume_session_finish` | `ApprovalSession.finish` |
| `approval_resume_session_inspect` | `ApprovalSession.inspect` |
| `approval_resume_session_save_progress` | `ApprovalSession.save_progress` |
| `approval_resume_session_settle` | `ApprovalSession.settle` |
| `approval_resume_session_state` | `ApprovalSession.state` |
| `approval_resume_settle` | internal |
| `async_fleet_cancel` | `Fleet.cancel` |
| `async_fleet_close` | `Fleet.close` |
| `async_fleet_drain` | `Fleet.drain` |
| `async_fleet_get` | `Fleet.get` |
| `async_fleet_launch` | `Fleet.launch` |
| `async_fleet_list` | `Fleet.list` |
| `async_fleet_register_subagent` | `Fleet.register_subagent` |
| `async_fleet_tool_action` | internal |
| `async_fleet_tool_definitions` | internal |
| `async_job_format` | internal |
| `async_job_tool_definitions` | internal |
| `async_jobs_callback_result` | `AsyncJobStore.callback_result` |
| `async_jobs_cancel` | `AsyncJobStore.cancel` |
| `async_jobs_cancel_claimed` | internal |
| `async_jobs_claim` | `AsyncJobStore.claim` |
| `async_jobs_complete` | `AsyncJobStore.complete` |
| `async_jobs_complete_claimed` | internal |
| `async_jobs_create` | `AsyncJobStore(…)` |
| `async_jobs_fail` | `AsyncJobStore.fail` |
| `async_jobs_fail_claimed` | internal |
| `async_jobs_get` | `AsyncJobStore.get` |
| `async_jobs_launch` | `AsyncJobStore.launch` |
| `async_jobs_list` | `AsyncJobStore.list` |
| `async_jobs_reconcile` | internal |
| `async_jobs_release` | internal |
| `async_jobs_renew` | internal |
| `async_jobs_tool_action` | `AsyncJobStore.tool_action` |
| `async_jobs_update` | `AsyncJobStore.update` |
| `async_jobs_update_claimed` | internal |
| `bm25_add` | `Bm25Index.add_document` |
| `bm25_create` | `Bm25Index(…)` |
| `bm25_num_docs` | `Bm25Index.num_docs` |
| `bm25_search` | `Bm25Index.search` |
| `bm25_tokenize` | `Bm25Index.tokenize` |
| `close` | removed: there is no client |
| `context_agent_tools` | internal |
| `context_append` | `Context.append` |
| `context_blackboard_action` | `Context.blackboard_action` |
| `context_check_storage_path` | `Context.check_storage_path` |
| `context_clear` | `Context.clear` |
| `context_compact_messages` | internal |
| `context_create` | `Context(…)` |
| `context_delete` | `Context.delete` |
| `context_document_compare` | `Context.compare_document` |
| `context_document_inspect` | `Context.inspect_document` |
| `context_document_read` | `Context.read_document` |
| `context_document_search` | `Context.search_document` |
| `context_document_stats` | `Context.document_stats` |
| `context_file_read` | `Context.read_file` |
| `context_file_write` | `Context.write_file` |
| `context_get` | `Context.get` |
| `context_grep` | `Context.grep` |
| `context_has` | `Context.has` |
| `context_list` | `Context.list` |
| `context_list_formatted` | `Context.list_text` |
| `context_offload_output` | internal |
| `context_patch` | `Context.patch` |
| `context_project` | `Context.project` |
| `context_prompt` | `Context.prompt` |
| `context_prompt_projection` | internal |
| `context_read_bytes` | `Context.read_bytes` |
| `context_read_formatted` | `Context.read_text` |
| `context_read_lines` | `Context.read_lines` |
| `context_replace_lines` | `Context.replace_lines` |
| `context_search_formatted` | `Context.search_text` |
| `context_section` | `Context.section` |
| `context_sections` | `Context.list_sections` |
| `context_set` | `Context.set` |
| `context_storage_create` | internal |
| `context_tool_action` | `Context.tool_action` |
| `control_plane_start` | `ControlPlaneServer(…)` |
| `control_plane_status` | `ControlPlaneServer.status` |
| `control_plane_stop` | `ControlPlaneServer.stop` |
| `crypto_info` | internal |
| `crypto_sha256` | internal |
| `cycle_detector_before_tool` | `CycleDetector.before_tool` |
| `cycle_detector_create` | `CycleDetector(…)` |
| `cycle_detector_history` | `CycleDetector.history` |
| `cycle_detector_record` | `CycleDetector.record` |
| `cycle_detector_record_event` | `CycleDetector.record_event` |
| `data_blob_cache_stats` | `BlobTable.cache_stats` |
| `data_blob_clear` | `BlobTable.clear` |
| `data_blob_clear_cache` | `BlobTable.clear_cache` |
| `data_blob_contains` | `BlobTable.contains` |
| `data_blob_create` | `BlobTable(…)` |
| `data_blob_delete` | `BlobTable.delete` |
| `data_blob_get` | `BlobTable.get` |
| `data_blob_len` | `BlobTable.len` |
| `data_blob_metadata` | `BlobTable.metadata` |
| `data_blob_path` | `BlobTable.path` |
| `data_blob_purge` | `BlobTable.purge` |
| `data_blob_store` | `BlobTable.store` |
| `data_object_clear` | `ObjectTable.clear` |
| `data_object_contains` | `ObjectTable.contains` |
| `data_object_create` | `ObjectTable(…)` |
| `data_object_delete` | `ObjectTable.delete` |
| `data_object_get` | `ObjectTable.get` |
| `data_object_get_str` | `ObjectTable.string` |
| `data_object_len` | `ObjectTable.len` |
| `data_object_store` | `ObjectTable.store` |
| `data_policy_check` | `DataPolicy.check` |
| `data_policy_create` | `DataPolicy(…)` |
| `data_policy_describe` | `DataPolicy.describe` |
| `data_policy_normalize_callback_result` | internal |
| `data_policy_payload_length` | `DataPolicy.payload_length` |
| `data_policy_sanitize` | `DataPolicy.sanitize` |
| `data_policy_sanitize_nested` | `DataPolicy.sanitize_nested` |
| `document_index_compare` | `DocumentIndex.compare` |
| `document_index_create` | `DocumentIndex(…)` |
| `document_index_inspect` | `DocumentIndex.inspect` |
| `document_index_read` | `DocumentIndex.read` |
| `document_index_search` | `DocumentIndex.search` |
| `document_index_stats` | `DocumentIndex.stats` |
| `env_fingerprint` | internal |
| `env_verify` | internal |
| `eval_aggregate` | `Evaluation.aggregate` |
| `eval_aggregate_by_tag` | `Evaluation.aggregate_by_tag` |
| `eval_assert` | `Evaluation.assert_case` |
| `eval_case` | `Evaluation.evaluate_case` |
| `eval_case_id` | `Evaluation.case_id` |
| `eval_diff` | `Evaluation.diff` |
| `eval_format_scoreboard` | `Evaluation.scoreboard_text` |
| `eval_normalize_concurrency` | internal |
| `eval_parse_jsonl` | `Evaluation.parse_jsonl` |
| `eval_quality_gate` | `Evaluation.quality_gate` |
| `eval_replay_artifact` | `Evaluation.replay_artifact` |
| `eval_run_claim` | `Evaluation.claim_run` |
| `eval_run_finish` | `Evaluation.finish_run` |
| `eval_run_get` | `Evaluation.run` |
| `eval_run_list` | `Evaluation.list_runs` |
| `eval_run_prepare` | `Evaluation.prepare_run` |
| `eval_run_record_case` | `Evaluation.record_run_case` |
| `eval_run_release` | `Evaluation.release_run_claim` |
| `eval_run_save` | `Evaluation.save_run` |
| `eval_run_save_claimed` | `Evaluation.save_claimed_run` |
| `eval_suite` | `Evaluation.build_suite` |
| `eval_validate_cases` | `Evaluation.validate_cases` |
| `events_agent_tools` | internal |
| `events_callback_failure` | internal |
| `events_callback_plan` | `EventBus.callback_plan` |
| `events_callback_register` | `EventBus.register_callback` |
| `events_callback_unregister` | `EventBus.unregister_callback` |
| `events_clear_failures` | internal |
| `events_clear_history` | `EventBus.clear_history` |
| `events_create` | `EventBus(…)` |
| `events_durable_mailbox_ack` | `DurableMailbox.ack` |
| `events_durable_mailbox_claim` | `DurableMailbox.claim` |
| `events_durable_mailbox_open` | `DurableMailbox(…)` |
| `events_durable_mailbox_pop` | `DurableMailbox.pop` |
| `events_durable_mailbox_send` | `DurableMailbox.send` |
| `events_durable_mailbox_stats` | `DurableMailbox.stats` |
| `events_failures` | `EventBus.delivery_failures` |
| `events_history` | `EventBus.history` |
| `events_inbox` | `EventBus.inbox` |
| `events_mailbox_create` | `BoundedMailbox(…)` |
| `events_mailbox_delivery_gaps` | `BoundedMailbox.drain_delivery_gaps` |
| `events_mailbox_pop` | `BoundedMailbox.pop` |
| `events_mailbox_send` | `BoundedMailbox.send` |
| `events_mailbox_stats` | `BoundedMailbox.stats` |
| `events_mailbox_telemetry_tags` | internal |
| `events_matches_topic` | `EventBus.matches_topic` |
| `events_poll` | `EventBus.poll` |
| `events_publish` | `EventBus.publish` |
| `events_publish_batch` | `EventBus.publish_batch` |
| `events_record_failure` | `EventBus.record_failure` |
| `events_subscribe` | `EventBus.subscribe` |
| `events_tool_action` | `EventBus.run_tool` |
| `events_unsubscribe` | `EventBus.unsubscribe` |
| `guardrail_check` | `Guardrail.check` |
| `guardrail_check_all` | `Guardrail.check_all` |
| `guardrail_create` | `Guardrail(…)` |
| `handle_close` | internal |
| `host_handlers_add` | internal |
| `host_options_validate` | internal |
| `host_state_require` | internal |
| `host_value_require` | internal |
| `http_server_address` | `HttpServer.address` |
| `http_server_start` | `HttpServer.start` |
| `http_server_stop` | `HttpServer.stop` |
| `id_generate` | internal |
| `is_closed` | removed: there is no client |
| `mcp_client_catalog` | internal |
| `mcp_client_catalog_continue` | internal |
| `mcp_client_catalog_page` | internal |
| `mcp_client_notification` | internal |
| `mcp_client_request` | internal |
| `mcp_client_result` | internal |
| `mcp_client_route_response` | internal |
| `mcp_client_tool_text` | internal |
| `mcp_client_tools` | internal |
| `mcp_server_complete_result` | internal |
| `mcp_server_complete_tool` | internal |
| `mcp_server_configure` | `McpServer.configure` |
| `mcp_server_create` | `McpServer(…)` |
| `mcp_server_dispatch` | internal |
| `mcp_server_error` | internal |
| `mcp_server_register` | `McpServer.register` |
| `mcp_transport_agent_tools` | `McpToolSet.tools` |
| `mcp_transport_call` | `McpClient.call` |
| `mcp_transport_call_tool` | `McpClient.call_tool` |
| `mcp_transport_get_prompt` | `McpClient.prompt` |
| `mcp_transport_list_prompts` | `McpClient.list_prompts` |
| `mcp_transport_list_resources` | `McpClient.list_resources` |
| `mcp_transport_list_tools` | `McpClient.list_tools` |
| `mcp_transport_notify` | `McpClient.notify` |
| `mcp_transport_read_resource` | `McpClient.read_resource` |
| `mcp_transport_request` | `McpClient.request` |
| `mcp_transport_start` | `McpClient(…)` |
| `mcp_transport_start_http` | internal |
| `mcp_transport_start_stdio` | internal |
| `memory_agent_tools` | internal |
| `memory_clear` | `Memory.clear` |
| `memory_create` | `Memory(…)` |
| `memory_get` | `Memory.get` |
| `memory_prompt` | `Memory.prompt_text` |
| `memory_recall` | `Memory.recall_text` |
| `memory_search` | `Memory.search` |
| `memory_store` | `Memory.store` |
| `metrics_create` | `Metrics(…)` |
| `metrics_observer` | `Metrics.observer` |
| `metrics_on_lifecycle` | `Metrics.on_lifecycle` |
| `metrics_record_call` | `Metrics.record_call` |
| `metrics_record_error` | `Metrics.record_error` |
| `metrics_snapshot` | `Metrics.snapshot` |
| `model_argument_check` | internal |
| `model_cacheable_text` | internal |
| `model_cascade_normalize` | internal |
| `model_config` | internal |
| `model_decide` | `Decisions.decide` |
| `model_generate` | `Model.generate` |
| `model_provider_normalize` | internal |
| `model_provider_resolve` | internal |
| `model_supports_temperature` | internal |
| `open_async_fleet` | `Fleet(tools: list[Tool], **options)` |
| `open_http_server` | `HttpServer(tools: list[Tool], **options)` |
| `open_persistence_connector` | `Persistence.connect(storage: Callable, storage_close: Callable \| None = None, **options)` |
| `otel_build_span` | internal |
| `otel_exporter_create` | `Otel(…)` |
| `otel_exporter_describe` | `Otel.describe` |
| `otel_exporter_observer` | `Otel.observer` |
| `otel_exporter_on_lifecycle` | `Otel.on_lifecycle` |
| `otel_exporter_spans` | `Otel.exported_spans` |
| `otel_hex` | internal |
| `otel_project` | internal |
| `output_extract_structured_json` | internal |
| `permissions_check` | `Permissions.explain` |
| `permissions_check_file_tool` | `Permissions.check_file_tool` |
| `permissions_check_tool_call` | `Permissions.check_tool_call` |
| `permissions_create` | `Permissions(…)` |
| `permissions_describe` | `Permissions.describe` |
| `permissions_explain_file_tool` | `Permissions.explain_file_tool` |
| `persistence_argument_check` | internal |
| `persistence_await_durable_ack` | `Persistence.await_durable_ack` |
| `persistence_create` | `Persistence(…)` |
| `persistence_flush` | internal |
| `persistence_info` | `Persistence.wal_mode` |
| `persistence_intent_claim_irreversible` | internal |
| `persistence_intent_get` | `Persistence.intent` |
| `persistence_intent_get_by_key` | `Persistence.intent_by_idempotency_key` |
| `persistence_intent_save` | `Persistence.save_intent` |
| `persistence_intent_update` | `Persistence.update_intent_status` |
| `persistence_latency_samples` | internal |
| `persistence_plan_run_spans` | internal |
| `persistence_resolve` | internal |
| `persistence_ring_buffer_stats` | internal |
| `persistence_session_get_messages` | `Persistence.session_messages` |
| `persistence_session_save_message` | `Persistence.save_session_message` |
| `persistence_side_effect_finish` | `Persistence.finish_side_effect` |
| `persistence_side_effect_prepare` | `Persistence.prepare_side_effect` |
| `persistence_side_effect_resolve_status` | internal |
| `persistence_snapshot_claim_resume` | internal |
| `persistence_snapshot_finish_resume` | internal |
| `persistence_snapshot_get` | `Persistence.snapshot` |
| `persistence_snapshot_get_resume_claim` | `Persistence.resume_claim` |
| `persistence_snapshot_reconcile_resume` | internal |
| `persistence_snapshot_save` | `Persistence.save_snapshot` |
| `persistence_snapshot_save_claimed` | internal |
| `persistence_span_list` | `Persistence.list_spans` |
| `persistence_span_list_all` | `Persistence.list_spans_by_trace` |
| `persistence_span_log` | `Persistence.log_span` |
| `persistence_step_get` | `Persistence.step` |
| `persistence_step_result` | `Persistence.step_result` |
| `persistence_step_save` | `Persistence.save_step` |
| `persistence_telemetry` | internal |
| `persistence_trace_finish` | `Persistence.finish_trace` |
| `persistence_trace_list` | `Persistence.list_traces` |
| `persistence_trace_start` | `Persistence.start_trace` |
| `persistence_workflow_list` | `Persistence.list_workflows` |
| `persistence_workflow_steps` | `Workflow.steps` |
| `plan_agent_tools` | internal |
| `plan_create` | `Plan(…)` |
| `plan_markdown` | `Plan.markdown` |
| `plan_steps` | `Plan.steps` |
| `plan_update` | `Plan.update_steps` |
| `prompt_assemble` | internal |
| `remote_agent_run` | `RemoteAgent.run` |
| `runner_checkpoint_fingerprint` | internal |
| `runner_checkpoint_get` | internal |
| `runner_checkpoint_reconcile` | internal |
| `runner_checkpoint_validate_controls` | internal |
| `runner_options_validate` | internal |
| `runner_registers_clone` | internal |
| `runner_registers_create` | internal |
| `runner_registers_defer` | internal |
| `runner_registers_finish` | internal |
| `runner_registers_get` | internal |
| `runner_registers_publish` | internal |
| `runner_registers_set` | internal |
| `runner_transcript_after_persisted_prefix` | internal |
| `runner_transcript_new_run_messages` | internal |
| `sandbox_assess` | `Sandbox.assess_profile` |
| `sandbox_create` | `Sandbox(…)` |
| `sandbox_delete` | `Sandbox.delete` |
| `sandbox_edit_file` | `Sandbox.edit_file` |
| `sandbox_eval_expression` | `CodeEvaluator.eval_code` |
| `sandbox_execute` | `Sandbox.execute` |
| `sandbox_glob` | `Sandbox.glob` |
| `sandbox_grep` | `Sandbox.grep` |
| `sandbox_ls` | `Sandbox.list` |
| `sandbox_process_execute` | `Sandbox.execute_process` |
| `sandbox_process_format` | `Sandbox.process_output_text` |
| `sandbox_process_options` | `Sandbox.process_options` |
| `sandbox_read_file` | `Sandbox.read_file` |
| `sandbox_resolve` | `Sandbox.resolve` |
| `sandbox_tools` | internal |
| `sandbox_wasm_execute` | `Sandbox.run_wasi_module` |
| `sandbox_write_file` | `Sandbox.write_file` |
| `schema_minify` | internal |
| `schema_provider_normalize` | internal |
| `scratchpad_create` | `Scratchpad(…)` |
| `scratchpad_export` | `Scratchpad.export` |
| `scratchpad_get` | `Scratchpad.get` |
| `scratchpad_merge` | `Scratchpad.merge` |
| `scratchpad_normalize_entries` | internal |
| `scratchpad_set` | `Scratchpad.set` |
| `security_check_domain` | `Security.check_domain` |
| `security_find_forged_secret` | `Security.find_forged_secret` |
| `security_masker_create` | `SecretMasker(…)` |
| `security_masker_has` | `SecretMasker.has_token` |
| `security_masker_info` | `SecretMasker.info` |
| `security_masker_mask` | `SecretMasker.mask` |
| `security_masker_register` | `SecretMasker.register` |
| `security_masker_register_capability` | `SecretMasker.register_capability` |
| `security_masker_resolve` | `SecretMasker.resolve_secret_reference` |
| `security_masker_revoke` | `SecretMasker.revoke_token` |
| `security_masker_unmask` | `SecretMasker.unmask_text` |
| `security_masker_unmask_nested` | `SecretMasker.unmask_nested` |
| `security_masker_unmask_nested_host` | `SecretMasker.unmask_nested_host` |
| `security_masker_valid` | `SecretMasker.is_valid_token` |
| `security_sanitize` | `Security.sanitize` |
| `server_configure_webhooks` | `HttpServerPolicy.configure_webhooks` |
| `server_json_body` | `HttpServerPolicy.json_body` |
| `server_notify_webhook` | `HttpServerPolicy.notify_webhook` |
| `server_response_plan` | `HttpServerPolicy.response_plan` |
| `server_route` | `HttpServerPolicy.plan_route` |
| `server_sse_frame` | `HttpServerPolicy.sse_frame` |
| `server_stream_plan` | `HttpServerPolicy.stream_plan` |
| `server_stream_record` | `HttpServerPolicy.stream_record` |
| `server_validate_bind` | `HttpServerPolicy.validate_bind` |
| `server_validate_request` | `HttpServerPolicy.validate_request` |
| `skills_activate` | `Skills.activate` |
| `skills_activate_stateless` | `Skills.activate_stateless` |
| `skills_activation_format` | `Skills.activation_text` |
| `skills_activation_transition` | `Skills.activation_transition` |
| `skills_active` | `Skills.active_skills` |
| `skills_add_search_path` | `Skills.add_search_path` |
| `skills_agent_tools` | internal |
| `skills_attach_prompt` | `Skills.attach_prompt` |
| `skills_bind_tool` | `Skills.bind_tool` |
| `skills_create` | `Skills(…)` |
| `skills_deactivate` | `Skills.deactivate` |
| `skills_get` | `Skills.get` |
| `skills_list` | `Skills.list` |
| `skills_list_files` | `Skills.list_files` |
| `skills_parse_markdown` | `Skills.parse_markdown` |
| `skills_prompt` | `Skills.prompt_text` |
| `skills_read_reference` | `Skills.read_reference` |
| `skills_register` | `Skills.register` |
| `skills_remove` | `Skills.remove` |
| `skills_search` | `Skills.search` |
| `sqlite_dsn_parse` | internal |
| `sqlite_path_is_memory` | internal |
| `storage_callback_plan` | internal |
| `stream_demand_validate` | internal |
| `subagent_definition_normalize` | internal |
| `subagent_guard_check` | internal |
| `subagent_task_format_report` | internal |
| `subagent_task_normalize` | internal |
| `subagent_task_prepare` | internal |
| `subagent_task_schema` | internal |
| `subagent_task_virtualization_plan` | internal |
| `subagent_task_virtualized_reference` | internal |
| `tool_accepts_secret_path` | internal |
| `tool_execution_metadata_normalize` | internal |
| `tool_from_descriptors` | internal |
| `tool_names_validate` | internal |
| `tool_openai_tool` | internal |
| `tool_operation_request` | internal |
| `tool_operation_result` | internal |
| `tool_schema_from_signature` | internal |
| `trace_context_child` | `Trace.child` |
| `trace_context_format` | `Trace.format` |
| `trace_context_parse` | `Trace.parse` |
| `trace_context_parse_headers` | `Trace.parse_headers` |
| `web_fetch_page` | `WebTools.fetch_page` |
| `web_tools` | internal |
| `workflow_approve` | `Workflow.approve` |
| `workflow_callback_step_finish` | internal |
| `workflow_callback_step_prepare` | internal |
| `workflow_condition_build` | internal |
| `workflow_graph_add_conditional` | `Graph.add_conditional` |
| `workflow_graph_add_edge` | `Graph.add_edge` |
| `workflow_graph_add_node` | `Graph.add_node` |
| `workflow_graph_add_parallel` | `Graph.add_parallel` |
| `workflow_graph_build` | `Graph.build` |
| `workflow_graph_configure` | `Graph.configure` |
| `workflow_graph_create` | `Graph(…)` |
| `workflow_graph_set_reducer` | `Graph.set_reducer` |
| `workflow_graph_validate` | `Graph.validate` |
| `workflow_positions_create` | internal |
| `workflow_positions_next` | internal |
| `workflow_reconcile_claim` | internal |
| `workflow_reject` | `Workflow.reject` |
| `workflow_retry_policy` | `Workflow.retry_policy` |
| `workflow_run_step` | `Workflow.run_step` |
| `workflow_step_cache_key` | internal |
| `workflow_step_decision` | `Workflow.decide_step` |
| `workflow_step_input_matches` | internal |
| `workflow_step_key` | `Workflow.step_key` |

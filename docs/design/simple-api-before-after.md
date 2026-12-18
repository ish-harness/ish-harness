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
| Top-level names | 1,375 exports (506 requests, 486 responses, 52 errors, the rest classes and enums) | about 60: `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `Trace`, the public facades, `IshClient`, `ClientOptions`, `Cancellation`, `AgentStream`, `AgentRunResponse`, `StreamEvent`, `ModelConfig`, `ProviderKind` |
| Request, response and data types | 1,220 types, exported at the top level | the same 1,220 in `ish.types` (shown as `types.X` below) |
| Errors | 52 at the top level | the same in `ish.errors` |
| `IshClient` | `open`, `close`, `is_closed`, `abi_version`, 5 entry points (`agent_run`, `open_http_server`, …) and 477 operation methods | `open`, `close`, `is_closed` only |
| Facades and runtime classes | 55 classes (52 facades, `AgentStream`, `AgentHttpServer`, `AsyncDelegationFleet`) | 45 public classes, plus `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `Trace` |
| Low-level agent API | `AgentRunRequest`, `AgentHandlers`, `HostTool`, `HostWorkflow`, `HostSubagent`, `ToolDescriptor`, `client.agent_run` | `AgentRunRequest` stays as the per-run override, in `types`; the rest is internal |
| Handler types | `ToolHandler`, `ModelHandler`, `StreamHandler`, `LifecycleHandler`, `PolicyCheckHandler`, `PolicyDecisionHandler`, `StorageHandler`, `StorageCloseHandler`, each with `blocking` / `asynchronous` | internal: plain functions everywhere |

Where the 485 `IshClient` methods go (section 6):

| Destination | Count |
|---|---|
| Moved to an existing facade method | 317 |
| Moved to a new or renamed home (`Agent`, `Fleet`, `HttpServer`, `Trace`, `McpClient.call`, `Model.generate`) | 17 |
| Entry points that become constructors (`agent_run`, `agent_stream`, `open_async_fleet`, `open_http_server`, `open_persistence_connector`) | 5 |
| Internal | 144 |
| Unchanged (`close`, `is_closed`) | 2 |

What happens to the 600 methods and constructors of the 55 classes (section 5):

| Change | Count |
|---|---|
| Constructors | 75 |
| Operation methods that stay public | 312: 161 with no required member, 109 with 1, 35 with 2, 5 with 3, 2 with 4 |
| … of which return a single-member result bare | 164 |
| … of which are renamed (`get_`, `_text`, `to_`, merged `_with_engine`) | 26 |
| Methods without a request (`close`, properties, stream pulls) | 70 |
| Internal (helper facades, claim protocols, diagnostics, normalisers) | 87 |
| `agent_tools`, replaced by an `Agent` member | 9 |
| Removed (`handle_id`, `opened`, `with_engine`: objects are passed, not ids) | 47 |

## 1. Agent

| Before (0.1.8) | After (proposed) |
|---|---|
| `IshClient.agent_run(request: AgentRunRequest, handlers: AgentHandlers, cancellation=None) -> AgentRunResponse` | `Agent.run(prompt: str, request: types.AgentRunRequest \| None = None, cancellation: Cancellation \| None = None) -> AgentRunResponse` |
| `IshClient.agent_stream(request, handlers, cancellation=None) -> AgentStream` | `Agent.stream(prompt: str, request: types.AgentRunRequest \| None = None, cancellation=None) -> AgentStream` |
| `IshClient.agent_options_validate(request) -> AgentOptionsValidateResponse` | `Agent.validate() -> None` |
| `AgentRunRequest(agent_name=..., system_prompt=..., ...)` | `Agent(name=..., model=..., instructions=..., tools=[...], ..., client=None)` |
| `AgentRunRequest.agent_name` | `Agent.name` |
| `AgentRunRequest.system_prompt`, `.instructions` (alias) | `Agent.instructions` |
| `AgentRunRequest.model: ModelConfig` | `Agent.model: str`, `Agent.model_config: ModelConfig` |
| `AgentRunRequest.context_handle: str` | `Agent.context: Context` |
| `AgentRunRequest.skill_catalog_handle: str` | `Agent.skills: Skills`, `Agent.skill_paths: list[str]` |
| `AgentRunRequest.persistence_handle`, `data_policy_handle`, `secret_masker_handle`, `object_table_handle`, `blob_table_handle` | `Agent.persistence: Persistence`, `Agent.data_policy: DataPolicy`, `Agent.secret_masker: SecretMasker`, `Agent.object_table: ObjectTable`, `Agent.blob_table: BlobTable` |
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
| `RemoteAgent(client, RemoteAgentOptions(url=..., ...)).run(...)` | `RemoteAgent(url=None, api_key=None, timeout=None, client=None).run(...)` |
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
| `DurableWorkflow.run_graph(request, handlers: dict[str, ToolHandler], ...)` | `Graph().add_node("plan", plan_step)`; `Workflow.run_graph(graph, initial_state, ...)` takes no handler map |

## 3. Client

| Before (0.1.8) | After (proposed) |
|---|---|
| `IshClient.open(options: ClientOptions) -> IshClient` | `IshClient.open(options: ClientOptions \| None = None) -> IshClient`, needed only for isolation |
| creating any object: `X.create(client, ...)` | `X(...)` on the Rust-owned default client, or `X(..., client=c)` |
| `IshClient.close()`, `is_closed()` | unchanged |
| `IshClient.abi_version()` | internal |
| 477 operation methods and 5 entry points | none: see section 6 for where each one goes |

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

How to read a row: "N positional" means N required request members became parameters; "request optional" means none did;
"bare result" means the response had one member and the method returns it; "—" means the method is not public any more.
`Callable` is a plain function: `(arguments, cancellation) -> result` for tools and engines. A required member named
`request` is written `request_`.

### `A2ARouter` → `A2aRouter`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `A2ARouter.create(client: IshClient, request: A2aCreateRequest) -> A2ARouter` | `A2aRouter(request: types.A2aCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `A2ARouter.attach(client: IshClient, handle: str) -> A2ARouter` | `A2aRouter.attach(handle: str, client: IshClient \| None = None) -> A2aRouter` | constructor |
| `A2ARouter.append_message(request: A2aMessageAppendRequest) -> A2aMessageAppendResponse` | `A2aRouter.append_message(request: types.A2aMessageAppendRequest \| None = None) -> bool` | request optional, bare result |
| `A2ARouter.clear(request: A2aClearRequest) -> A2aClearResponse` | `A2aRouter.clear(request: types.A2aClearRequest \| None = None) -> bool` | request optional, bare result |
| `A2ARouter.close() -> None` | `A2aRouter.close() -> None` | renamed class |
| `A2ARouter.create_message(request: A2aMessageCreateRequest) -> A2aMessageCreateResponse` | `A2aRouter.create_message(request: types.A2aMessageCreateRequest \| None = None) -> types.A2aMessage` | request optional, bare result |
| `A2ARouter.handle_id() -> str` | — | removed: plumbing |
| `A2ARouter.history(request: A2aHistoryRequest) -> A2aHistoryResponse` | `A2aRouter.history(request: types.A2aHistoryRequest \| None = None) -> list[types.A2aMessage]` | request optional, bare result |
| `A2ARouter.limits(request: A2aLimitsRequest) -> A2aLimitsResponse` | `A2aRouter.limits(request: types.A2aLimitsRequest \| None = None) -> types.A2aLimitsResponse` | request optional |
| `A2ARouter.register_endpoint(request: A2aEndpointRegisterRequest) -> A2aEndpointRegisterResponse` | `A2aRouter.register_endpoint(name: str, request: types.A2aEndpointRegisterRequest \| None = None) -> bool` | 1 positional, bare result |
| `A2ARouter.route_message(request: A2aMessageRouteRequest) -> A2aMessageRouteResponse` | `A2aRouter.route_message(message: types.A2aMessage, request: types.A2aMessageRouteRequest \| None = None) -> types.A2aMessageRouteResponse` | 1 positional |
| `A2ARouter.send(request: A2aMessageSendRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> A2aMessageSendResponse` | `A2aRouter.send(message: types.A2aMessage, tools: list[Tool], request: types.A2aMessageSendRequest \| None = None, cancellation: Cancellation \| None=None) -> types.A2aMessageSendResponse` | functions, no wrappers, 1 positional |
| `A2ARouter.stats(request: A2aStatsRequest) -> A2aStatsResponse` | `A2aRouter.stats(request: types.A2aStatsRequest \| None = None) -> types.A2aStatsResponse` | request optional |
| `A2ARouter.unregister_endpoint(request: A2aEndpointUnregisterRequest) -> A2aEndpointUnregisterResponse` | `A2aRouter.unregister_endpoint(name: str, request: types.A2aEndpointUnregisterRequest \| None = None) -> bool` | 1 positional, bare result |

### `ACPServer` → `AcpServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ACPServer.create(client: IshClient, request: AcpCreateRequest) -> ACPServer` | `AcpServer(request: types.AcpCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ACPServer.attach(client: IshClient, handle: str) -> ACPServer` | `AcpServer.attach(handle: str, client: IshClient \| None = None) -> AcpServer` | constructor |
| `ACPServer.close() -> None` | `AcpServer.close() -> None` | renamed class |
| `ACPServer.complete_turn(request: AcpCompleteTurnRequest) -> AcpCompleteTurnResponse` | `AcpServer.complete_turn(response: Any, request: types.AcpCompleteTurnRequest \| None = None) -> types.AcpCompleteTurnResponse` | 1 positional |
| `ACPServer.handle_id() -> str` | — | removed: plumbing |
| `ACPServer.handle_rpc(request: AcpHandleRpcRequest) -> AcpHandleRpcResponse` | `AcpServer.handle_rpc(request: types.AcpHandleRpcRequest \| None = None) -> types.AcpHandleRpcResponse` | request optional |
| `ACPServer.serve_rpc(request: AcpServeRpcRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> AcpServeRpcResponse` | `AcpServer.serve_rpc(request_: str, tools: list[Tool], request: types.AcpServeRpcRequest \| None = None, cancellation: Cancellation \| None=None) -> Any` | functions, no wrappers, 1 positional, bare result |
| `ACPServer.session_status(request: AcpSessionStatusRequest) -> AcpSessionStatusResponse` | `AcpServer.session_status(request: types.AcpSessionStatusRequest \| None = None) -> str \| None` | request optional, bare result |

### `AGUIEvent` → `AguiEvent`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AGUIEvent.__init__(client: IshClient, options: AGUIEventOptions) -> None` | `AguiEvent(event_type: types.AguiEventType \| None = None, data: Any \| None = None, timestamp: float \| None = None, client: IshClient \| None = None)` | constructor |
| `AGUIEvent.close() -> None` | `AguiEvent.close() -> None` | renamed class |
| `AGUIEvent.handle_id() -> str` | — | removed: plumbing |
| `AGUIEvent.to_sse(request: AguiEventSseRequest) -> AguiEventSseResponse` | `AguiEvent.sse(request: types.AguiEventSseRequest \| None = None) -> types.AguiEventSseResponse` | renamed (`_text` / no `to_`), request optional |
| `AGUIEvent.validate(request: AguiEventValidateRequest) -> AguiEventValidateResponse` | `AguiEvent.validate(request: types.AguiEventValidateRequest \| None = None) -> types.AguiEventValidateResponse` | request optional |

### `AGUIStream` → `AguiStream`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AGUIStream.create(client: IshClient, request: AguiStreamCreateRequest) -> AGUIStream` | `AguiStream(request: types.AguiStreamCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `AGUIStream.attach(client: IshClient, handle: str) -> AGUIStream` | `AguiStream.attach(handle: str, client: IshClient \| None = None) -> AguiStream` | constructor |
| `AGUIStream.close() -> None` | `AguiStream.close() -> None` | renamed class |
| `AGUIStream.close_stream(request: AguiStreamCloseRequest) -> AguiStreamCloseResponse` | `AguiStream.close_stream(request: types.AguiStreamCloseRequest \| None = None) -> bool` | request optional, bare result |
| `AGUIStream.emit(request: AguiStreamEmitRequest) -> AguiStreamEmitResponse` | `AguiStream.emit(event_type: types.AguiEventType, request: types.AguiStreamEmitRequest \| None = None) -> float` | 1 positional, bare result |
| `AGUIStream.handle_id() -> str` | — | removed: plumbing |
| `AGUIStream.receive(request: AguiStreamReceiveRequest) -> AguiStreamReceiveResponse` | `AguiStream.receive(request: types.AguiStreamReceiveRequest \| None = None) -> types.AguiStreamReceiveResponse` | request optional |

### `AgentHttpServer` → `HttpServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AgentHttpServer.address(request: HttpServerAddressRequest) -> HttpServerAddressResponse` | `HttpServer.address(request: types.HttpServerAddressRequest \| None = None) -> types.HttpServerAddressResponse` | request optional |
| `AgentHttpServer.close() -> None` | `HttpServer.close() -> None` | renamed class |
| `AgentHttpServer.handle_id() -> str` | — | removed: plumbing |
| `AgentHttpServer.opened() -> HttpServerOpenResponse` | — | removed: plumbing |
| `AgentHttpServer.start(request: HttpServerStartRequest) -> HttpServerStartResponse` | `HttpServer.start(request: types.HttpServerStartRequest \| None = None) -> types.HttpServerStartResponse` | request optional |
| `AgentHttpServer.stop(request: HttpServerStopRequest) -> HttpServerStopResponse` | `HttpServer.stop(request: types.HttpServerStopRequest \| None = None) -> types.HttpServerStopResponse` | request optional |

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
| `AgentsMdMemory.create(client: IshClient, request: AgentsMdCreateRequest) -> AgentsMdMemory` | `AgentsMd(request: types.AgentsMdCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `AgentsMdMemory.attach(client: IshClient, handle: str) -> AgentsMdMemory` | `AgentsMd.attach(handle: str, client: IshClient \| None = None) -> AgentsMd` | constructor |
| `AgentsMdMemory.append(request: AgentsMdAppendRequest) -> None` | `AgentsMd.append(request: types.AgentsMdAppendRequest \| None = None) -> None` | request optional |
| `AgentsMdMemory.append_pitfall(request: AgentsMdAppendPitfallRequest) -> None` | `AgentsMd.append_pitfall(request: types.AgentsMdAppendPitfallRequest \| None = None) -> None` | request optional |
| `AgentsMdMemory.close() -> None` | `AgentsMd.close() -> None` | renamed class |
| `AgentsMdMemory.handle_id() -> str` | — | removed: plumbing |
| `AgentsMdMemory.load(request: AgentsMdLoadRequest) -> AgentsMdLoadResponse` | `AgentsMd.load(request: types.AgentsMdLoadRequest \| None = None) -> str` | request optional, bare result |
| `AgentsMdMemory.path() -> str \| None` | `AgentsMd.path() -> str \| None` | renamed class |

### `ApprovalResumeSession` → `ApprovalSession`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ApprovalResumeSession.create(client: IshClient, request: ApprovalResumeSessionBeginRequest) -> ApprovalResumeSession` | `ApprovalSession(persistence_handle: str, snapshot_id: str, request: types.ApprovalResumeSessionBeginRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ApprovalResumeSession.attach(client: IshClient, handle: str) -> ApprovalResumeSession` | `ApprovalSession.attach(handle: str, client: IshClient \| None = None) -> ApprovalSession` | constructor |
| `ApprovalResumeSession.close() -> None` | `ApprovalSession.close() -> None` | renamed class |
| `ApprovalResumeSession.finish(request: ApprovalResumeSessionFinishRequest) -> ApprovalResumeSessionFinishResponse` | `ApprovalSession.finish(request: types.ApprovalResumeSessionFinishRequest \| None = None) -> bool` | request optional, bare result |
| `ApprovalResumeSession.handle_id() -> str` | — | removed: plumbing |
| `ApprovalResumeSession.history(request: ApprovalResumeHistoryRequest) -> ApprovalResumeHistoryResponse` | `ApprovalSession.history(history: list[types.ChatMessage], action_results: list[types.ActionResult], request: types.ApprovalResumeHistoryRequest \| None = None) -> list[types.ChatMessage]` | 2 positional, bare result |
| `ApprovalResumeSession.inspect(request: ApprovalResumeSessionInspectRequest) -> ApprovalResumeSessionInspectResponse` | `ApprovalSession.inspect(request: types.ApprovalResumeSessionInspectRequest \| None = None) -> types.ApprovalResumeSessionInspectResponse` | request optional |
| `ApprovalResumeSession.save_progress(request: ApprovalResumeSessionSaveProgressRequest) -> ApprovalResumeSessionSaveProgressResponse` | `ApprovalSession.save_progress(history: list[types.ChatMessage], request: types.ApprovalResumeSessionSaveProgressRequest \| None = None) -> types.ApprovalResumeSessionSaveProgressResponse` | 1 positional |
| `ApprovalResumeSession.settle(request: ApprovalResumeSessionSettleRequest) -> ApprovalResumeSessionSettleResponse` | `ApprovalSession.settle(outcome: types.ResumeOutcome, request: types.ApprovalResumeSessionSettleRequest \| None = None) -> types.ApprovalResumeSessionSettleResponse` | 1 positional |
| `ApprovalResumeSession.state(request: ApprovalResumeSessionStateRequest) -> ApprovalResumeSessionStateResponse` | `ApprovalSession.state(request: types.ApprovalResumeSessionStateRequest \| None = None) -> types.ApprovalResumeSessionStateResponse` | request optional |

### `AsyncDelegationFleet` → `Fleet`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AsyncDelegationFleet.cancel(request: AsyncFleetCancelRequest) -> AsyncFleetCancelResponse` | `Fleet.cancel(job_id: str, request: types.AsyncFleetCancelRequest \| None = None) -> types.AsyncFleetCancelResponse` | 1 positional |
| `AsyncDelegationFleet.close() -> None` | `Fleet.close() -> None` | renamed class |
| `AsyncDelegationFleet.drain(request: AsyncFleetDrainRequest) -> AsyncFleetDrainResponse` | `Fleet.drain(request: types.AsyncFleetDrainRequest \| None = None) -> types.AsyncFleetDrainResponse` | request optional |
| `AsyncDelegationFleet.get(request: AsyncFleetGetRequest) -> AsyncFleetGetResponse` | `Fleet.get(job_id: str, request: types.AsyncFleetGetRequest \| None = None) -> types.AsyncJob \| None` | 1 positional, bare result |
| `AsyncDelegationFleet.handle_id() -> str` | — | removed: plumbing |
| `AsyncDelegationFleet.launch(request: AsyncFleetLaunchRequest) -> AsyncFleetLaunchResponse` | `Fleet.launch(subagent_name: str, request: types.AsyncFleetLaunchRequest \| None = None) -> types.AsyncFleetLaunchResponse` | 1 positional |
| `AsyncDelegationFleet.list(request: AsyncFleetListRequest) -> AsyncFleetListResponse` | `Fleet.list(request: types.AsyncFleetListRequest \| None = None) -> list[types.AsyncJob]` | request optional, bare result |
| `AsyncDelegationFleet.opened() -> AsyncJobsOpenFleetResponse` | — | removed: plumbing |
| `AsyncDelegationFleet.register_subagent(request: AsyncFleetRegisterSubagentRequest) -> AsyncFleetRegisterSubagentResponse` | `Fleet.register_subagent(name: str, request: types.AsyncFleetRegisterSubagentRequest \| None = None) -> types.AsyncFleetRegisterSubagentResponse` | 1 positional |
| `AsyncDelegationFleet.tool_action(request: AsyncFleetToolActionRequest) -> AsyncFleetToolActionResponse` | — | internal |
| `AsyncDelegationFleet.tool_definitions(request: AsyncFleetToolDefinitionsRequest) -> AsyncFleetToolDefinitionsResponse` | — | internal |

### `AsyncJobStore`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AsyncJobStore.create(client: IshClient, request: AsyncJobsCreateRequest) -> AsyncJobStore` | `AsyncJobStore(request: types.AsyncJobsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `AsyncJobStore.attach(client: IshClient, handle: str) -> AsyncJobStore` | `AsyncJobStore.attach(handle: str, client: IshClient \| None = None) -> AsyncJobStore` | constructor |
| `AsyncJobStore.callback_result(request: AsyncJobsCallbackResultRequest) -> AsyncJobsCallbackResultResponse` | `AsyncJobStore.callback_result(job_id: str, request: types.AsyncJobsCallbackResultRequest \| None = None) -> types.AsyncJobsCallbackResultResponse` | 1 positional |
| `AsyncJobStore.cancel(request: AsyncJobsCancelRequest) -> AsyncJobsCancelResponse` | `AsyncJobStore.cancel(request: types.AsyncJobsCancelRequest \| None = None) -> types.AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.cancel_claimed(request: AsyncJobsCancelClaimedRequest) -> AsyncJobsCancelClaimedResponse` | — | internal |
| `AsyncJobStore.claim(request: AsyncJobsClaimRequest) -> AsyncJobsClaimResponse` | `AsyncJobStore.claim(worker_id: str, lease_seconds: float, request: types.AsyncJobsClaimRequest \| None = None) -> Any \| None` | 2 positional, bare result |
| `AsyncJobStore.close() -> None` | `AsyncJobStore.close() -> None` | unchanged |
| `AsyncJobStore.complete(request: AsyncJobsCompleteRequest) -> AsyncJobsCompleteResponse` | `AsyncJobStore.complete(request: types.AsyncJobsCompleteRequest \| None = None) -> types.AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.complete_claimed(request: AsyncJobsCompleteClaimedRequest) -> AsyncJobsCompleteClaimedResponse` | — | internal |
| `AsyncJobStore.fail(request: AsyncJobsFailRequest) -> AsyncJobsFailResponse` | `AsyncJobStore.fail(request: types.AsyncJobsFailRequest \| None = None) -> types.AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.fail_claimed(request: AsyncJobsFailClaimedRequest) -> AsyncJobsFailClaimedResponse` | — | internal |
| `AsyncJobStore.get(request: AsyncJobsGetRequest) -> AsyncJobsGetResponse` | `AsyncJobStore.get(request: types.AsyncJobsGetRequest \| None = None) -> types.AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.handle_id() -> str` | — | removed: plumbing |
| `AsyncJobStore.launch(request: AsyncJobsLaunchRequest) -> AsyncJobsLaunchResponse` | `AsyncJobStore.launch(request: types.AsyncJobsLaunchRequest \| None = None) -> types.AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.list(request: AsyncJobsListRequest) -> AsyncJobsListResponse` | `AsyncJobStore.list(request: types.AsyncJobsListRequest \| None = None) -> list[types.AsyncJob]` | request optional, bare result |
| `AsyncJobStore.reconcile(request: AsyncJobsReconcileRequest) -> AsyncJobsReconcileResponse` | — | internal |
| `AsyncJobStore.release_claim(request: AsyncJobsReleaseRequest) -> AsyncJobsReleaseResponse` | — | internal |
| `AsyncJobStore.renew(request: AsyncJobsRenewRequest) -> AsyncJobsRenewResponse` | — | internal |
| `AsyncJobStore.tool_action(request: AsyncJobsToolActionRequest) -> AsyncJobsToolActionResponse` | `AsyncJobStore.tool_action(tool_name: types.SubagentToolName, arguments: Any, request: types.AsyncJobsToolActionRequest \| None = None) -> types.AsyncJobsToolActionResponse` | 2 positional |
| `AsyncJobStore.update(request: AsyncJobsUpdateRequest) -> AsyncJobsUpdateResponse` | `AsyncJobStore.update(request: types.AsyncJobsUpdateRequest \| None = None) -> types.AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.update_claimed(request: AsyncJobsUpdateClaimedRequest) -> AsyncJobsUpdateClaimedResponse` | — | internal |

### `BM25Index` → `Bm25Index`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BM25Index.create(client: IshClient, request: Bm25CreateRequest) -> BM25Index` | `Bm25Index(request: types.Bm25CreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `BM25Index.attach(client: IshClient, handle: str) -> BM25Index` | `Bm25Index.attach(handle: str, client: IshClient \| None = None) -> Bm25Index` | constructor |
| `BM25Index.add_document(request: Bm25AddRequest) -> Bm25AddResponse` | `Bm25Index.add_document(text: str, request: types.Bm25AddRequest \| None = None) -> int` | 1 positional, bare result |
| `BM25Index.close() -> None` | `Bm25Index.close() -> None` | renamed class |
| `BM25Index.handle_id() -> str` | — | removed: plumbing |
| `BM25Index.num_docs(request: Bm25NumDocsRequest) -> Bm25NumDocsResponse` | `Bm25Index.num_docs(request: types.Bm25NumDocsRequest \| None = None) -> int` | request optional, bare result |
| `BM25Index.search(request: Bm25SearchRequest) -> Bm25SearchResponse` | `Bm25Index.search(query: str, request: types.Bm25SearchRequest \| None = None) -> list[types.Bm25Hit]` | 1 positional, bare result |
| `BM25Index.tokenize(request: Bm25TokenizeRequest) -> Bm25TokenizeResponse` | `Bm25Index.tokenize(text: str, request: types.Bm25TokenizeRequest \| None = None) -> list[str]` | 1 positional, bare result |

### `BlobTable`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BlobTable.create(client: IshClient, request: DataBlobCreateRequest) -> BlobTable` | `BlobTable(request: types.DataBlobCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `BlobTable.attach(client: IshClient, handle: str) -> BlobTable` | `BlobTable.attach(handle: str, client: IshClient \| None = None) -> BlobTable` | constructor |
| `BlobTable.cache_stats(request: DataBlobCacheStatsRequest) -> DataBlobCacheStatsResponse` | `BlobTable.cache_stats(request: types.DataBlobCacheStatsRequest \| None = None) -> types.DataBlobCacheStatsResponse` | request optional |
| `BlobTable.clear(request: DataBlobClearRequest) -> None` | `BlobTable.clear(request: types.DataBlobClearRequest \| None = None) -> None` | request optional |
| `BlobTable.clear_cache(request: DataBlobClearCacheRequest) -> None` | `BlobTable.clear_cache(request: types.DataBlobClearCacheRequest \| None = None) -> None` | request optional |
| `BlobTable.close() -> None` | `BlobTable.close() -> None` | unchanged |
| `BlobTable.contains(request: DataBlobContainsRequest) -> DataBlobContainsResponse` | `BlobTable.contains(reference: str, request: types.DataBlobContainsRequest \| None = None) -> bool` | 1 positional, bare result |
| `BlobTable.delete(request: DataBlobDeleteRequest) -> DataBlobDeleteResponse` | `BlobTable.delete(reference: str, request: types.DataBlobDeleteRequest \| None = None) -> bool` | 1 positional, bare result |
| `BlobTable.get(request: DataBlobGetRequest) -> DataBlobGetResponse` | `BlobTable.get(reference: str, request: types.DataBlobGetRequest \| None = None) -> types.DataBlobGetResponse` | 1 positional |
| `BlobTable.get_path(request: DataBlobPathRequest) -> DataBlobPathResponse` | `BlobTable.path(reference: str, request: types.DataBlobPathRequest \| None = None) -> str` | renamed (no `get_`), 1 positional, bare result |
| `BlobTable.handle_id() -> str` | — | removed: plumbing |
| `BlobTable.len(request: DataBlobLenRequest) -> DataBlobLenResponse` | `BlobTable.len(request: types.DataBlobLenRequest \| None = None) -> types.DataBlobLenResponse` | request optional |
| `BlobTable.metadata(request: DataBlobMetadataRequest) -> DataBlobMetadataResponse` | `BlobTable.metadata(reference: str, request: types.DataBlobMetadataRequest \| None = None) -> types.BlobMetadata \| None` | 1 positional, bare result |
| `BlobTable.purge(request: DataBlobPurgeRequest) -> None` | `BlobTable.purge(request: types.DataBlobPurgeRequest \| None = None) -> None` | request optional |
| `BlobTable.store(request: DataBlobStoreRequest) -> DataBlobStoreResponse` | `BlobTable.store(request: types.DataBlobStoreRequest \| None = None) -> types.DataBlobStoreResponse` | request optional |

### `BoundedMailbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BoundedMailbox.create(client: IshClient, request: EventsMailboxCreateRequest) -> BoundedMailbox` | `BoundedMailbox(request: types.EventsMailboxCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `BoundedMailbox.attach(client: IshClient, handle: str) -> BoundedMailbox` | `BoundedMailbox.attach(handle: str, client: IshClient \| None = None) -> BoundedMailbox` | constructor |
| `BoundedMailbox.close() -> None` | `BoundedMailbox.close() -> None` | unchanged |
| `BoundedMailbox.drain_delivery_gaps(request: EventsMailboxDeliveryGapsRequest) -> EventsMailboxDeliveryGapsResponse` | `BoundedMailbox.drain_delivery_gaps(request: types.EventsMailboxDeliveryGapsRequest \| None = None) -> list[types.DeliveryGap]` | request optional, bare result |
| `BoundedMailbox.handle_id() -> str` | — | removed: plumbing |
| `BoundedMailbox.pop(request: EventsMailboxPopRequest) -> EventsMailboxPopResponse` | `BoundedMailbox.pop(request: types.EventsMailboxPopRequest \| None = None) -> types.MailboxMessage \| None` | request optional, bare result |
| `BoundedMailbox.send(request: EventsMailboxSendRequest) -> EventsMailboxSendResponse` | `BoundedMailbox.send(request: types.EventsMailboxSendRequest \| None = None) -> int` | request optional, bare result |
| `BoundedMailbox.static_telemetry_tags(request: EventsMailboxTelemetryTagsRequest) -> EventsMailboxTelemetryTagsResponse` | — | internal |
| `BoundedMailbox.stats(request: EventsMailboxStatsRequest) -> EventsMailboxStatsResponse` | `BoundedMailbox.stats(request: types.EventsMailboxStatsRequest \| None = None) -> types.EventsMailboxStatsResponse` | request optional |

### `CodeEvaluator`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `CodeEvaluator.__init__(client: IshClient) -> None` | `CodeEvaluator(client: IshClient \| None = None)` | constructor |
| `CodeEvaluator.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | `Agent(sandbox=)` | internal: pass the object to `Agent` |
| `CodeEvaluator.close() -> None` | `CodeEvaluator.close() -> None` | unchanged |
| `CodeEvaluator.eval_code(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | `CodeEvaluator.eval_code(code: str, request: types.SandboxEvalExpressionRequest \| None = None) -> str` | 1 positional, bare result |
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
| `ContextStore.create(client: IshClient, request: ContextCreateRequest) -> ContextStore` | `Context(request: types.ContextCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ContextStore.attach(client: IshClient, handle: str) -> ContextStore` | `Context.attach(handle: str, client: IshClient \| None = None) -> Context` | constructor |
| `ContextStore.agent_tools(request: ContextAgentToolsRequest) -> ContextAgentToolsResponse` | `Agent(context=)` | internal: pass the object to `Agent` |
| `ContextStore.append(request: ContextAppendRequest) -> ContextAppendResponse` | `Context.append(key: str, content: str, request: types.ContextAppendRequest \| None = None) -> int` | 2 positional, bare result |
| `ContextStore.blackboard_action(request: ContextBlackboardActionRequest) -> ContextBlackboardActionResponse` | `Context.blackboard_action(action: types.BlackboardAction, request: types.ContextBlackboardActionRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.check_storage_path(request: ContextCheckStoragePathRequest) -> ContextCheckStoragePathResponse` | `Context.check_storage_path(filename: str, request: types.ContextCheckStoragePathRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.clear(request: ContextClearRequest) -> None` | `Context.clear(request: types.ContextClearRequest \| None = None) -> None` | request optional |
| `ContextStore.close() -> None` | `Context.close() -> None` | renamed class |
| `ContextStore.compare_document(request: ContextDocumentCompareRequest) -> ContextDocumentCompareResponse` | `Context.compare_document(key: str, queries: list[types.DocumentQuery], request: types.ContextDocumentCompareRequest \| None = None) -> str` | 2 positional, bare result |
| `ContextStore.delete(request: ContextDeleteRequest) -> ContextDeleteResponse` | `Context.delete(key: str, request: types.ContextDeleteRequest \| None = None) -> types.ContextDeleteResponse` | 1 positional |
| `ContextStore.document_stats(request: ContextDocumentStatsRequest) -> ContextDocumentStatsResponse` | `Context.document_stats(key: str, request: types.ContextDocumentStatsRequest \| None = None) -> types.ContextDocumentStatsResponse` | 1 positional |
| `ContextStore.get(request: ContextGetRequest) -> ContextGetResponse` | `Context.get(key: str, request: types.ContextGetRequest \| None = None) -> types.ContextEntry \| None` | 1 positional, bare result |
| `ContextStore.grep(request: ContextGrepRequest) -> ContextGrepResponse` | `Context.grep(key: str, pattern: str, request: types.ContextGrepRequest \| None = None) -> list[types.GrepMatch]` | 2 positional, bare result |
| `ContextStore.handle_id() -> str` | — | removed: plumbing |
| `ContextStore.has(request: ContextHasRequest) -> ContextHasResponse` | `Context.has(key: str, request: types.ContextHasRequest \| None = None) -> bool` | 1 positional, bare result |
| `ContextStore.inspect_document(request: ContextDocumentInspectRequest) -> ContextDocumentInspectResponse` | `Context.inspect_document(key: str, request: types.ContextDocumentInspectRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.list(request: ContextListRequest) -> ContextListResponse` | `Context.list(request: types.ContextListRequest \| None = None) -> list[types.ContextEntry]` | request optional, bare result |
| `ContextStore.list_formatted(request: ContextListFormattedRequest) -> ContextListFormattedResponse` | `Context.list_text(request: types.ContextListFormattedRequest \| None = None) -> str` | renamed (`_text` / no `to_`), request optional, bare result |
| `ContextStore.list_sections(request: ContextSectionsRequest) -> ContextSectionsResponse` | `Context.list_sections(key: str, request: types.ContextSectionsRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.patch(request: ContextPatchRequest) -> ContextPatchResponse` | `Context.patch(key: str, path: str, content: Any, request: types.ContextPatchRequest \| None = None) -> int` | 3 positional, bare result |
| `ContextStore.project(request: ContextProjectRequest) -> ContextProjectResponse` | `Context.project(key: str, path: str, request: types.ContextProjectRequest \| None = None) -> str` | 2 positional, bare result |
| `ContextStore.prompt(request: ContextPromptRequest) -> ContextPromptResponse` | `Context.prompt(request: types.ContextPromptRequest \| None = None) -> str` | request optional, bare result |
| `ContextStore.read_bytes(request: ContextReadBytesRequest) -> ContextReadBytesResponse` | `Context.read_bytes(key: str, request: types.ContextReadBytesRequest \| None = None) -> types.ByteSlice \| None` | 1 positional, bare result |
| `ContextStore.read_document(request: ContextDocumentReadRequest) -> ContextDocumentReadResponse` | `Context.read_document(key: str, request: types.ContextDocumentReadRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.read_file(request: ContextFileReadRequest) -> ContextFileReadResponse` | `Context.read_file(filename: str, request: types.ContextFileReadRequest \| None = None) -> types.ContextFileReadResponse` | 1 positional |
| `ContextStore.read_formatted_slice(request: ContextReadFormattedRequest) -> ContextReadFormattedResponse` | `Context.read_text(key: str, request: types.ContextReadFormattedRequest \| None = None) -> str` | renamed (`_text` / no `to_`), 1 positional, bare result |
| `ContextStore.read_lines(request: ContextReadLinesRequest) -> ContextReadLinesResponse` | `Context.read_lines(key: str, request: types.ContextReadLinesRequest \| None = None) -> types.LineSlice \| None` | 1 positional, bare result |
| `ContextStore.replace_lines(request: ContextReplaceLinesRequest) -> ContextReplaceLinesResponse` | `Context.replace_lines(key: str, replacement: str, request: types.ContextReplaceLinesRequest \| None = None) -> int` | 2 positional, bare result |
| `ContextStore.search_document(request: ContextDocumentSearchRequest) -> ContextDocumentSearchResponse` | `Context.search_document(key: str, query: str, request: types.ContextDocumentSearchRequest \| None = None) -> str` | 2 positional, bare result |
| `ContextStore.search_formatted(request: ContextSearchFormattedRequest) -> ContextSearchFormattedResponse` | `Context.search_text(key: str, query: str, request: types.ContextSearchFormattedRequest \| None = None) -> str` | renamed (`_text` / no `to_`), 2 positional, bare result |
| `ContextStore.section(request: ContextSectionRequest) -> ContextSectionResponse` | `Context.section(key: str, request: types.ContextSectionRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.set(request: ContextSetRequest) -> ContextSetResponse` | `Context.set(key: str, value: Any, request: types.ContextSetRequest \| None = None) -> types.ContextSetResponse` | 2 positional |
| `ContextStore.storage_directory() -> str \| None` | `Context.storage_directory() -> str \| None` | renamed class |
| `ContextStore.tool_action(request: ContextToolActionRequest) -> ContextToolActionResponse` | `Context.tool_action(tool: types.ContextToolName, request: types.ContextToolActionRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.write_file(request: ContextFileWriteRequest) -> ContextFileWriteResponse` | `Context.write_file(filename: str, content: str, request: types.ContextFileWriteRequest \| None = None) -> types.ContextFileWriteResponse` | 2 positional |

### `ControlPlaneServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ControlPlaneServer.create(client: IshClient, request: ControlPlaneStartRequest) -> ControlPlaneServer` | `ControlPlaneServer(request: types.ControlPlaneStartRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ControlPlaneServer.attach(client: IshClient, handle: str) -> ControlPlaneServer` | `ControlPlaneServer.attach(handle: str, client: IshClient \| None = None) -> ControlPlaneServer` | constructor |
| `ControlPlaneServer.address() -> str \| None` | `ControlPlaneServer.address() -> str \| None` | unchanged |
| `ControlPlaneServer.admin_api_key() -> str \| None` | `ControlPlaneServer.admin_api_key() -> str \| None` | unchanged |
| `ControlPlaneServer.close() -> None` | `ControlPlaneServer.close() -> None` | unchanged |
| `ControlPlaneServer.database_path() -> str \| None` | `ControlPlaneServer.database_path() -> str \| None` | unchanged |
| `ControlPlaneServer.handle_id() -> str` | — | removed: plumbing |
| `ControlPlaneServer.host() -> str \| None` | `ControlPlaneServer.host() -> str \| None` | unchanged |
| `ControlPlaneServer.port() -> int \| None` | `ControlPlaneServer.port() -> int \| None` | unchanged |
| `ControlPlaneServer.status(request: ControlPlaneStatusRequest) -> ControlPlaneStatus` | `ControlPlaneServer.status(request: types.ControlPlaneStatusRequest \| None = None) -> types.ControlPlaneStatus` | request optional |
| `ControlPlaneServer.stop(request: ControlPlaneStopRequest) -> ControlPlaneStopResult` | `ControlPlaneServer.stop(request: types.ControlPlaneStopRequest \| None = None) -> types.ControlPlaneStopResult` | request optional |
| `ControlPlaneServer.url() -> str \| None` | `ControlPlaneServer.url() -> str \| None` | unchanged |
| `ControlPlaneServer.workspace() -> str \| None` | `ControlPlaneServer.workspace() -> str \| None` | unchanged |

### `CycleDetector`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `CycleDetector.create(client: IshClient, request: CycleDetectorCreateRequest) -> CycleDetector` | `CycleDetector(request: types.CycleDetectorCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `CycleDetector.attach(client: IshClient, handle: str) -> CycleDetector` | `CycleDetector.attach(handle: str, client: IshClient \| None = None) -> CycleDetector` | constructor |
| `CycleDetector.before_tool(request: CycleDetectorBeforeToolRequest) -> CycleDetectorBeforeToolResponse` | `CycleDetector.before_tool(request: types.CycleDetectorBeforeToolRequest \| None = None) -> types.CycleDetectorBeforeToolResponse` | request optional |
| `CycleDetector.close() -> None` | `CycleDetector.close() -> None` | unchanged |
| `CycleDetector.handle_id() -> str` | — | removed: plumbing |
| `CycleDetector.history(request: CycleDetectorHistoryRequest) -> CycleDetectorHistoryResponse` | `CycleDetector.history(request: types.CycleDetectorHistoryRequest \| None = None) -> list[types.CycleRecord]` | request optional, bare result |
| `CycleDetector.record(request: CycleDetectorRecordRequest) -> CycleDetectorRecordResponse` | `CycleDetector.record(tool_name: str, request: types.CycleDetectorRecordRequest \| None = None) -> types.CycleDetectorRecordResponse` | 1 positional |
| `CycleDetector.record_event(request: CycleDetectorRecordEventRequest) -> CycleDetectorRecordEventResponse` | `CycleDetector.record_event(tool_name: str, request: types.CycleDetectorRecordEventRequest \| None = None) -> types.CycleDetectorRecordEventResponse` | 1 positional |

### `DataPlanePolicy` → `DataPolicy`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DataPlanePolicy.create(client: IshClient, request: DataPolicyCreateRequest) -> DataPlanePolicy` | `DataPolicy(request: types.DataPolicyCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `DataPlanePolicy.attach(client: IshClient, handle: str) -> DataPlanePolicy` | `DataPolicy.attach(handle: str, client: IshClient \| None = None) -> DataPolicy` | constructor |
| `DataPlanePolicy.check(request: DataPolicyCheckRequest) -> DataPolicyCheckResponse` | `DataPolicy.check(request: types.DataPolicyCheckRequest \| None = None) -> bool` | request optional, bare result |
| `DataPlanePolicy.check_with_engine(request: DataPolicyEngineCheckRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineCheckResponse` | `DataPolicy.check(request: types.DataPolicyEngineCheckRequest \| None = None, engine: Callable \| None = None, cancellation: Cancellation \| None=None) -> types.DataPolicyEngineCheckResponse` | merged, functions, no wrappers, request optional |
| `DataPlanePolicy.close() -> None` | `DataPolicy.close() -> None` | renamed class |
| `DataPlanePolicy.describe(request: DataPolicyDescribeRequest) -> DataPolicyDescribeResponse` | `DataPolicy.describe(request: types.DataPolicyDescribeRequest \| None = None) -> types.DataPolicyDescribeResponse` | request optional |
| `DataPlanePolicy.handle_id() -> str` | — | removed: plumbing |
| `DataPlanePolicy.normalize_callback_result(request: DataPolicyNormalizeCallbackResultRequest) -> PolicyDecision` | — | internal |
| `DataPlanePolicy.payload_length(request: DataPolicyPayloadLengthRequest) -> DataPolicyPayloadLengthResponse` | `DataPolicy.payload_length(request: types.DataPolicyPayloadLengthRequest \| None = None) -> int` | request optional, bare result |
| `DataPlanePolicy.sanitize(request: DataPolicySanitizeRequest) -> DataPolicySanitizeResponse` | `DataPolicy.sanitize(request: types.DataPolicySanitizeRequest \| None = None) -> str` | request optional, bare result |
| `DataPlanePolicy.sanitize_nested(request: DataPolicySanitizeNestedRequest) -> DataPolicySanitizeNestedResponse` | `DataPolicy.sanitize_nested(request: types.DataPolicySanitizeNestedRequest \| None = None) -> Any` | request optional, bare result |
| `DataPlanePolicy.sanitize_with_engine(request: DataPolicyEngineSanitizeRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineSanitizeResponse` | `DataPolicy.sanitize(request: types.DataPolicyEngineSanitizeRequest \| None = None, engine: Callable \| None = None, cancellation: Cancellation \| None=None) -> str` | merged, functions, no wrappers, request optional, bare result |
| `DataPlanePolicy.unmask_with_engine(request: DataPolicyEngineUnmaskRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineUnmaskResponse` | `DataPolicy.unmask(masker_handle: str, request: types.DataPolicyEngineUnmaskRequest \| None = None, engine: Callable \| None = None, cancellation: Cancellation \| None=None) -> Any` | merged, functions, no wrappers, 1 positional, bare result |
| `DataPlanePolicy.with_engine(engine: ToolHandler) -> DataPlanePolicy` | — | removed: pass `engine=` to the method |

### `DecisionsClient` → `Decisions`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DecisionsClient.__init__(client: IshClient, options: DecisionsClientOptions) -> None` | `Decisions(client: IshClient \| None = None)` | constructor |
| `DecisionsClient.close() -> None` | `Decisions.close() -> None` | renamed class |
| `DecisionsClient.decide(request: ModelDecideRequest) -> ModelDecideResponse` | `Decisions.decide(input: str, questions: list[types.DecisionQuestion], request: types.ModelDecideRequest \| None = None) -> types.ModelDecideResponse` | 2 positional |
| `DecisionsClient.handle_id() -> str` | — | removed: plumbing |

### `DocumentIndex`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DocumentIndex.create(client: IshClient, request: DocumentIndexCreateRequest) -> DocumentIndex` | `DocumentIndex(source: str, request: types.DocumentIndexCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `DocumentIndex.attach(client: IshClient, handle: str) -> DocumentIndex` | `DocumentIndex.attach(handle: str, client: IshClient \| None = None) -> DocumentIndex` | constructor |
| `DocumentIndex.close() -> None` | `DocumentIndex.close() -> None` | unchanged |
| `DocumentIndex.compare(request: DocumentIndexCompareRequest) -> DocumentIndexCompareResponse` | `DocumentIndex.compare(queries: list[types.DocumentQuery], request: types.DocumentIndexCompareRequest \| None = None) -> str` | 1 positional, bare result |
| `DocumentIndex.handle_id() -> str` | — | removed: plumbing |
| `DocumentIndex.inspect(request: DocumentIndexInspectRequest) -> DocumentIndexInspectResponse` | `DocumentIndex.inspect(request: types.DocumentIndexInspectRequest \| None = None) -> str` | request optional, bare result |
| `DocumentIndex.read(request: DocumentIndexReadRequest) -> DocumentIndexReadResponse` | `DocumentIndex.read(request: types.DocumentIndexReadRequest \| None = None) -> str` | request optional, bare result |
| `DocumentIndex.search(request: DocumentIndexSearchRequest) -> DocumentIndexSearchResponse` | `DocumentIndex.search(query: str, request: types.DocumentIndexSearchRequest \| None = None) -> str` | 1 positional, bare result |
| `DocumentIndex.stats(request: DocumentIndexStatsRequest) -> DocumentIndexStatsResponse` | `DocumentIndex.stats(request: types.DocumentIndexStatsRequest \| None = None) -> types.DocumentIndexStatsResponse` | request optional |

### `DurableMailbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DurableMailbox.create(client: IshClient, request: EventsDurableMailboxOpenRequest) -> DurableMailbox` | `DurableMailbox(path: str, request: types.EventsDurableMailboxOpenRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `DurableMailbox.attach(client: IshClient, handle: str) -> DurableMailbox` | `DurableMailbox.attach(handle: str, client: IshClient \| None = None) -> DurableMailbox` | constructor |
| `DurableMailbox.ack(request: EventsDurableMailboxAckRequest) -> EventsDurableMailboxAckResponse` | `DurableMailbox.ack(seq: int, lease_token: str, request: types.EventsDurableMailboxAckRequest \| None = None) -> bool` | 2 positional, bare result |
| `DurableMailbox.claim(request: EventsDurableMailboxClaimRequest) -> EventsDurableMailboxClaimResponse` | `DurableMailbox.claim(request: types.EventsDurableMailboxClaimRequest \| None = None) -> types.MailboxClaim \| None` | request optional, bare result |
| `DurableMailbox.close() -> None` | `DurableMailbox.close() -> None` | unchanged |
| `DurableMailbox.handle_id() -> str` | — | removed: plumbing |
| `DurableMailbox.pop(request: EventsDurableMailboxPopRequest) -> EventsDurableMailboxPopResponse` | `DurableMailbox.pop(request: types.EventsDurableMailboxPopRequest \| None = None) -> types.MailboxMessage \| None` | request optional, bare result |
| `DurableMailbox.send(request: EventsDurableMailboxSendRequest) -> EventsDurableMailboxSendResponse` | `DurableMailbox.send(topic: str, payload: Any, request: types.EventsDurableMailboxSendRequest \| None = None) -> int` | 2 positional, bare result |
| `DurableMailbox.stats(request: EventsDurableMailboxStatsRequest) -> EventsDurableMailboxStatsResponse` | `DurableMailbox.stats(request: types.EventsDurableMailboxStatsRequest \| None = None) -> types.EventsDurableMailboxStatsResponse` | request optional |

### `DurableWorkflow` → `Workflow`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DurableWorkflow.create(client: IshClient, request: PersistenceCreateRequest, options: DurableWorkflowOptions) -> DurableWorkflow` | `Workflow(workflow_id: str \| None = None, request: types.PersistenceCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `DurableWorkflow.borrow(client: IshClient, handle: str, options: DurableWorkflowOptions) -> DurableWorkflow` | `Workflow.borrow(handle: str, workflow_id: str \| None = None, client: IshClient \| None = None) -> Workflow` | constructor |
| `DurableWorkflow.approve(request: WorkflowApproveRequest) -> None` | `Workflow.approve(snapshot_id: str, request: types.WorkflowApproveRequest \| None = None) -> None` | 1 positional |
| `DurableWorkflow.close() -> None` | `Workflow.close() -> None` | renamed class |
| `DurableWorkflow.decide_step(request: WorkflowStepDecisionRequest) -> WorkflowStepDecisionResponse` | `Workflow.decide_step(request: types.WorkflowStepDecisionRequest \| None = None) -> types.WorkflowStepDecisionResponse` | request optional |
| `DurableWorkflow.handle_id() -> str` | — | removed: plumbing |
| `DurableWorkflow.reconcile_claim(request: WorkflowReconcileClaimRequest) -> WorkflowReconcileClaimResponse` | — | internal |
| `DurableWorkflow.reject(request: WorkflowRejectRequest) -> None` | `Workflow.reject(snapshot_id: str, request: types.WorkflowRejectRequest \| None = None) -> None` | 1 positional |
| `DurableWorkflow.retry_policy(request: WorkflowRetryPolicyRequest) -> WorkflowRetryPolicyResponse` | `Workflow.retry_policy(request: types.WorkflowRetryPolicyRequest \| None = None) -> types.WorkflowRetryPolicyResponse` | request optional |
| `DurableWorkflow.run_graph(request: WorkflowGraphRunRequest, handlers: dict[str, ToolHandler], fallback: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> WorkflowGraphRunResponse` | `Workflow.run_graph(graph: types.WorkflowGraph, initial_state: Any, request: types.WorkflowGraphRunRequest \| None = None, fallback: Callable \| None = None, cancellation: Cancellation \| None=None) -> types.WorkflowGraphRunResponse` | node functions come from the graph, functions, no wrappers, 2 positional |
| `DurableWorkflow.run_host_step(request: WorkflowCallbackStepRunRequest, handler: ToolHandler, cancellation: Cancellation \| None=None) -> WorkflowCallbackStepRunResponse` | `Workflow.run_host_step(step_name: str, step_key: str, function: Callable, request: types.WorkflowCallbackStepRunRequest \| None = None, cancellation: Cancellation \| None=None) -> types.WorkflowCallbackStepRunResponse` | functions, no wrappers, 2 positional |
| `DurableWorkflow.run_step(request: WorkflowRunStepRequest, cancellation: Cancellation \| None=None) -> WorkflowRunStepResponse` | `Workflow.run_step(operation: str, request: types.WorkflowRunStepRequest \| None = None, cancellation: Cancellation \| None=None) -> types.WorkflowRunStepResponse` | 1 positional |
| `DurableWorkflow.step_key(request: WorkflowStepKeyRequest) -> WorkflowStepKeyResponse` | `Workflow.step_key(step_name: str, request: types.WorkflowStepKeyRequest \| None = None) -> str` | 1 positional, bare result |
| `DurableWorkflow.steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | `Workflow.steps(request: types.PersistenceWorkflowStepsRequest \| None = None) -> types.PersistenceWorkflowStepsResponse` | request optional |
| `DurableWorkflow.validate_graph(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | `Workflow.validate_graph(request: types.WorkflowGraphValidateRequest \| None = None) -> types.WorkflowGraphValidateResponse` | request optional |

### `EvaluationClient` → `Evaluation`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `EvaluationClient.__init__(client: IshClient) -> None` | `Evaluation(client: IshClient \| None = None)` | constructor |
| `EvaluationClient.aggregate(request: EvalAggregateRequest) -> EvalAggregateResponse` | `Evaluation.aggregate(request: types.EvalAggregateRequest \| None = None) -> types.EvalAggregateResponse` | request optional |
| `EvaluationClient.aggregate_by_tag(request: EvalAggregateByTagRequest) -> EvalAggregateByTagResponse` | `Evaluation.aggregate_by_tag(artifact: types.EvalArtifact, request: types.EvalAggregateByTagRequest \| None = None) -> types.EvalAggregateByTagResponse` | 1 positional |
| `EvaluationClient.assert_case(request: EvalAssertRequest) -> EvalAssertResponse` | `Evaluation.assert_case(request: types.EvalAssertRequest \| None = None) -> types.EvalAssertResponse` | request optional |
| `EvaluationClient.build_suite(request: EvalSuiteRequest) -> EvalSuiteResponse` | `Evaluation.build_suite(cases: list[types.EvalArtifactCase], request: types.EvalSuiteRequest \| None = None) -> types.EvalSuiteResponse` | 1 positional |
| `EvaluationClient.case_id(request: EvalCaseIdRequest) -> EvalCaseIdResponse` | `Evaluation.case_id(request: types.EvalCaseIdRequest \| None = None) -> str` | request optional, bare result |
| `EvaluationClient.claim_run(request: EvalRunClaimRequest) -> EvalRunClaimResponse` | `Evaluation.claim_run(run_id: str, request: types.EvalRunClaimRequest \| None = None) -> types.EvalRunClaimResponse` | 1 positional |
| `EvaluationClient.close() -> None` | `Evaluation.close() -> None` | renamed class |
| `EvaluationClient.diff(request: EvalDiffRequest) -> EvalDiffResponse` | `Evaluation.diff(request: types.EvalDiffRequest \| None = None) -> types.EvalDiffResponse` | request optional |
| `EvaluationClient.evaluate_case(request: EvalCaseRequest) -> EvalCaseResponse` | `Evaluation.evaluate_case(request: types.EvalCaseRequest \| None = None) -> types.EvalCaseResponse` | request optional |
| `EvaluationClient.finish_run(request: EvalRunFinishRequest) -> EvalRunFinishResponse` | `Evaluation.finish_run(request: types.EvalRunFinishRequest \| None = None) -> types.EvalRunFinishResponse` | request optional |
| `EvaluationClient.format_scoreboard(request: EvalFormatScoreboardRequest) -> EvalFormatScoreboardResponse` | `Evaluation.scoreboard_text(suite: Any, request: types.EvalFormatScoreboardRequest \| None = None) -> str` | renamed (`_text` / no `to_`), 1 positional, bare result |
| `EvaluationClient.get_run(request: EvalRunGetRequest) -> EvalRunGetResponse` | `Evaluation.run(run_id: str, request: types.EvalRunGetRequest \| None = None) -> types.EvalArtifact \| None` | renamed (no `get_`), 1 positional, bare result |
| `EvaluationClient.handle_id() -> str` | — | removed: plumbing |
| `EvaluationClient.list_runs(request: EvalRunListRequest) -> EvalRunListResponse` | `Evaluation.list_runs(request: types.EvalRunListRequest \| None = None) -> list[types.EvalRunSummary]` | request optional, bare result |
| `EvaluationClient.normalize_concurrency(request: EvalNormalizeConcurrencyRequest) -> EvalNormalizeConcurrencyResponse` | — | internal |
| `EvaluationClient.parse_jsonl(request: EvalParseJsonlRequest) -> EvalParseJsonlResponse` | `Evaluation.parse_jsonl(text: str, request: types.EvalParseJsonlRequest \| None = None) -> list[types.JsonlCase]` | 1 positional, bare result |
| `EvaluationClient.prepare_run(request: EvalRunPrepareRequest) -> EvalRunPrepareResponse` | `Evaluation.prepare_run(cases: list[types.EvalCase], request: types.EvalRunPrepareRequest \| None = None) -> types.EvalRunPrepareResponse` | 1 positional |
| `EvaluationClient.quality_gate(request: EvalQualityGateRequest) -> EvalQualityGateResponse` | `Evaluation.quality_gate(artifact: types.EvalArtifact, policy: Any, request: types.EvalQualityGateRequest \| None = None) -> types.EvalQualityGateResponse` | 2 positional |
| `EvaluationClient.record_run_case(request: EvalRunRecordCaseRequest) -> EvalRunRecordCaseResponse` | `Evaluation.record_run_case(request: types.EvalRunRecordCaseRequest \| None = None) -> types.EvalRunRecordCaseResponse` | request optional |
| `EvaluationClient.release_run_claim(request: EvalRunReleaseRequest) -> EvalRunReleaseResponse` | `Evaluation.release_run_claim(run_id: str, request: types.EvalRunReleaseRequest \| None = None) -> types.EvalRunReleaseResponse` | 1 positional |
| `EvaluationClient.replay_artifact(request: EvalReplayArtifactRequest) -> EvalReplayArtifactResponse` | `Evaluation.replay_artifact(artifact: types.EvalArtifact, request: types.EvalReplayArtifactRequest \| None = None) -> types.EvalReplayArtifactResponse` | 1 positional |
| `EvaluationClient.save_claimed_run(request: EvalRunSaveClaimedRequest) -> EvalRunSaveClaimedResponse` | `Evaluation.save_claimed_run(run_id: str, artifact: types.EvalArtifact, request: types.EvalRunSaveClaimedRequest \| None = None) -> types.EvalRunSaveClaimedResponse` | 2 positional |
| `EvaluationClient.save_run(request: EvalRunSaveRequest) -> EvalRunSaveResponse` | `Evaluation.save_run(run_id: str, artifact: types.EvalArtifact, request: types.EvalRunSaveRequest \| None = None) -> types.EvalRunSaveResponse` | 2 positional |
| `EvaluationClient.validate_cases(request: EvalValidateCasesRequest) -> EvalValidateCasesResponse` | `Evaluation.validate_cases(cases: list[Any], request: types.EvalValidateCasesRequest \| None = None) -> list[types.EvalArtifactCase]` | 1 positional, bare result |

### `EventBus`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `EventBus.create(client: IshClient, request: EventsCreateRequest) -> EventBus` | `EventBus(request: types.EventsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `EventBus.attach(client: IshClient, handle: str) -> EventBus` | `EventBus.attach(handle: str, client: IshClient \| None = None) -> EventBus` | constructor |
| `EventBus.agent_tools(request: EventsAgentToolsRequest) -> EventsAgentToolsResponse` | `Agent(events=)` | internal: pass the object to `Agent` |
| `EventBus.callback_plan(request: EventsCallbackPlanRequest) -> EventsCallbackPlanResponse` | `EventBus.callback_plan(topic: str, request: types.EventsCallbackPlanRequest \| None = None) -> list[types.CallbackPlan]` | 1 positional, bare result |
| `EventBus.clear_delivery_failures(request: EventsClearFailuresRequest) -> None` | — | internal |
| `EventBus.clear_history(request: EventsClearHistoryRequest) -> None` | `EventBus.clear_history(request: types.EventsClearHistoryRequest \| None = None) -> None` | request optional |
| `EventBus.close() -> None` | `EventBus.close() -> None` | unchanged |
| `EventBus.delivery_failures(request: EventsFailuresRequest) -> EventsFailuresResponse` | `EventBus.delivery_failures(request: types.EventsFailuresRequest \| None = None) -> list[Any]` | request optional, bare result |
| `EventBus.handle_id() -> str` | — | removed: plumbing |
| `EventBus.history(request: EventsHistoryRequest) -> EventsHistoryResponse` | `EventBus.history(request: types.EventsHistoryRequest \| None = None) -> list[types.BusEvent]` | request optional, bare result |
| `EventBus.inbox(request: EventsInboxRequest) -> EventsInboxResponse` | `EventBus.inbox(request: types.EventsInboxRequest \| None = None) -> list[types.BusEvent]` | request optional, bare result |
| `EventBus.matches_topic(request: EventsMatchesTopicRequest) -> EventsMatchesTopicResponse` | `EventBus.matches_topic(request: types.EventsMatchesTopicRequest \| None = None) -> bool` | request optional, bare result |
| `EventBus.poll(request: EventsPollRequest, cancellation: Cancellation \| None=None) -> EventsPollResponse` | `EventBus.poll(request: types.EventsPollRequest \| None = None, cancellation: Cancellation \| None=None) -> types.EventsPollResponse` | request optional |
| `EventBus.publish(request: EventsPublishRequest) -> EventsPublishResponse` | `EventBus.publish(request: types.EventsPublishRequest \| None = None) -> types.EventsPublishResponse` | request optional |
| `EventBus.publish_batch(request: EventsPublishBatchRequest) -> EventsPublishBatchResponse` | `EventBus.publish_batch(events: list[types.EventDraft], request: types.EventsPublishBatchRequest \| None = None) -> types.EventsPublishBatchResponse` | 1 positional |
| `EventBus.record_callback_failure(request: EventsCallbackFailureRequest) -> None` | — | internal |
| `EventBus.record_failure(request: EventsRecordFailureRequest) -> None` | `EventBus.record_failure(failure: Any, request: types.EventsRecordFailureRequest \| None = None) -> None` | 1 positional |
| `EventBus.register_callback(request: EventsCallbackRegisterRequest) -> EventsCallbackRegisterResponse` | `EventBus.register_callback(callback_id: str, request: types.EventsCallbackRegisterRequest \| None = None) -> str` | 1 positional, bare result |
| `EventBus.run_tool(request: EventsToolActionRequest) -> EventsToolActionResponse` | `EventBus.run_tool(name: str, request: types.EventsToolActionRequest \| None = None) -> types.EventsToolActionResponse` | 1 positional |
| `EventBus.subscribe(request: EventsSubscribeRequest) -> EventsSubscribeResponse` | `EventBus.subscribe(request: types.EventsSubscribeRequest \| None = None) -> str \| None` | request optional, bare result |
| `EventBus.topic_grammar() -> TopicGrammar \| None` | `EventBus.topic_grammar() -> types.TopicGrammar \| None` | unchanged |
| `EventBus.unregister_callback(request: EventsCallbackUnregisterRequest) -> EventsCallbackUnregisterResponse` | `EventBus.unregister_callback(registration_id: str, request: types.EventsCallbackUnregisterRequest \| None = None) -> bool` | 1 positional, bare result |
| `EventBus.unsubscribe(request: EventsUnsubscribeRequest) -> EventsUnsubscribeResponse` | `EventBus.unsubscribe(request: types.EventsUnsubscribeRequest \| None = None) -> bool` | request optional, bare result |

### `GuardrailChecker` → `Guardrail`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `GuardrailChecker.create(client: IshClient, request: GuardrailCreateRequest) -> GuardrailChecker` | `Guardrail(request: types.GuardrailCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `GuardrailChecker.attach(client: IshClient, handle: str) -> GuardrailChecker` | `Guardrail.attach(handle: str, client: IshClient \| None = None) -> Guardrail` | constructor |
| `GuardrailChecker.check(request: GuardrailCheckRequest) -> GuardrailCheckResponse` | `Guardrail.check(payload: str, request: types.GuardrailCheckRequest \| None = None) -> types.GuardrailViolation \| None` | 1 positional, bare result |
| `GuardrailChecker.check_all(request: GuardrailCheckAllRequest) -> GuardrailCheckAllResponse` | `Guardrail.check_all(handles: list[str], stage: types.GuardrailStage, payload: str, request: types.GuardrailCheckAllRequest \| None = None) -> types.StageViolation \| None` | 3 positional, bare result |
| `GuardrailChecker.close() -> None` | `Guardrail.close() -> None` | renamed class |
| `GuardrailChecker.handle_id() -> str` | — | removed: plumbing |

### `HttpServerPolicy`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `HttpServerPolicy.__init__(client: IshClient) -> None` | `HttpServerPolicy(client: IshClient \| None = None)` | constructor |
| `HttpServerPolicy.close() -> None` | `HttpServerPolicy.close() -> None` | unchanged |
| `HttpServerPolicy.configure_webhooks(request: ServerConfigureWebhooksRequest) -> ServerConfigureWebhooksResponse` | `HttpServerPolicy.configure_webhooks(request: types.ServerConfigureWebhooksRequest \| None = None) -> types.ServerConfigureWebhooksResponse` | request optional |
| `HttpServerPolicy.handle_id() -> str` | — | removed: plumbing |
| `HttpServerPolicy.json_body(request: ServerJsonBodyRequest) -> ServerJsonBodyResponse` | `HttpServerPolicy.json_body(data: Any, request: types.ServerJsonBodyRequest \| None = None) -> types.ServerJsonBodyResponse` | 1 positional |
| `HttpServerPolicy.notify_webhook(request: ServerNotifyWebhookRequest) -> ServerNotifyWebhookResponse` | `HttpServerPolicy.notify_webhook(url: str, snapshot_id: str, reason: str, action: Any, request: types.ServerNotifyWebhookRequest \| None = None) -> types.ServerNotifyWebhookResponse` | 4 positional |
| `HttpServerPolicy.plan_route(request: ServerRouteRequest) -> HttpRoutePlan` | `HttpServerPolicy.plan_route(method: str, target: str, request: types.ServerRouteRequest \| None = None) -> types.HttpRoutePlan` | 2 positional |
| `HttpServerPolicy.response_plan(request: ServerResponsePlanRequest) -> ServerResponsePlanResponse` | `HttpServerPolicy.response_plan(request: types.ServerResponsePlanRequest \| None = None) -> types.ServerResponsePlanResponse` | request optional |
| `HttpServerPolicy.sse_frame(request: ServerSseFrameRequest) -> ServerSseFrameResponse` | `HttpServerPolicy.sse_frame(request: types.ServerSseFrameRequest \| None = None) -> str` | request optional, bare result |
| `HttpServerPolicy.stream_plan(request: ServerStreamPlanRequest) -> ServerStreamPlanResponse` | `HttpServerPolicy.stream_plan(format: types.StreamFormat, request: types.ServerStreamPlanRequest \| None = None) -> types.ServerStreamPlanResponse` | 1 positional |
| `HttpServerPolicy.stream_record(request: ServerStreamRecordRequest) -> ServerStreamRecordResponse` | `HttpServerPolicy.stream_record(format: types.StreamFormat, data: Any, request: types.ServerStreamRecordRequest \| None = None) -> str` | 2 positional, bare result |
| `HttpServerPolicy.validate_bind(request: ServerValidateBindRequest) -> ServerValidateBindResponse` | `HttpServerPolicy.validate_bind(request: types.ServerValidateBindRequest \| None = None) -> types.ServerValidateBindResponse` | request optional |
| `HttpServerPolicy.validate_request(request: ServerValidateRequestRequest) -> ServerValidateRequestResponse` | `HttpServerPolicy.validate_request(request: types.ServerValidateRequestRequest \| None = None) -> types.ServerValidateRequestResponse` | request optional |

### `McpClient`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpClient.create(client: IshClient, request: McpTransportStartRequest) -> McpClient` | `McpClient(request: types.McpTransportStartRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `McpClient.attach(client: IshClient, handle: str) -> McpClient` | `McpClient.attach(handle: str, client: IshClient \| None = None) -> McpClient` | constructor |
| `McpClient.agent_tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | `Agent(mcp=[...])` | internal: pass the object to `Agent` |
| `McpClient.call_tool(request: McpTransportCallToolRequest) -> McpTransportCallToolResponse` | `McpClient.call_tool(name: str, request: types.McpTransportCallToolRequest \| None = None) -> str` | 1 positional, bare result |
| `McpClient.close() -> None` | `McpClient.close() -> None` | unchanged |
| `McpClient.get_prompt(request: McpTransportGetPromptRequest) -> McpTransportGetPromptResponse` | `McpClient.prompt(name: str, request: types.McpTransportGetPromptRequest \| None = None) -> Any` | renamed (no `get_`), 1 positional, bare result |
| `McpClient.handle_id() -> str` | — | removed: plumbing |
| `McpClient.list_prompts(request: McpTransportListPromptsRequest) -> McpTransportListPromptsResponse` | `McpClient.list_prompts(request: types.McpTransportListPromptsRequest \| None = None) -> list[Any]` | request optional, bare result |
| `McpClient.list_resources(request: McpTransportListResourcesRequest) -> McpTransportListResourcesResponse` | `McpClient.list_resources(request: types.McpTransportListResourcesRequest \| None = None) -> list[Any]` | request optional, bare result |
| `McpClient.list_tools(request: McpTransportListToolsRequest) -> McpTransportListToolsResponse` | `McpClient.list_tools(request: types.McpTransportListToolsRequest \| None = None) -> list[Any]` | request optional, bare result |
| `McpClient.notify(request: McpTransportNotifyRequest, cancellation: Cancellation \| None=None) -> None` | `McpClient.notify(method: str, request: types.McpTransportNotifyRequest \| None = None, cancellation: Cancellation \| None=None) -> None` | 1 positional |
| `McpClient.read_resource(request: McpTransportReadResourceRequest) -> McpTransportReadResourceResponse` | `McpClient.read_resource(uri: str, request: types.McpTransportReadResourceRequest \| None = None) -> Any` | 1 positional, bare result |
| `McpClient.request(request: McpTransportRequestRequest) -> McpTransportRequestResponse` | `McpClient.request(method: str, request: types.McpTransportRequestRequest \| None = None) -> Any` | 1 positional, bare result |
| `McpClient.transport() -> McpTransportKind \| None` | `McpClient.transport() -> types.McpTransportKind \| None` | unchanged |

### `McpServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpServer.create(client: IshClient, request: McpServerCreateRequest) -> McpServer` | `McpServer(request: types.McpServerCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `McpServer.attach(client: IshClient, handle: str) -> McpServer` | `McpServer.attach(handle: str, client: IshClient \| None = None) -> McpServer` | constructor |
| `McpServer.close() -> None` | `McpServer.close() -> None` | unchanged |
| `McpServer.configure(request: McpServerConfigureRequest) -> None` | `McpServer.configure(request: types.McpServerConfigureRequest \| None = None) -> None` | request optional |
| `McpServer.handle(request: McpServerHandleRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerHandleResponse` | `McpServer.handle(request_: Any, tools: list[Tool], request: types.McpServerHandleRequest \| None = None, cancellation: Cancellation \| None=None) -> Any \| None` | functions, no wrappers, 1 positional, bare result |
| `McpServer.handle_id() -> str` | — | removed: plumbing |
| `McpServer.register(request: McpServerRegisterRequest) -> McpServerRegisterResponse` | `McpServer.register(kind: str, descriptor: Any, has_handler: bool, request: types.McpServerRegisterRequest \| None = None) -> types.McpServerRegisterResponse` | 3 positional |
| `McpServer.serve_stdio(request: McpServerServeStdioRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerServeStdioResponse` | `McpServer.serve_stdio(tools: list[Tool], request: types.McpServerServeStdioRequest \| None = None, cancellation: Cancellation \| None=None) -> int` | functions, no wrappers, request optional, bare result |

### `McpToolSet`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpToolSet.create(client: IshClient, request: McpTransportStartRequest) -> McpToolSet` | `McpToolSet(request: types.McpTransportStartRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `McpToolSet.borrow(client: IshClient, handle: str) -> McpToolSet` | `McpToolSet.borrow(handle: str, client: IshClient \| None = None) -> McpToolSet` | constructor |
| `McpToolSet.close() -> None` | `McpToolSet.close() -> None` | unchanged |
| `McpToolSet.handle_id() -> str` | — | removed: plumbing |
| `McpToolSet.tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | `McpToolSet.tools(request: types.McpTransportAgentToolsRequest \| None = None, cancellation: Cancellation \| None=None) -> list[types.ToolDescriptor]` | request optional, bare result |

### `MemoryStore` → `Memory`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `MemoryStore.create(client: IshClient, request: MemoryCreateRequest) -> MemoryStore` | `Memory(request: types.MemoryCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `MemoryStore.attach(client: IshClient, handle: str) -> MemoryStore` | `Memory.attach(handle: str, client: IshClient \| None = None) -> Memory` | constructor |
| `MemoryStore.agent_tools(request: MemoryAgentToolsRequest) -> MemoryAgentToolsResponse` | `Agent(memory=)` | internal: pass the object to `Agent` |
| `MemoryStore.clear(request: MemoryClearRequest) -> None` | `Memory.clear(request: types.MemoryClearRequest \| None = None) -> None` | request optional |
| `MemoryStore.close() -> None` | `Memory.close() -> None` | renamed class |
| `MemoryStore.get(request: MemoryGetRequest) -> MemoryGetResponse` | `Memory.get(key: str, request: types.MemoryGetRequest \| None = None) -> str \| None` | 1 positional, bare result |
| `MemoryStore.get_system_prompt_block(request: MemoryPromptRequest) -> MemoryPromptResponse` | `Memory.prompt_text(request: types.MemoryPromptRequest \| None = None) -> str` | renamed (`_text` / no `to_`), request optional, bare result |
| `MemoryStore.handle_id() -> str` | — | removed: plumbing |
| `MemoryStore.recall_formatted(request: MemoryRecallRequest) -> MemoryRecallResponse` | `Memory.recall_text(query: str, request: types.MemoryRecallRequest \| None = None) -> str` | renamed (`_text` / no `to_`), 1 positional, bare result |
| `MemoryStore.search(request: MemorySearchRequest) -> MemorySearchResponse` | `Memory.search(query: str, request: types.MemorySearchRequest \| None = None) -> types.MemorySearchResponse` | 1 positional |
| `MemoryStore.store(request: MemoryStoreRequest) -> None` | `Memory.store(key: str, content: str, request: types.MemoryStoreRequest \| None = None) -> None` | 2 positional |

### `MetricsInterceptor` → `Metrics`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `MetricsInterceptor.create(client: IshClient, request: MetricsCreateRequest) -> MetricsInterceptor` | `Metrics(request: types.MetricsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `MetricsInterceptor.attach(client: IshClient, handle: str) -> MetricsInterceptor` | `Metrics.attach(handle: str, client: IshClient \| None = None) -> Metrics` | constructor |
| `MetricsInterceptor.close() -> None` | `Metrics.close() -> None` | renamed class |
| `MetricsInterceptor.handle_id() -> str` | — | removed: plumbing |
| `MetricsInterceptor.observer(request: MetricsObserverRequest) -> MetricsObserverResponse` | `Metrics.observer(request: types.MetricsObserverRequest \| None = None) -> types.LifecycleObserver` | request optional, bare result |
| `MetricsInterceptor.on_lifecycle(request: MetricsOnLifecycleRequest) -> None` | `Metrics.on_lifecycle(request_: Any, request: types.MetricsOnLifecycleRequest \| None = None) -> None` | 1 positional |
| `MetricsInterceptor.record_call(request: MetricsRecordCallRequest) -> None` | `Metrics.record_call(request: types.MetricsRecordCallRequest \| None = None) -> None` | request optional |
| `MetricsInterceptor.record_error(request: MetricsRecordErrorRequest) -> None` | `Metrics.record_error(request: types.MetricsRecordErrorRequest \| None = None) -> None` | request optional |
| `MetricsInterceptor.snapshot(request: MetricsSnapshotRequest) -> MetricsSnapshotResponse` | `Metrics.snapshot(request: types.MetricsSnapshotRequest \| None = None) -> types.MetricsSnapshotResponse` | request optional |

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
| `OTelInterceptor.create(client: IshClient, request: OtelExporterCreateRequest) -> OTelInterceptor` | `Otel(request: types.OtelExporterCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `OTelInterceptor.attach(client: IshClient, handle: str) -> OTelInterceptor` | `Otel.attach(handle: str, client: IshClient \| None = None) -> Otel` | constructor |
| `OTelInterceptor.close() -> None` | `Otel.close() -> None` | renamed class |
| `OTelInterceptor.describe(request: OtelExporterDescribeRequest) -> OtelExporterDescribeResponse` | `Otel.describe(request: types.OtelExporterDescribeRequest \| None = None) -> types.OtelExporterDescribeResponse` | request optional |
| `OTelInterceptor.disabled() -> bool \| None` | `Otel.disabled() -> bool \| None` | renamed class |
| `OTelInterceptor.endpoint() -> str \| None` | `Otel.endpoint() -> str \| None` | renamed class |
| `OTelInterceptor.export_to_memory() -> bool \| None` | `Otel.export_to_memory() -> bool \| None` | renamed class |
| `OTelInterceptor.exported_spans(request: OtelExporterSpansRequest) -> OtelExporterSpansResponse` | `Otel.exported_spans(request: types.OtelExporterSpansRequest \| None = None) -> types.OtelExporterSpansResponse` | request optional |
| `OTelInterceptor.genai() -> bool \| None` | `Otel.genai() -> bool \| None` | renamed class |
| `OTelInterceptor.handle_id() -> str` | — | removed: plumbing |
| `OTelInterceptor.observer(request: OtelExporterObserverRequest) -> OtelExporterObserverResponse` | `Otel.observer(request: types.OtelExporterObserverRequest \| None = None) -> types.LifecycleObserver` | request optional, bare result |
| `OTelInterceptor.on_lifecycle(request: OtelExporterOnLifecycleRequest) -> None` | `Otel.on_lifecycle(request_: Any, request: types.OtelExporterOnLifecycleRequest \| None = None) -> None` | 1 positional |
| `OTelInterceptor.preset() -> str \| None` | `Otel.preset() -> str \| None` | renamed class |
| `OTelInterceptor.service_name() -> str \| None` | `Otel.service_name() -> str \| None` | renamed class |
| `OTelInterceptor.trace_export_data() -> str \| None` | `Otel.trace_export_data() -> str \| None` | renamed class |

### `ObjectTable`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ObjectTable.create(client: IshClient, request: DataObjectCreateRequest) -> ObjectTable` | `ObjectTable(request: types.DataObjectCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ObjectTable.attach(client: IshClient, handle: str) -> ObjectTable` | `ObjectTable.attach(handle: str, client: IshClient \| None = None) -> ObjectTable` | constructor |
| `ObjectTable.clear(request: DataObjectClearRequest) -> None` | `ObjectTable.clear(request: types.DataObjectClearRequest \| None = None) -> None` | request optional |
| `ObjectTable.close() -> None` | `ObjectTable.close() -> None` | unchanged |
| `ObjectTable.contains(request: DataObjectContainsRequest) -> DataObjectContainsResponse` | `ObjectTable.contains(reference: str, request: types.DataObjectContainsRequest \| None = None) -> bool` | 1 positional, bare result |
| `ObjectTable.delete(request: DataObjectDeleteRequest) -> DataObjectDeleteResponse` | `ObjectTable.delete(reference: str, request: types.DataObjectDeleteRequest \| None = None) -> bool` | 1 positional, bare result |
| `ObjectTable.get(request: DataObjectGetRequest) -> DataObjectGetResponse` | `ObjectTable.get(reference: str, request: types.DataObjectGetRequest \| None = None) -> types.DataObjectGetResponse` | 1 positional |
| `ObjectTable.get_string(request: DataObjectGetStrRequest) -> DataObjectGetStrResponse` | `ObjectTable.string(reference: str, request: types.DataObjectGetStrRequest \| None = None) -> str \| None` | renamed (no `get_`), 1 positional, bare result |
| `ObjectTable.handle_id() -> str` | — | removed: plumbing |
| `ObjectTable.len(request: DataObjectLenRequest) -> DataObjectLenResponse` | `ObjectTable.len(request: types.DataObjectLenRequest \| None = None) -> int` | request optional, bare result |
| `ObjectTable.store(request: DataObjectStoreRequest) -> DataObjectStoreResponse` | `ObjectTable.store(request: types.DataObjectStoreRequest \| None = None) -> str` | request optional, bare result |

### `PermissionsManager` → `Permissions`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PermissionsManager.create(client: IshClient, request: PermissionsCreateRequest) -> PermissionsManager` | `Permissions(request: types.PermissionsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `PermissionsManager.attach(client: IshClient, handle: str) -> PermissionsManager` | `Permissions.attach(handle: str, client: IshClient \| None = None) -> Permissions` | constructor |
| `PermissionsManager.check_file_tool(request: PermissionsCheckFileToolRequest) -> PermissionsCheckFileToolResponse` | `Permissions.check_file_tool(tool_name: str, path: str, request: types.PermissionsCheckFileToolRequest \| None = None) -> bool \| None` | 2 positional, bare result |
| `PermissionsManager.check_tool_call(request: PermissionsCheckToolCallRequest) -> PermissionsCheckToolCallResponse` | `Permissions.check_tool_call(request: types.PermissionsCheckToolCallRequest \| None = None) -> types.PermissionsCheckToolCallResponse` | request optional |
| `PermissionsManager.close() -> None` | `Permissions.close() -> None` | renamed class |
| `PermissionsManager.describe(request: PermissionsDescribeRequest) -> PermissionsDescribeResponse` | `Permissions.describe(request: types.PermissionsDescribeRequest \| None = None) -> types.PermissionsDescribeResponse` | request optional |
| `PermissionsManager.explain(request: PermissionsCheckRequest) -> PermissionsCheckResponse` | `Permissions.explain(request: types.PermissionsCheckRequest \| None = None) -> types.PermissionsCheckResponse` | request optional |
| `PermissionsManager.explain_file_tool(request: PermissionsExplainFileToolRequest) -> PermissionsExplainFileToolResponse` | `Permissions.explain_file_tool(tool_name: str, path: str, request: types.PermissionsExplainFileToolRequest \| None = None) -> Any \| None` | 2 positional, bare result |
| `PermissionsManager.handle_id() -> str` | — | removed: plumbing |

### `PersistenceStore` → `Persistence`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PersistenceStore.create(client: IshClient, request: PersistenceCreateRequest) -> PersistenceStore` | `Persistence(request: types.PersistenceCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `PersistenceStore.attach(client: IshClient, handle: str) -> PersistenceStore` | `Persistence.attach(handle: str, client: IshClient \| None = None) -> Persistence` | constructor |
| `PersistenceStore.await_durable_ack(request: PersistenceAwaitDurableAckRequest) -> PersistenceAwaitDurableAckResponse` | `Persistence.await_durable_ack(seq: int, request: types.PersistenceAwaitDurableAckRequest \| None = None) -> types.PersistenceAwaitDurableAckResponse` | 1 positional |
| `PersistenceStore.claim_irreversible_intent(request: PersistenceIntentClaimIrreversibleRequest) -> PersistenceIntentClaimIrreversibleResponse` | — | internal |
| `PersistenceStore.claim_resume(request: PersistenceSnapshotClaimResumeRequest) -> PersistenceSnapshotClaimResumeResponse` | — | internal |
| `PersistenceStore.clear_diagnostics(request: PersistenceTelemetryRequest) -> None` | `Persistence.clear_diagnostics(action: types.TelemetryAction, request: types.PersistenceTelemetryRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.close() -> None` | `Persistence.close() -> None` | renamed class |
| `PersistenceStore.commit_latency_samples(request: PersistenceLatencySamplesRequest) -> PersistenceLatencySamplesResponse` | — | internal |
| `PersistenceStore.db_path() -> str \| None` | `Persistence.db_path() -> str \| None` | renamed class |
| `PersistenceStore.diagnostics(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | `Persistence.diagnostics(action: types.TelemetryAction, request: types.PersistenceTelemetryRequest \| None = None) -> types.PersistenceTelemetryResponse` | 1 positional |
| `PersistenceStore.finish_resume(request: PersistenceSnapshotFinishResumeRequest) -> PersistenceSnapshotFinishResumeResponse` | — | internal |
| `PersistenceStore.finish_side_effect(request: PersistenceSideEffectFinishRequest) -> None` | `Persistence.finish_side_effect(intent_id: str, request: types.PersistenceSideEffectFinishRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.finish_trace(request: PersistenceTraceFinishRequest) -> None` | `Persistence.finish_trace(request: types.PersistenceTraceFinishRequest \| None = None) -> None` | request optional |
| `PersistenceStore.flush(request: PersistenceFlushRequest) -> PersistenceFlushResponse` | `Persistence.flush(request: types.PersistenceFlushRequest \| None = None) -> int` | request optional, bare result |
| `PersistenceStore.get_commit_latency_percentiles(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | — | internal |
| `PersistenceStore.get_intent(request: PersistenceIntentGetRequest) -> PersistenceIntentGetResponse` | `Persistence.intent(request: types.PersistenceIntentGetRequest \| None = None) -> types.StoredSideEffectIntent \| None` | renamed (no `get_`), request optional, bare result |
| `PersistenceStore.get_intent_by_idempotency_key(request: PersistenceIntentGetByKeyRequest) -> PersistenceIntentGetByKeyResponse` | `Persistence.intent_by_idempotency_key(request: types.PersistenceIntentGetByKeyRequest \| None = None) -> types.StoredSideEffectIntent \| None` | renamed (no `get_`), request optional, bare result |
| `PersistenceStore.get_resume_claim(request: PersistenceSnapshotGetResumeClaimRequest) -> PersistenceSnapshotGetResumeClaimResponse` | `Persistence.resume_claim(snapshot_id: str, request: types.PersistenceSnapshotGetResumeClaimRequest \| None = None) -> types.ResumeClaim \| None` | renamed (no `get_`), 1 positional, bare result |
| `PersistenceStore.get_ring_buffer_stats(request: PersistenceRingBufferStatsRequest) -> PersistenceRingBufferStatsResponse` | — | internal |
| `PersistenceStore.get_session_messages(request: PersistenceSessionGetMessagesRequest) -> PersistenceSessionGetMessagesResponse` | `Persistence.session_messages(request: types.PersistenceSessionGetMessagesRequest \| None = None) -> list[types.StoredMessage]` | renamed (no `get_`), request optional, bare result |
| `PersistenceStore.get_snapshot(request: PersistenceSnapshotGetRequest) -> PersistenceSnapshotGetResponse` | `Persistence.snapshot(snapshot_id: str, request: types.PersistenceSnapshotGetRequest \| None = None) -> types.PersistenceSnapshotGetResponse` | renamed (no `get_`), 1 positional |
| `PersistenceStore.get_step(request: PersistenceStepGetRequest) -> PersistenceStepGetResponse` | `Persistence.step(request: types.PersistenceStepGetRequest \| None = None) -> types.StepRecord \| None` | renamed (no `get_`), request optional, bare result |
| `PersistenceStore.get_step_result(request: PersistenceStepResultRequest) -> PersistenceStepResultResponse` | `Persistence.step_result(workflow_id: str, step_name: str, request: types.PersistenceStepResultRequest \| None = None) -> types.StepResultRecord \| None` | renamed (no `get_`), 2 positional, bare result |
| `PersistenceStore.get_workflow_steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | `Persistence.workflow_steps(request: types.PersistenceWorkflowStepsRequest \| None = None) -> types.PersistenceWorkflowStepsResponse` | renamed (no `get_`), request optional |
| `PersistenceStore.handle_id() -> str` | — | removed: plumbing |
| `PersistenceStore.list_spans(request: PersistenceSpanListRequest) -> PersistenceSpanListResponse` | `Persistence.list_spans(trace_id: str, request: types.PersistenceSpanListRequest \| None = None) -> list[types.Span]` | 1 positional, bare result |
| `PersistenceStore.list_spans_by_trace(request: PersistenceSpanListAllRequest) -> PersistenceSpanListAllResponse` | `Persistence.list_spans_by_trace(request: types.PersistenceSpanListAllRequest \| None = None) -> list[types.TraceSpans]` | request optional, bare result |
| `PersistenceStore.list_traces(request: PersistenceTraceListRequest) -> PersistenceTraceListResponse` | `Persistence.list_traces(request: types.PersistenceTraceListRequest \| None = None) -> list[types.TraceSummary]` | request optional, bare result |
| `PersistenceStore.list_workflows(request: PersistenceWorkflowListRequest) -> PersistenceWorkflowListResponse` | `Persistence.list_workflows(request: types.PersistenceWorkflowListRequest \| None = None) -> list[types.WorkflowSummary]` | request optional, bare result |
| `PersistenceStore.log_span(request: PersistenceSpanLogRequest) -> None` | `Persistence.log_span(span_id: str, trace_id: str, name: str, request: types.PersistenceSpanLogRequest \| None = None) -> None` | 3 positional |
| `PersistenceStore.prepare_side_effect(request: PersistenceSideEffectPrepareRequest) -> PersistenceSideEffectPrepareResponse` | `Persistence.prepare_side_effect(intent: Any, request: types.PersistenceSideEffectPrepareRequest \| None = None) -> types.PersistenceSideEffectPrepareResponse` | 1 positional |
| `PersistenceStore.reconcile_resume(request: PersistenceSnapshotReconcileResumeRequest) -> PersistenceSnapshotReconcileResumeResponse` | — | internal |
| `PersistenceStore.record_commit_latency(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.record_diagnostic(request: PersistenceTelemetryRequest) -> None` | `Persistence.record_diagnostic(action: types.TelemetryAction, request: types.PersistenceTelemetryRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.resolve_side_effect_status(request: PersistenceSideEffectResolveStatusRequest) -> PersistenceSideEffectResolveStatusResponse` | — | internal |
| `PersistenceStore.save_intent(request: PersistenceIntentSaveRequest) -> PersistenceIntentSaveResponse` | `Persistence.save_intent(intent: types.SideEffectIntent, request: types.PersistenceIntentSaveRequest \| None = None) -> int` | 1 positional, bare result |
| `PersistenceStore.save_session_message(request: PersistenceSessionSaveMessageRequest) -> None` | `Persistence.save_session_message(request: types.PersistenceSessionSaveMessageRequest \| None = None) -> None` | request optional |
| `PersistenceStore.save_snapshot(request: PersistenceSnapshotSaveRequest) -> None` | `Persistence.save_snapshot(request: types.PersistenceSnapshotSaveRequest \| None = None) -> None` | request optional |
| `PersistenceStore.save_snapshot_claimed(request: PersistenceSnapshotSaveClaimedRequest) -> PersistenceSnapshotSaveClaimedResponse` | — | internal |
| `PersistenceStore.save_step(request: PersistenceStepSaveRequest) -> PersistenceStepSaveResponse` | `Persistence.save_step(request: types.PersistenceStepSaveRequest \| None = None) -> str` | request optional, bare result |
| `PersistenceStore.set_diagnostic_capacity(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.start_trace(request: PersistenceTraceStartRequest) -> None` | `Persistence.start_trace(request: types.PersistenceTraceStartRequest \| None = None) -> None` | request optional |
| `PersistenceStore.update_intent_status(request: PersistenceIntentUpdateRequest) -> PersistenceIntentUpdateResponse` | `Persistence.update_intent_status(request: types.PersistenceIntentUpdateRequest \| None = None) -> int` | request optional, bare result |
| `PersistenceStore.wal_mode(request: PersistenceInfoRequest) -> PersistenceInfoResponse` | `Persistence.wal_mode(request: types.PersistenceInfoRequest \| None = None) -> types.WalMode` | request optional, bare result |

### `Plan`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Plan.create(client: IshClient, request: PlanCreateRequest) -> Plan` | `Plan(request: types.PlanCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `Plan.attach(client: IshClient, handle: str) -> Plan` | `Plan.attach(handle: str, client: IshClient \| None = None) -> Plan` | constructor |
| `Plan.agent_tools(request: PlanAgentToolsRequest) -> PlanAgentToolsResponse` | `Agent(plan=)` | internal: pass the object to `Agent` |
| `Plan.close() -> None` | `Plan.close() -> None` | unchanged |
| `Plan.handle_id() -> str` | — | removed: plumbing |
| `Plan.steps(request: PlanStepsRequest) -> PlanStepsResponse` | `Plan.steps(request: types.PlanStepsRequest \| None = None) -> list[types.PlanStep]` | request optional, bare result |
| `Plan.to_markdown(request: PlanMarkdownRequest) -> PlanMarkdownResponse` | `Plan.markdown(request: types.PlanMarkdownRequest \| None = None) -> types.PlanMarkdownResponse` | renamed (`_text` / no `to_`), request optional |
| `Plan.update_steps(request: PlanUpdateRequest) -> PlanUpdateResponse` | `Plan.update_steps(steps: list[types.PlanStepUpdate], request: types.PlanUpdateRequest \| None = None) -> str` | 1 positional, bare result |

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
| `RemoteAgent.__init__(client: IshClient, options: RemoteAgentOptions) -> None` | `RemoteAgent(url: str \| None = None, api_key: str \| None = None, timeout: float \| None = None, client: IshClient \| None = None)` | constructor |
| `RemoteAgent.close() -> None` | `RemoteAgent.close() -> None` | unchanged |
| `RemoteAgent.handle_id() -> str` | — | removed: plumbing |
| `RemoteAgent.run(request: RemoteAgentRunRequest, cancellation: Cancellation \| None=None) -> RemoteAgentRunResponse` | `RemoteAgent.run(prompt: str, request: types.RemoteAgentRunRequest \| None = None, cancellation: Cancellation \| None=None) -> Any` | 1 positional, bare result |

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
| `Sandbox.create(client: IshClient, request: SandboxCreateRequest) -> Sandbox` | `Sandbox(request: types.SandboxCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `Sandbox.attach(client: IshClient, handle: str) -> Sandbox` | `Sandbox.attach(handle: str, client: IshClient \| None = None) -> Sandbox` | constructor |
| `Sandbox.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | `Agent(sandbox=)` | internal: pass the object to `Agent` |
| `Sandbox.assess_profile(request: SandboxAssessRequest) -> SandboxAssessResponse` | `Sandbox.assess_profile(profile: Any, capabilities: Any, request: types.SandboxAssessRequest \| None = None) -> types.SandboxAssessResponse` | 2 positional |
| `Sandbox.close() -> None` | `Sandbox.close() -> None` | unchanged |
| `Sandbox.delete(request: SandboxDeleteRequest) -> SandboxDeleteResponse` | `Sandbox.delete(path: str, request: types.SandboxDeleteRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.edit_file(request: SandboxEditFileRequest) -> SandboxEditFileResponse` | `Sandbox.edit_file(path: str, target: str, request: types.SandboxEditFileRequest \| None = None) -> str` | 2 positional, bare result |
| `Sandbox.evaluate_expression(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | `Sandbox.evaluate_expression(code: str, request: types.SandboxEvalExpressionRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.execute(request: SandboxExecuteRequest, cancellation: Cancellation \| None=None) -> SandboxExecuteResponse` | `Sandbox.execute(command: str, request: types.SandboxExecuteRequest \| None = None, cancellation: Cancellation \| None=None) -> str` | 1 positional, bare result |
| `Sandbox.execute_process(request: SandboxProcessExecuteRequest) -> ProcessExecution` | `Sandbox.execute_process(command: str, request: types.SandboxProcessExecuteRequest \| None = None) -> types.ProcessExecution` | 1 positional |
| `Sandbox.format_process_output(request: SandboxProcessFormatRequest) -> SandboxProcessFormatResponse` | `Sandbox.process_output_text(request: types.SandboxProcessFormatRequest \| None = None) -> types.SandboxProcessFormatResponse` | renamed (`_text` / no `to_`), request optional |
| `Sandbox.glob(request: SandboxGlobRequest) -> SandboxGlobResponse` | `Sandbox.glob(request: types.SandboxGlobRequest \| None = None) -> str` | request optional, bare result |
| `Sandbox.grep(request: SandboxGrepRequest) -> SandboxGrepResponse` | `Sandbox.grep(query: str, request: types.SandboxGrepRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.handle_id() -> str` | — | removed: plumbing |
| `Sandbox.kernel_isolation_backend() -> str \| None` | `Sandbox.kernel_isolation_backend() -> str \| None` | unchanged |
| `Sandbox.list(request: SandboxLsRequest) -> SandboxLsResponse` | `Sandbox.list(request: types.SandboxLsRequest \| None = None) -> str` | request optional, bare result |
| `Sandbox.process_options(request: SandboxProcessOptionsRequest) -> SandboxProcessOptionsResponse` | `Sandbox.process_options(request: types.SandboxProcessOptionsRequest \| None = None) -> types.SandboxProcessOptionsResponse` | request optional |
| `Sandbox.read_file(request: SandboxReadFileRequest) -> SandboxReadFileResponse` | `Sandbox.read_file(path: str, request: types.SandboxReadFileRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.resolve(request: SandboxResolveRequest) -> SandboxResolveResponse` | `Sandbox.resolve(path: str, request: types.SandboxResolveRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.root_dir() -> str \| None` | `Sandbox.root_dir() -> str \| None` | unchanged |
| `Sandbox.run_wasi_module(request: SandboxWasmExecuteRequest) -> SandboxWasmExecuteResponse` | `Sandbox.run_wasi_module(module_b64: str, request: types.SandboxWasmExecuteRequest \| None = None) -> types.SandboxWasmExecuteResponse` | 1 positional |
| `Sandbox.write_file(request: SandboxWriteFileRequest) -> SandboxWriteFileResponse` | `Sandbox.write_file(path: str, request: types.SandboxWriteFileRequest \| None = None) -> str` | 1 positional, bare result |

### `Scratchpad`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Scratchpad.create(client: IshClient, request: ScratchpadCreateRequest) -> Scratchpad` | `Scratchpad(request: types.ScratchpadCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `Scratchpad.attach(client: IshClient, handle: str) -> Scratchpad` | `Scratchpad.attach(handle: str, client: IshClient \| None = None) -> Scratchpad` | constructor |
| `Scratchpad.close() -> None` | `Scratchpad.close() -> None` | unchanged |
| `Scratchpad.export(request: ScratchpadExportRequest) -> ScratchpadExportResponse` | `Scratchpad.export(request: types.ScratchpadExportRequest \| None = None) -> types.ScratchpadExportResponse` | request optional |
| `Scratchpad.get(request: ScratchpadGetRequest) -> ScratchpadGetResponse` | `Scratchpad.get(key: str, request: types.ScratchpadGetRequest \| None = None) -> types.ScratchpadGetResponse` | 1 positional |
| `Scratchpad.handle_id() -> str` | — | removed: plumbing |
| `Scratchpad.merge(request: ScratchpadMergeRequest) -> ScratchpadMergeResponse` | `Scratchpad.merge(entries: Any, request: types.ScratchpadMergeRequest \| None = None) -> types.ScratchpadMergeResponse` | 1 positional |
| `Scratchpad.node_id() -> str \| None` | `Scratchpad.node_id() -> str \| None` | unchanged |
| `Scratchpad.normalize_entries(request: ScratchpadNormalizeEntriesRequest) -> ScratchpadNormalizeEntriesResponse` | — | internal |
| `Scratchpad.set(request: ScratchpadSetRequest) -> None` | `Scratchpad.set(key: str, value: Any, request: types.ScratchpadSetRequest \| None = None) -> None` | 2 positional |

### `SecretMasker`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SecretMasker.create(client: IshClient, request: SecurityMaskerCreateRequest) -> SecretMasker` | `SecretMasker(request: types.SecurityMaskerCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `SecretMasker.attach(client: IshClient, handle: str) -> SecretMasker` | `SecretMasker.attach(handle: str, client: IshClient \| None = None) -> SecretMasker` | constructor |
| `SecretMasker.close() -> None` | `SecretMasker.close() -> None` | unchanged |
| `SecretMasker.handle_id() -> str` | — | removed: plumbing |
| `SecretMasker.has_token(request: SecurityMaskerHasRequest) -> SecurityMaskerHasResponse` | `SecretMasker.has_token(request: types.SecurityMaskerHasRequest \| None = None) -> bool` | request optional, bare result |
| `SecretMasker.info(request: SecurityMaskerInfoRequest) -> SecurityMaskerInfoResponse` | `SecretMasker.info(request: types.SecurityMaskerInfoRequest \| None = None) -> types.SecurityMaskerInfoResponse` | request optional |
| `SecretMasker.is_valid_token(request: SecurityMaskerValidRequest) -> SecurityMaskerValidResponse` | `SecretMasker.is_valid_token(request: types.SecurityMaskerValidRequest \| None = None) -> bool` | request optional, bare result |
| `SecretMasker.mask(request: SecurityMaskerMaskRequest) -> SecurityMaskerMaskResponse` | `SecretMasker.mask(request: types.SecurityMaskerMaskRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.register(request: SecurityMaskerRegisterRequest) -> SecurityMaskerRegisterResponse` | `SecretMasker.register(request: types.SecurityMaskerRegisterRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.register_capability(request: SecurityMaskerRegisterCapabilityRequest) -> SecurityMaskerRegisterCapabilityResponse` | `SecretMasker.register_capability(request: types.SecurityMaskerRegisterCapabilityRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.resolve_secret_reference(request: SecurityMaskerResolveRequest) -> SecurityMaskerResolveResponse` | `SecretMasker.resolve_secret_reference(request: types.SecurityMaskerResolveRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.revoke_token(request: SecurityMaskerRevokeRequest) -> SecurityMaskerRevokeResponse` | `SecretMasker.revoke_token(request: types.SecurityMaskerRevokeRequest \| None = None) -> bool` | request optional, bare result |
| `SecretMasker.unmask_nested(request: SecurityMaskerUnmaskNestedRequest) -> Any` | `SecretMasker.unmask_nested(request: types.SecurityMaskerUnmaskNestedRequest \| None = None) -> Any` | request optional |
| `SecretMasker.unmask_nested_host(request: SecurityMaskerUnmaskNestedHostRequest) -> SecurityMaskerUnmaskNestedHostResponse` | `SecretMasker.unmask_nested_host(request: types.SecurityMaskerUnmaskNestedHostRequest \| None = None) -> types.SecurityMaskerUnmaskNestedHostResponse` | request optional |
| `SecretMasker.unmask_text(request: SecurityMaskerUnmaskRequest) -> SecurityMaskerUnmaskResponse` | `SecretMasker.unmask_text(request: types.SecurityMaskerUnmaskRequest \| None = None) -> str` | request optional, bare result |

### `SecurityClient` → `Security`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SecurityClient.__init__(client: IshClient) -> None` | `Security(client: IshClient \| None = None)` | constructor |
| `SecurityClient.check_domain(request: SecurityCheckDomainRequest) -> SecurityCheckDomainResponse` | `Security.check_domain(request: types.SecurityCheckDomainRequest \| None = None) -> bool` | request optional, bare result |
| `SecurityClient.close() -> None` | `Security.close() -> None` | renamed class |
| `SecurityClient.find_forged_secret(request: SecurityFindForgedSecretRequest) -> SecurityFindForgedSecretResponse` | `Security.find_forged_secret(request: types.SecurityFindForgedSecretRequest \| None = None) -> str \| None` | request optional, bare result |
| `SecurityClient.handle_id() -> str` | — | removed: plumbing |
| `SecurityClient.sanitize(request: SecuritySanitizeRequest) -> SecuritySanitizeResponse` | `Security.sanitize(request: types.SecuritySanitizeRequest \| None = None) -> str` | request optional, bare result |

### `SkillCatalog` → `Skills`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SkillCatalog.create(client: IshClient, request: SkillsCreateRequest) -> SkillCatalog` | `Skills(request: types.SkillsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `SkillCatalog.attach(client: IshClient, handle: str) -> SkillCatalog` | `Skills.attach(handle: str, client: IshClient \| None = None) -> Skills` | constructor |
| `SkillCatalog.activate(request: SkillsActivateRequest) -> SkillActivation` | `Skills.activate(name: str, request: types.SkillsActivateRequest \| None = None) -> types.SkillActivation` | 1 positional |
| `SkillCatalog.activate_stateless(request: SkillsActivateStatelessRequest) -> SkillsActivateStatelessResponse` | `Skills.activate_stateless(name: str, active_skills: list[str], request: types.SkillsActivateStatelessRequest \| None = None) -> types.SkillsActivateStatelessResponse` | 2 positional |
| `SkillCatalog.activation_transition(request: SkillsActivationTransitionRequest) -> SkillsActivationTransitionResponse` | `Skills.activation_transition(active_skills: list[str], skill_name: str, request: types.SkillsActivationTransitionRequest \| None = None) -> types.SkillsActivationTransitionResponse` | 2 positional |
| `SkillCatalog.active_skills(request: SkillsActiveRequest) -> SkillsActiveResponse` | `Skills.active_skills(request: types.SkillsActiveRequest \| None = None) -> list[str]` | request optional, bare result |
| `SkillCatalog.add_search_path(request: SkillsAddSearchPathRequest) -> SkillLoadResult` | `Skills.add_search_path(request: types.SkillsAddSearchPathRequest \| None = None) -> types.SkillLoadResult` | request optional |
| `SkillCatalog.agent_tools(request: SkillsAgentToolsRequest) -> SkillsAgentToolsResponse` | `Agent(skills=)` | internal: pass the object to `Agent` |
| `SkillCatalog.attach_prompt(request: SkillsAttachPromptRequest) -> SkillsAttachPromptResponse` | `Skills.attach_prompt(request: types.SkillsAttachPromptRequest \| None = None) -> str` | request optional, bare result |
| `SkillCatalog.bind_tool(request: SkillsBindToolRequest) -> SkillsBindToolResponse` | `Skills.bind_tool(tool: Any, skill_name: str, request: types.SkillsBindToolRequest \| None = None) -> types.SkillBinding` | 2 positional, bare result |
| `SkillCatalog.close() -> None` | `Skills.close() -> None` | renamed class |
| `SkillCatalog.deactivate(request: SkillsDeactivateRequest) -> SkillsDeactivateResponse` | `Skills.deactivate(name: str, request: types.SkillsDeactivateRequest \| None = None) -> list[str]` | 1 positional, bare result |
| `SkillCatalog.format_activation(request: SkillsActivationFormatRequest) -> SkillsActivationFormatResponse` | `Skills.activation_text(request: types.SkillsActivationFormatRequest \| None = None) -> types.SkillsActivationFormatResponse` | renamed (`_text` / no `to_`), request optional |
| `SkillCatalog.get(request: SkillsGetRequest) -> SkillsGetResponse` | `Skills.get(name: str, request: types.SkillsGetRequest \| None = None) -> types.SkillsGetResponse` | 1 positional |
| `SkillCatalog.get_catalog_prompt(request: SkillsPromptRequest) -> SkillsPromptResponse` | `Skills.prompt_text(request: types.SkillsPromptRequest \| None = None) -> str` | renamed (`_text` / no `to_`), request optional, bare result |
| `SkillCatalog.handle_id() -> str` | — | removed: plumbing |
| `SkillCatalog.list(request: SkillsListRequest) -> SkillsListResponse` | `Skills.list(request: types.SkillsListRequest \| None = None) -> types.SkillsListResponse` | request optional |
| `SkillCatalog.list_files(request: SkillsListFilesRequest) -> SkillsListFilesResponse` | `Skills.list_files(request: types.SkillsListFilesRequest \| None = None) -> types.SkillsListFilesResponse` | request optional |
| `SkillCatalog.parse_markdown(request: SkillsParseMarkdownRequest) -> SkillsParseMarkdownResponse` | `Skills.parse_markdown(request: types.SkillsParseMarkdownRequest \| None = None) -> types.SkillsParseMarkdownResponse` | request optional |
| `SkillCatalog.read_reference(request: SkillsReadReferenceRequest) -> SkillsReadReferenceResponse` | `Skills.read_reference(request: types.SkillsReadReferenceRequest \| None = None) -> str` | request optional, bare result |
| `SkillCatalog.register(request: SkillsRegisterRequest) -> None` | `Skills.register(request: types.SkillsRegisterRequest \| None = None) -> None` | request optional |
| `SkillCatalog.remove(request: SkillsRemoveRequest) -> SkillsRemoveResponse` | `Skills.remove(request: types.SkillsRemoveRequest \| None = None) -> bool` | request optional, bare result |
| `SkillCatalog.search(request: SkillsSearchRequest) -> SkillsSearchResponse` | `Skills.search(request: types.SkillsSearchRequest \| None = None) -> types.SkillsSearchResponse` | request optional |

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
| `TransactionalSideEffect.borrow(client: IshClient, handle: str) -> TransactionalSideEffect` | `SideEffect.borrow(handle: str, client: IshClient \| None = None) -> SideEffect` | constructor |
| `TransactionalSideEffect.close() -> None` | `SideEffect.close() -> None` | renamed class |
| `TransactionalSideEffect.execute(request: TransactionalSideEffectRunRequest, handler: ToolHandler, status_lookup: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> Any` | `SideEffect.execute(intent_id: str, step_id: str, idempotency_key: str, tool_name: str, capability_tier: types.SideEffectCapabilityTier, function: Callable, request: types.TransactionalSideEffectRunRequest \| None = None, status_lookup: Callable \| None = None, cancellation: Cancellation \| None=None) -> Any` | functions, no wrappers, 5 positional |
| `TransactionalSideEffect.handle_id() -> str` | — | removed: plumbing |

### `WebTools`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `WebTools.__init__(client: IshClient) -> None` | `WebTools(client: IshClient \| None = None)` | constructor |
| `WebTools.agent_tools(request: WebToolsRequest) -> WebToolsResponse` | `Agent(web=True)` | internal: pass the object to `Agent` |
| `WebTools.close() -> None` | `WebTools.close() -> None` | unchanged |
| `WebTools.fetch_page(request: WebFetchPageRequest) -> WebFetchPageResponse` | `WebTools.fetch_page(url: str, request: types.WebFetchPageRequest \| None = None) -> str` | 1 positional, bare result |
| `WebTools.handle_id() -> str` | — | removed: plumbing |

### `WorkflowGraphBuilder` → `Graph`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `WorkflowGraphBuilder.create(client: IshClient, request: WorkflowGraphCreateRequest) -> WorkflowGraphBuilder` | `Graph(request: types.WorkflowGraphCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `WorkflowGraphBuilder.attach(client: IshClient, handle: str) -> WorkflowGraphBuilder` | `Graph.attach(handle: str, client: IshClient \| None = None) -> Graph` | constructor |
| `WorkflowGraphBuilder.add_conditional(request: WorkflowGraphAddConditionalRequest) -> WorkflowGraphAddConditionalResponse` | `Graph.add_conditional(from: str, branches: list[types.ConditionalBranch], default: str, request: types.WorkflowGraphAddConditionalRequest \| None = None) -> int` | 3 positional, bare result |
| `WorkflowGraphBuilder.add_edge(request: WorkflowGraphAddEdgeRequest) -> WorkflowGraphAddEdgeResponse` | `Graph.add_edge(from: str, to: str, request: types.WorkflowGraphAddEdgeRequest \| None = None) -> int` | 2 positional, bare result |
| `WorkflowGraphBuilder.add_node(request: WorkflowGraphAddNodeRequest) -> WorkflowGraphAddNodeResponse` | `Graph.add_node(node: types.GraphNode, request: types.WorkflowGraphAddNodeRequest \| None = None) -> types.WorkflowGraphAddNodeResponse` | 1 positional |
| `WorkflowGraphBuilder.add_parallel(request: WorkflowGraphAddParallelRequest) -> None` | `Graph.add_parallel(from: str, targets: list[str], request: types.WorkflowGraphAddParallelRequest \| None = None) -> None` | 2 positional |
| `WorkflowGraphBuilder.build(request: WorkflowGraphBuildRequest) -> WorkflowGraphBuildResponse` | `Graph.build(request: types.WorkflowGraphBuildRequest \| None = None) -> types.WorkflowGraphBuildResponse` | request optional |
| `WorkflowGraphBuilder.close() -> None` | `Graph.close() -> None` | renamed class |
| `WorkflowGraphBuilder.configure(request: WorkflowGraphConfigureRequest) -> None` | `Graph.configure(request: types.WorkflowGraphConfigureRequest \| None = None) -> None` | request optional |
| `WorkflowGraphBuilder.handle_id() -> str` | — | removed: plumbing |
| `WorkflowGraphBuilder.set_reducer(request: WorkflowGraphSetReducerRequest) -> None` | `Graph.set_reducer(field: str, reducer: types.StateReducer, request: types.WorkflowGraphSetReducerRequest \| None = None) -> None` | 2 positional |
| `WorkflowGraphBuilder.validate(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | `Graph.validate(request: types.WorkflowGraphValidateRequest \| None = None) -> types.WorkflowGraphValidateResponse` | request optional |

## 6. IshClient methods (generated)

Where each of the 485 operation and entry methods of `IshClient` goes. "internal" means the operation is still in Rust and reachable from the SDK kernels and conformance runners, but not part of the public SDK surface.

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
| `close` | unchanged |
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
| `is_closed` | unchanged |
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
| `open_async_fleet` | `Fleet(request, tools: list[Tool], client=None)` |
| `open_http_server` | `HttpServer(request, tools: list[Tool], client=None)` |
| `open_persistence_connector` | `Persistence.connect(request, storage: Callable, storage_close: Callable \| None = None, client=None)` |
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

# Migrating from 0.1.8 to 0.2.0

0.2.0 replaces the client and request API of 0.1.8 with a surface of plain values: there is no `IshClient` and no
`ClientOptions`, an `Agent`, a `Tool` or a `Sandbox` is built from its members, tools are plain functions, and the request,
response and error types move to `types` and `errors`. There is no compatibility layer: every old name below is gone.

This guide maps the 0.1.8 Python API to the 0.2.0 surface. Python is shown; the other five SDKs
(TypeScript, Go, C#, Java and the Rust crate) change identically, spelled per the
[host-ergonomics table](https://github.com/ish-harness/ish-harness/blob/main/sdks/README.md#host-ergonomics-layer-the-only-allowed-differences). The numbered rules
are those of the [design document](https://github.com/ish-harness/ish-harness/blob/main/docs/design/simple-agent-api.md), and the
[tour](https://github.com/ish-harness/ish-harness/blob/main/docs/design/simple-api-tour.md) writes one program per language that uses every new symbol.

Sections 1–4 describe the main changes. Sections 5 and 6 map old classes and operations to their new homes. Async forms follow the blocking forms. Signatures below use Python spelling.

## Summary

- Construct values such as `Agent`, `Tool` and `Sandbox` directly. There is no client or client options object.
- Required method members are positional. Python methods mark them positional-only with `/`. Optional members are passed together as options, using keyword arguments in Python.
- Use `Agent.subagents` for host functions and `Agent.subagent_definitions` for declarative definitions.
- Pass run-specific history, approvals, tracing and checkpoint settings to `run` or `stream`. The members are `history`, `approved_actions`, `trace_id`, `trace_context`, `checkpoint_run_id` and `resume_checkpoint`.
- `Graph.add_node` returns the node index. `McpServer` registers the tools supplied to `handle` or `serve_stdio`.
- An unknown skill read returns `{"content": null}`. Tool names beginning with `__ish_` are reserved and refused.
- `ProviderKind` is an open value. Provider support is validated by Rust.
- Typed errors take a message, and types with details also take their details record. The root error takes message, code, details and cause.

| Area | 0.1.8 | 0.2.0 |
|---|---|---|
| Client | `IshClient`, `ClientOptions` | Removed |
| Agent | Request and handler objects | An `Agent` value and per-run options |
| Types and errors | Top-level exports | `ish.types` and `ish.errors` |
| Host callbacks | Handler wrappers | Functions on tool and agent values |

## 1. Agent

| Before (0.1.8) | After (0.2.0) |
|---|---|
| `IshClient.agent_run(request: AgentRunRequest, handlers: AgentHandlers, cancellation=None) -> AgentRunResponse` | `Agent.run(prompt: str, *, cancellation: Cancellation \| None = None, **overrides: Unpack[types._AgentRunRequestOptions]) -> AgentRunResponse` |
| `IshClient.agent_stream(request, handlers, cancellation=None) -> AgentStream` | `Agent.stream(prompt: str, *, cancellation=None, **overrides) -> AgentStream` |
| `IshClient.agent_options_validate(request) -> AgentOptionsValidateResponse` | `Agent.validate() -> None` |
| `AgentRunRequest(agent_name=..., system_prompt=..., ...)` | `Agent(name=..., model=..., instructions=..., tools=[...], ...)` |
| `AgentRunRequest.agent_name` | `Agent.name` |
| `AgentRunRequest.system_prompt`, `.instructions` (alias) | `Agent.instructions` |
| `AgentRunRequest.model: ModelConfig` | `Agent.model: str`, `Agent.model_config: ModelConfig` |
| `AgentRunRequest.context_handle: str` | `Agent.context: Context` |
| `AgentRunRequest.skill_catalog_handle: str` | `Agent.skills: Skills`, `Agent.skill_paths: list[str]` |
| `AgentRunRequest.persistence_handle`, `data_policy_handle`, `secret_masker_handle`, `object_table_handle`, `blob_table_handle` | `Agent.persistence: Persistence`, `Agent.data_policy: DataPolicy`, `Agent.secret_masker: SecretMasker`, `Agent.object_table: ObjectTable`, `Agent.blob_table: BlobTable` |
| `McpClient.create(client, McpTransportStartRequest(command=c)).agent_tools()` passed as tools | `Agent.mcp_servers: list[str]` (rule 18), or `Agent.mcp_clients: list[McpClient]` |
| `ContextStore.agent_tools()`, `MemoryStore.agent_tools()`, `Sandbox.agent_tools()`, `EventBus.agent_tools()`, `Plan.agent_tools()`, `WebTools.agent_tools()`, `McpClient.agent_tools()`, … passed as tools | `Agent.memory: Memory`, `Agent.sandbox: Sandbox`, `Agent.event_bus: EventBus`, `Agent.plan: Plan`, `Agent.web: bool`, `Agent.mcp_clients: list[McpClient]` |
| `AgentHandlers.tools: list[HostTool]` | `Agent.tools: list[Tool]` |
| `AgentHandlers.workflows: list[HostWorkflow]` | `Agent.workflows: list[Tool]` |
| `AgentHandlers.host_subagents: list[HostSubagent]` | `Agent.subagents: list[Subagent]` |
| `AgentRunRequest.subagents: list[SubagentDefinition]` (wire key `subagents`; Rust runs these children) | `Agent.subagent_definitions: list[SubagentDefinition]`, and the same per-run option of `Agent.run` / `Agent.stream` |
| Python `Agent.add_subagent(SubagentDefinition)` / `AgentRequest.subagents=[...]` | `Agent(subagent_definitions=[SubagentDefinition(name=..., instructions=...)])` |
| TypeScript `agent.addSubagent(def)`, `agent.addSubagents([...])`, `AgentRequest.subagents` | `new Agent({ subagent_definitions: [{ name, instructions }] })`; `agent.run(prompt, { subagent_definitions })` |
| Go `agent.AddSubagent(types.SubagentDefinition{...})`, `AgentRunRequest.Subagents` | `ish.Agent{SubagentDefinitions: []types.SubagentDefinition{{Name: ..., Instructions: ...}}}`; `agent.RunWith(prompt, types.AgentRunRequest{SubagentDefinitions: ...})` |
| C# `agent.AddSubagent(SubagentDefinition)`, `AgentRunRequest.Subagents` | `new Agent { SubagentDefinitions = [new SubagentDefinition { Name = ..., Instructions = ... }] }`; `Run(prompt, subagentDefinitions: ...)` |
| Java `agent.addSubagent(SubagentDefinition)`, `AgentRunRequest.subagents` | `new Agent().withSubagentDefinitions(List.of(new SubagentDefinition().withName(name).withInstructions(instructions)))`; `run(prompt, options)` with `subagentDefinitions` |
| Rust `Agent::add_subagent(SubagentDefinition)`, `AgentRunRequest.subagents` | `Agent::new().subagent_definitions(vec![SubagentDefinition::new().name("name")])`; `run_with(prompt, AgentRunRequest::new().subagent_definitions(...))` |
| `AgentHandlers.model: ModelHandler` | `Agent.model_handler: Callable`, `Agent.async_model_handler: Callable` |
| `AgentHandlers.stream: StreamHandler` | `Agent.on_event: Callable` |
| `AgentHandlers.lifecycle: LifecycleHandler` | `Agent.on_lifecycle: Callable` |
| `AgentHandlers.policy_decision: PolicyDecisionHandler` | `Agent.policy_handler: Callable` |
| `AgentHandlers.tool_stages`, `host_persistence`, `draft_model` | `Agent.on_tool_stage: Callable`, `Agent.persistence_hooks: dict[str, Callable]`, `Agent.draft_model_handler: Callable` |
| `AgentRunResponse`, `AgentStream`, `StreamEvent` | unchanged, top level (decision D14); `AgentStream.result()` returns `AgentRunResponse` and fails with `stream_not_finished` before the end (6.10) |
| `RemoteAgent(client, RemoteAgentOptions(url=..., ...)).run(...)` | `RemoteAgent(url=None, api_key=None, timeout=None).run(...)` |
| `IshClient.model_generate(ModelGenerateRequest(...))` | `Model.generate(prompt: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._ModelGenerateRequestOptions]) -> types.ModelGenerateResponse` on a `Model` value | Use a model value

## 2. Tools and subagents

| Before (0.1.8) | After (0.2.0) |
|---|---|
| `HostTool(descriptor=ToolDescriptor(name=n, description=d, parameters=schema), handler=ToolHandler.blocking(f))` | `Tool(n, d, "city: string, days: integer?", f)` |
| `HostTool(descriptor=..., handler=ToolHandler.asynchronous(f))` | `AsyncTool(n, d, "city: string", f)` |
| `ToolDescriptor.parameters` (JSON Schema) | `Tool.parameters: str` (short form, parsed by Rust) or `Tool.schema` (JSON Schema) |
| tool function `f(name: str, arguments: Any, cancellation: Cancellation)` | `f(arguments: dict[str, Any], cancellation: Cancellation)` |
| `ToolDescriptor(read_only=..., requires_approval=..., ...)` | `Tool(n, d, p, f, read_only=..., requires_approval=..., ...)` |
| — | `Tool.is_async: bool` (read-only) |
| `HostSubagent(descriptor=HostSubagentDescriptor(...), handler=ToolHandler.blocking(f))` | `Subagent(name, description, f)` |
| `HostSubagent(..., handler=ToolHandler.asynchronous(f))` | `AsyncSubagent(name, description, f)` |
| `handlers: dict[str, ToolHandler]` on `A2ARouter.send`, `ACPServer.serve_rpc`, `McpServer.handle`, `McpServer.serve_stdio`, `open_http_server` | `tools: list[Tool]`; `open_async_fleet` becomes `Fleet(subagents: list[Subagent])` (rule 24) |
| `policy_engine: ToolHandler`, `handler: ToolHandler`, `fallback: ToolHandler`, `storage: StorageHandler` | `engine: Callable`, `function: Callable`, `fallback: Callable`, `storage: Callable` |
| `DurableWorkflow.run_graph(request, handlers: dict[str, ToolHandler], ...)` | `Graph().add_node("plan", plan_step)`; `Workflow.run_graph(graph: Graph, initial_state, ...)` takes the `Graph` and no handler map (rule 18) |

## 3. Client

The SDKs no longer expose a client. Construct each value directly and set `ISH_NATIVE_LIBRARY` when a specific native library is needed.

| Before (0.1.8) | After (0.2.0) |
|---|---|
| `IshClient.open(options: ClientOptions) -> IshClient` | removed |
| `ClientOptions(native_library=...)` | removed: set `ISH_NATIVE_LIBRARY` (Rust ignores it, as today) |
| creating any object: `X.create(client, ...)` | `X(...)`; no constructor takes a client |
| `IshClient.close()`, `is_closed()`, `with IshClient.open(...)` | removed; each object still has its own `close` |
| `IshClient.abi_version()` | internal (the kernels check it when they load the library) |
| 477 operation methods and 5 entry points | see section 6 for where each one goes |
| errors with code `client_closed` | gone from the public surface; the code stays in Rust for the kernels |

## 4. Types and namespaces

| Before (0.1.8) | After (0.2.0) |
|---|---|
| `from ish import ContextSetRequest, ContextEntry, ...` | `from ish import types`, then `types.ContextSetRequest`, `types.ContextEntry` |
| `from ish import ApprovalRequiredError, ...` | `from ish.errors import ApprovalRequiredError` |
| `AgentRunRequest` (85 members, aliases) | `types.AgentRunRequest`: `name`, `instructions` (no aliases), `model` + `model_config`, `skill_paths`, the new handle members of section 1 |
| `AGUIEventOptions`, `DecisionsClientOptions`, `DurableWorkflowOptions`, `ProgressiveContextOptions`, `RemoteAgentOptions` | removed: their members are constructor parameters |
| `HostTool`, `HostWorkflow`, `HostSubagent`, `HostSubagentDescriptor`, `ToolDescriptor`, `AgentHandlers` and the eight handler types | internal |
| — | new: `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`, `Trace`, `EvalRun` (section 5 lists `EvalRun`, `Model` and `Trace` at the end) |
| — | new: `ModelChunks`, the chunk sink that is the second parameter of every model function (`Agent.model_handler`, `async_model_handler`, `draft_model_handler`): `chunks.send(text)` streams a partial answer. It is public because those signatures name it; it has no constructor and the SDK creates it. |

## 5. Facades and runtime classes (generated)

Renames (rule 11): `ContextStore` → `Context`, `MemoryStore` → `Memory`, `SkillCatalog` → `Skills`, `PersistenceStore` →
`Persistence`, `PermissionsManager` → `Permissions`, `GuardrailChecker` → `Guardrail`, `A2ARouter` → `A2aRouter`,
`ACPServer` → `AcpServer`, `AGUIEvent` → `AguiEvent`, `AGUIStream` → `AguiStream`, `BoundedMailbox` and `DurableMailbox` → `Mailbox`, `McpToolSet` → `McpClient` (rule 24),
`OTelInterceptor` → `OtelExporter`, `WebTools` → `Web`, `DataPlanePolicy` → `DataPolicy`, `DurableWorkflow` → `Workflow`, `WorkflowGraphBuilder` →
`Graph`, `MetricsInterceptor` → `Metrics`, `AgentsMdMemory` → `AgentsMd`, `ApprovalResumeSession` → `ApprovalSession`,
`TransactionalSideEffect` → `SideEffect`, `EvaluationClient` → `Evaluation`, `SecurityClient` → `Security`,
`DecisionsClient` → `Decisions`, `AsyncDelegationFleet` → `Fleet`, `AgentHttpServer` → `HttpServer`.

Internal (rule 9): `SubagentSupport`, `PromptAssembler`, `PromptCache`, `ToolDefinitions`, `ContextOffloader`,
`ContextCompactor`, `RunnerRegisters`, `RunnerCheckpointStore`, `ModelProviders`, `ProgressiveContext`.

How to read a row: "N positional" means N required request members became parameters; "no request object" means none did;
`**options` means the optional members of `X` are keyword arguments (rule 16), and `*` marks the keyword-only `cancellation` (rule 23); graph edges use `source` and `target` (never the keyword `from`); `bytes` is the language's byte type (rule 27); "static" means the class
holds no state and the method is called on the class (rule 17);
"bare result" means the response had one member and the method returns it; "—" means the method is not public any more.
`Callable` is a plain function: `(arguments, cancellation) -> result` for tools and engines.

### `A2ARouter` → `A2aRouter`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `A2ARouter.create(client: IshClient, request: A2aCreateRequest) -> A2ARouter` | `A2aRouter(**options: Unpack[types._A2aCreateRequestOptions])` | See the 0.2.0 signature
| `A2ARouter.attach(client: IshClient, handle: str) -> A2ARouter` | — | removed: objects are passed, never handles (rule 19) |
| `A2ARouter.append_message(request: A2aMessageAppendRequest) -> A2aMessageAppendResponse` | — | internal |
| `A2ARouter.clear(request: A2aClearRequest) -> A2aClearResponse` | `A2aRouter.clear() -> bool` | See the 0.2.0 signature
| `A2ARouter.close() -> None` | `A2aRouter.close() -> None` | See the 0.2.0 signature
| `A2ARouter.create_message(request: A2aMessageCreateRequest) -> A2aMessageCreateResponse` | — | internal |
| `A2ARouter.handle_id() -> str` | — | removed: plumbing |
| `A2ARouter.history(request: A2aHistoryRequest) -> A2aHistoryResponse` | `A2aRouter.history(**options: Unpack[types._A2aHistoryRequestOptions]) -> list[types.A2aMessage]` | See the 0.2.0 signature
| `A2ARouter.limits(request: A2aLimitsRequest) -> A2aLimitsResponse` | `A2aRouter.limits() -> types.A2aLimitsResponse` | See the 0.2.0 signature
| `A2ARouter.register_endpoint(request: A2aEndpointRegisterRequest) -> A2aEndpointRegisterResponse` | `A2aRouter.register_endpoint(name: str, /, **options: Unpack[types._A2aEndpointRegisterRequestOptions]) -> bool` | See the 0.2.0 signature
| `A2ARouter.route_message(request: A2aMessageRouteRequest) -> A2aMessageRouteResponse` | — | internal |
| `A2ARouter.send(request: A2aMessageSendRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> A2aMessageSendResponse` | `A2aRouter.send(message: types.A2aMessageInput, tools: list[Tool], /, *, cancellation: Cancellation \| None=None) -> types.A2aMessageSendResponse` | See the 0.2.0 signature
| `A2ARouter.stats(request: A2aStatsRequest) -> A2aStatsResponse` | `A2aRouter.stats() -> types.A2aStatsResponse` | See the 0.2.0 signature
| `A2ARouter.unregister_endpoint(request: A2aEndpointUnregisterRequest) -> A2aEndpointUnregisterResponse` | `A2aRouter.unregister_endpoint(name: str, /) -> bool` | See the 0.2.0 signature

### `ACPServer` → `AcpServer`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ACPServer.create(client: IshClient, request: AcpCreateRequest) -> ACPServer` | `AcpServer()` | See the 0.2.0 signature
| `ACPServer.attach(client: IshClient, handle: str) -> ACPServer` | — | removed: objects are passed, never handles (rule 19) |
| `ACPServer.close() -> None` | `AcpServer.close() -> None` | See the 0.2.0 signature
| `ACPServer.complete_turn(request: AcpCompleteTurnRequest) -> AcpCompleteTurnResponse` | `AcpServer.complete_turn(response: Any, /, **options: Unpack[types._AcpCompleteTurnRequestOptions]) -> types.AcpCompleteTurnResponse` | See the 0.2.0 signature
| `ACPServer.handle_id() -> str` | — | removed: plumbing |
| `ACPServer.handle_rpc(request: AcpHandleRpcRequest) -> AcpHandleRpcResponse` | — | internal: one RPC entry point, `serve_rpc` |
| `ACPServer.serve_rpc(request: AcpServeRpcRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> AcpServeRpcResponse` | `AcpServer.serve_rpc(request: str, tools: list[Tool], /, *, cancellation: Cancellation \| None=None) -> Any` | See the 0.2.0 signature
| `ACPServer.session_status(request: AcpSessionStatusRequest) -> AcpSessionStatusResponse` | `AcpServer.session_status(session_id: str, /) -> str \| None` | See the 0.2.0 signature

### `AGUIEvent` → `AguiEvent`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `AGUIEvent.__init__(client: IshClient, options: AGUIEventOptions) -> None` | `AguiEvent(event_type: types.AguiEventType \| None=None, data: Any \| None=None, timestamp: float \| None=None)` | See the 0.2.0 signature
| `AGUIEvent.close() -> None` | — | removed: an event is a value (rule 2) |
| `AGUIEvent.handle_id() -> str` | — | removed: plumbing |
| `AGUIEvent.to_sse(request: AguiEventSseRequest) -> AguiEventSseResponse` | `AguiEvent.sse() -> types.AguiEventSseResponse` | renamed (`_text` / no `to_`), no request object |
| `AGUIEvent.validate(request: AguiEventValidateRequest) -> AguiEventValidateResponse` | `AguiEvent.validate() -> types.AguiEventValidateResponse` | See the 0.2.0 signature

### `AGUIStream` → `AguiStream`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `AGUIStream.create(client: IshClient, request: AguiStreamCreateRequest) -> AGUIStream` | `AguiStream()` | See the 0.2.0 signature
| `AGUIStream.attach(client: IshClient, handle: str) -> AGUIStream` | — | removed: objects are passed, never handles (rule 19) |
| `AGUIStream.close() -> None` | `AguiStream.close() -> None` | See the 0.2.0 signature
| `AGUIStream.close_stream(request: AguiStreamCloseRequest) -> AguiStreamCloseResponse` | `AguiStream.end() -> bool` | renamed (review, 6.9), no request object, bare result |
| `AGUIStream.emit(request: AguiStreamEmitRequest) -> AguiStreamEmitResponse` | `AguiStream.emit(event_type: types.AguiEventType, /, **options: Unpack[types._AguiStreamEmitRequestOptions]) -> float` | See the 0.2.0 signature
| `AGUIStream.handle_id() -> str` | — | removed: plumbing |
| `AGUIStream.receive(request: AguiStreamReceiveRequest) -> AguiStreamReceiveResponse` | `AguiStream.receive(**options: Unpack[types._AguiStreamReceiveRequestOptions]) -> types.AguiStreamReceiveResponse` | See the 0.2.0 signature

### `AgentHttpServer` → `HttpServer`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `IshClient.open_http_server(...)` | `HttpServer(tools: list[Tool], /, **options: Unpack[types._HttpServerOpenRequestOptions])` | See the 0.2.0 signature
| `AgentHttpServer.address(request: HttpServerAddressRequest) -> HttpServerAddressResponse` | `HttpServer.address() -> types.HttpServerAddressResponse` | See the 0.2.0 signature
| `AgentHttpServer.close() -> None` | `HttpServer.close() -> None` | See the 0.2.0 signature
| `AgentHttpServer.handle_id() -> str` | — | removed: plumbing |
| `AgentHttpServer.opened() -> HttpServerOpenResponse` | — | removed: plumbing |
| `AgentHttpServer.start(request: HttpServerStartRequest) -> HttpServerStartResponse` | `HttpServer.start() -> types.HttpServerStartResponse` | See the 0.2.0 signature
| `AgentHttpServer.stop(request: HttpServerStopRequest) -> HttpServerStopResponse` | `HttpServer.stop(**options: Unpack[types._HttpServerStopRequestOptions]) -> types.HttpServerStopResponse` | See the 0.2.0 signature

### `AgentStream`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `AgentStream.close() -> None` | `AgentStream.close() -> None` | unchanged |
| `AgentStream.next() -> StreamEvent \| None` | `AgentStream.next() -> StreamEvent \| None` | unchanged |
| `AgentStream.request(n: int) -> AgentStreamDemandResponse` | `AgentStream.demand(n: int, /) -> types.AgentStreamDemandResponse` | renamed (review, 6.9) |
| `AgentStream.result() -> AgentRunResponse \| None` | `AgentStream.result() -> AgentRunResponse` | fails with `stream_not_finished` before the end |

### `AgentsMdMemory` → `AgentsMd`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `AgentsMdMemory.create(client: IshClient, request: AgentsMdCreateRequest) -> AgentsMdMemory` | `AgentsMd(**options: Unpack[types._AgentsMdCreateRequestOptions])` | See the 0.2.0 signature
| `AgentsMdMemory.attach(client: IshClient, handle: str) -> AgentsMdMemory` | — | removed: objects are passed, never handles (rule 19) |
| `AgentsMdMemory.append(request: AgentsMdAppendRequest) -> None` | `AgentsMd.append(content: str, /) -> None` | See the 0.2.0 signature
| `AgentsMdMemory.append_pitfall(request: AgentsMdAppendPitfallRequest) -> None` | `AgentsMd.append_pitfall(pitfall: str, /, **options: Unpack[types._AgentsMdAppendPitfallRequestOptions]) -> None` | See the 0.2.0 signature
| `AgentsMdMemory.close() -> None` | `AgentsMd.close() -> None` | See the 0.2.0 signature
| `AgentsMdMemory.handle_id() -> str` | — | removed: plumbing |
| `AgentsMdMemory.load(request: AgentsMdLoadRequest) -> AgentsMdLoadResponse` | `AgentsMd.load() -> str` | See the 0.2.0 signature
| `AgentsMdMemory.path() -> str \| None` | `AgentsMd.path -> str \| None` | See the 0.2.0 signature

### `ApprovalResumeSession` → `ApprovalSession`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ApprovalResumeSession.create(client: IshClient, request: ApprovalResumeSessionBeginRequest) -> ApprovalResumeSession` | `ApprovalSession(persistence: Persistence, snapshot_id: str, /, **options: Unpack[types._ApprovalResumeSessionBeginRequestOptions])` | See the 0.2.0 signature
| `ApprovalResumeSession.attach(client: IshClient, handle: str) -> ApprovalResumeSession` | — | removed: objects are passed, never handles (rule 19) |
| `ApprovalResumeSession.close() -> None` | `ApprovalSession.close() -> None` | See the 0.2.0 signature
| `ApprovalResumeSession.finish(request: ApprovalResumeSessionFinishRequest) -> ApprovalResumeSessionFinishResponse` | `ApprovalSession.finish(**options: Unpack[types._ApprovalResumeSessionFinishRequestOptions]) -> bool` | See the 0.2.0 signature
| `ApprovalResumeSession.handle_id() -> str` | — | removed: plumbing |
| `ApprovalResumeSession.history(request: ApprovalResumeHistoryRequest) -> ApprovalResumeHistoryResponse` | `ApprovalSession.resume_history(history: list[types.ChatMessage], action_results: list[types.ActionResult], /, **options: Unpack[types._ApprovalResumeHistoryRequestOptions]) -> list[types.ChatMessage]` | renamed (review, 6.9), 2 positional, bare result |
| `ApprovalResumeSession.inspect(request: ApprovalResumeSessionInspectRequest) -> ApprovalResumeSessionInspectResponse` | `ApprovalSession.inspect(**options: Unpack[types._ApprovalResumeSessionInspectRequestOptions]) -> types.ApprovalResumeSessionInspectResponse` | See the 0.2.0 signature
| `ApprovalResumeSession.save_progress(request: ApprovalResumeSessionSaveProgressRequest) -> ApprovalResumeSessionSaveProgressResponse` | `ApprovalSession.save_progress(history: list[types.ChatMessage], /) -> types.ApprovalResumeSessionSaveProgressResponse` | See the 0.2.0 signature
| `ApprovalResumeSession.settle(request: ApprovalResumeSessionSettleRequest) -> ApprovalResumeSessionSettleResponse` | `ApprovalSession.settle(outcome: types.ResumeOutcome, /, **options: Unpack[types._ApprovalResumeSessionSettleRequestOptions]) -> types.ApprovalResumeSessionSettleResponse` | See the 0.2.0 signature
| `ApprovalResumeSession.state(request: ApprovalResumeSessionStateRequest) -> ApprovalResumeSessionStateResponse` | `ApprovalSession.state() -> types.ApprovalResumeSessionStateResponse` | See the 0.2.0 signature

### `AsyncDelegationFleet` → `Fleet`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `IshClient.open_async_fleet(...)` | `Fleet(subagents: list[Subagent], /, **options: Unpack[types._AsyncJobsOpenFleetRequestOptions])` | See the 0.2.0 signature
| `AsyncDelegationFleet.cancel(request: AsyncFleetCancelRequest) -> AsyncFleetCancelResponse` | `Fleet.cancel(job_id: str, /) -> types.AsyncFleetCancelResponse` | See the 0.2.0 signature
| `AsyncDelegationFleet.close() -> None` | `Fleet.close() -> None` | See the 0.2.0 signature
| `AsyncDelegationFleet.drain(request: AsyncFleetDrainRequest) -> AsyncFleetDrainResponse` | `Fleet.drain(**options: Unpack[types._AsyncFleetDrainRequestOptions]) -> types.AsyncFleetDrainResponse` | See the 0.2.0 signature
| `AsyncDelegationFleet.get(request: AsyncFleetGetRequest) -> AsyncFleetGetResponse` | `Fleet.get(job_id: str, /) -> types.AsyncJob \| None` | See the 0.2.0 signature
| `AsyncDelegationFleet.handle_id() -> str` | — | removed: plumbing |
| `AsyncDelegationFleet.launch(request: AsyncFleetLaunchRequest) -> AsyncFleetLaunchResponse` | `Fleet.launch(subagent_name: str, prompt: str, /) -> types.AsyncFleetLaunchResponse` | See the 0.2.0 signature
| `AsyncDelegationFleet.list(request: AsyncFleetListRequest) -> AsyncFleetListResponse` | `Fleet.list() -> list[types.AsyncJob]` | See the 0.2.0 signature
| `AsyncDelegationFleet.opened() -> AsyncJobsOpenFleetResponse` | — | removed: plumbing |
| `AsyncDelegationFleet.register_subagent(request: AsyncFleetRegisterSubagentRequest) -> AsyncFleetRegisterSubagentResponse` | — | internal: `Fleet(subagents)` registers them |
| `AsyncDelegationFleet.tool_action(request: AsyncFleetToolActionRequest) -> AsyncFleetToolActionResponse` | — | internal |
| `AsyncDelegationFleet.tool_definitions(request: AsyncFleetToolDefinitionsRequest) -> AsyncFleetToolDefinitionsResponse` | — | internal |

### `AsyncJobStore` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `AsyncJobStore.create(client: IshClient, request: AsyncJobsCreateRequest) -> AsyncJobStore` | — | internal (helper facade) |
| `AsyncJobStore.attach(client: IshClient, handle: str) -> AsyncJobStore` | — | internal (helper facade) |
| `AsyncJobStore.callback_result(request: AsyncJobsCallbackResultRequest) -> AsyncJobsCallbackResultResponse` | — | internal (helper facade) |
| `AsyncJobStore.cancel(request: AsyncJobsCancelRequest) -> AsyncJobsCancelResponse` | — | internal (helper facade) |
| `AsyncJobStore.cancel_claimed(request: AsyncJobsCancelClaimedRequest) -> AsyncJobsCancelClaimedResponse` | — | internal (helper facade) |
| `AsyncJobStore.claim(request: AsyncJobsClaimRequest) -> AsyncJobsClaimResponse` | — | internal (helper facade) |
| `AsyncJobStore.close() -> None` | — | internal (helper facade) |
| `AsyncJobStore.complete(request: AsyncJobsCompleteRequest) -> AsyncJobsCompleteResponse` | — | internal (helper facade) |
| `AsyncJobStore.complete_claimed(request: AsyncJobsCompleteClaimedRequest) -> AsyncJobsCompleteClaimedResponse` | — | internal (helper facade) |
| `AsyncJobStore.fail(request: AsyncJobsFailRequest) -> AsyncJobsFailResponse` | — | internal (helper facade) |
| `AsyncJobStore.fail_claimed(request: AsyncJobsFailClaimedRequest) -> AsyncJobsFailClaimedResponse` | — | internal (helper facade) |
| `AsyncJobStore.get(request: AsyncJobsGetRequest) -> AsyncJobsGetResponse` | — | internal (helper facade) |
| `AsyncJobStore.handle_id() -> str` | — | internal (helper facade) |
| `AsyncJobStore.launch(request: AsyncJobsLaunchRequest) -> AsyncJobsLaunchResponse` | — | internal (helper facade) |
| `AsyncJobStore.list(request: AsyncJobsListRequest) -> AsyncJobsListResponse` | — | internal (helper facade) |
| `AsyncJobStore.reconcile(request: AsyncJobsReconcileRequest) -> AsyncJobsReconcileResponse` | — | internal (helper facade) |
| `AsyncJobStore.release_claim(request: AsyncJobsReleaseRequest) -> AsyncJobsReleaseResponse` | — | internal (helper facade) |
| `AsyncJobStore.renew(request: AsyncJobsRenewRequest) -> AsyncJobsRenewResponse` | — | internal (helper facade) |
| `AsyncJobStore.tool_action(request: AsyncJobsToolActionRequest) -> AsyncJobsToolActionResponse` | — | internal (helper facade) |
| `AsyncJobStore.update(request: AsyncJobsUpdateRequest) -> AsyncJobsUpdateResponse` | — | internal (helper facade) |
| `AsyncJobStore.update_claimed(request: AsyncJobsUpdateClaimedRequest) -> AsyncJobsUpdateClaimedResponse` | — | internal (helper facade) |

### `BM25Index` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `BM25Index.create(client: IshClient, request: Bm25CreateRequest) -> BM25Index` | — | internal (helper facade) |
| `BM25Index.attach(client: IshClient, handle: str) -> BM25Index` | — | internal (helper facade) |
| `BM25Index.add_document(request: Bm25AddRequest) -> Bm25AddResponse` | — | internal (helper facade) |
| `BM25Index.close() -> None` | — | internal (helper facade) |
| `BM25Index.handle_id() -> str` | — | internal (helper facade) |
| `BM25Index.num_docs(request: Bm25NumDocsRequest) -> Bm25NumDocsResponse` | — | internal (helper facade) |
| `BM25Index.search(request: Bm25SearchRequest) -> Bm25SearchResponse` | — | internal (helper facade) |
| `BM25Index.tokenize(request: Bm25TokenizeRequest) -> Bm25TokenizeResponse` | — | internal (helper facade) |

### `BlobTable`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `BlobTable.create(client: IshClient, request: DataBlobCreateRequest) -> BlobTable` | `BlobTable(**options: Unpack[types._DataBlobCreateRequestOptions])` | See the 0.2.0 signature
| `BlobTable.attach(client: IshClient, handle: str) -> BlobTable` | — | removed: objects are passed, never handles (rule 19) |
| `BlobTable.cache_stats(request: DataBlobCacheStatsRequest) -> DataBlobCacheStatsResponse` | — | internal |
| `BlobTable.clear(request: DataBlobClearRequest) -> None` | — | internal |
| `BlobTable.clear_cache(request: DataBlobClearCacheRequest) -> None` | — | internal |
| `BlobTable.close() -> None` | `BlobTable.close() -> None` | unchanged |
| `BlobTable.contains(request: DataBlobContainsRequest) -> DataBlobContainsResponse` | `BlobTable.has(reference: str, /) -> bool` | renamed (review, 6.9), 1 positional, bare result |
| `BlobTable.delete(request: DataBlobDeleteRequest) -> DataBlobDeleteResponse` | `BlobTable.delete(reference: str, /) -> bool` | See the 0.2.0 signature
| `BlobTable.get(request: DataBlobGetRequest) -> DataBlobGetResponse` | `BlobTable.get(reference: str, /) -> types.DataBlobGetResponse` | See the 0.2.0 signature
| `BlobTable.get_path(request: DataBlobPathRequest) -> DataBlobPathResponse` | `BlobTable.path(reference: str, /) -> str` | renamed (no `get_`), 1 positional, bare result |
| `BlobTable.handle_id() -> str` | — | removed: plumbing |
| `BlobTable.len(request: DataBlobLenRequest) -> DataBlobLenResponse` | `BlobTable.count() -> int` | renamed, bare `int` like `ObjectTable.count` |
| `BlobTable.metadata(request: DataBlobMetadataRequest) -> DataBlobMetadataResponse` | `BlobTable.metadata(reference: str, /) -> types.BlobMetadata \| None` | See the 0.2.0 signature
| `BlobTable.purge(request: DataBlobPurgeRequest) -> None` | `BlobTable.clear() -> None` | renamed (review, 6.9), no request object |
| `BlobTable.store(request: DataBlobStoreRequest) -> DataBlobStoreResponse` | `BlobTable.store(text: str, /, **options: Unpack[types._DataBlobStoreRequestOptions]) -> types.DataBlobStoreResponse` | See the 0.2.0 signature

### `BoundedMailbox` → `Mailbox`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `BoundedMailbox.create(client: IshClient, request: EventsMailboxCreateRequest) -> BoundedMailbox` | `Mailbox(**options: Unpack[types._EventsMailboxCreateRequestOptions])` | See the 0.2.0 signature
| `BoundedMailbox.attach(client: IshClient, handle: str) -> BoundedMailbox` | — | removed: objects are passed, never handles (rule 19) |
| `BoundedMailbox.close() -> None` | `Mailbox.close() -> None` | See the 0.2.0 signature
| `BoundedMailbox.drain_delivery_gaps(request: EventsMailboxDeliveryGapsRequest) -> EventsMailboxDeliveryGapsResponse` | `Mailbox.drain_delivery_gaps() -> list[types.DeliveryGap]` | See the 0.2.0 signature
| `BoundedMailbox.handle_id() -> str` | — | removed: plumbing |
| `BoundedMailbox.pop(request: EventsMailboxPopRequest) -> EventsMailboxPopResponse` | `Mailbox.pop() -> types.MailboxMessage \| None` | See the 0.2.0 signature
| `BoundedMailbox.send(request: EventsMailboxSendRequest) -> EventsMailboxSendResponse` | `Mailbox.send(topic: str, payload: Any, /, **options: Unpack[types._EventsMailboxSendRequestOptions]) -> int` | See the 0.2.0 signature
| `BoundedMailbox.static_telemetry_tags(request: EventsMailboxTelemetryTagsRequest) -> EventsMailboxTelemetryTagsResponse` | — | internal |
| `BoundedMailbox.stats(request: EventsMailboxStatsRequest) -> EventsMailboxStatsResponse` | `Mailbox.stats() -> types.EventsMailboxStatsResponse` | See the 0.2.0 signature

### `CodeEvaluator`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `CodeEvaluator.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `CodeEvaluator.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | — | removed: `Agent(sandbox=…)` gives the agent code evaluation |
| `CodeEvaluator.close() -> None` | — | removed: a static class holds nothing to close |
| `CodeEvaluator.eval_code(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | `CodeEvaluator.eval(code: str, /) -> str` | renamed (rule 24), 1 positional, static, bare result |
| `CodeEvaluator.handle_id() -> str` | — | removed: plumbing |

### `ContextCompactor` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ContextCompactor.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `ContextCompactor.close() -> None` | — | internal (helper facade) |
| `ContextCompactor.compact(request: ContextCompactMessagesRequest) -> Any` | — | internal (helper facade) |
| `ContextCompactor.handle_id() -> str` | — | internal (helper facade) |

### `ContextOffloader` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ContextOffloader.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `ContextOffloader.close() -> None` | — | internal (helper facade) |
| `ContextOffloader.handle_id() -> str` | — | internal (helper facade) |
| `ContextOffloader.offload(request: ContextOffloadOutputRequest) -> ContextOffloadOutputResponse` | — | internal (helper facade) |

### `ContextStore` → `Context`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ContextStore.create(client: IshClient, request: ContextCreateRequest) -> ContextStore` | `Context(**options: Unpack[types._ContextCreateRequestOptions])` | See the 0.2.0 signature
| `ContextStore.attach(client: IshClient, handle: str) -> ContextStore` | — | removed: objects are passed, never handles (rule 19) |
| `ContextStore.agent_tools(request: ContextAgentToolsRequest) -> ContextAgentToolsResponse` | `Agent(context=context)` | internal: pass the object to `Agent` |
| `ContextStore.append(request: ContextAppendRequest) -> ContextAppendResponse` | `Context.append(key: str, content: str, /, **options: Unpack[types._ContextAppendRequestOptions]) -> int` | See the 0.2.0 signature
| `ContextStore.blackboard_action(request: ContextBlackboardActionRequest) -> ContextBlackboardActionResponse` | — | internal |
| `ContextStore.check_storage_path(request: ContextCheckStoragePathRequest) -> ContextCheckStoragePathResponse` | `Context.check_storage_path(filename: str, /, **options: Unpack[types._ContextCheckStoragePathRequestOptions]) -> str` | See the 0.2.0 signature
| `ContextStore.clear(request: ContextClearRequest) -> None` | `Context.clear() -> None` | See the 0.2.0 signature
| `ContextStore.close() -> None` | `Context.close() -> None` | See the 0.2.0 signature
| `ContextStore.compare_document(request: ContextDocumentCompareRequest) -> ContextDocumentCompareResponse` | `Context.compare_document(key: str, queries: list[types.DocumentQuery], /, **options: Unpack[types._ContextDocumentCompareRequestOptions]) -> str` | See the 0.2.0 signature
| `ContextStore.delete(request: ContextDeleteRequest) -> ContextDeleteResponse` | `Context.delete(key: str, /, **options: Unpack[types._ContextDeleteRequestOptions]) -> types.ContextDeleteResponse` | See the 0.2.0 signature
| `ContextStore.document_stats(request: ContextDocumentStatsRequest) -> ContextDocumentStatsResponse` | `Context.document_stats(key: str, /) -> types.ContextDocumentStatsResponse` | See the 0.2.0 signature
| `ContextStore.get(request: ContextGetRequest) -> ContextGetResponse` | `Context.get(key: str, /) -> types.ContextEntry \| None` | See the 0.2.0 signature
| `ContextStore.grep(request: ContextGrepRequest) -> ContextGrepResponse` | `Context.grep(key: str, pattern: str, /, **options: Unpack[types._ContextGrepRequestOptions]) -> list[types.GrepMatch]` | See the 0.2.0 signature
| `ContextStore.handle_id() -> str` | — | removed: plumbing |
| `ContextStore.has(request: ContextHasRequest) -> ContextHasResponse` | `Context.has(key: str, /) -> bool` | See the 0.2.0 signature
| `ContextStore.inspect_document(request: ContextDocumentInspectRequest) -> ContextDocumentInspectResponse` | `Context.inspect_document(key: str, /) -> str` | See the 0.2.0 signature
| `ContextStore.list(request: ContextListRequest) -> ContextListResponse` | `Context.list() -> list[types.ContextEntry]` | See the 0.2.0 signature
| `ContextStore.list_formatted(request: ContextListFormattedRequest) -> ContextListFormattedResponse` | `Context.list_text() -> str` | renamed (`_text` / no `to_`), no request object, bare result |
| `ContextStore.list_sections(request: ContextSectionsRequest) -> ContextSectionsResponse` | `Context.sections(key: str, /) -> str` | no `list_` before a noun |
| `ContextStore.patch(request: ContextPatchRequest) -> ContextPatchResponse` | `Context.patch(key: str, path: str, content: Any, /, **options: Unpack[types._ContextPatchRequestOptions]) -> int` | See the 0.2.0 signature
| `ContextStore.project(request: ContextProjectRequest) -> ContextProjectResponse` | `Context.project(key: str, path: str, /) -> str` | See the 0.2.0 signature
| `ContextStore.prompt(request: ContextPromptRequest) -> ContextPromptResponse` | `Context.prompt_text(**options: Unpack[types._ContextPromptRequestOptions]) -> str` | renamed (review, 6.9), no request object, bare result |
| `ContextStore.read_bytes(request: ContextReadBytesRequest) -> ContextReadBytesResponse` | `Context.read_bytes(key: str, /, **options: Unpack[types._ContextReadBytesRequestOptions]) -> types.ByteSlice \| None` | See the 0.2.0 signature
| `ContextStore.read_document(request: ContextDocumentReadRequest) -> ContextDocumentReadResponse` | `Context.read_document(key: str, /, **options: Unpack[types._ContextDocumentReadRequestOptions]) -> str` | See the 0.2.0 signature
| `ContextStore.read_file(request: ContextFileReadRequest) -> ContextFileReadResponse` | `Context.read_file(filename: str, /, **options: Unpack[types._ContextFileReadRequestOptions]) -> types.ContextFileReadResponse` | See the 0.2.0 signature
| `ContextStore.read_formatted_slice(request: ContextReadFormattedRequest) -> ContextReadFormattedResponse` | `Context.read_text(key: str, /, **options: Unpack[types._ContextReadFormattedRequestOptions]) -> str` | renamed (`_text` / no `to_`), 1 positional, bare result |
| `ContextStore.read_lines(request: ContextReadLinesRequest) -> ContextReadLinesResponse` | `Context.read_lines(key: str, /, **options: Unpack[types._ContextReadLinesRequestOptions]) -> types.LineSlice \| None` | See the 0.2.0 signature
| `ContextStore.replace_lines(request: ContextReplaceLinesRequest) -> ContextReplaceLinesResponse` | `Context.replace_lines(key: str, replacement: str, /, **options: Unpack[types._ContextReplaceLinesRequestOptions]) -> int` | See the 0.2.0 signature
| `ContextStore.search_document(request: ContextDocumentSearchRequest) -> ContextDocumentSearchResponse` | `Context.search_document(key: str, query: str, /, **options: Unpack[types._ContextDocumentSearchRequestOptions]) -> str` | See the 0.2.0 signature
| `ContextStore.search_formatted(request: ContextSearchFormattedRequest) -> ContextSearchFormattedResponse` | `Context.search_text(key: str, query: str, /, **options: Unpack[types._ContextSearchFormattedRequestOptions]) -> str` | renamed (`_text` / no `to_`), 2 positional, bare result |
| `ContextStore.section(request: ContextSectionRequest) -> ContextSectionResponse` | `Context.section(key: str, /, **options: Unpack[types._ContextSectionRequestOptions]) -> str` | See the 0.2.0 signature
| `ContextStore.set(request: ContextSetRequest) -> ContextSetResponse` | `Context.set(key: str, value: Any, /, **options: Unpack[types._ContextSetRequestOptions]) -> types.ContextSetResponse` | See the 0.2.0 signature
| `ContextStore.storage_directory() -> str \| None` | `Context.storage_directory() -> str \| None` | See the 0.2.0 signature
| `ContextStore.tool_action(request: ContextToolActionRequest) -> ContextToolActionResponse` | — | internal |
| `ContextStore.write_file(request: ContextFileWriteRequest) -> ContextFileWriteResponse` | `Context.write_file(filename: str, content: str, /, **options: Unpack[types._ContextFileWriteRequestOptions]) -> types.ContextFileWriteResponse` | See the 0.2.0 signature

### `ControlPlaneServer`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ControlPlaneServer.create(client: IshClient, request: ControlPlaneStartRequest) -> ControlPlaneServer` | `ControlPlaneServer(**options: Unpack[types._ControlPlaneStartRequestOptions])` | See the 0.2.0 signature
| `ControlPlaneServer.attach(client: IshClient, handle: str) -> ControlPlaneServer` | — | removed: objects are passed, never handles (rule 19) |
| `ControlPlaneServer.address() -> str \| None` | — | internal |
| `ControlPlaneServer.admin_api_key() -> str \| None` | — | internal |
| `ControlPlaneServer.close() -> None` | `ControlPlaneServer.close() -> None` | unchanged |
| `ControlPlaneServer.database_path() -> str \| None` | — | internal |
| `ControlPlaneServer.handle_id() -> str` | — | removed: plumbing |
| `ControlPlaneServer.host() -> str \| None` | — | internal |
| `ControlPlaneServer.port() -> int \| None` | — | internal |
| `ControlPlaneServer.status(request: ControlPlaneStatusRequest) -> ControlPlaneStatus` | `ControlPlaneServer.status() -> types.ControlPlaneStatus` | See the 0.2.0 signature
| `ControlPlaneServer.stop(request: ControlPlaneStopRequest) -> ControlPlaneStopResult` | `ControlPlaneServer.stop(**options: Unpack[types._ControlPlaneStopRequestOptions]) -> types.ControlPlaneStopResult` | See the 0.2.0 signature
| `ControlPlaneServer.url() -> str \| None` | — | internal |
| `ControlPlaneServer.workspace() -> str \| None` | — | internal |

### `CycleDetector`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `CycleDetector.create(client: IshClient, request: CycleDetectorCreateRequest) -> CycleDetector` | `CycleDetector(**options: Unpack[types._CycleDetectorCreateRequestOptions])` | See the 0.2.0 signature
| `CycleDetector.attach(client: IshClient, handle: str) -> CycleDetector` | — | removed: objects are passed, never handles (rule 19) |
| `CycleDetector.before_tool(request: CycleDetectorBeforeToolRequest) -> CycleDetectorBeforeToolResponse` | `CycleDetector.before_tool(tool_name: str, payload: Any, /, **options: Unpack[types._CycleDetectorBeforeToolRequestOptions]) -> types.CycleDetectorBeforeToolResponse` | See the 0.2.0 signature
| `CycleDetector.close() -> None` | `CycleDetector.close() -> None` | unchanged |
| `CycleDetector.handle_id() -> str` | — | removed: plumbing |
| `CycleDetector.history(request: CycleDetectorHistoryRequest) -> CycleDetectorHistoryResponse` | `CycleDetector.history() -> list[types.CycleRecord]` | See the 0.2.0 signature
| `CycleDetector.record(request: CycleDetectorRecordRequest) -> CycleDetectorRecordResponse` | — | internal |
| `CycleDetector.record_event(request: CycleDetectorRecordEventRequest) -> CycleDetectorRecordEventResponse` | `CycleDetector.record(tool_name: str, /, **options: Unpack[types._CycleDetectorRecordRequestOptions]) -> types.CycleDetectorRecordResponse` | renamed (review, 6.9), 1 positional |

### `DataPlanePolicy` → `DataPolicy`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `DataPlanePolicy.create(client: IshClient, request: DataPolicyCreateRequest) -> DataPlanePolicy` | `DataPolicy(**options: Unpack[types._DataPolicyCreateRequestOptions])` | See the 0.2.0 signature
| `DataPlanePolicy.attach(client: IshClient, handle: str) -> DataPlanePolicy` | — | removed: objects are passed, never handles (rule 19) |
| `DataPlanePolicy.check(request: DataPolicyCheckRequest) -> DataPolicyCheckResponse` | — | merged: `DataPolicy.check(source_tool, target_tool, engine=None, …)` |
| `DataPlanePolicy.check_with_engine(request: DataPolicyEngineCheckRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineCheckResponse` | `DataPolicy.check(source_tool: str, target_tool: str, /, *, engine: Callable \| None=None, cancellation: Cancellation \| None=None, **options: Unpack[types._DataPolicyEngineCheckRequestOptions]) -> types.DataPolicyEngineCheckResponse` | merged, functions, no wrappers, required by audit, 2 positional |
| `DataPlanePolicy.close() -> None` | `DataPolicy.close() -> None` | See the 0.2.0 signature
| `DataPlanePolicy.describe(request: DataPolicyDescribeRequest) -> DataPolicyDescribeResponse` | `DataPolicy.describe() -> types.DataPolicyDescribeResponse` | See the 0.2.0 signature
| `DataPlanePolicy.handle_id() -> str` | — | removed: plumbing |
| `DataPlanePolicy.normalize_callback_result(request: DataPolicyNormalizeCallbackResultRequest) -> PolicyDecision` | — | internal |
| `DataPlanePolicy.payload_length(request: DataPolicyPayloadLengthRequest) -> DataPolicyPayloadLengthResponse` | `DataPolicy.payload_length(payload: str, /) -> int` | See the 0.2.0 signature
| `DataPlanePolicy.sanitize(request: DataPolicySanitizeRequest) -> DataPolicySanitizeResponse` | — | merged: `DataPolicy.sanitize(payload, engine=None, …)` |
| `DataPlanePolicy.sanitize_nested(request: DataPolicySanitizeNestedRequest) -> DataPolicySanitizeNestedResponse` | `DataPolicy.sanitize_nested(value: Any, /, **options: Unpack[types._DataPolicySanitizeNestedRequestOptions]) -> Any` | See the 0.2.0 signature
| `DataPlanePolicy.sanitize_with_engine(request: DataPolicyEngineSanitizeRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineSanitizeResponse` | `DataPolicy.sanitize(payload: str, /, *, engine: Callable \| None=None, cancellation: Cancellation \| None=None, **options: Unpack[types._DataPolicyEngineSanitizeRequestOptions]) -> str` | merged, functions, no wrappers, required by audit, 1 positional, bare result |
| `DataPlanePolicy.unmask_with_engine(request: DataPolicyEngineUnmaskRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineUnmaskResponse` | `DataPolicy.unmask(masker: SecretMasker, /, *, engine: Callable \| None=None, cancellation: Cancellation \| None=None, **options: Unpack[types._DataPolicyEngineUnmaskRequestOptions]) -> Any` | merged, functions, no wrappers, 1 positional, bare result |
| `DataPlanePolicy.with_engine(engine: ToolHandler) -> DataPlanePolicy` | — | removed: pass `engine=` to the method |

### `DecisionsClient` → `Decisions`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `DecisionsClient.__init__(client: IshClient, options: DecisionsClientOptions) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `DecisionsClient.close() -> None` | — | removed: a static class holds nothing to close |
| `DecisionsClient.decide(request: ModelDecideRequest) -> ModelDecideResponse` | `Decisions.decide(text: str, questions: list[types.DecisionQuestion], /, **options: Unpack[types._ModelDecideRequestOptions]) -> types.ModelDecideResponse` | See the 0.2.0 signature
| `DecisionsClient.handle_id() -> str` | — | removed: plumbing |

### `DocumentIndex`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `DocumentIndex.create(client: IshClient, request: DocumentIndexCreateRequest) -> DocumentIndex` | `DocumentIndex(source: str, /, **options: Unpack[types._DocumentIndexCreateRequestOptions])` | See the 0.2.0 signature
| `DocumentIndex.attach(client: IshClient, handle: str) -> DocumentIndex` | — | removed: objects are passed, never handles (rule 19) |
| `DocumentIndex.close() -> None` | `DocumentIndex.close() -> None` | unchanged |
| `DocumentIndex.compare(request: DocumentIndexCompareRequest) -> DocumentIndexCompareResponse` | `DocumentIndex.compare(queries: list[types.DocumentQuery], /, **options: Unpack[types._DocumentIndexCompareRequestOptions]) -> str` | See the 0.2.0 signature
| `DocumentIndex.handle_id() -> str` | — | removed: plumbing |
| `DocumentIndex.inspect(request: DocumentIndexInspectRequest) -> DocumentIndexInspectResponse` | `DocumentIndex.inspect() -> str` | See the 0.2.0 signature
| `DocumentIndex.read(request: DocumentIndexReadRequest) -> DocumentIndexReadResponse` | `DocumentIndex.read(**options: Unpack[types._DocumentIndexReadRequestOptions]) -> str` | See the 0.2.0 signature
| `DocumentIndex.search(request: DocumentIndexSearchRequest) -> DocumentIndexSearchResponse` | `DocumentIndex.search(query: str, /, **options: Unpack[types._DocumentIndexSearchRequestOptions]) -> str` | See the 0.2.0 signature
| `DocumentIndex.stats(request: DocumentIndexStatsRequest) -> DocumentIndexStatsResponse` | `DocumentIndex.stats() -> types.DocumentIndexStatsResponse` | See the 0.2.0 signature

### `DurableMailbox` → `Mailbox`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `DurableMailbox.create(client: IshClient, request: EventsDurableMailboxOpenRequest) -> DurableMailbox` | — | merged: `Mailbox(path=…)` |
| `DurableMailbox.attach(client: IshClient, handle: str) -> DurableMailbox` | — | removed: objects are passed, never handles (rule 19) |
| `DurableMailbox.ack(request: EventsDurableMailboxAckRequest) -> EventsDurableMailboxAckResponse` | `Mailbox.ack(seq: int, lease_token: str, /) -> bool` | See the 0.2.0 signature
| `DurableMailbox.claim(request: EventsDurableMailboxClaimRequest) -> EventsDurableMailboxClaimResponse` | `Mailbox.claim(**options: Unpack[types._EventsDurableMailboxClaimRequestOptions]) -> types.MailboxClaim \| None` | See the 0.2.0 signature
| `DurableMailbox.close() -> None` | — | merged: `Mailbox.close` |
| `DurableMailbox.handle_id() -> str` | — | removed: plumbing |
| `DurableMailbox.pop(request: EventsDurableMailboxPopRequest) -> EventsDurableMailboxPopResponse` | — | merged: `Mailbox.pop` |
| `DurableMailbox.send(request: EventsDurableMailboxSendRequest) -> EventsDurableMailboxSendResponse` | — | merged: `Mailbox.send` |
| `DurableMailbox.stats(request: EventsDurableMailboxStatsRequest) -> EventsDurableMailboxStatsResponse` | — | merged: `Mailbox.stats` (one stats type) |

### `DurableWorkflow` → `Workflow`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `DurableWorkflow.create(client: IshClient, request: PersistenceCreateRequest, options: DurableWorkflowOptions) -> DurableWorkflow` | `Workflow(workflow_id: str, /, **options: Unpack[types._PersistenceCreateRequestWithoutConnectorMethodsScanModeStorageStorageCloseWorkflowAdapterOptions])` | See the 0.2.0 signature
| `DurableWorkflow.borrow(client: IshClient, handle: str, options: DurableWorkflowOptions) -> DurableWorkflow` | — | removed: objects are passed, never handles (rule 19) |
| `DurableWorkflow.approve(request: WorkflowApproveRequest) -> None` | `Workflow.approve(snapshot_id: str, /) -> None` | See the 0.2.0 signature
| `DurableWorkflow.close() -> None` | `Workflow.close() -> None` | See the 0.2.0 signature
| `DurableWorkflow.decide_step(request: WorkflowStepDecisionRequest) -> WorkflowStepDecisionResponse` | `Workflow.decide_step(**options: Unpack[types._WorkflowStepDecisionRequestOptions]) -> types.WorkflowStepDecisionResponse` | See the 0.2.0 signature
| `DurableWorkflow.handle_id() -> str` | — | removed: plumbing |
| `DurableWorkflow.reconcile_claim(request: WorkflowReconcileClaimRequest) -> WorkflowReconcileClaimResponse` | — | internal |
| `DurableWorkflow.reject(request: WorkflowRejectRequest) -> None` | `Workflow.reject(snapshot_id: str, /, **options: Unpack[types._WorkflowRejectRequestOptions]) -> None` | See the 0.2.0 signature
| `DurableWorkflow.retry_policy(request: WorkflowRetryPolicyRequest) -> WorkflowRetryPolicyResponse` | `Workflow.retry_policy(**options: Unpack[types._WorkflowRetryPolicyRequestOptions]) -> types.WorkflowRetryPolicyResponse` | See the 0.2.0 signature
| `DurableWorkflow.run_graph(request: WorkflowGraphRunRequest, handlers: dict[str, ToolHandler], fallback: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> WorkflowGraphRunResponse` | `Workflow.run_graph(graph: Graph, initial_state: Any, /, *, fallback: Callable \| None=None, cancellation: Cancellation \| None=None, **options: Unpack[types._WorkflowGraphRunRequestOptions]) -> types.WorkflowGraphRunResponse` | takes the `Graph` (rule 18); node functions come from the graph |
| `DurableWorkflow.run_host_step(request: WorkflowCallbackStepRunRequest, handler: ToolHandler, cancellation: Cancellation \| None=None) -> WorkflowCallbackStepRunResponse` | `Workflow.run_step(step_name: str, step_key: str, function: Callable, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._WorkflowCallbackStepRunRequestOptions]) -> types.WorkflowCallbackStepRunResponse` | renamed (review, 6.9), functions, no wrappers, 2 positional |
| `DurableWorkflow.run_step(request: WorkflowRunStepRequest, cancellation: Cancellation \| None=None) -> WorkflowRunStepResponse` | — | internal |
| `DurableWorkflow.step_key(request: WorkflowStepKeyRequest) -> WorkflowStepKeyResponse` | `Workflow.step_key(step_name: str, /, **options: Unpack[types._WorkflowStepKeyRequestOptions]) -> str` | See the 0.2.0 signature
| `DurableWorkflow.steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | `Workflow.steps() -> types.PersistenceWorkflowStepsResponse` | See the 0.2.0 signature
| `DurableWorkflow.validate_graph(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | — | removed: `Graph.validate()` (one way) |

### `EvaluationClient` → `Evaluation`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `EvaluationClient.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `EvaluationClient.aggregate(request: EvalAggregateRequest) -> EvalAggregateResponse` | `Evaluation.aggregate(results: list[Any], /) -> types.EvalAggregateResponse` | See the 0.2.0 signature
| `EvaluationClient.aggregate_by_tag(request: EvalAggregateByTagRequest) -> EvalAggregateByTagResponse` | `Evaluation.aggregate_by_tag(artifact: types.EvalArtifact, /) -> types.EvalAggregateByTagResponse` | See the 0.2.0 signature
| `EvaluationClient.assert_case(request: EvalAssertRequest) -> EvalAssertResponse` | `Evaluation.assert_case(content: str, /, **options: Unpack[types._EvalAssertRequestOptions]) -> types.EvalAssertResponse` | See the 0.2.0 signature
| `EvaluationClient.build_suite(request: EvalSuiteRequest) -> EvalSuiteResponse` | `Evaluation.build_suite(cases: list[types.EvalArtifactCase], /, **options: Unpack[types._EvalSuiteRequestOptions]) -> types.EvalSuiteResponse` | See the 0.2.0 signature
| `EvaluationClient.case_id(request: EvalCaseIdRequest) -> EvalCaseIdResponse` | `Evaluation.case_id(text: str, /, **options: Unpack[types._EvalCaseIdRequestOptions]) -> str` | See the 0.2.0 signature
| `EvaluationClient.claim_run(request: EvalRunClaimRequest) -> EvalRunClaimResponse` | — | internal |
| `EvaluationClient.close() -> None` | — | removed: a static class holds nothing to close |
| `EvaluationClient.diff(request: EvalDiffRequest) -> EvalDiffResponse` | `Evaluation.diff(before_cases: list[Any], after_cases: list[Any], /, **options: Unpack[types._EvalDiffRequestOptions]) -> types.EvalDiffResponse` | See the 0.2.0 signature
| `EvaluationClient.evaluate_case(request: EvalCaseRequest) -> EvalCaseResponse` | `Evaluation.evaluate_case(case: Any, agent_result: Any, /, **options: Unpack[types._EvalCaseRequestOptions]) -> types.EvalCaseResponse` | See the 0.2.0 signature
| `EvaluationClient.finish_run(request: EvalRunFinishRequest) -> EvalRunFinishResponse` | `Evaluation.finish_run(cases: list[Any], captures: list[Any], /, **options: Unpack[types._EvalRunFinishRequestWithoutCapturesCasesOptions]) -> types.EvalRunFinishResponse` | static form; `EvalRun.finish()` finishes a prepared run |
| `EvaluationClient.format_scoreboard(request: EvalFormatScoreboardRequest) -> EvalFormatScoreboardResponse` | `Evaluation.scoreboard_text(suite: Any, /) -> str` | renamed (`_text` / no `to_`), 1 positional, static, bare result |
| `EvaluationClient.get_run(request: EvalRunGetRequest) -> EvalRunGetResponse` | `Evaluation.load_run(run_id: str, /, **options: Unpack[types._EvalRunGetRequestOptions]) -> types.EvalArtifact \| None` | renamed (review, 6.9), 1 positional, static, bare result |
| `EvaluationClient.handle_id() -> str` | — | removed: plumbing |
| `EvaluationClient.list_runs(request: EvalRunListRequest) -> EvalRunListResponse` | `Evaluation.runs(**options: Unpack[types._EvalRunListRequestOptions]) -> list[types.EvalRunSummary]` | renamed (review, 6.9), no request object, static, bare result |
| `EvaluationClient.normalize_concurrency(request: EvalNormalizeConcurrencyRequest) -> EvalNormalizeConcurrencyResponse` | — | internal |
| `EvaluationClient.parse_jsonl(request: EvalParseJsonlRequest) -> EvalParseJsonlResponse` | `Evaluation.parse_jsonl(text: str, /) -> list[types.JsonlCase]` | See the 0.2.0 signature
| `EvaluationClient.prepare_run(request: EvalRunPrepareRequest) -> EvalRunPrepareResponse` | `Evaluation.prepare_run(cases: list[types.EvalCase], /, **options: Unpack[types._EvalRunPrepareRequestOptions]) -> EvalRun` | static; returns an `EvalRun` object (rule 18) |
| `EvaluationClient.quality_gate(request: EvalQualityGateRequest) -> EvalQualityGateResponse` | `Evaluation.quality_gate(artifact: types.EvalArtifact, policy: Any, /) -> types.EvalQualityGateResponse` | See the 0.2.0 signature
| `EvaluationClient.record_run_case(request: EvalRunRecordCaseRequest) -> EvalRunRecordCaseResponse` | `EvalRun.record_case(agent_result: Any, /, **options: Unpack[types._EvalRunRecordCaseRequestOptions]) -> types.EvalRunRecordCaseResponse` | moved to `EvalRun` |
| `EvaluationClient.release_run_claim(request: EvalRunReleaseRequest) -> EvalRunReleaseResponse` | — | internal |
| `EvaluationClient.replay_artifact(request: EvalReplayArtifactRequest) -> EvalReplayArtifactResponse` | `Evaluation.replay_artifact(artifact: types.EvalArtifact, /, **options: Unpack[types._EvalReplayArtifactRequestOptions]) -> types.EvalReplayArtifactResponse` | See the 0.2.0 signature
| `EvaluationClient.save_claimed_run(request: EvalRunSaveClaimedRequest) -> EvalRunSaveClaimedResponse` | — | internal |
| `EvaluationClient.save_run(request: EvalRunSaveRequest) -> EvalRunSaveResponse` | `Evaluation.save_run(run_id: str, artifact: types.EvalArtifact, /, **options: Unpack[types._EvalRunSaveRequestOptions]) -> types.EvalRunSaveResponse` | See the 0.2.0 signature
| `EvaluationClient.validate_cases(request: EvalValidateCasesRequest) -> EvalValidateCasesResponse` | `Evaluation.validate_cases(cases: list[Any], /) -> list[types.EvalArtifactCase]` | See the 0.2.0 signature

### `EventBus`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `EventBus.create(client: IshClient, request: EventsCreateRequest) -> EventBus` | `EventBus(**options: Unpack[types._EventsCreateRequestOptions])` | See the 0.2.0 signature
| `EventBus.attach(client: IshClient, handle: str) -> EventBus` | — | removed: objects are passed, never handles (rule 19) |
| `EventBus.agent_tools(request: EventsAgentToolsRequest) -> EventsAgentToolsResponse` | `Agent(event_bus=event_bus)` | internal: pass the object to `Agent` |
| `EventBus.callback_plan(request: EventsCallbackPlanRequest) -> EventsCallbackPlanResponse` | `EventBus.callback_plan(topic: str, /) -> list[types.CallbackPlan]` | See the 0.2.0 signature
| `EventBus.clear_delivery_failures(request: EventsClearFailuresRequest) -> None` | — | internal |
| `EventBus.clear_history(request: EventsClearHistoryRequest) -> None` | `EventBus.clear_history() -> None` | See the 0.2.0 signature
| `EventBus.close() -> None` | `EventBus.close() -> None` | unchanged |
| `EventBus.delivery_failures(request: EventsFailuresRequest) -> EventsFailuresResponse` | — | internal |
| `EventBus.handle_id() -> str` | — | removed: plumbing |
| `EventBus.history(request: EventsHistoryRequest) -> EventsHistoryResponse` | `EventBus.history() -> list[types.BusEvent]` | See the 0.2.0 signature
| `EventBus.inbox(request: EventsInboxRequest) -> EventsInboxResponse` | `EventBus.inbox(agent: str, /, **options: Unpack[types._EventsInboxRequestOptions]) -> list[types.BusEvent]` | See the 0.2.0 signature
| `EventBus.matches_topic(request: EventsMatchesTopicRequest) -> EventsMatchesTopicResponse` | `EventBus.matches_topic(topic: str, pattern: str, /) -> bool` | See the 0.2.0 signature
| `EventBus.poll(request: EventsPollRequest, cancellation: Cancellation \| None=None) -> EventsPollResponse` | `EventBus.poll(subscription: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._EventsPollRequestOptions]) -> types.EventsPollResponse` | See the 0.2.0 signature
| `EventBus.publish(request: EventsPublishRequest) -> EventsPublishResponse` | `EventBus.publish(topic: str, payload: Any, /, **options: Unpack[types._EventsPublishRequestOptions]) -> types.EventsPublishResponse` | See the 0.2.0 signature
| `EventBus.publish_batch(request: EventsPublishBatchRequest) -> EventsPublishBatchResponse` | `EventBus.publish_batch(events: list[types.EventDraft], /, **options: Unpack[types._EventsPublishBatchRequestOptions]) -> types.EventsPublishBatchResponse` | See the 0.2.0 signature
| `EventBus.record_callback_failure(request: EventsCallbackFailureRequest) -> None` | — | internal |
| `EventBus.record_failure(request: EventsRecordFailureRequest) -> None` | — | internal |
| `EventBus.register_callback(request: EventsCallbackRegisterRequest) -> EventsCallbackRegisterResponse` | `EventBus.register_callback(callback_id: str, /, **options: Unpack[types._EventsCallbackRegisterRequestOptions]) -> str` | See the 0.2.0 signature
| `EventBus.run_tool(request: EventsToolActionRequest) -> EventsToolActionResponse` | — | internal |
| `EventBus.subscribe(request: EventsSubscribeRequest) -> EventsSubscribeResponse` | `EventBus.subscribe(pattern: str, /) -> str` | See the 0.2.0 signature
| `EventBus.topic_grammar() -> TopicGrammar \| None` | `EventBus.topic_grammar() -> types.TopicGrammar \| None` | unchanged |
| `EventBus.unregister_callback(request: EventsCallbackUnregisterRequest) -> EventsCallbackUnregisterResponse` | `EventBus.unregister_callback(registration_id: str, /) -> bool` | See the 0.2.0 signature
| `EventBus.unsubscribe(request: EventsUnsubscribeRequest) -> EventsUnsubscribeResponse` | `EventBus.unsubscribe(subscription: str, /) -> bool` | See the 0.2.0 signature

### `GuardrailChecker` → `Guardrail`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `GuardrailChecker.create(client: IshClient, request: GuardrailCreateRequest) -> GuardrailChecker` | `Guardrail(**options: Unpack[types._GuardrailCreateRequestOptions])` | See the 0.2.0 signature
| `GuardrailChecker.attach(client: IshClient, handle: str) -> GuardrailChecker` | — | removed: objects are passed, never handles (rule 19) |
| `GuardrailChecker.check(request: GuardrailCheckRequest) -> GuardrailCheckResponse` | `Guardrail.check(payload: str, /) -> types.GuardrailViolation \| None` | See the 0.2.0 signature
| `GuardrailChecker.check_all(request: GuardrailCheckAllRequest) -> GuardrailCheckAllResponse` | `Guardrail.check_all(guardrails: list[Guardrail], command: str, /, **options: Unpack[types._GuardrailCheckAllRequestOptions]) -> types.StageViolation \| None` | static; objects, not handles (rule 18) |
| `GuardrailChecker.close() -> None` | `Guardrail.close() -> None` | See the 0.2.0 signature
| `GuardrailChecker.handle_id() -> str` | — | removed: plumbing |

### `HttpServerPolicy` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `HttpServerPolicy.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `HttpServerPolicy.close() -> None` | — | internal (helper facade) |
| `HttpServerPolicy.configure_webhooks(request: ServerConfigureWebhooksRequest) -> ServerConfigureWebhooksResponse` | — | internal (helper facade) |
| `HttpServerPolicy.handle_id() -> str` | — | internal (helper facade) |
| `HttpServerPolicy.json_body(request: ServerJsonBodyRequest) -> ServerJsonBodyResponse` | — | internal (helper facade) |
| `HttpServerPolicy.notify_webhook(request: ServerNotifyWebhookRequest) -> ServerNotifyWebhookResponse` | — | internal (helper facade) |
| `HttpServerPolicy.plan_route(request: ServerRouteRequest) -> HttpRoutePlan` | — | internal (helper facade) |
| `HttpServerPolicy.response_plan(request: ServerResponsePlanRequest) -> ServerResponsePlanResponse` | — | internal (helper facade) |
| `HttpServerPolicy.sse_frame(request: ServerSseFrameRequest) -> ServerSseFrameResponse` | — | internal (helper facade) |
| `HttpServerPolicy.stream_plan(request: ServerStreamPlanRequest) -> ServerStreamPlanResponse` | — | internal (helper facade) |
| `HttpServerPolicy.stream_record(request: ServerStreamRecordRequest) -> ServerStreamRecordResponse` | — | internal (helper facade) |
| `HttpServerPolicy.validate_bind(request: ServerValidateBindRequest) -> ServerValidateBindResponse` | — | internal (helper facade) |
| `HttpServerPolicy.validate_request(request: ServerValidateRequestRequest) -> ServerValidateRequestResponse` | — | internal (helper facade) |

### `McpClient`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `McpClient.create(client: IshClient, request: McpTransportStartRequest) -> McpClient` | `McpClient(**options: Unpack[types._McpTransportStartRequestOptions])` | See the 0.2.0 signature
| `McpClient.attach(client: IshClient, handle: str) -> McpClient` | — | removed: objects are passed, never handles (rule 19) |
| `McpClient.agent_tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | `Agent(mcp_clients=[client])` | internal: pass the object to `Agent` |
| `McpClient.call_tool(request: McpTransportCallToolRequest) -> McpTransportCallToolResponse` | `McpClient.call_tool(name: str, /, **options: Unpack[types._McpTransportCallToolRequestOptions]) -> str` | See the 0.2.0 signature
| `McpClient.close() -> None` | `McpClient.close() -> None` | unchanged |
| `McpClient.get_prompt(request: McpTransportGetPromptRequest) -> McpTransportGetPromptResponse` | `McpClient.prompt(name: str, /, **options: Unpack[types._McpTransportGetPromptRequestOptions]) -> Any` | renamed (no `get_`), 1 positional, bare result |
| `McpClient.handle_id() -> str` | — | removed: plumbing |
| `McpClient.list_prompts(request: McpTransportListPromptsRequest) -> McpTransportListPromptsResponse` | `McpClient.prompts() -> list[Any]` | renamed (review, 6.9), no request object, bare result |
| `McpClient.list_resources(request: McpTransportListResourcesRequest) -> McpTransportListResourcesResponse` | `McpClient.resources() -> list[Any]` | renamed (review, 6.9), no request object, bare result |
| `McpClient.list_tools(request: McpTransportListToolsRequest) -> McpTransportListToolsResponse` | `McpClient.tools() -> list[Any]` | renamed (rule 24), no request object, bare result |
| `McpClient.notify(request: McpTransportNotifyRequest, cancellation: Cancellation \| None=None) -> None` | `McpClient.notify(method: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._McpTransportNotifyRequestOptions]) -> None` | See the 0.2.0 signature
| `McpClient.read_resource(request: McpTransportReadResourceRequest) -> McpTransportReadResourceResponse` | `McpClient.read_resource(uri: str, /) -> Any` | See the 0.2.0 signature
| `McpClient.request(request: McpTransportRequestRequest) -> McpTransportRequestResponse` | `McpClient.request(method: str, /, **options: Unpack[types._McpTransportRequestRequestOptions]) -> Any` | See the 0.2.0 signature
| `McpClient.transport() -> McpTransportKind \| None` | `McpClient.transport() -> types.McpTransportKind \| None` | unchanged |

### `McpServer`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `McpServer.create(client: IshClient, request: McpServerCreateRequest) -> McpServer` | `McpServer(**options: Unpack[types._McpServerCreateRequestOptions])` | See the 0.2.0 signature
| `McpServer.attach(client: IshClient, handle: str) -> McpServer` | — | removed: objects are passed, never handles (rule 19) |
| `McpServer.close() -> None` | `McpServer.close() -> None` | unchanged |
| `McpServer.configure(request: McpServerConfigureRequest) -> None` | `McpServer.configure(**options: Unpack[types._McpServerConfigureRequestOptions]) -> None` | See the 0.2.0 signature
| `McpServer.handle(request: McpServerHandleRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerHandleResponse` | `McpServer.handle(request: Any, tools: list[Tool], /, *, cancellation: Cancellation \| None=None) -> Any \| None` | See the 0.2.0 signature
| `McpServer.handle_id() -> str` | — | removed: plumbing |
| `McpServer.register(request: McpServerRegisterRequest) -> McpServerRegisterResponse` | — | Tools register automatically when passed to `handle` or `serve_stdio` |
| `McpServer.serve_stdio(request: McpServerServeStdioRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerServeStdioResponse` | `McpServer.serve_stdio(tools: list[Tool], /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._McpServerServeStdioRequestOptions]) -> int` | See the 0.2.0 signature

### `McpToolSet` → `McpClient`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `McpToolSet.create(client: IshClient, request: McpTransportStartRequest) -> McpToolSet` | — | merged: `McpClient(…)` |
| `McpToolSet.borrow(client: IshClient, handle: str) -> McpToolSet` | — | removed: objects are passed, never handles (rule 19) |
| `McpToolSet.close() -> None` | — | merged: `McpClient.close` |
| `McpToolSet.handle_id() -> str` | — | removed: plumbing |
| `McpToolSet.tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | — | merged: `McpClient.tools()` |

### `MemoryStore` → `Memory`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `MemoryStore.create(client: IshClient, request: MemoryCreateRequest) -> MemoryStore` | `Memory(**options: Unpack[types._MemoryCreateRequestOptions])` | See the 0.2.0 signature
| `MemoryStore.attach(client: IshClient, handle: str) -> MemoryStore` | — | removed: objects are passed, never handles (rule 19) |
| `MemoryStore.agent_tools(request: MemoryAgentToolsRequest) -> MemoryAgentToolsResponse` | `Agent(memory=memory)` | internal: pass the object to `Agent` |
| `MemoryStore.clear(request: MemoryClearRequest) -> None` | `Memory.clear() -> None` | See the 0.2.0 signature
| `MemoryStore.close() -> None` | `Memory.close() -> None` | See the 0.2.0 signature
| `MemoryStore.get(request: MemoryGetRequest) -> MemoryGetResponse` | `Memory.get(key: str, /, **options: Unpack[types._MemoryGetRequestOptions]) -> str \| None` | See the 0.2.0 signature
| `MemoryStore.get_system_prompt_block(request: MemoryPromptRequest) -> MemoryPromptResponse` | `Memory.prompt_text() -> str` | renamed (`_text` / no `to_`), no request object, bare result |
| `MemoryStore.handle_id() -> str` | — | removed: plumbing |
| `MemoryStore.recall_formatted(request: MemoryRecallRequest) -> MemoryRecallResponse` | `Memory.recall_text(query: str, /, **options: Unpack[types._MemoryRecallRequestOptions]) -> str` | renamed (`_text` / no `to_`), 1 positional, bare result |
| `MemoryStore.search(request: MemorySearchRequest) -> MemorySearchResponse` | `Memory.search(query: str, /, **options: Unpack[types._MemorySearchRequestOptions]) -> types.MemorySearchResponse` | See the 0.2.0 signature
| `MemoryStore.store(request: MemoryStoreRequest) -> None` | `Memory.store(key: str, content: str, /, **options: Unpack[types._MemoryStoreRequestOptions]) -> None` | See the 0.2.0 signature

### `MetricsInterceptor` → `Metrics`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `MetricsInterceptor.create(client: IshClient, request: MetricsCreateRequest) -> MetricsInterceptor` | `Metrics()` | See the 0.2.0 signature
| `MetricsInterceptor.attach(client: IshClient, handle: str) -> MetricsInterceptor` | — | removed: objects are passed, never handles (rule 19) |
| `MetricsInterceptor.close() -> None` | `Metrics.close() -> None` | See the 0.2.0 signature
| `MetricsInterceptor.handle_id() -> str` | — | removed: plumbing |
| `MetricsInterceptor.observer(request: MetricsObserverRequest) -> MetricsObserverResponse` | `Metrics.observer(**options: Unpack[types._MetricsObserverRequestOptions]) -> types.LifecycleObserver` | See the 0.2.0 signature
| `MetricsInterceptor.on_lifecycle(request: MetricsOnLifecycleRequest) -> None` | — | internal |
| `MetricsInterceptor.record_call(request: MetricsRecordCallRequest) -> None` | `Metrics.record_call(entity_type: str, /, **options: Unpack[types._MetricsRecordCallRequestOptions]) -> None` | See the 0.2.0 signature
| `MetricsInterceptor.record_error(request: MetricsRecordErrorRequest) -> None` | `Metrics.record_error() -> None` | See the 0.2.0 signature
| `MetricsInterceptor.snapshot(request: MetricsSnapshotRequest) -> MetricsSnapshotResponse` | `Metrics.snapshot() -> types.MetricsSnapshotResponse` | See the 0.2.0 signature

### `ModelProviders` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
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

### `OTelInterceptor` → `OtelExporter`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `OTelInterceptor.create(client: IshClient, request: OtelExporterCreateRequest) -> OTelInterceptor` | `OtelExporter(**options: Unpack[types._OtelExporterCreateRequestOptions])` | See the 0.2.0 signature
| `OTelInterceptor.attach(client: IshClient, handle: str) -> OTelInterceptor` | — | removed: objects are passed, never handles (rule 19) |
| `OTelInterceptor.close() -> None` | `OtelExporter.close() -> None` | See the 0.2.0 signature
| `OTelInterceptor.describe(request: OtelExporterDescribeRequest) -> OtelExporterDescribeResponse` | `OtelExporter.describe() -> types.OtelExporterDescribeResponse` | See the 0.2.0 signature
| `OTelInterceptor.disabled() -> bool \| None` | `OtelExporter.disabled -> bool \| None` | See the 0.2.0 signature
| `OTelInterceptor.endpoint() -> str \| None` | `OtelExporter.endpoint -> str \| None` | See the 0.2.0 signature
| `OTelInterceptor.export_to_memory() -> bool \| None` | `OtelExporter.export_to_memory -> bool \| None` | See the 0.2.0 signature
| `OTelInterceptor.exported_spans(request: OtelExporterSpansRequest) -> OtelExporterSpansResponse` | `OtelExporter.exported_spans() -> types.OtelExporterSpansResponse` | See the 0.2.0 signature
| `OTelInterceptor.genai() -> bool \| None` | `OtelExporter.genai_enabled() -> bool \| None` | renamed (review, 6.9) |
| `OTelInterceptor.handle_id() -> str` | — | removed: plumbing |
| `OTelInterceptor.observer(request: OtelExporterObserverRequest) -> OtelExporterObserverResponse` | `OtelExporter.observer(**options: Unpack[types._OtelExporterObserverRequestOptions]) -> types.LifecycleObserver` | See the 0.2.0 signature
| `OTelInterceptor.on_lifecycle(request: OtelExporterOnLifecycleRequest) -> None` | — | internal |
| `OTelInterceptor.preset() -> str \| None` | `OtelExporter.preset -> str \| None` | See the 0.2.0 signature
| `OTelInterceptor.service_name() -> str \| None` | `OtelExporter.service_name -> str \| None` | See the 0.2.0 signature
| `OTelInterceptor.trace_export_data() -> str \| None` | `OtelExporter.trace_export_data -> str \| None` | See the 0.2.0 signature

### `ObjectTable`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ObjectTable.create(client: IshClient, request: DataObjectCreateRequest) -> ObjectTable` | `ObjectTable(**options: Unpack[types._DataObjectCreateRequestOptions])` | See the 0.2.0 signature
| `ObjectTable.attach(client: IshClient, handle: str) -> ObjectTable` | — | removed: objects are passed, never handles (rule 19) |
| `ObjectTable.clear(request: DataObjectClearRequest) -> None` | `ObjectTable.clear() -> None` | See the 0.2.0 signature
| `ObjectTable.close() -> None` | `ObjectTable.close() -> None` | unchanged |
| `ObjectTable.contains(request: DataObjectContainsRequest) -> DataObjectContainsResponse` | `ObjectTable.has(reference: str, /) -> bool` | renamed (review, 6.9), 1 positional, bare result |
| `ObjectTable.delete(request: DataObjectDeleteRequest) -> DataObjectDeleteResponse` | `ObjectTable.delete(reference: str, /) -> bool` | See the 0.2.0 signature
| `ObjectTable.get(request: DataObjectGetRequest) -> DataObjectGetResponse` | `ObjectTable.get(reference: str, /) -> types.DataObjectGetResponse` | See the 0.2.0 signature
| `ObjectTable.get_string(request: DataObjectGetStrRequest) -> DataObjectGetStrResponse` | `ObjectTable.text(reference: str, /) -> str \| None` | renamed (review, 6.9), 1 positional, bare result |
| `ObjectTable.handle_id() -> str` | — | removed: plumbing |
| `ObjectTable.len(request: DataObjectLenRequest) -> DataObjectLenResponse` | `ObjectTable.count() -> int` | renamed (review, 6.9), no request object, bare result |
| `ObjectTable.store(request: DataObjectStoreRequest) -> DataObjectStoreResponse` | `ObjectTable.store(text: str, /, **options: Unpack[types._DataObjectStoreRequestOptions]) -> str` | See the 0.2.0 signature

### `PermissionsManager` → `Permissions`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `PermissionsManager.create(client: IshClient, request: PermissionsCreateRequest) -> PermissionsManager` | `Permissions(**options: Unpack[types._PermissionsCreateRequestOptions])` | See the 0.2.0 signature
| `PermissionsManager.attach(client: IshClient, handle: str) -> PermissionsManager` | — | removed: objects are passed, never handles (rule 19) |
| `PermissionsManager.check_file_tool(request: PermissionsCheckFileToolRequest) -> PermissionsCheckFileToolResponse` | — | internal: `check_file_tool` returns the decision |
| `PermissionsManager.check_tool_call(request: PermissionsCheckToolCallRequest) -> PermissionsCheckToolCallResponse` | `Permissions.check_tool_call(tool_name: str, input_payload: Any, /) -> types.PermissionsCheckToolCallResponse` | See the 0.2.0 signature
| `PermissionsManager.close() -> None` | `Permissions.close() -> None` | See the 0.2.0 signature
| `PermissionsManager.describe(request: PermissionsDescribeRequest) -> PermissionsDescribeResponse` | `Permissions.describe() -> types.PermissionsDescribeResponse` | See the 0.2.0 signature
| `PermissionsManager.explain(request: PermissionsCheckRequest) -> PermissionsCheckResponse` | `Permissions.check(path: str, /, **options: Unpack[types._PermissionsCheckRequestOptions]) -> types.PermissionsCheckResponse` | renamed (review, 6.9), required by audit, 1 positional |
| `PermissionsManager.explain_file_tool(request: PermissionsExplainFileToolRequest) -> PermissionsExplainFileToolResponse` | `Permissions.check_file_tool(tool_name: str, path: str, /) -> Any \| None` | renamed: one check per subject, each returns the decision |
| `PermissionsManager.handle_id() -> str` | — | removed: plumbing |

### `PersistenceStore` → `Persistence`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `PersistenceStore.create(client: IshClient, request: PersistenceCreateRequest) -> PersistenceStore` | `Persistence(**options: Unpack[types._PersistenceCreateRequestOptions])` | See the 0.2.0 signature
| `PersistenceStore.attach(client: IshClient, handle: str) -> PersistenceStore` | — | removed: objects are passed, never handles (rule 19) |
| `PersistenceStore.await_durable_ack(request: PersistenceAwaitDurableAckRequest) -> PersistenceAwaitDurableAckResponse` | `Persistence.await_durable_ack(seq: int, /, **options: Unpack[types._PersistenceAwaitDurableAckRequestOptions]) -> types.PersistenceAwaitDurableAckResponse` | See the 0.2.0 signature
| `PersistenceStore.claim_irreversible_intent(request: PersistenceIntentClaimIrreversibleRequest) -> PersistenceIntentClaimIrreversibleResponse` | — | internal |
| `PersistenceStore.claim_resume(request: PersistenceSnapshotClaimResumeRequest) -> PersistenceSnapshotClaimResumeResponse` | — | internal |
| `PersistenceStore.clear_diagnostics(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.close() -> None` | `Persistence.close() -> None` | See the 0.2.0 signature
| `PersistenceStore.commit_latency_samples(request: PersistenceLatencySamplesRequest) -> PersistenceLatencySamplesResponse` | — | internal |
| `PersistenceStore.db_path() -> str \| None` | `Persistence.db_path() -> str \| None` | See the 0.2.0 signature
| `PersistenceStore.diagnostics(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | — | internal |
| `PersistenceStore.finish_resume(request: PersistenceSnapshotFinishResumeRequest) -> PersistenceSnapshotFinishResumeResponse` | — | internal |
| `PersistenceStore.finish_side_effect(request: PersistenceSideEffectFinishRequest) -> None` | `Persistence.finish_side_effect(intent_id: str, /, **options: Unpack[types._PersistenceSideEffectFinishRequestOptions]) -> None` | See the 0.2.0 signature
| `PersistenceStore.finish_trace(request: PersistenceTraceFinishRequest) -> None` | `Persistence.finish_trace(trace_id: str, /, **options: Unpack[types._PersistenceTraceFinishRequestOptions]) -> None` | See the 0.2.0 signature
| `PersistenceStore.flush(request: PersistenceFlushRequest) -> PersistenceFlushResponse` | `Persistence.flush() -> int` | See the 0.2.0 signature
| `PersistenceStore.get_commit_latency_percentiles(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | — | internal |
| `PersistenceStore.get_intent(request: PersistenceIntentGetRequest) -> PersistenceIntentGetResponse` | `Persistence.intent(intent_id: str, /) -> types.StoredSideEffectIntent \| None` | renamed (no `get_`), required by audit, 1 positional, bare result |
| `PersistenceStore.get_intent_by_idempotency_key(request: PersistenceIntentGetByKeyRequest) -> PersistenceIntentGetByKeyResponse` | `Persistence.intent_by_idempotency_key(idempotency_key: str, /) -> types.StoredSideEffectIntent \| None` | renamed (no `get_`), required by audit, 1 positional, bare result |
| `PersistenceStore.get_resume_claim(request: PersistenceSnapshotGetResumeClaimRequest) -> PersistenceSnapshotGetResumeClaimResponse` | — | internal |
| `PersistenceStore.get_ring_buffer_stats(request: PersistenceRingBufferStatsRequest) -> PersistenceRingBufferStatsResponse` | — | internal |
| `PersistenceStore.get_session_messages(request: PersistenceSessionGetMessagesRequest) -> PersistenceSessionGetMessagesResponse` | `Persistence.session_messages(session_id: str, /) -> list[types.StoredMessage]` | renamed (no `get_`), required by audit, 1 positional, bare result |
| `PersistenceStore.get_snapshot(request: PersistenceSnapshotGetRequest) -> PersistenceSnapshotGetResponse` | `Persistence.snapshot(snapshot_id: str, /) -> types.PersistenceSnapshotGetResponse` | renamed (no `get_`), 1 positional |
| `PersistenceStore.get_step(request: PersistenceStepGetRequest) -> PersistenceStepGetResponse` | `Persistence.step(snapshot_id: str, /) -> types.StepRecord \| None` | renamed (no `get_`), required by audit, 1 positional, bare result |
| `PersistenceStore.get_step_result(request: PersistenceStepResultRequest) -> PersistenceStepResultResponse` | `Persistence.step_result(workflow_id: str, step_name: str, /, **options: Unpack[types._PersistenceStepResultRequestOptions]) -> types.StepResultRecord \| None` | renamed (no `get_`), 2 positional, bare result |
| `PersistenceStore.get_workflow_steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | — | internal |
| `PersistenceStore.handle_id() -> str` | — | removed: plumbing |
| `PersistenceStore.list_spans(request: PersistenceSpanListRequest) -> PersistenceSpanListResponse` | `Persistence.spans(trace_id: str, /) -> list[types.Span]` | renamed (review, 6.9), 1 positional, bare result |
| `PersistenceStore.list_spans_by_trace(request: PersistenceSpanListAllRequest) -> PersistenceSpanListAllResponse` | `Persistence.spans_by_trace() -> list[types.TraceSpans]` | renamed (review, 6.9), no request object, bare result |
| `PersistenceStore.list_traces(request: PersistenceTraceListRequest) -> PersistenceTraceListResponse` | `Persistence.traces(**options: Unpack[types._PersistenceTraceListRequestOptions]) -> list[types.TraceSummary]` | renamed (review, 6.9), no request object, bare result |
| `PersistenceStore.list_workflows(request: PersistenceWorkflowListRequest) -> PersistenceWorkflowListResponse` | `Persistence.workflows(**options: Unpack[types._PersistenceWorkflowListRequestOptions]) -> list[types.WorkflowSummary]` | renamed (review, 6.9), no request object, bare result |
| `PersistenceStore.log_span(request: PersistenceSpanLogRequest) -> None` | `Persistence.save_span(span_id: str, trace_id: str, name: str, /, **options: Unpack[types._PersistenceSpanLogRequestOptions]) -> None` | renamed (review, 6.9), 3 positional |
| `PersistenceStore.prepare_side_effect(request: PersistenceSideEffectPrepareRequest) -> PersistenceSideEffectPrepareResponse` | `Persistence.prepare_side_effect(intent: Any, /) -> types.PersistenceSideEffectPrepareResponse` | See the 0.2.0 signature
| `PersistenceStore.reconcile_resume(request: PersistenceSnapshotReconcileResumeRequest) -> PersistenceSnapshotReconcileResumeResponse` | — | internal |
| `PersistenceStore.record_commit_latency(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.record_diagnostic(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.resolve_side_effect_status(request: PersistenceSideEffectResolveStatusRequest) -> PersistenceSideEffectResolveStatusResponse` | — | internal |
| `PersistenceStore.save_intent(request: PersistenceIntentSaveRequest) -> PersistenceIntentSaveResponse` | `Persistence.save_intent(intent: types.SideEffectIntent, /) -> int` | See the 0.2.0 signature
| `PersistenceStore.save_session_message(request: PersistenceSessionSaveMessageRequest) -> None` | `Persistence.save_session_message(session_id: str, /, **options: Unpack[types._PersistenceSessionSaveMessageRequestOptions]) -> None` | See the 0.2.0 signature
| `PersistenceStore.save_snapshot(request: PersistenceSnapshotSaveRequest) -> None` | `Persistence.save_snapshot(snapshot_id: str, payload: Any, /, **options: Unpack[types._PersistenceSnapshotSaveRequestOptions]) -> None` | See the 0.2.0 signature
| `PersistenceStore.save_snapshot_claimed(request: PersistenceSnapshotSaveClaimedRequest) -> PersistenceSnapshotSaveClaimedResponse` | — | internal |
| `PersistenceStore.save_step(request: PersistenceStepSaveRequest) -> PersistenceStepSaveResponse` | `Persistence.save_step(workflow_id: str, step_name: str, /, **options: Unpack[types._PersistenceStepSaveRequestOptions]) -> str` | See the 0.2.0 signature
| `PersistenceStore.set_diagnostic_capacity(request: PersistenceTelemetryRequest) -> None` | — | internal |
| `PersistenceStore.start_trace(request: PersistenceTraceStartRequest) -> None` | `Persistence.start_trace(trace_id: str, /, **options: Unpack[types._PersistenceTraceStartRequestOptions]) -> None` | See the 0.2.0 signature
| `PersistenceStore.update_intent_status(request: PersistenceIntentUpdateRequest) -> PersistenceIntentUpdateResponse` | `Persistence.update_intent_status(intent_id: str, status: types.SideEffectStatus, /, **options: Unpack[types._PersistenceIntentUpdateRequestOptions]) -> int` | See the 0.2.0 signature
| `PersistenceStore.wal_mode(request: PersistenceInfoRequest) -> PersistenceInfoResponse` | `Persistence.journal_mode() -> types.WalMode` | renamed (review, 6.9), no request object, bare result |

### `Plan`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `Plan.create(client: IshClient, request: PlanCreateRequest) -> Plan` | `Plan()` | See the 0.2.0 signature
| `Plan.attach(client: IshClient, handle: str) -> Plan` | — | removed: objects are passed, never handles (rule 19) |
| `Plan.agent_tools(request: PlanAgentToolsRequest) -> PlanAgentToolsResponse` | `Agent(plan=plan)` | internal: pass the object to `Agent` |
| `Plan.close() -> None` | `Plan.close() -> None` | unchanged |
| `Plan.handle_id() -> str` | — | removed: plumbing |
| `Plan.steps(request: PlanStepsRequest) -> PlanStepsResponse` | `Plan.steps() -> list[types.PlanStep]` | See the 0.2.0 signature
| `Plan.to_markdown(request: PlanMarkdownRequest) -> PlanMarkdownResponse` | `Plan.markdown() -> types.PlanMarkdownResponse` | renamed (`_text` / no `to_`), no request object |
| `Plan.update_steps(request: PlanUpdateRequest) -> PlanUpdateResponse` | `Plan.update_steps(steps: list[types.PlanStepUpdate], /) -> str` | See the 0.2.0 signature

### `ProgressiveContext` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ProgressiveContext.borrow(client: IshClient, handle: str, options: ProgressiveContextOptions) -> ProgressiveContext` | — | internal (helper facade) |
| `ProgressiveContext.agent_tools(request: ContextAgentToolsRequest) -> ContextAgentToolsResponse` | — | internal (helper facade) |
| `ProgressiveContext.close() -> None` | — | internal (helper facade) |
| `ProgressiveContext.handle_id() -> str` | — | internal (helper facade) |

### `PromptAssembler` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `PromptAssembler.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `PromptAssembler.assemble(request: PromptAssembleRequest) -> PromptAssembleResponse` | — | internal (helper facade) |
| `PromptAssembler.close() -> None` | — | internal (helper facade) |
| `PromptAssembler.handle_id() -> str` | — | internal (helper facade) |

### `PromptCache` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `PromptCache.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `PromptCache.close() -> None` | — | internal (helper facade) |
| `PromptCache.handle_id() -> str` | — | internal (helper facade) |
| `PromptCache.mark_cacheable_text(request: ModelCacheableTextRequest) -> ModelCacheableTextResponse` | — | internal (helper facade) |

### `RemoteAgent`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `RemoteAgent.__init__(client: IshClient, options: RemoteAgentOptions) -> None` | `RemoteAgent(url: str \| None=None, api_key: str \| None=None, timeout: float \| None=None)` | See the 0.2.0 signature
| `RemoteAgent.close() -> None` | `RemoteAgent.close() -> None` | unchanged |
| `RemoteAgent.handle_id() -> str` | — | removed: plumbing |
| `RemoteAgent.run(request: RemoteAgentRunRequest, cancellation: Cancellation \| None=None) -> RemoteAgentRunResponse` | `RemoteAgent.run(prompt: str, /, *, cancellation: Cancellation \| None=None) -> Any` | See the 0.2.0 signature

### `RunnerCheckpointStore` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `RunnerCheckpointStore.create(client: IshClient, request: PersistenceCreateRequest) -> RunnerCheckpointStore` | — | internal (helper facade) |
| `RunnerCheckpointStore.borrow(client: IshClient, handle: str) -> RunnerCheckpointStore` | — | internal (helper facade) |
| `RunnerCheckpointStore.close() -> None` | — | internal (helper facade) |
| `RunnerCheckpointStore.flush(request: PersistenceFlushRequest) -> None` | — | internal (helper facade) |
| `RunnerCheckpointStore.get(request: RunnerCheckpointGetRequest) -> RunnerCheckpointGetResponse` | — | internal (helper facade) |
| `RunnerCheckpointStore.handle_id() -> str` | — | internal (helper facade) |
| `RunnerCheckpointStore.reconcile(request: RunnerCheckpointReconcileRequest) -> RunnerCheckpointReconcileResponse` | — | internal (helper facade) |

### `RunnerRegisters` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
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

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `Sandbox.create(client: IshClient, request: SandboxCreateRequest) -> Sandbox` | `Sandbox(**options: Unpack[types._SandboxCreateRequestOptions])` | See the 0.2.0 signature
| `Sandbox.attach(client: IshClient, handle: str) -> Sandbox` | — | removed: objects are passed, never handles (rule 19) |
| `Sandbox.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | `Agent(sandbox=sandbox)` | internal: pass the object to `Agent` |
| `Sandbox.assess_profile(request: SandboxAssessRequest) -> SandboxAssessResponse` | `Sandbox.assess_profile(profile: Any, capabilities: Any, /) -> types.SandboxAssessResponse` | See the 0.2.0 signature
| `Sandbox.close() -> None` | `Sandbox.close() -> None` | unchanged |
| `Sandbox.delete(request: SandboxDeleteRequest) -> SandboxDeleteResponse` | `Sandbox.delete(path: str, /, **options: Unpack[types._SandboxDeleteRequestOptions]) -> str` | See the 0.2.0 signature
| `Sandbox.edit_file(request: SandboxEditFileRequest) -> SandboxEditFileResponse` | `Sandbox.edit_file(path: str, target: str, /, **options: Unpack[types._SandboxEditFileRequestOptions]) -> str` | See the 0.2.0 signature
| `Sandbox.evaluate_expression(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | — | internal |
| `Sandbox.execute(request: SandboxExecuteRequest, cancellation: Cancellation \| None=None) -> SandboxExecuteResponse` | `Sandbox.execute(command: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._SandboxExecuteRequestOptions]) -> str` | See the 0.2.0 signature
| `Sandbox.execute_process(request: SandboxProcessExecuteRequest) -> ProcessExecution` | — | internal |
| `Sandbox.format_process_output(request: SandboxProcessFormatRequest) -> SandboxProcessFormatResponse` | `Sandbox.process_output_text(**options: Unpack[types._SandboxProcessFormatRequestOptions]) -> types.SandboxProcessFormatResponse` | renamed (`_text` / no `to_`), no request object |
| `Sandbox.glob(request: SandboxGlobRequest) -> SandboxGlobResponse` | `Sandbox.glob(**options: Unpack[types._SandboxGlobRequestOptions]) -> str` | See the 0.2.0 signature
| `Sandbox.grep(request: SandboxGrepRequest) -> SandboxGrepResponse` | `Sandbox.grep(query: str, /, **options: Unpack[types._SandboxGrepRequestOptions]) -> str` | See the 0.2.0 signature
| `Sandbox.handle_id() -> str` | — | removed: plumbing |
| `Sandbox.kernel_isolation_backend() -> str \| None` | `Sandbox.kernel_isolation_backend() -> str \| None` | unchanged |
| `Sandbox.list(request: SandboxLsRequest) -> SandboxLsResponse` | `Sandbox.list(**options: Unpack[types._SandboxLsRequestOptions]) -> str` | See the 0.2.0 signature
| `Sandbox.process_options(request: SandboxProcessOptionsRequest) -> SandboxProcessOptionsResponse` | `Sandbox.process_options(**options: Unpack[types._SandboxProcessOptionsRequestOptions]) -> types.SandboxProcessOptionsResponse` | See the 0.2.0 signature
| `Sandbox.read_file(request: SandboxReadFileRequest) -> SandboxReadFileResponse` | `Sandbox.read_file(path: str, /, **options: Unpack[types._SandboxReadFileRequestOptions]) -> str` | See the 0.2.0 signature
| `Sandbox.resolve(request: SandboxResolveRequest) -> SandboxResolveResponse` | `Sandbox.resolve(path: str, /) -> str` | See the 0.2.0 signature
| `Sandbox.root_dir() -> str \| None` | `Sandbox.root_dir -> str \| None` | unchanged |
| `Sandbox.run_wasi_module(request: SandboxWasmExecuteRequest) -> SandboxWasmExecuteResponse` | `Sandbox.run_wasi_module(module: bytes, /, **options: Unpack[types._SandboxWasmExecuteRequestOptions]) -> types.SandboxWasmExecuteResponse` | See the 0.2.0 signature
| `Sandbox.write_file(request: SandboxWriteFileRequest) -> SandboxWriteFileResponse` | `Sandbox.write_file(path: str, content: str, /) -> str` | See the 0.2.0 signature

### `Scratchpad`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `Scratchpad.create(client: IshClient, request: ScratchpadCreateRequest) -> Scratchpad` | `Scratchpad(**options: Unpack[types._ScratchpadCreateRequestOptions])` | See the 0.2.0 signature
| `Scratchpad.attach(client: IshClient, handle: str) -> Scratchpad` | — | removed: objects are passed, never handles (rule 19) |
| `Scratchpad.close() -> None` | `Scratchpad.close() -> None` | unchanged |
| `Scratchpad.export(request: ScratchpadExportRequest) -> ScratchpadExportResponse` | `Scratchpad.entries() -> types.ScratchpadExportResponse` | renamed (review, 6.9), no request object |
| `Scratchpad.get(request: ScratchpadGetRequest) -> ScratchpadGetResponse` | `Scratchpad.get(key: str, /) -> types.ScratchpadGetResponse` | See the 0.2.0 signature
| `Scratchpad.handle_id() -> str` | — | removed: plumbing |
| `Scratchpad.merge(request: ScratchpadMergeRequest) -> ScratchpadMergeResponse` | `Scratchpad.merge(entries: Any, /, **options: Unpack[types._ScratchpadMergeRequestOptions]) -> types.ScratchpadMergeResponse` | See the 0.2.0 signature
| `Scratchpad.node_id() -> str \| None` | `Scratchpad.node_id -> str \| None` | unchanged |
| `Scratchpad.normalize_entries(request: ScratchpadNormalizeEntriesRequest) -> ScratchpadNormalizeEntriesResponse` | — | internal |
| `Scratchpad.set(request: ScratchpadSetRequest) -> None` | `Scratchpad.set(key: str, value: Any, /, **options: Unpack[types._ScratchpadSetRequestOptions]) -> None` | See the 0.2.0 signature

### `SecretMasker`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `SecretMasker.create(client: IshClient, request: SecurityMaskerCreateRequest) -> SecretMasker` | `SecretMasker(**options: Unpack[types._SecurityMaskerCreateRequestOptions])` | See the 0.2.0 signature
| `SecretMasker.attach(client: IshClient, handle: str) -> SecretMasker` | — | removed: objects are passed, never handles (rule 19) |
| `SecretMasker.close() -> None` | `SecretMasker.close() -> None` | unchanged |
| `SecretMasker.handle_id() -> str` | — | removed: plumbing |
| `SecretMasker.has_token(request: SecurityMaskerHasRequest) -> SecurityMaskerHasResponse` | `SecretMasker.has_token(token: str, /) -> bool` | See the 0.2.0 signature
| `SecretMasker.info(request: SecurityMaskerInfoRequest) -> SecurityMaskerInfoResponse` | `SecretMasker.info() -> types.SecurityMaskerInfoResponse` | See the 0.2.0 signature
| `SecretMasker.is_valid_token(request: SecurityMaskerValidRequest) -> SecurityMaskerValidResponse` | `SecretMasker.is_valid_token(token: str, /) -> bool` | See the 0.2.0 signature
| `SecretMasker.mask(request: SecurityMaskerMaskRequest) -> SecurityMaskerMaskResponse` | `SecretMasker.mask(text: str, /, **options: Unpack[types._SecurityMaskerMaskRequestOptions]) -> str` | See the 0.2.0 signature
| `SecretMasker.register(request: SecurityMaskerRegisterRequest) -> SecurityMaskerRegisterResponse` | `SecretMasker.register(secret: str, /, **options: Unpack[types._SecurityMaskerRegisterRequestOptions]) -> str` | See the 0.2.0 signature
| `SecretMasker.register_capability(request: SecurityMaskerRegisterCapabilityRequest) -> SecurityMaskerRegisterCapabilityResponse` | `SecretMasker.register_capability(secret: str, /, **options: Unpack[types._SecurityMaskerRegisterCapabilityRequestOptions]) -> str` | See the 0.2.0 signature
| `SecretMasker.resolve_secret_reference(request: SecurityMaskerResolveRequest) -> SecurityMaskerResolveResponse` | `SecretMasker.resolve_reference(token: str, /, **options: Unpack[types._SecurityMaskerResolveRequestOptions]) -> str` | renamed (review, 6.9), required by audit, 1 positional, bare result |
| `SecretMasker.revoke_token(request: SecurityMaskerRevokeRequest) -> SecurityMaskerRevokeResponse` | `SecretMasker.revoke_token(token: str, /) -> bool` | See the 0.2.0 signature
| `SecretMasker.unmask_nested(request: SecurityMaskerUnmaskNestedRequest) -> Any` | `SecretMasker.unmask_nested(value: Any, /, **options: Unpack[types._SecurityMaskerUnmaskNestedRequestOptions]) -> Any` | See the 0.2.0 signature
| `SecretMasker.unmask_nested_host(request: SecurityMaskerUnmaskNestedHostRequest) -> SecurityMaskerUnmaskNestedHostResponse` | — | internal |
| `SecretMasker.unmask_text(request: SecurityMaskerUnmaskRequest) -> SecurityMaskerUnmaskResponse` | `SecretMasker.unmask_text(text: str, /, **options: Unpack[types._SecurityMaskerUnmaskRequestOptions]) -> str` | See the 0.2.0 signature

### `SecurityClient` → `Security`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `SecurityClient.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `SecurityClient.check_domain(request: SecurityCheckDomainRequest) -> SecurityCheckDomainResponse` | `Security.check_domain(url: str, allowed_domains: list[str], /, **options: Unpack[types._SecurityCheckDomainRequestOptions]) -> bool` | See the 0.2.0 signature
| `SecurityClient.close() -> None` | — | removed: a static class holds nothing to close |
| `SecurityClient.find_forged_secret(request: SecurityFindForgedSecretRequest) -> SecurityFindForgedSecretResponse` | `Security.find_forged_secret(value: Any, /, **options: Unpack[types._SecurityFindForgedSecretRequestOptions]) -> str \| None` | See the 0.2.0 signature
| `SecurityClient.handle_id() -> str` | — | removed: plumbing |
| `SecurityClient.sanitize(request: SecuritySanitizeRequest) -> SecuritySanitizeResponse` | `Security.sanitize(payload: str, /, **options: Unpack[types._SecuritySanitizeRequestOptions]) -> str` | See the 0.2.0 signature

### `SkillCatalog` → `Skills`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `SkillCatalog.create(client: IshClient, request: SkillsCreateRequest) -> SkillCatalog` | `Skills()` | See the 0.2.0 signature
| `SkillCatalog.attach(client: IshClient, handle: str) -> SkillCatalog` | — | removed: objects are passed, never handles (rule 19) |
| `SkillCatalog.activate(request: SkillsActivateRequest) -> SkillActivation` | `Skills.activate(name: str, /, **options: Unpack[types._SkillsActivateRequestOptions]) -> types.SkillActivation` | See the 0.2.0 signature
| `SkillCatalog.activate_stateless(request: SkillsActivateStatelessRequest) -> SkillsActivateStatelessResponse` | — | internal: prompt-assembly plumbing |
| `SkillCatalog.activation_transition(request: SkillsActivationTransitionRequest) -> SkillsActivationTransitionResponse` | — | internal: prompt-assembly plumbing |
| `SkillCatalog.active_skills(request: SkillsActiveRequest) -> SkillsActiveResponse` | `Skills.active_skills() -> list[str]` | See the 0.2.0 signature
| `SkillCatalog.add_search_path(request: SkillsAddSearchPathRequest) -> SkillLoadResult` | `Skills.add_search_path(path: str, /) -> types.SkillLoadResult` | See the 0.2.0 signature
| `SkillCatalog.agent_tools(request: SkillsAgentToolsRequest) -> SkillsAgentToolsResponse` | `Agent(skills=skills)` | internal: pass the object to `Agent` |
| `SkillCatalog.attach_prompt(request: SkillsAttachPromptRequest) -> SkillsAttachPromptResponse` | — | internal: prompt-assembly plumbing |
| `SkillCatalog.bind_tool(request: SkillsBindToolRequest) -> SkillsBindToolResponse` | — | internal: prompt-assembly plumbing |
| `SkillCatalog.close() -> None` | `Skills.close() -> None` | See the 0.2.0 signature
| `SkillCatalog.deactivate(request: SkillsDeactivateRequest) -> SkillsDeactivateResponse` | `Skills.deactivate(name: str, /) -> list[str]` | See the 0.2.0 signature
| `SkillCatalog.format_activation(request: SkillsActivationFormatRequest) -> SkillsActivationFormatResponse` | `Skills.activation_text(name: str, content: str, /, **options: Unpack[types._SkillsActivationFormatRequestOptions]) -> types.SkillsActivationFormatResponse` | renamed (`_text` / no `to_`), required by audit, 2 positional |
| `SkillCatalog.get(request: SkillsGetRequest) -> SkillsGetResponse` | `Skills.get(name: str, /, **options: Unpack[types._SkillsGetRequestOptions]) -> types.SkillsGetResponse` | See the 0.2.0 signature
| `SkillCatalog.get_catalog_prompt(request: SkillsPromptRequest) -> SkillsPromptResponse` | `Skills.prompt_text(**options: Unpack[types._SkillsPromptRequestOptions]) -> str` | renamed (`_text` / no `to_`), no request object, bare result |
| `SkillCatalog.handle_id() -> str` | — | removed: plumbing |
| `SkillCatalog.list(request: SkillsListRequest) -> SkillsListResponse` | `Skills.list(**options: Unpack[types._SkillsListRequestOptions]) -> types.SkillsListResponse` | See the 0.2.0 signature
| `SkillCatalog.list_files(request: SkillsListFilesRequest) -> SkillsListFilesResponse` | `Skills.files(skill_dir: str, /, **options: Unpack[types._SkillsListFilesRequestOptions]) -> list[str]` | no `list_` before a noun |
| `SkillCatalog.parse_markdown(request: SkillsParseMarkdownRequest) -> SkillsParseMarkdownResponse` | `Skills.parse_markdown(content: str, /) -> types.SkillsParseMarkdownResponse` | See the 0.2.0 signature
| `SkillCatalog.read_reference(request: SkillsReadReferenceRequest) -> SkillsReadReferenceResponse` | `Skills.read_reference(skill_dir: str, skill_name: str, relative_path: str, /) -> str` | See the 0.2.0 signature
| `SkillCatalog.register(request: SkillsRegisterRequest) -> None` | `Skills.register(name: str, content: str, /, **options: Unpack[types._SkillsRegisterRequestOptions]) -> None` | See the 0.2.0 signature
| `SkillCatalog.remove(request: SkillsRemoveRequest) -> SkillsRemoveResponse` | `Skills.delete(name: str, /) -> bool` | renamed (review, 6.9), required by audit, 1 positional, bare result |
| `SkillCatalog.search(request: SkillsSearchRequest) -> SkillsSearchResponse` | `Skills.search(query: str, /, **options: Unpack[types._SkillsSearchRequestOptions]) -> types.SkillsSearchResponse` | See the 0.2.0 signature

### `SubagentSupport` (internal)

| Before (0.1.8) | After (0.2.0) | Change |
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

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `ToolDefinitions.__init__(client: IshClient) -> None` | — | internal (helper facade) |
| `ToolDefinitions.close() -> None` | — | internal (helper facade) |
| `ToolDefinitions.handle_id() -> str` | — | internal (helper facade) |
| `ToolDefinitions.to_openai_tool(request: ToolOpenaiToolRequest) -> ToolOpenaiToolResponse` | — | internal (helper facade) |

### `TransactionalSideEffect` → `SideEffect`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| (none: 0.1.8 wraps a handle) | `SideEffect(persistence: Persistence)` | constructor |
| `TransactionalSideEffect.borrow(client: IshClient, handle: str) -> TransactionalSideEffect` | — | removed: objects are passed, never handles (rule 19) |
| `TransactionalSideEffect.close() -> None` | — | Removed. A SideEffect uses its persistence object.
| `TransactionalSideEffect.execute(request: TransactionalSideEffectRunRequest, handler: ToolHandler, status_lookup: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> Any` | `SideEffect.execute(intent_id: str, step_id: str, tool_name: str, capability_tier: types.SideEffectCapabilityTier, function: Callable, /, *, status_lookup: Callable \| None=None, cancellation: Cancellation \| None=None, **options: Unpack[types._TransactionalSideEffectRunRequestOptions]) -> Any` | See the 0.2.0 signature
| `TransactionalSideEffect.handle_id() -> str` | — | removed: plumbing |

### `WebTools` → `Web`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `WebTools.__init__(client: IshClient) -> None` | — | removed: no state, so its methods are static (rule 17) |
| `WebTools.agent_tools(request: WebToolsRequest) -> WebToolsResponse` | `Agent(web=True)` | internal: pass the object to `Agent` |
| `WebTools.close() -> None` | — | removed: a static class holds nothing to close |
| `WebTools.fetch_page(request: WebFetchPageRequest) -> WebFetchPageResponse` | `Web.fetch_page(url: str, /, **options: Unpack[types._WebFetchPageRequestOptions]) -> str` | See the 0.2.0 signature
| `WebTools.handle_id() -> str` | — | removed: plumbing |

### `WorkflowGraphBuilder` → `Graph`

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `WorkflowGraphBuilder.create(client: IshClient, request: WorkflowGraphCreateRequest) -> WorkflowGraphBuilder` | `Graph(**options: Unpack[types._WorkflowGraphCreateRequestOptions])` | See the 0.2.0 signature
| `WorkflowGraphBuilder.attach(client: IshClient, handle: str) -> WorkflowGraphBuilder` | — | removed: objects are passed, never handles (rule 19) |
| `WorkflowGraphBuilder.add_conditional(request: WorkflowGraphAddConditionalRequest) -> WorkflowGraphAddConditionalResponse` | `Graph.add_branch(source: str, branches: list[types.ConditionalBranch], default: str, /) -> int` | renamed (review, 6.9), 3 positional, bare result |
| `WorkflowGraphBuilder.add_edge(request: WorkflowGraphAddEdgeRequest) -> WorkflowGraphAddEdgeResponse` | `Graph.add_edge(source: str, target: str, /) -> int` | See the 0.2.0 signature
| `WorkflowGraphBuilder.add_node(request: WorkflowGraphAddNodeRequest) -> WorkflowGraphAddNodeResponse` | `Graph.add_node(name: str, function: Callable, /, **options: Unpack[types._WorkflowGraphAddNodeRequestOptions]) -> int` | See the 0.2.0 signature
| `WorkflowGraphBuilder.add_parallel(request: WorkflowGraphAddParallelRequest) -> None` | `Graph.add_parallel(source: str, targets: list[str], /) -> None` | See the 0.2.0 signature
| `WorkflowGraphBuilder.build(request: WorkflowGraphBuildRequest) -> WorkflowGraphBuildResponse` | — | internal: `run_graph(graph)` and `validate()` build it (rule 18) |
| `WorkflowGraphBuilder.close() -> None` | `Graph.close() -> None` | See the 0.2.0 signature
| `WorkflowGraphBuilder.configure(request: WorkflowGraphConfigureRequest) -> None` | `Graph.configure(**options: Unpack[types._WorkflowGraphConfigureRequestOptions]) -> None` | See the 0.2.0 signature
| `WorkflowGraphBuilder.handle_id() -> str` | — | removed: plumbing |
| `WorkflowGraphBuilder.set_reducer(request: WorkflowGraphSetReducerRequest) -> None` | `Graph.set_reducer(field: str, reducer: types.StateReducer, /) -> None` | See the 0.2.0 signature
| `WorkflowGraphBuilder.validate(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | `Graph.validate() -> types.WorkflowGraphValidateResponse` | See the 0.2.0 signature

### `EvalRun` (new)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `EvaluationClient.prepare_run` returned `run_handle` | `Evaluation.prepare_run(cases: list[types.EvalCase], /, **options: Unpack[types._EvalRunPrepareRequestOptions]) -> EvalRun` | a prepared run is an object (6.10) |
| `EvaluationClient.record_run_case(run_handle=...)` | `EvalRun.record_case(agent_result: Any, /, **options: Unpack[types._EvalRunRecordCaseRequestOptions]) -> types.EvalRunRecordCaseResponse` | moved |
| `EvaluationClient.finish_run(run_handle=...)` | `EvalRun.finish(**options: Unpack[types._EvalRunFinishRequestOptions]) -> types.EvalRunFinishResponse` | moved |
| — | `EvalRun.close() -> None` | releases the run |

### `Model` (new)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `IshClient.model_generate(ModelGenerateRequest(...))` | `Model.generate(prompt: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._ModelGenerateRequestOptions]) -> types.ModelGenerateResponse` on a `Model` value | Use a model value
| `IshClient.model_generate` | `Model.generate(prompt: str, /, *, cancellation: Cancellation \| None=None, **options: Unpack[types._ModelGenerateRequestOptions]) -> types.ModelGenerateResponse` | See the 0.2.0 signature

### `Trace` (new)

| Before (0.1.8) | After (0.2.0) | Change |
|---|---|---|
| `IshClient.trace_context_parse` | `Trace.parse(traceparent: str, /, **options: Unpack[types._TraceContextParseRequestOptions]) -> types.TraceContextParseResponse` | static |
| `IshClient.trace_context_parse_headers` | `Trace.parse_headers(headers: Any, /) -> types.TraceContextParseHeadersResponse` | static |
| `IshClient.trace_context_child` | `Trace.child(parent: types.TraceContext, /, **options: Unpack[types._TraceContextChildRequestOptions]) -> types.TraceContextChildResponse` | static |
| `IshClient.trace_context_format` | `Trace.format(context: types.TraceParentFields, /) -> str` | static |

## 6. IshClient methods (generated)

Where each of the 485 operation and entry methods of `IshClient` goes, now that `IshClient` itself is removed. "internal" means the operation is still in Rust and reachable from the SDK kernels and conformance runners, but not part of the public SDK surface.

| `IshClient` method (0.1.8) | After (0.2.0) |
|---|---|
| `a2a_clear` | `A2aRouter.clear` |
| `a2a_create` | `A2aRouter(…)` |
| `a2a_endpoint_register` | `A2aRouter.register_endpoint` |
| `a2a_endpoint_unregister` | `A2aRouter.unregister_endpoint` |
| `a2a_history` | `A2aRouter.history` |
| `a2a_limits` | `A2aRouter.limits` |
| `a2a_message_append` | internal |
| `a2a_message_create` | internal |
| `a2a_message_route` | internal |
| `a2a_stats` | `A2aRouter.stats` |
| `abi_schema` | internal |
| `abi_validate` | internal |
| `abi_version` | internal |
| `acp_complete_turn` | `AcpServer.complete_turn` |
| `acp_create` | `AcpServer(…)` |
| `acp_handle_rpc` | internal |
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
| `agui_stream_close` | `AguiStream.end` |
| `agui_stream_create` | `AguiStream(…)` |
| `agui_stream_emit` | `AguiStream.emit` |
| `agui_stream_receive` | `AguiStream.receive` |
| `approval_actions_index` | internal |
| `approval_actions_validate` | internal |
| `approval_resume_begin` | internal |
| `approval_resume_finish` | internal |
| `approval_resume_history` | `ApprovalSession.resume_history` |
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
| `async_fleet_register_subagent` | internal |
| `async_fleet_tool_action` | internal |
| `async_fleet_tool_definitions` | internal |
| `async_job_format` | internal |
| `async_job_tool_definitions` | internal |
| `async_jobs_callback_result` | internal |
| `async_jobs_cancel` | internal |
| `async_jobs_cancel_claimed` | internal |
| `async_jobs_claim` | internal |
| `async_jobs_complete` | internal |
| `async_jobs_complete_claimed` | internal |
| `async_jobs_create` | internal |
| `async_jobs_fail` | internal |
| `async_jobs_fail_claimed` | internal |
| `async_jobs_get` | internal |
| `async_jobs_launch` | internal |
| `async_jobs_list` | internal |
| `async_jobs_reconcile` | internal |
| `async_jobs_release` | internal |
| `async_jobs_renew` | internal |
| `async_jobs_tool_action` | internal |
| `async_jobs_update` | internal |
| `async_jobs_update_claimed` | internal |
| `bm25_add` | internal |
| `bm25_create` | internal |
| `bm25_num_docs` | internal |
| `bm25_search` | internal |
| `bm25_tokenize` | internal |
| `close` | removed: there is no client |
| `context_agent_tools` | internal |
| `context_append` | `Context.append` |
| `context_blackboard_action` | internal |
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
| `context_prompt` | `Context.prompt_text` |
| `context_prompt_projection` | internal |
| `context_read_bytes` | `Context.read_bytes` |
| `context_read_formatted` | `Context.read_text` |
| `context_read_lines` | `Context.read_lines` |
| `context_replace_lines` | `Context.replace_lines` |
| `context_search_formatted` | `Context.search_text` |
| `context_section` | `Context.section` |
| `context_sections` | `Context.sections` |
| `context_set` | `Context.set` |
| `context_storage_create` | internal |
| `context_tool_action` | internal |
| `control_plane_start` | `ControlPlaneServer(…)` |
| `control_plane_status` | `ControlPlaneServer.status` |
| `control_plane_stop` | `ControlPlaneServer.stop` |
| `crypto_info` | internal |
| `crypto_sha256` | internal |
| `cycle_detector_before_tool` | `CycleDetector.before_tool` |
| `cycle_detector_create` | `CycleDetector(…)` |
| `cycle_detector_history` | `CycleDetector.history` |
| `cycle_detector_record` | internal |
| `cycle_detector_record_event` | `CycleDetector.record` |
| `data_blob_cache_stats` | internal |
| `data_blob_clear` | internal |
| `data_blob_clear_cache` | internal |
| `data_blob_contains` | `BlobTable.has` |
| `data_blob_create` | `BlobTable(…)` |
| `data_blob_delete` | `BlobTable.delete` |
| `data_blob_get` | `BlobTable.get` |
| `data_blob_len` | `BlobTable.count` |
| `data_blob_metadata` | `BlobTable.metadata` |
| `data_blob_path` | `BlobTable.path` |
| `data_blob_purge` | `BlobTable.clear` |
| `data_blob_store` | `BlobTable.store` |
| `data_object_clear` | `ObjectTable.clear` |
| `data_object_contains` | `ObjectTable.has` |
| `data_object_create` | `ObjectTable(…)` |
| `data_object_delete` | `ObjectTable.delete` |
| `data_object_get` | `ObjectTable.get` |
| `data_object_get_str` | `ObjectTable.text` |
| `data_object_len` | `ObjectTable.count` |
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
| `eval_run_claim` | internal |
| `eval_run_finish` | `Evaluation.finish_run` |
| `eval_run_get` | `Evaluation.load_run` |
| `eval_run_list` | `Evaluation.runs` |
| `eval_run_prepare` | `Evaluation.prepare_run` |
| `eval_run_record_case` | `EvalRun.record_case` |
| `eval_run_release` | internal |
| `eval_run_save` | `Evaluation.save_run` |
| `eval_run_save_claimed` | internal |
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
| `events_durable_mailbox_ack` | `Mailbox.ack` |
| `events_durable_mailbox_claim` | `Mailbox.claim` |
| `events_durable_mailbox_open` | `Mailbox(…)` |
| `events_durable_mailbox_pop` | `Mailbox.pop` |
| `events_durable_mailbox_send` | `Mailbox.send` |
| `events_durable_mailbox_stats` | `Mailbox.stats` |
| `events_failures` | internal |
| `events_history` | `EventBus.history` |
| `events_inbox` | `EventBus.inbox` |
| `events_mailbox_create` | `Mailbox(…)` |
| `events_mailbox_delivery_gaps` | `Mailbox.drain_delivery_gaps` |
| `events_mailbox_pop` | `Mailbox.pop` |
| `events_mailbox_send` | `Mailbox.send` |
| `events_mailbox_stats` | `Mailbox.stats` |
| `events_mailbox_telemetry_tags` | internal |
| `events_matches_topic` | `EventBus.matches_topic` |
| `events_poll` | `EventBus.poll` |
| `events_publish` | `EventBus.publish` |
| `events_publish_batch` | `EventBus.publish_batch` |
| `events_record_failure` | internal |
| `events_subscribe` | `EventBus.subscribe` |
| `events_tool_action` | internal |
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
| `mcp_server_register` |  `McpServer.handle` or `McpServer.serve_stdio` (tools register automatically) |
| `mcp_transport_agent_tools` | `Agent(mcp_clients=[client])` |
| `mcp_transport_call` | `McpClient.call_tool` |
| `mcp_transport_call_tool` | `McpClient.call_tool` |
| `mcp_transport_get_prompt` | `McpClient.prompt` |
| `mcp_transport_list_prompts` | `McpClient.prompts` |
| `mcp_transport_list_resources` | `McpClient.resources` |
| `mcp_transport_list_tools` | `McpClient.tools` |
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
| `metrics_on_lifecycle` | internal |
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
| `open_async_fleet` | `Fleet(subagents: list[Subagent], /, **options: Unpack[types._AsyncJobsOpenFleetRequestOptions])` |
| `open_http_server` | `HttpServer(tools: list[Tool], /, **options: Unpack[types._HttpServerOpenRequestOptions])` |
| `open_persistence_connector` | `Persistence(**options: Unpack[types._PersistenceCreateRequestOptions])` |
| `otel_build_span` | internal |
| `otel_exporter_create` | `OtelExporter(…)` |
| `otel_exporter_describe` | `OtelExporter.describe` |
| `otel_exporter_observer` | `OtelExporter.observer` |
| `otel_exporter_on_lifecycle` | internal |
| `otel_exporter_spans` | `OtelExporter.exported_spans` |
| `otel_hex` | internal |
| `otel_project` | internal |
| `output_extract_structured_json` | internal |
| `permissions_check` | `Permissions.check` |
| `permissions_check_file_tool` | `Permissions.check_file_tool` |
| `permissions_check_tool_call` | `Permissions.check_tool_call` |
| `permissions_create` | `Permissions(…)` |
| `permissions_describe` | `Permissions.describe` |
| `permissions_explain_file_tool` | internal |
| `persistence_argument_check` | internal |
| `persistence_await_durable_ack` | `Persistence.await_durable_ack` |
| `persistence_create` | `Persistence(…)` |
| `persistence_flush` | internal |
| `persistence_info` | `Persistence.journal_mode` |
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
| `persistence_snapshot_get_resume_claim` | internal |
| `persistence_snapshot_reconcile_resume` | internal |
| `persistence_snapshot_save` | `Persistence.save_snapshot` |
| `persistence_snapshot_save_claimed` | internal |
| `persistence_span_list` | `Persistence.spans` |
| `persistence_span_list_all` | `Persistence.spans_by_trace` |
| `persistence_span_log` | `Persistence.save_span` |
| `persistence_step_get` | `Persistence.step` |
| `persistence_step_result` | `Persistence.step_result` |
| `persistence_step_save` | `Persistence.save_step` |
| `persistence_telemetry` | internal |
| `persistence_trace_finish` | `Persistence.finish_trace` |
| `persistence_trace_list` | `Persistence.traces` |
| `persistence_trace_start` | `Persistence.start_trace` |
| `persistence_workflow_list` | `Persistence.workflows` |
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
| `sandbox_eval_expression` | `CodeEvaluator.eval` |
| `sandbox_execute` | `Sandbox.execute` |
| `sandbox_glob` | `Sandbox.glob` |
| `sandbox_grep` | `Sandbox.grep` |
| `sandbox_ls` | `Sandbox.list` |
| `sandbox_process_execute` | internal |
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
| `scratchpad_export` | `Scratchpad.entries` |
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
| `security_masker_resolve` | `SecretMasker.resolve_reference` |
| `security_masker_revoke` | `SecretMasker.revoke_token` |
| `security_masker_unmask` | `SecretMasker.unmask_text` |
| `security_masker_unmask_nested` | `SecretMasker.unmask_nested` |
| `security_masker_unmask_nested_host` | internal |
| `security_masker_valid` | `SecretMasker.is_valid_token` |
| `security_sanitize` | `Security.sanitize` |
| `server_configure_webhooks` | internal |
| `server_json_body` | internal |
| `server_notify_webhook` | internal |
| `server_response_plan` | internal |
| `server_route` | internal |
| `server_sse_frame` | internal |
| `server_stream_plan` | internal |
| `server_stream_record` | internal |
| `server_validate_bind` | internal |
| `server_validate_request` | internal |
| `skills_activate` | `Skills.activate` |
| `skills_activate_stateless` | internal |
| `skills_activation_format` | `Skills.activation_text` |
| `skills_activation_transition` | internal |
| `skills_active` | `Skills.active_skills` |
| `skills_add_search_path` | `Skills.add_search_path` |
| `skills_agent_tools` | internal |
| `skills_attach_prompt` | internal |
| `skills_bind_tool` | internal |
| `skills_create` | `Skills(…)` |
| `skills_deactivate` | `Skills.deactivate` |
| `skills_get` | `Skills.get` |
| `skills_list` | `Skills.list` |
| `skills_list_files` | `Skills.files` |
| `skills_parse_markdown` | `Skills.parse_markdown` |
| `skills_prompt` | `Skills.prompt_text` |
| `skills_read_reference` | `Skills.read_reference` |
| `skills_register` | `Skills.register` |
| `skills_remove` | `Skills.delete` |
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
| `web_fetch_page` | `Web.fetch_page` |
| `web_tools` | internal |
| `workflow_approve` | `Workflow.approve` |
| `workflow_callback_step_finish` | internal |
| `workflow_callback_step_prepare` | internal |
| `workflow_condition_build` | internal |
| `workflow_graph_add_conditional` | `Graph.add_branch` |
| `workflow_graph_add_edge` | `Graph.add_edge` |
| `workflow_graph_add_node` | `Graph.add_node` |
| `workflow_graph_add_parallel` | `Graph.add_parallel` |
| `workflow_graph_build` | internal |
| `workflow_graph_configure` | `Graph.configure` |
| `workflow_graph_create` | `Graph(…)` |
| `workflow_graph_set_reducer` | `Graph.set_reducer` |
| `workflow_graph_validate` | `Graph.validate` |
| `workflow_positions_create` | internal |
| `workflow_positions_next` | internal |
| `workflow_reconcile_claim` | internal |
| `workflow_reject` | `Workflow.reject` |
| `workflow_retry_policy` | `Workflow.retry_policy` |
| `workflow_run_step` | internal |
| `workflow_step_cache_key` | internal |
| `workflow_step_decision` | `Workflow.decide_step` |
| `workflow_step_input_matches` | internal |
| `workflow_step_key` | `Workflow.step_key` |

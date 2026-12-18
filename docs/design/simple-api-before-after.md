# Before and after: every public symbol (Python)

Companion to [simple-agent-api.md](simple-agent-api.md). It lists every public symbol of the 0.1.8 Python SDK and what it
becomes under the proposal. Python is shown; the other five SDKs change identically, spelled per the host-ergonomics table.

Sections 1 to 4 are written by hand (the agent, tools, client and types). Section 5 is generated from
`sdks/generator/describe/api.json` and the Python API lock `sdks/generator/api/python.txt` by applying the proposal's rules
mechanically, so it covers every facade method of 0.1.8. Async forms (`*_async`) and context-manager methods are left
out: each `_async` method changes exactly like its blocking twin.

## Summary

| Area | Symbols in 0.1.8 | Change |
|---|---|---|
| Agent and tools | `AgentRunRequest` + `AgentHandlers` + `HostTool` + `ToolDescriptor` + `ToolHandler` | New `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`; the old ones stay as the low-level layer |
| `IshClient` | `open`, `close` and 486 other methods | `open`'s options become optional; every other method unchanged |
| Request, response and data types | 1,220 (1,136 structs, 82 enums, 2 unions) | Unchanged, except `AgentRunRequest` (aliases removed) |
| Facade options types | `AGUIEventOptions`, `DecisionsClientOptions`, `DurableWorkflowOptions`, `ProgressiveContextOptions`, `RemoteAgentOptions` | Removed: their members become constructor parameters |
| Facades | 52 classes, 579 public methods and constructors | 6 renamed; constructors take an optional client; methods take required members as parameters and return single-member results bare |
| Handlers | `ToolHandler`, `ModelHandler`, `StreamHandler`, `LifecycleHandler`, `PolicyCheckHandler`, `PolicyDecisionHandler`, `StorageHandler`, `StorageCloseHandler` | Unchanged |
| Streams and servers | `AgentStream`, `ModelChunks`, `AgentHttpServer`, `AsyncDelegationFleet` | Unchanged |
| Errors | 49 error classes | Unchanged |

Facade methods in section 5, by change:

| Change | Count |
|---|---|
| Constructors (`create`, `attach`, `borrow`, `__init__`) | 87 |
| Request becomes optional (no required member) | 184 |
| 1 required member becomes a parameter | 121 |
| 2 required members | 38 |
| 3 required members | 12 |
| 4 required members | 10 |
| Single-member result returned bare | 202 (of the above) |
| Required member named `request`, escaped as `request_` | 4 (of the above) |
| No request (`close`, `handle_id`, properties, `with_engine`, …): unchanged or renamed only | 127 |

Two details of rule 4 that the full list made visible, now part of the proposal:

- **Parameter order**: required members, then the method's other required parameters (`handlers`, `handler`), then the
  optional `request`, then the other optional parameters (`fallback`, `cancellation`).
- **Name clash**: four methods have a required member named `request` (for example `ACPServer.serve_rpc`, whose member is
  the JSON-RPC request line). That member is escaped with a trailing `_`, as the existing "Keyword and clash escaping" row
  already does for keywords.

## 1. Agent

| Before (0.1.8) | After (proposed) |
|---|---|
| `IshClient.agent_run(request: AgentRunRequest, handlers: AgentHandlers, cancellation=None) -> AgentRunResponse` | `Agent.run(prompt: str, request: AgentRunRequest \| None = None, cancellation=None) -> AgentRunResponse` (the client method stays) |
| `IshClient.agent_stream(request, handlers, cancellation=None) -> AgentStream` | `Agent.stream(prompt: str, request: AgentRunRequest \| None = None, cancellation=None) -> AgentStream` (the client method stays) |
| — | `Agent.validate() -> None` |
| `AgentRunRequest(agent_name=..., system_prompt=..., instructions=..., user_prompt=..., ...)` (85 members) | `Agent(name=..., model=..., model_config=..., instructions=..., tools=[...], context=..., skills=..., skill_paths=..., max_turns=..., ..., client=None)` |
| `AgentRunRequest.agent_name` | `AgentRunRequest.name`, `Agent.name` |
| `AgentRunRequest.system_prompt`, `AgentRunRequest.instructions` (alias) | `AgentRunRequest.instructions`, `Agent.instructions` |
| `AgentRunRequest.model: ModelConfig` | `Agent.model: str` and `Agent.model_config: ModelConfig` (`AgentRunRequest` gets the same pair) |
| `AgentRunRequest.context_handle: str` | `Agent.context: Context` (sent as `context_handle`) |
| `AgentRunRequest.skill_catalog_handle: str` | `Agent.skills: Skills` (sent as `skill_catalog_handle`), `Agent.skill_paths: list[str]` (new) |
| `AgentHandlers.tools: list[HostTool]` | `Agent.tools: list[Tool]` |
| `AgentHandlers.workflows: list[HostWorkflow]` | `Agent.workflows: list[Tool]` |
| `AgentHandlers.host_subagents: list[HostSubagent]` | `Agent.subagents: list[Subagent]` |
| `AgentHandlers.model: ModelHandler` | `Agent.model_handler: ModelHandler` |
| `AgentHandlers.stream`, `lifecycle`, `policy_decision`, `tool_stages`, `host_persistence`, `draft_model` | not on `Agent`: use `AgentHandlers` with `IshClient.agent_run` |
| `AgentRunResponse`, `AgentStream` | unchanged |

## 2. Tools and subagents

| Before (0.1.8) | After (proposed) |
|---|---|
| `HostTool(descriptor=ToolDescriptor(name=n, description=d, parameters=schema), handler=ToolHandler.blocking(f))` | `Tool(n, d, parameters, f)` |
| `HostTool(descriptor=..., handler=ToolHandler.asynchronous(f))` | `AsyncTool(n, d, parameters, f)` |
| tool function `f(name, arguments, cancellation)` | tool function `f(arguments, cancellation)` |
| `ToolDescriptor.parameters`: JSON Schema only | JSON Schema, or the short form `{"city": "string", "days": "integer?"}` (expanded by Rust) |
| `ToolDescriptor(read_only=True, requires_approval=True, ...)` | `Tool(n, d, p, f, read_only=True, requires_approval=True, ...)` |
| — | `Tool.asynchronous: bool` (read-only) |
| `HostSubagent(descriptor=HostSubagentDescriptor(...), handler=ToolHandler.blocking(f))` | `Subagent(name, description, f)` |
| `HostSubagent(..., handler=ToolHandler.asynchronous(f))` | `AsyncSubagent(name, description, f)` |
| `HostTool`, `HostWorkflow`, `HostSubagent`, `ToolDescriptor`, `ToolHandler` | unchanged, as the low-level layer |

## 3. Client

| Before (0.1.8) | After (proposed) |
|---|---|
| `IshClient.open(options: ClientOptions) -> IshClient` | `IshClient.open(options: ClientOptions \| None = None) -> IshClient` |
| creating any object: `X.create(client, ...)` | `X(...)` uses the Rust-owned default client; `X(..., client=c)` uses `c` |
| `close` and the other 486 `IshClient` methods (`agent_run`, `context_set`, `persistence_*`, …) | unchanged |

## 4. Types

| Before (0.1.8) | After (proposed) |
|---|---|
| `AgentRunRequest` (85 members) | the same, with `agent_name` → `name`, `system_prompt` + `instructions` → `instructions`, `model` split into `model` (string) and `model_config`, and the new `skill_paths` |
| `AGUIEventOptions` | removed: `AGUIEvent(event_type=None, data=None, timestamp=None, client=None)` |
| `DecisionsClientOptions` | removed: `DecisionsClient(client=None)` |
| `DurableWorkflowOptions` | removed: `DurableWorkflow(workflow_id=None, request=None, client=None)` |
| `ProgressiveContextOptions` | removed: `ProgressiveContext.borrow(handle, default_key=None, client=None)` |
| `RemoteAgentOptions` | removed: `RemoteAgent(url=None, api_key=None, timeout=None, client=None)` |
| — | new: `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent` |
| every other request, response, data and enum type (1,214) | unchanged |
| all 49 error classes, all handler types, `AgentStream`, `ModelChunks`, `AgentHttpServer`, `AsyncDelegationFleet` | unchanged |

## 5. Facades (generated)

Renamed classes: `ContextStore` → `Context`, `MemoryStore` → `Memory`, `SkillCatalog` → `Skills`,
`PersistenceStore` → `Persistence`, `PermissionsManager` → `Permissions`, `GuardrailChecker` → `Guardrail`. Every other
facade keeps its name.

How to read a row: "N positional" means N required request members became parameters; "request optional" means the method
had none, so it can now be called with no arguments; "bare result" means the response had one member and the method returns
that member. The `request` parameter that remains is the same request type as today, used only for optional members.

<!-- Generated from sdks/generator/describe/api.json and sdks/generator/api/python.txt (ish 0.1.8); do not edit by hand. -->

### `A2ARouter`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `A2ARouter.create(client: IshClient, request: A2aCreateRequest) -> A2ARouter` | `A2ARouter(request: A2aCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `A2ARouter.attach(client: IshClient, handle: str) -> A2ARouter` | `A2ARouter.attach(handle: str, client: IshClient \| None = None) -> A2ARouter` | constructor |
| `A2ARouter.append_message(request: A2aMessageAppendRequest) -> A2aMessageAppendResponse` | `A2ARouter.append_message(request: A2aMessageAppendRequest \| None = None) -> bool` | request optional, bare result |
| `A2ARouter.clear(request: A2aClearRequest) -> A2aClearResponse` | `A2ARouter.clear(request: A2aClearRequest \| None = None) -> bool` | request optional, bare result |
| `A2ARouter.close() -> None` | `A2ARouter.close() -> None` | unchanged |
| `A2ARouter.create_message(request: A2aMessageCreateRequest) -> A2aMessageCreateResponse` | `A2ARouter.create_message(request: A2aMessageCreateRequest \| None = None) -> A2aMessage` | request optional, bare result |
| `A2ARouter.handle_id() -> str` | `A2ARouter.handle_id() -> str` | unchanged |
| `A2ARouter.history(request: A2aHistoryRequest) -> A2aHistoryResponse` | `A2ARouter.history(request: A2aHistoryRequest \| None = None) -> list[A2aMessage]` | request optional, bare result |
| `A2ARouter.limits(request: A2aLimitsRequest) -> A2aLimitsResponse` | `A2ARouter.limits(request: A2aLimitsRequest \| None = None) -> A2aLimitsResponse` | request optional |
| `A2ARouter.register_endpoint(request: A2aEndpointRegisterRequest) -> A2aEndpointRegisterResponse` | `A2ARouter.register_endpoint(name: str, request: A2aEndpointRegisterRequest \| None = None) -> bool` | 1 positional, bare result |
| `A2ARouter.route_message(request: A2aMessageRouteRequest) -> A2aMessageRouteResponse` | `A2ARouter.route_message(message: A2aMessage, request: A2aMessageRouteRequest \| None = None) -> A2aMessageRouteResponse` | 1 positional |
| `A2ARouter.send(request: A2aMessageSendRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> A2aMessageSendResponse` | `A2ARouter.send(message: A2aMessage, handlers: dict[str, ToolHandler], request: A2aMessageSendRequest \| None = None, cancellation: Cancellation \| None=None) -> A2aMessageSendResponse` | 1 positional |
| `A2ARouter.stats(request: A2aStatsRequest) -> A2aStatsResponse` | `A2ARouter.stats(request: A2aStatsRequest \| None = None) -> A2aStatsResponse` | request optional |
| `A2ARouter.unregister_endpoint(request: A2aEndpointUnregisterRequest) -> A2aEndpointUnregisterResponse` | `A2ARouter.unregister_endpoint(name: str, request: A2aEndpointUnregisterRequest \| None = None) -> bool` | 1 positional, bare result |

### `ACPServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ACPServer.create(client: IshClient, request: AcpCreateRequest) -> ACPServer` | `ACPServer(request: AcpCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ACPServer.attach(client: IshClient, handle: str) -> ACPServer` | `ACPServer.attach(handle: str, client: IshClient \| None = None) -> ACPServer` | constructor |
| `ACPServer.close() -> None` | `ACPServer.close() -> None` | unchanged |
| `ACPServer.complete_turn(request: AcpCompleteTurnRequest) -> AcpCompleteTurnResponse` | `ACPServer.complete_turn(response: Any, request: AcpCompleteTurnRequest \| None = None) -> AcpCompleteTurnResponse` | 1 positional |
| `ACPServer.handle_id() -> str` | `ACPServer.handle_id() -> str` | unchanged |
| `ACPServer.handle_rpc(request: AcpHandleRpcRequest) -> AcpHandleRpcResponse` | `ACPServer.handle_rpc(request: AcpHandleRpcRequest \| None = None) -> AcpHandleRpcResponse` | request optional |
| `ACPServer.serve_rpc(request: AcpServeRpcRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> AcpServeRpcResponse` | `ACPServer.serve_rpc(request_: str, handlers: dict[str, ToolHandler], request: AcpServeRpcRequest \| None = None, cancellation: Cancellation \| None=None) -> Any` | 1 positional, member `request` escaped as `request_`, bare result |
| `ACPServer.session_status(request: AcpSessionStatusRequest) -> AcpSessionStatusResponse` | `ACPServer.session_status(request: AcpSessionStatusRequest \| None = None) -> str \| None` | request optional, bare result |

### `AGUIEvent`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AGUIEvent.__init__(client: IshClient, options: AGUIEventOptions) -> None` | `AGUIEvent(event_type: AguiEventType \| None = None, data: Any \| None = None, timestamp: float \| None = None, client: IshClient \| None = None)` | constructor; `AGUIEventOptions` removed |
| `AGUIEvent.close() -> None` | `AGUIEvent.close() -> None` | unchanged |
| `AGUIEvent.handle_id() -> str` | `AGUIEvent.handle_id() -> str` | unchanged |
| `AGUIEvent.to_sse(request: AguiEventSseRequest) -> AguiEventSseResponse` | `AGUIEvent.to_sse(request: AguiEventSseRequest \| None = None) -> AguiEventSseResponse` | request optional |
| `AGUIEvent.validate(request: AguiEventValidateRequest) -> AguiEventValidateResponse` | `AGUIEvent.validate(request: AguiEventValidateRequest \| None = None) -> AguiEventValidateResponse` | request optional |

### `AGUIStream`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AGUIStream.create(client: IshClient, request: AguiStreamCreateRequest) -> AGUIStream` | `AGUIStream(request: AguiStreamCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `AGUIStream.attach(client: IshClient, handle: str) -> AGUIStream` | `AGUIStream.attach(handle: str, client: IshClient \| None = None) -> AGUIStream` | constructor |
| `AGUIStream.close() -> None` | `AGUIStream.close() -> None` | unchanged |
| `AGUIStream.close_stream(request: AguiStreamCloseRequest) -> AguiStreamCloseResponse` | `AGUIStream.close_stream(request: AguiStreamCloseRequest \| None = None) -> bool` | request optional, bare result |
| `AGUIStream.emit(request: AguiStreamEmitRequest) -> AguiStreamEmitResponse` | `AGUIStream.emit(event_type: AguiEventType, request: AguiStreamEmitRequest \| None = None) -> float` | 1 positional, bare result |
| `AGUIStream.handle_id() -> str` | `AGUIStream.handle_id() -> str` | unchanged |
| `AGUIStream.receive(request: AguiStreamReceiveRequest) -> AguiStreamReceiveResponse` | `AGUIStream.receive(request: AguiStreamReceiveRequest \| None = None) -> AguiStreamReceiveResponse` | request optional |

### `AgentsMdMemory`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AgentsMdMemory.create(client: IshClient, request: AgentsMdCreateRequest) -> AgentsMdMemory` | `AgentsMdMemory(request: AgentsMdCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `AgentsMdMemory.attach(client: IshClient, handle: str) -> AgentsMdMemory` | `AgentsMdMemory.attach(handle: str, client: IshClient \| None = None) -> AgentsMdMemory` | constructor |
| `AgentsMdMemory.append(request: AgentsMdAppendRequest) -> None` | `AgentsMdMemory.append(request: AgentsMdAppendRequest \| None = None) -> None` | request optional |
| `AgentsMdMemory.append_pitfall(request: AgentsMdAppendPitfallRequest) -> None` | `AgentsMdMemory.append_pitfall(request: AgentsMdAppendPitfallRequest \| None = None) -> None` | request optional |
| `AgentsMdMemory.close() -> None` | `AgentsMdMemory.close() -> None` | unchanged |
| `AgentsMdMemory.handle_id() -> str` | `AgentsMdMemory.handle_id() -> str` | unchanged |
| `AgentsMdMemory.load(request: AgentsMdLoadRequest) -> AgentsMdLoadResponse` | `AgentsMdMemory.load(request: AgentsMdLoadRequest \| None = None) -> str` | request optional, bare result |
| `AgentsMdMemory.path() -> str \| None` | `AgentsMdMemory.path() -> str \| None` | unchanged |

### `ApprovalResumeSession`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ApprovalResumeSession.create(client: IshClient, request: ApprovalResumeSessionBeginRequest) -> ApprovalResumeSession` | `ApprovalResumeSession(persistence_handle: str, snapshot_id: str, request: ApprovalResumeSessionBeginRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ApprovalResumeSession.attach(client: IshClient, handle: str) -> ApprovalResumeSession` | `ApprovalResumeSession.attach(handle: str, client: IshClient \| None = None) -> ApprovalResumeSession` | constructor |
| `ApprovalResumeSession.close() -> None` | `ApprovalResumeSession.close() -> None` | unchanged |
| `ApprovalResumeSession.finish(request: ApprovalResumeSessionFinishRequest) -> ApprovalResumeSessionFinishResponse` | `ApprovalResumeSession.finish(request: ApprovalResumeSessionFinishRequest \| None = None) -> bool` | request optional, bare result |
| `ApprovalResumeSession.handle_id() -> str` | `ApprovalResumeSession.handle_id() -> str` | unchanged |
| `ApprovalResumeSession.history(request: ApprovalResumeHistoryRequest) -> ApprovalResumeHistoryResponse` | `ApprovalResumeSession.history(history: list[ChatMessage], action_results: list[ActionResult], request: ApprovalResumeHistoryRequest \| None = None) -> list[ChatMessage]` | 2 positional, bare result |
| `ApprovalResumeSession.inspect(request: ApprovalResumeSessionInspectRequest) -> ApprovalResumeSessionInspectResponse` | `ApprovalResumeSession.inspect(request: ApprovalResumeSessionInspectRequest \| None = None) -> ApprovalResumeSessionInspectResponse` | request optional |
| `ApprovalResumeSession.save_progress(request: ApprovalResumeSessionSaveProgressRequest) -> ApprovalResumeSessionSaveProgressResponse` | `ApprovalResumeSession.save_progress(history: list[ChatMessage], request: ApprovalResumeSessionSaveProgressRequest \| None = None) -> ApprovalResumeSessionSaveProgressResponse` | 1 positional |
| `ApprovalResumeSession.settle(request: ApprovalResumeSessionSettleRequest) -> ApprovalResumeSessionSettleResponse` | `ApprovalResumeSession.settle(outcome: ResumeOutcome, request: ApprovalResumeSessionSettleRequest \| None = None) -> ApprovalResumeSessionSettleResponse` | 1 positional |
| `ApprovalResumeSession.state(request: ApprovalResumeSessionStateRequest) -> ApprovalResumeSessionStateResponse` | `ApprovalResumeSession.state(request: ApprovalResumeSessionStateRequest \| None = None) -> ApprovalResumeSessionStateResponse` | request optional |

### `AsyncJobStore`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `AsyncJobStore.create(client: IshClient, request: AsyncJobsCreateRequest) -> AsyncJobStore` | `AsyncJobStore(request: AsyncJobsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `AsyncJobStore.attach(client: IshClient, handle: str) -> AsyncJobStore` | `AsyncJobStore.attach(handle: str, client: IshClient \| None = None) -> AsyncJobStore` | constructor |
| `AsyncJobStore.callback_result(request: AsyncJobsCallbackResultRequest) -> AsyncJobsCallbackResultResponse` | `AsyncJobStore.callback_result(job_id: str, request: AsyncJobsCallbackResultRequest \| None = None) -> AsyncJobsCallbackResultResponse` | 1 positional |
| `AsyncJobStore.cancel(request: AsyncJobsCancelRequest) -> AsyncJobsCancelResponse` | `AsyncJobStore.cancel(request: AsyncJobsCancelRequest \| None = None) -> AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.cancel_claimed(request: AsyncJobsCancelClaimedRequest) -> AsyncJobsCancelClaimedResponse` | `AsyncJobStore.cancel_claimed(job_id: str, worker_id: str, claim_token: str, request: AsyncJobsCancelClaimedRequest \| None = None) -> Any` | 3 positional, bare result |
| `AsyncJobStore.claim(request: AsyncJobsClaimRequest) -> AsyncJobsClaimResponse` | `AsyncJobStore.claim(worker_id: str, lease_seconds: float, request: AsyncJobsClaimRequest \| None = None) -> Any \| None` | 2 positional, bare result |
| `AsyncJobStore.close() -> None` | `AsyncJobStore.close() -> None` | unchanged |
| `AsyncJobStore.complete(request: AsyncJobsCompleteRequest) -> AsyncJobsCompleteResponse` | `AsyncJobStore.complete(request: AsyncJobsCompleteRequest \| None = None) -> AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.complete_claimed(request: AsyncJobsCompleteClaimedRequest) -> AsyncJobsCompleteClaimedResponse` | `AsyncJobStore.complete_claimed(job_id: str, worker_id: str, claim_token: str, result: str, request: AsyncJobsCompleteClaimedRequest \| None = None) -> Any` | 4 positional, bare result |
| `AsyncJobStore.fail(request: AsyncJobsFailRequest) -> AsyncJobsFailResponse` | `AsyncJobStore.fail(request: AsyncJobsFailRequest \| None = None) -> AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.fail_claimed(request: AsyncJobsFailClaimedRequest) -> AsyncJobsFailClaimedResponse` | `AsyncJobStore.fail_claimed(job_id: str, worker_id: str, claim_token: str, error: str, request: AsyncJobsFailClaimedRequest \| None = None) -> Any` | 4 positional, bare result |
| `AsyncJobStore.get(request: AsyncJobsGetRequest) -> AsyncJobsGetResponse` | `AsyncJobStore.get(request: AsyncJobsGetRequest \| None = None) -> AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.handle_id() -> str` | `AsyncJobStore.handle_id() -> str` | unchanged |
| `AsyncJobStore.launch(request: AsyncJobsLaunchRequest) -> AsyncJobsLaunchResponse` | `AsyncJobStore.launch(request: AsyncJobsLaunchRequest \| None = None) -> AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.list(request: AsyncJobsListRequest) -> AsyncJobsListResponse` | `AsyncJobStore.list(request: AsyncJobsListRequest \| None = None) -> list[AsyncJob]` | request optional, bare result |
| `AsyncJobStore.reconcile(request: AsyncJobsReconcileRequest) -> AsyncJobsReconcileResponse` | `AsyncJobStore.reconcile(job_id: str, outcome: TerminalStatus, detail: str, request: AsyncJobsReconcileRequest \| None = None) -> AsyncJob \| None` | 3 positional, bare result |
| `AsyncJobStore.release_claim(request: AsyncJobsReleaseRequest) -> AsyncJobsReleaseResponse` | `AsyncJobStore.release_claim(job_id: str, worker_id: str, claim_token: str, request: AsyncJobsReleaseRequest \| None = None) -> bool` | 3 positional, bare result |
| `AsyncJobStore.renew(request: AsyncJobsRenewRequest) -> AsyncJobsRenewResponse` | `AsyncJobStore.renew(job_id: str, worker_id: str, claim_token: str, lease_seconds: float, request: AsyncJobsRenewRequest \| None = None) -> Any` | 4 positional, bare result |
| `AsyncJobStore.tool_action(request: AsyncJobsToolActionRequest) -> AsyncJobsToolActionResponse` | `AsyncJobStore.tool_action(tool_name: SubagentToolName, arguments: Any, request: AsyncJobsToolActionRequest \| None = None) -> AsyncJobsToolActionResponse` | 2 positional |
| `AsyncJobStore.update(request: AsyncJobsUpdateRequest) -> AsyncJobsUpdateResponse` | `AsyncJobStore.update(request: AsyncJobsUpdateRequest \| None = None) -> AsyncJob \| None` | request optional, bare result |
| `AsyncJobStore.update_claimed(request: AsyncJobsUpdateClaimedRequest) -> AsyncJobsUpdateClaimedResponse` | `AsyncJobStore.update_claimed(job_id: str, worker_id: str, claim_token: str, message: str, request: AsyncJobsUpdateClaimedRequest \| None = None) -> Any` | 4 positional, bare result |

### `BM25Index`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BM25Index.create(client: IshClient, request: Bm25CreateRequest) -> BM25Index` | `BM25Index(request: Bm25CreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `BM25Index.attach(client: IshClient, handle: str) -> BM25Index` | `BM25Index.attach(handle: str, client: IshClient \| None = None) -> BM25Index` | constructor |
| `BM25Index.add_document(request: Bm25AddRequest) -> Bm25AddResponse` | `BM25Index.add_document(text: str, request: Bm25AddRequest \| None = None) -> int` | 1 positional, bare result |
| `BM25Index.close() -> None` | `BM25Index.close() -> None` | unchanged |
| `BM25Index.handle_id() -> str` | `BM25Index.handle_id() -> str` | unchanged |
| `BM25Index.num_docs(request: Bm25NumDocsRequest) -> Bm25NumDocsResponse` | `BM25Index.num_docs(request: Bm25NumDocsRequest \| None = None) -> int` | request optional, bare result |
| `BM25Index.search(request: Bm25SearchRequest) -> Bm25SearchResponse` | `BM25Index.search(query: str, request: Bm25SearchRequest \| None = None) -> list[Bm25Hit]` | 1 positional, bare result |
| `BM25Index.tokenize(request: Bm25TokenizeRequest) -> Bm25TokenizeResponse` | `BM25Index.tokenize(text: str, request: Bm25TokenizeRequest \| None = None) -> list[str]` | 1 positional, bare result |

### `BlobTable`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BlobTable.create(client: IshClient, request: DataBlobCreateRequest) -> BlobTable` | `BlobTable(request: DataBlobCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `BlobTable.attach(client: IshClient, handle: str) -> BlobTable` | `BlobTable.attach(handle: str, client: IshClient \| None = None) -> BlobTable` | constructor |
| `BlobTable.cache_stats(request: DataBlobCacheStatsRequest) -> DataBlobCacheStatsResponse` | `BlobTable.cache_stats(request: DataBlobCacheStatsRequest \| None = None) -> DataBlobCacheStatsResponse` | request optional |
| `BlobTable.clear(request: DataBlobClearRequest) -> None` | `BlobTable.clear(request: DataBlobClearRequest \| None = None) -> None` | request optional |
| `BlobTable.clear_cache(request: DataBlobClearCacheRequest) -> None` | `BlobTable.clear_cache(request: DataBlobClearCacheRequest \| None = None) -> None` | request optional |
| `BlobTable.close() -> None` | `BlobTable.close() -> None` | unchanged |
| `BlobTable.contains(request: DataBlobContainsRequest) -> DataBlobContainsResponse` | `BlobTable.contains(reference: str, request: DataBlobContainsRequest \| None = None) -> bool` | 1 positional, bare result |
| `BlobTable.delete(request: DataBlobDeleteRequest) -> DataBlobDeleteResponse` | `BlobTable.delete(reference: str, request: DataBlobDeleteRequest \| None = None) -> bool` | 1 positional, bare result |
| `BlobTable.get(request: DataBlobGetRequest) -> DataBlobGetResponse` | `BlobTable.get(reference: str, request: DataBlobGetRequest \| None = None) -> DataBlobGetResponse` | 1 positional |
| `BlobTable.get_path(request: DataBlobPathRequest) -> DataBlobPathResponse` | `BlobTable.get_path(reference: str, request: DataBlobPathRequest \| None = None) -> str` | 1 positional, bare result |
| `BlobTable.handle_id() -> str` | `BlobTable.handle_id() -> str` | unchanged |
| `BlobTable.len(request: DataBlobLenRequest) -> DataBlobLenResponse` | `BlobTable.len(request: DataBlobLenRequest \| None = None) -> DataBlobLenResponse` | request optional |
| `BlobTable.metadata(request: DataBlobMetadataRequest) -> DataBlobMetadataResponse` | `BlobTable.metadata(reference: str, request: DataBlobMetadataRequest \| None = None) -> BlobMetadata \| None` | 1 positional, bare result |
| `BlobTable.purge(request: DataBlobPurgeRequest) -> None` | `BlobTable.purge(request: DataBlobPurgeRequest \| None = None) -> None` | request optional |
| `BlobTable.store(request: DataBlobStoreRequest) -> DataBlobStoreResponse` | `BlobTable.store(request: DataBlobStoreRequest \| None = None) -> DataBlobStoreResponse` | request optional |

### `BoundedMailbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `BoundedMailbox.create(client: IshClient, request: EventsMailboxCreateRequest) -> BoundedMailbox` | `BoundedMailbox(request: EventsMailboxCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `BoundedMailbox.attach(client: IshClient, handle: str) -> BoundedMailbox` | `BoundedMailbox.attach(handle: str, client: IshClient \| None = None) -> BoundedMailbox` | constructor |
| `BoundedMailbox.close() -> None` | `BoundedMailbox.close() -> None` | unchanged |
| `BoundedMailbox.drain_delivery_gaps(request: EventsMailboxDeliveryGapsRequest) -> EventsMailboxDeliveryGapsResponse` | `BoundedMailbox.drain_delivery_gaps(request: EventsMailboxDeliveryGapsRequest \| None = None) -> list[DeliveryGap]` | request optional, bare result |
| `BoundedMailbox.handle_id() -> str` | `BoundedMailbox.handle_id() -> str` | unchanged |
| `BoundedMailbox.pop(request: EventsMailboxPopRequest) -> EventsMailboxPopResponse` | `BoundedMailbox.pop(request: EventsMailboxPopRequest \| None = None) -> MailboxMessage \| None` | request optional, bare result |
| `BoundedMailbox.send(request: EventsMailboxSendRequest) -> EventsMailboxSendResponse` | `BoundedMailbox.send(request: EventsMailboxSendRequest \| None = None) -> int` | request optional, bare result |
| `BoundedMailbox.static_telemetry_tags(request: EventsMailboxTelemetryTagsRequest) -> EventsMailboxTelemetryTagsResponse` | `BoundedMailbox.static_telemetry_tags(message_class: str, status: str, request: EventsMailboxTelemetryTagsRequest \| None = None) -> TelemetryTags` | 2 positional, bare result |
| `BoundedMailbox.stats(request: EventsMailboxStatsRequest) -> EventsMailboxStatsResponse` | `BoundedMailbox.stats(request: EventsMailboxStatsRequest \| None = None) -> EventsMailboxStatsResponse` | request optional |

### `CodeEvaluator`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `CodeEvaluator.__init__(client: IshClient) -> None` | `CodeEvaluator(client: IshClient \| None = None)` | constructor |
| `CodeEvaluator.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | `CodeEvaluator.agent_tools(request: SandboxToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `CodeEvaluator.close() -> None` | `CodeEvaluator.close() -> None` | unchanged |
| `CodeEvaluator.eval_code(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | `CodeEvaluator.eval_code(code: str, request: SandboxEvalExpressionRequest \| None = None) -> str` | 1 positional, bare result |
| `CodeEvaluator.handle_id() -> str` | `CodeEvaluator.handle_id() -> str` | unchanged |

### `ContextCompactor`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ContextCompactor.__init__(client: IshClient) -> None` | `ContextCompactor(client: IshClient \| None = None)` | constructor |
| `ContextCompactor.close() -> None` | `ContextCompactor.close() -> None` | unchanged |
| `ContextCompactor.compact(request: ContextCompactMessagesRequest) -> Any` | `ContextCompactor.compact(request: ContextCompactMessagesRequest \| None = None) -> Any` | request optional |
| `ContextCompactor.handle_id() -> str` | `ContextCompactor.handle_id() -> str` | unchanged |

### `ContextOffloader`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ContextOffloader.__init__(client: IshClient) -> None` | `ContextOffloader(client: IshClient \| None = None)` | constructor |
| `ContextOffloader.close() -> None` | `ContextOffloader.close() -> None` | unchanged |
| `ContextOffloader.handle_id() -> str` | `ContextOffloader.handle_id() -> str` | unchanged |
| `ContextOffloader.offload(request: ContextOffloadOutputRequest) -> ContextOffloadOutputResponse` | `ContextOffloader.offload(output: str, request: ContextOffloadOutputRequest \| None = None) -> str \| None` | 1 positional, bare result |

### `ContextStore` → `Context`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ContextStore.create(client: IshClient, request: ContextCreateRequest) -> ContextStore` | `Context(request: ContextCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ContextStore.attach(client: IshClient, handle: str) -> ContextStore` | `Context.attach(handle: str, client: IshClient \| None = None) -> Context` | constructor |
| `ContextStore.agent_tools(request: ContextAgentToolsRequest) -> ContextAgentToolsResponse` | `Context.agent_tools(request: ContextAgentToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `ContextStore.append(request: ContextAppendRequest) -> ContextAppendResponse` | `Context.append(key: str, content: str, request: ContextAppendRequest \| None = None) -> int` | 2 positional, bare result |
| `ContextStore.blackboard_action(request: ContextBlackboardActionRequest) -> ContextBlackboardActionResponse` | `Context.blackboard_action(action: BlackboardAction, request: ContextBlackboardActionRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.check_storage_path(request: ContextCheckStoragePathRequest) -> ContextCheckStoragePathResponse` | `Context.check_storage_path(filename: str, request: ContextCheckStoragePathRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.clear(request: ContextClearRequest) -> None` | `Context.clear(request: ContextClearRequest \| None = None) -> None` | request optional |
| `ContextStore.close() -> None` | `Context.close() -> None` | rename only |
| `ContextStore.compare_document(request: ContextDocumentCompareRequest) -> ContextDocumentCompareResponse` | `Context.compare_document(key: str, queries: list[DocumentQuery], request: ContextDocumentCompareRequest \| None = None) -> str` | 2 positional, bare result |
| `ContextStore.delete(request: ContextDeleteRequest) -> ContextDeleteResponse` | `Context.delete(key: str, request: ContextDeleteRequest \| None = None) -> ContextDeleteResponse` | 1 positional |
| `ContextStore.document_stats(request: ContextDocumentStatsRequest) -> ContextDocumentStatsResponse` | `Context.document_stats(key: str, request: ContextDocumentStatsRequest \| None = None) -> ContextDocumentStatsResponse` | 1 positional |
| `ContextStore.get(request: ContextGetRequest) -> ContextGetResponse` | `Context.get(key: str, request: ContextGetRequest \| None = None) -> ContextEntry \| None` | 1 positional, bare result |
| `ContextStore.grep(request: ContextGrepRequest) -> ContextGrepResponse` | `Context.grep(key: str, pattern: str, request: ContextGrepRequest \| None = None) -> list[GrepMatch]` | 2 positional, bare result |
| `ContextStore.handle_id() -> str` | `Context.handle_id() -> str` | rename only |
| `ContextStore.has(request: ContextHasRequest) -> ContextHasResponse` | `Context.has(key: str, request: ContextHasRequest \| None = None) -> bool` | 1 positional, bare result |
| `ContextStore.inspect_document(request: ContextDocumentInspectRequest) -> ContextDocumentInspectResponse` | `Context.inspect_document(key: str, request: ContextDocumentInspectRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.list(request: ContextListRequest) -> ContextListResponse` | `Context.list(request: ContextListRequest \| None = None) -> list[ContextEntry]` | request optional, bare result |
| `ContextStore.list_formatted(request: ContextListFormattedRequest) -> ContextListFormattedResponse` | `Context.list_formatted(request: ContextListFormattedRequest \| None = None) -> str` | request optional, bare result |
| `ContextStore.list_sections(request: ContextSectionsRequest) -> ContextSectionsResponse` | `Context.list_sections(key: str, request: ContextSectionsRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.patch(request: ContextPatchRequest) -> ContextPatchResponse` | `Context.patch(key: str, path: str, content: Any, request: ContextPatchRequest \| None = None) -> int` | 3 positional, bare result |
| `ContextStore.project(request: ContextProjectRequest) -> ContextProjectResponse` | `Context.project(key: str, path: str, request: ContextProjectRequest \| None = None) -> str` | 2 positional, bare result |
| `ContextStore.prompt(request: ContextPromptRequest) -> ContextPromptResponse` | `Context.prompt(request: ContextPromptRequest \| None = None) -> str` | request optional, bare result |
| `ContextStore.read_bytes(request: ContextReadBytesRequest) -> ContextReadBytesResponse` | `Context.read_bytes(key: str, request: ContextReadBytesRequest \| None = None) -> ByteSlice \| None` | 1 positional, bare result |
| `ContextStore.read_document(request: ContextDocumentReadRequest) -> ContextDocumentReadResponse` | `Context.read_document(key: str, request: ContextDocumentReadRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.read_file(request: ContextFileReadRequest) -> ContextFileReadResponse` | `Context.read_file(filename: str, request: ContextFileReadRequest \| None = None) -> ContextFileReadResponse` | 1 positional |
| `ContextStore.read_formatted_slice(request: ContextReadFormattedRequest) -> ContextReadFormattedResponse` | `Context.read_formatted_slice(key: str, request: ContextReadFormattedRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.read_lines(request: ContextReadLinesRequest) -> ContextReadLinesResponse` | `Context.read_lines(key: str, request: ContextReadLinesRequest \| None = None) -> LineSlice \| None` | 1 positional, bare result |
| `ContextStore.replace_lines(request: ContextReplaceLinesRequest) -> ContextReplaceLinesResponse` | `Context.replace_lines(key: str, replacement: str, request: ContextReplaceLinesRequest \| None = None) -> int` | 2 positional, bare result |
| `ContextStore.search_document(request: ContextDocumentSearchRequest) -> ContextDocumentSearchResponse` | `Context.search_document(key: str, query: str, request: ContextDocumentSearchRequest \| None = None) -> str` | 2 positional, bare result |
| `ContextStore.search_formatted(request: ContextSearchFormattedRequest) -> ContextSearchFormattedResponse` | `Context.search_formatted(key: str, query: str, request: ContextSearchFormattedRequest \| None = None) -> str` | 2 positional, bare result |
| `ContextStore.section(request: ContextSectionRequest) -> ContextSectionResponse` | `Context.section(key: str, request: ContextSectionRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.set(request: ContextSetRequest) -> ContextSetResponse` | `Context.set(key: str, value: Any, request: ContextSetRequest \| None = None) -> ContextSetResponse` | 2 positional |
| `ContextStore.storage_directory() -> str \| None` | `Context.storage_directory() -> str \| None` | rename only |
| `ContextStore.tool_action(request: ContextToolActionRequest) -> ContextToolActionResponse` | `Context.tool_action(tool: ContextToolName, request: ContextToolActionRequest \| None = None) -> str` | 1 positional, bare result |
| `ContextStore.write_file(request: ContextFileWriteRequest) -> ContextFileWriteResponse` | `Context.write_file(filename: str, content: str, request: ContextFileWriteRequest \| None = None) -> ContextFileWriteResponse` | 2 positional |

### `ControlPlaneServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ControlPlaneServer.create(client: IshClient, request: ControlPlaneStartRequest) -> ControlPlaneServer` | `ControlPlaneServer(request: ControlPlaneStartRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ControlPlaneServer.attach(client: IshClient, handle: str) -> ControlPlaneServer` | `ControlPlaneServer.attach(handle: str, client: IshClient \| None = None) -> ControlPlaneServer` | constructor |
| `ControlPlaneServer.address() -> str \| None` | `ControlPlaneServer.address() -> str \| None` | unchanged |
| `ControlPlaneServer.admin_api_key() -> str \| None` | `ControlPlaneServer.admin_api_key() -> str \| None` | unchanged |
| `ControlPlaneServer.close() -> None` | `ControlPlaneServer.close() -> None` | unchanged |
| `ControlPlaneServer.database_path() -> str \| None` | `ControlPlaneServer.database_path() -> str \| None` | unchanged |
| `ControlPlaneServer.handle_id() -> str` | `ControlPlaneServer.handle_id() -> str` | unchanged |
| `ControlPlaneServer.host() -> str \| None` | `ControlPlaneServer.host() -> str \| None` | unchanged |
| `ControlPlaneServer.port() -> int \| None` | `ControlPlaneServer.port() -> int \| None` | unchanged |
| `ControlPlaneServer.status(request: ControlPlaneStatusRequest) -> ControlPlaneStatus` | `ControlPlaneServer.status(request: ControlPlaneStatusRequest \| None = None) -> ControlPlaneStatus` | request optional |
| `ControlPlaneServer.stop(request: ControlPlaneStopRequest) -> ControlPlaneStopResult` | `ControlPlaneServer.stop(request: ControlPlaneStopRequest \| None = None) -> ControlPlaneStopResult` | request optional |
| `ControlPlaneServer.url() -> str \| None` | `ControlPlaneServer.url() -> str \| None` | unchanged |
| `ControlPlaneServer.workspace() -> str \| None` | `ControlPlaneServer.workspace() -> str \| None` | unchanged |

### `CycleDetector`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `CycleDetector.create(client: IshClient, request: CycleDetectorCreateRequest) -> CycleDetector` | `CycleDetector(request: CycleDetectorCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `CycleDetector.attach(client: IshClient, handle: str) -> CycleDetector` | `CycleDetector.attach(handle: str, client: IshClient \| None = None) -> CycleDetector` | constructor |
| `CycleDetector.before_tool(request: CycleDetectorBeforeToolRequest) -> CycleDetectorBeforeToolResponse` | `CycleDetector.before_tool(request: CycleDetectorBeforeToolRequest \| None = None) -> CycleDetectorBeforeToolResponse` | request optional |
| `CycleDetector.close() -> None` | `CycleDetector.close() -> None` | unchanged |
| `CycleDetector.handle_id() -> str` | `CycleDetector.handle_id() -> str` | unchanged |
| `CycleDetector.history(request: CycleDetectorHistoryRequest) -> CycleDetectorHistoryResponse` | `CycleDetector.history(request: CycleDetectorHistoryRequest \| None = None) -> list[CycleRecord]` | request optional, bare result |
| `CycleDetector.record(request: CycleDetectorRecordRequest) -> CycleDetectorRecordResponse` | `CycleDetector.record(tool_name: str, request: CycleDetectorRecordRequest \| None = None) -> CycleDetectorRecordResponse` | 1 positional |
| `CycleDetector.record_event(request: CycleDetectorRecordEventRequest) -> CycleDetectorRecordEventResponse` | `CycleDetector.record_event(tool_name: str, request: CycleDetectorRecordEventRequest \| None = None) -> CycleDetectorRecordEventResponse` | 1 positional |

### `DataPlanePolicy`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DataPlanePolicy.create(client: IshClient, request: DataPolicyCreateRequest) -> DataPlanePolicy` | `DataPlanePolicy(request: DataPolicyCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `DataPlanePolicy.attach(client: IshClient, handle: str) -> DataPlanePolicy` | `DataPlanePolicy.attach(handle: str, client: IshClient \| None = None) -> DataPlanePolicy` | constructor |
| `DataPlanePolicy.check(request: DataPolicyCheckRequest) -> DataPolicyCheckResponse` | `DataPlanePolicy.check(request: DataPolicyCheckRequest \| None = None) -> bool` | request optional, bare result |
| `DataPlanePolicy.check_with_engine(request: DataPolicyEngineCheckRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineCheckResponse` | `DataPlanePolicy.check_with_engine(request: DataPolicyEngineCheckRequest \| None = None, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineCheckResponse` | request optional |
| `DataPlanePolicy.close() -> None` | `DataPlanePolicy.close() -> None` | unchanged |
| `DataPlanePolicy.describe(request: DataPolicyDescribeRequest) -> DataPolicyDescribeResponse` | `DataPlanePolicy.describe(request: DataPolicyDescribeRequest \| None = None) -> DataPolicyDescribeResponse` | request optional |
| `DataPlanePolicy.handle_id() -> str` | `DataPlanePolicy.handle_id() -> str` | unchanged |
| `DataPlanePolicy.normalize_callback_result(request: DataPolicyNormalizeCallbackResultRequest) -> PolicyDecision` | `DataPlanePolicy.normalize_callback_result(action: PolicyCallbackAction, result: Any, request: DataPolicyNormalizeCallbackResultRequest \| None = None) -> PolicyDecision` | 2 positional |
| `DataPlanePolicy.payload_length(request: DataPolicyPayloadLengthRequest) -> DataPolicyPayloadLengthResponse` | `DataPlanePolicy.payload_length(request: DataPolicyPayloadLengthRequest \| None = None) -> int` | request optional, bare result |
| `DataPlanePolicy.sanitize(request: DataPolicySanitizeRequest) -> DataPolicySanitizeResponse` | `DataPlanePolicy.sanitize(request: DataPolicySanitizeRequest \| None = None) -> str` | request optional, bare result |
| `DataPlanePolicy.sanitize_nested(request: DataPolicySanitizeNestedRequest) -> DataPolicySanitizeNestedResponse` | `DataPlanePolicy.sanitize_nested(request: DataPolicySanitizeNestedRequest \| None = None) -> Any` | request optional, bare result |
| `DataPlanePolicy.sanitize_with_engine(request: DataPolicyEngineSanitizeRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineSanitizeResponse` | `DataPlanePolicy.sanitize_with_engine(request: DataPolicyEngineSanitizeRequest \| None = None, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> str` | request optional, bare result |
| `DataPlanePolicy.unmask_with_engine(request: DataPolicyEngineUnmaskRequest, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> DataPolicyEngineUnmaskResponse` | `DataPlanePolicy.unmask_with_engine(masker_handle: str, request: DataPolicyEngineUnmaskRequest \| None = None, policy_engine: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> Any` | 1 positional, bare result |
| `DataPlanePolicy.with_engine(engine: ToolHandler) -> DataPlanePolicy` | `DataPlanePolicy.with_engine(engine: ToolHandler) -> DataPlanePolicy` | unchanged |

### `DecisionsClient`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DecisionsClient.__init__(client: IshClient, options: DecisionsClientOptions) -> None` | `DecisionsClient(client: IshClient \| None = None)` | constructor; `DecisionsClientOptions` removed |
| `DecisionsClient.close() -> None` | `DecisionsClient.close() -> None` | unchanged |
| `DecisionsClient.decide(request: ModelDecideRequest) -> ModelDecideResponse` | `DecisionsClient.decide(input: str, questions: list[DecisionQuestion], request: ModelDecideRequest \| None = None) -> ModelDecideResponse` | 2 positional |
| `DecisionsClient.handle_id() -> str` | `DecisionsClient.handle_id() -> str` | unchanged |

### `DocumentIndex`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DocumentIndex.create(client: IshClient, request: DocumentIndexCreateRequest) -> DocumentIndex` | `DocumentIndex(source: str, request: DocumentIndexCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `DocumentIndex.attach(client: IshClient, handle: str) -> DocumentIndex` | `DocumentIndex.attach(handle: str, client: IshClient \| None = None) -> DocumentIndex` | constructor |
| `DocumentIndex.close() -> None` | `DocumentIndex.close() -> None` | unchanged |
| `DocumentIndex.compare(request: DocumentIndexCompareRequest) -> DocumentIndexCompareResponse` | `DocumentIndex.compare(queries: list[DocumentQuery], request: DocumentIndexCompareRequest \| None = None) -> str` | 1 positional, bare result |
| `DocumentIndex.handle_id() -> str` | `DocumentIndex.handle_id() -> str` | unchanged |
| `DocumentIndex.inspect(request: DocumentIndexInspectRequest) -> DocumentIndexInspectResponse` | `DocumentIndex.inspect(request: DocumentIndexInspectRequest \| None = None) -> str` | request optional, bare result |
| `DocumentIndex.read(request: DocumentIndexReadRequest) -> DocumentIndexReadResponse` | `DocumentIndex.read(request: DocumentIndexReadRequest \| None = None) -> str` | request optional, bare result |
| `DocumentIndex.search(request: DocumentIndexSearchRequest) -> DocumentIndexSearchResponse` | `DocumentIndex.search(query: str, request: DocumentIndexSearchRequest \| None = None) -> str` | 1 positional, bare result |
| `DocumentIndex.stats(request: DocumentIndexStatsRequest) -> DocumentIndexStatsResponse` | `DocumentIndex.stats(request: DocumentIndexStatsRequest \| None = None) -> DocumentIndexStatsResponse` | request optional |

### `DurableMailbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DurableMailbox.create(client: IshClient, request: EventsDurableMailboxOpenRequest) -> DurableMailbox` | `DurableMailbox(path: str, request: EventsDurableMailboxOpenRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `DurableMailbox.attach(client: IshClient, handle: str) -> DurableMailbox` | `DurableMailbox.attach(handle: str, client: IshClient \| None = None) -> DurableMailbox` | constructor |
| `DurableMailbox.ack(request: EventsDurableMailboxAckRequest) -> EventsDurableMailboxAckResponse` | `DurableMailbox.ack(seq: int, lease_token: str, request: EventsDurableMailboxAckRequest \| None = None) -> bool` | 2 positional, bare result |
| `DurableMailbox.claim(request: EventsDurableMailboxClaimRequest) -> EventsDurableMailboxClaimResponse` | `DurableMailbox.claim(request: EventsDurableMailboxClaimRequest \| None = None) -> MailboxClaim \| None` | request optional, bare result |
| `DurableMailbox.close() -> None` | `DurableMailbox.close() -> None` | unchanged |
| `DurableMailbox.handle_id() -> str` | `DurableMailbox.handle_id() -> str` | unchanged |
| `DurableMailbox.pop(request: EventsDurableMailboxPopRequest) -> EventsDurableMailboxPopResponse` | `DurableMailbox.pop(request: EventsDurableMailboxPopRequest \| None = None) -> MailboxMessage \| None` | request optional, bare result |
| `DurableMailbox.send(request: EventsDurableMailboxSendRequest) -> EventsDurableMailboxSendResponse` | `DurableMailbox.send(topic: str, payload: Any, request: EventsDurableMailboxSendRequest \| None = None) -> int` | 2 positional, bare result |
| `DurableMailbox.stats(request: EventsDurableMailboxStatsRequest) -> EventsDurableMailboxStatsResponse` | `DurableMailbox.stats(request: EventsDurableMailboxStatsRequest \| None = None) -> EventsDurableMailboxStatsResponse` | request optional |

### `DurableWorkflow`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `DurableWorkflow.create(client: IshClient, request: PersistenceCreateRequest, options: DurableWorkflowOptions) -> DurableWorkflow` | `DurableWorkflow(workflow_id: str \| None = None, request: PersistenceCreateRequest \| None = None, client: IshClient \| None = None)` | constructor; `DurableWorkflowOptions` removed |
| `DurableWorkflow.borrow(client: IshClient, handle: str, options: DurableWorkflowOptions) -> DurableWorkflow` | `DurableWorkflow.borrow(handle: str, workflow_id: str \| None = None, client: IshClient \| None = None) -> DurableWorkflow` | constructor; `DurableWorkflowOptions` removed |
| `DurableWorkflow.approve(request: WorkflowApproveRequest) -> None` | `DurableWorkflow.approve(snapshot_id: str, request: WorkflowApproveRequest \| None = None) -> None` | 1 positional |
| `DurableWorkflow.close() -> None` | `DurableWorkflow.close() -> None` | unchanged |
| `DurableWorkflow.decide_step(request: WorkflowStepDecisionRequest) -> WorkflowStepDecisionResponse` | `DurableWorkflow.decide_step(request: WorkflowStepDecisionRequest \| None = None) -> WorkflowStepDecisionResponse` | request optional |
| `DurableWorkflow.handle_id() -> str` | `DurableWorkflow.handle_id() -> str` | unchanged |
| `DurableWorkflow.reconcile_claim(request: WorkflowReconcileClaimRequest) -> WorkflowReconcileClaimResponse` | `DurableWorkflow.reconcile_claim(step_name: str, step_key: str, resolution: ReconcileResolution, process_stopped: bool, request: WorkflowReconcileClaimRequest \| None = None) -> WorkflowReconcileClaimResponse` | 4 positional |
| `DurableWorkflow.reject(request: WorkflowRejectRequest) -> None` | `DurableWorkflow.reject(snapshot_id: str, request: WorkflowRejectRequest \| None = None) -> None` | 1 positional |
| `DurableWorkflow.retry_policy(request: WorkflowRetryPolicyRequest) -> WorkflowRetryPolicyResponse` | `DurableWorkflow.retry_policy(request: WorkflowRetryPolicyRequest \| None = None) -> WorkflowRetryPolicyResponse` | request optional |
| `DurableWorkflow.run_graph(request: WorkflowGraphRunRequest, handlers: dict[str, ToolHandler], fallback: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> WorkflowGraphRunResponse` | `DurableWorkflow.run_graph(graph: WorkflowGraph, initial_state: Any, handlers: dict[str, ToolHandler], request: WorkflowGraphRunRequest \| None = None, fallback: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> WorkflowGraphRunResponse` | 2 positional |
| `DurableWorkflow.run_host_step(request: WorkflowCallbackStepRunRequest, handler: ToolHandler, cancellation: Cancellation \| None=None) -> WorkflowCallbackStepRunResponse` | `DurableWorkflow.run_host_step(step_name: str, step_key: str, handler: ToolHandler, request: WorkflowCallbackStepRunRequest \| None = None, cancellation: Cancellation \| None=None) -> WorkflowCallbackStepRunResponse` | 2 positional |
| `DurableWorkflow.run_step(request: WorkflowRunStepRequest, cancellation: Cancellation \| None=None) -> WorkflowRunStepResponse` | `DurableWorkflow.run_step(operation: str, request: WorkflowRunStepRequest \| None = None, cancellation: Cancellation \| None=None) -> WorkflowRunStepResponse` | 1 positional |
| `DurableWorkflow.step_key(request: WorkflowStepKeyRequest) -> WorkflowStepKeyResponse` | `DurableWorkflow.step_key(step_name: str, request: WorkflowStepKeyRequest \| None = None) -> str` | 1 positional, bare result |
| `DurableWorkflow.steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | `DurableWorkflow.steps(request: PersistenceWorkflowStepsRequest \| None = None) -> PersistenceWorkflowStepsResponse` | request optional |
| `DurableWorkflow.validate_graph(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | `DurableWorkflow.validate_graph(request: WorkflowGraphValidateRequest \| None = None) -> WorkflowGraphValidateResponse` | request optional |

### `EvaluationClient`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `EvaluationClient.__init__(client: IshClient) -> None` | `EvaluationClient(client: IshClient \| None = None)` | constructor |
| `EvaluationClient.aggregate(request: EvalAggregateRequest) -> EvalAggregateResponse` | `EvaluationClient.aggregate(request: EvalAggregateRequest \| None = None) -> EvalAggregateResponse` | request optional |
| `EvaluationClient.aggregate_by_tag(request: EvalAggregateByTagRequest) -> EvalAggregateByTagResponse` | `EvaluationClient.aggregate_by_tag(artifact: EvalArtifact, request: EvalAggregateByTagRequest \| None = None) -> EvalAggregateByTagResponse` | 1 positional |
| `EvaluationClient.assert_case(request: EvalAssertRequest) -> EvalAssertResponse` | `EvaluationClient.assert_case(request: EvalAssertRequest \| None = None) -> EvalAssertResponse` | request optional |
| `EvaluationClient.build_suite(request: EvalSuiteRequest) -> EvalSuiteResponse` | `EvaluationClient.build_suite(cases: list[EvalArtifactCase], request: EvalSuiteRequest \| None = None) -> EvalSuiteResponse` | 1 positional |
| `EvaluationClient.case_id(request: EvalCaseIdRequest) -> EvalCaseIdResponse` | `EvaluationClient.case_id(request: EvalCaseIdRequest \| None = None) -> str` | request optional, bare result |
| `EvaluationClient.claim_run(request: EvalRunClaimRequest) -> EvalRunClaimResponse` | `EvaluationClient.claim_run(run_id: str, request: EvalRunClaimRequest \| None = None) -> EvalRunClaimResponse` | 1 positional |
| `EvaluationClient.close() -> None` | `EvaluationClient.close() -> None` | unchanged |
| `EvaluationClient.diff(request: EvalDiffRequest) -> EvalDiffResponse` | `EvaluationClient.diff(request: EvalDiffRequest \| None = None) -> EvalDiffResponse` | request optional |
| `EvaluationClient.evaluate_case(request: EvalCaseRequest) -> EvalCaseResponse` | `EvaluationClient.evaluate_case(request: EvalCaseRequest \| None = None) -> EvalCaseResponse` | request optional |
| `EvaluationClient.finish_run(request: EvalRunFinishRequest) -> EvalRunFinishResponse` | `EvaluationClient.finish_run(request: EvalRunFinishRequest \| None = None) -> EvalRunFinishResponse` | request optional |
| `EvaluationClient.format_scoreboard(request: EvalFormatScoreboardRequest) -> EvalFormatScoreboardResponse` | `EvaluationClient.format_scoreboard(suite: Any, request: EvalFormatScoreboardRequest \| None = None) -> str` | 1 positional, bare result |
| `EvaluationClient.get_run(request: EvalRunGetRequest) -> EvalRunGetResponse` | `EvaluationClient.get_run(run_id: str, request: EvalRunGetRequest \| None = None) -> EvalArtifact \| None` | 1 positional, bare result |
| `EvaluationClient.handle_id() -> str` | `EvaluationClient.handle_id() -> str` | unchanged |
| `EvaluationClient.list_runs(request: EvalRunListRequest) -> EvalRunListResponse` | `EvaluationClient.list_runs(request: EvalRunListRequest \| None = None) -> list[EvalRunSummary]` | request optional, bare result |
| `EvaluationClient.normalize_concurrency(request: EvalNormalizeConcurrencyRequest) -> EvalNormalizeConcurrencyResponse` | `EvaluationClient.normalize_concurrency(request: EvalNormalizeConcurrencyRequest \| None = None) -> int` | request optional, bare result |
| `EvaluationClient.parse_jsonl(request: EvalParseJsonlRequest) -> EvalParseJsonlResponse` | `EvaluationClient.parse_jsonl(text: str, request: EvalParseJsonlRequest \| None = None) -> list[JsonlCase]` | 1 positional, bare result |
| `EvaluationClient.prepare_run(request: EvalRunPrepareRequest) -> EvalRunPrepareResponse` | `EvaluationClient.prepare_run(cases: list[EvalCase], request: EvalRunPrepareRequest \| None = None) -> EvalRunPrepareResponse` | 1 positional |
| `EvaluationClient.quality_gate(request: EvalQualityGateRequest) -> EvalQualityGateResponse` | `EvaluationClient.quality_gate(artifact: EvalArtifact, policy: Any, request: EvalQualityGateRequest \| None = None) -> EvalQualityGateResponse` | 2 positional |
| `EvaluationClient.record_run_case(request: EvalRunRecordCaseRequest) -> EvalRunRecordCaseResponse` | `EvaluationClient.record_run_case(request: EvalRunRecordCaseRequest \| None = None) -> EvalRunRecordCaseResponse` | request optional |
| `EvaluationClient.release_run_claim(request: EvalRunReleaseRequest) -> EvalRunReleaseResponse` | `EvaluationClient.release_run_claim(run_id: str, request: EvalRunReleaseRequest \| None = None) -> EvalRunReleaseResponse` | 1 positional |
| `EvaluationClient.replay_artifact(request: EvalReplayArtifactRequest) -> EvalReplayArtifactResponse` | `EvaluationClient.replay_artifact(artifact: EvalArtifact, request: EvalReplayArtifactRequest \| None = None) -> EvalReplayArtifactResponse` | 1 positional |
| `EvaluationClient.save_claimed_run(request: EvalRunSaveClaimedRequest) -> EvalRunSaveClaimedResponse` | `EvaluationClient.save_claimed_run(run_id: str, artifact: EvalArtifact, request: EvalRunSaveClaimedRequest \| None = None) -> EvalRunSaveClaimedResponse` | 2 positional |
| `EvaluationClient.save_run(request: EvalRunSaveRequest) -> EvalRunSaveResponse` | `EvaluationClient.save_run(run_id: str, artifact: EvalArtifact, request: EvalRunSaveRequest \| None = None) -> EvalRunSaveResponse` | 2 positional |
| `EvaluationClient.validate_cases(request: EvalValidateCasesRequest) -> EvalValidateCasesResponse` | `EvaluationClient.validate_cases(cases: list[Any], request: EvalValidateCasesRequest \| None = None) -> list[EvalArtifactCase]` | 1 positional, bare result |

### `EventBus`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `EventBus.create(client: IshClient, request: EventsCreateRequest) -> EventBus` | `EventBus(request: EventsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `EventBus.attach(client: IshClient, handle: str) -> EventBus` | `EventBus.attach(handle: str, client: IshClient \| None = None) -> EventBus` | constructor |
| `EventBus.agent_tools(request: EventsAgentToolsRequest) -> EventsAgentToolsResponse` | `EventBus.agent_tools(request: EventsAgentToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `EventBus.callback_plan(request: EventsCallbackPlanRequest) -> EventsCallbackPlanResponse` | `EventBus.callback_plan(topic: str, request: EventsCallbackPlanRequest \| None = None) -> list[CallbackPlan]` | 1 positional, bare result |
| `EventBus.clear_delivery_failures(request: EventsClearFailuresRequest) -> None` | `EventBus.clear_delivery_failures(request: EventsClearFailuresRequest \| None = None) -> None` | request optional |
| `EventBus.clear_history(request: EventsClearHistoryRequest) -> None` | `EventBus.clear_history(request: EventsClearHistoryRequest \| None = None) -> None` | request optional |
| `EventBus.close() -> None` | `EventBus.close() -> None` | unchanged |
| `EventBus.delivery_failures(request: EventsFailuresRequest) -> EventsFailuresResponse` | `EventBus.delivery_failures(request: EventsFailuresRequest \| None = None) -> list[Any]` | request optional, bare result |
| `EventBus.handle_id() -> str` | `EventBus.handle_id() -> str` | unchanged |
| `EventBus.history(request: EventsHistoryRequest) -> EventsHistoryResponse` | `EventBus.history(request: EventsHistoryRequest \| None = None) -> list[BusEvent]` | request optional, bare result |
| `EventBus.inbox(request: EventsInboxRequest) -> EventsInboxResponse` | `EventBus.inbox(request: EventsInboxRequest \| None = None) -> list[BusEvent]` | request optional, bare result |
| `EventBus.matches_topic(request: EventsMatchesTopicRequest) -> EventsMatchesTopicResponse` | `EventBus.matches_topic(request: EventsMatchesTopicRequest \| None = None) -> bool` | request optional, bare result |
| `EventBus.poll(request: EventsPollRequest, cancellation: Cancellation \| None=None) -> EventsPollResponse` | `EventBus.poll(request: EventsPollRequest \| None = None, cancellation: Cancellation \| None=None) -> EventsPollResponse` | request optional |
| `EventBus.publish(request: EventsPublishRequest) -> EventsPublishResponse` | `EventBus.publish(request: EventsPublishRequest \| None = None) -> EventsPublishResponse` | request optional |
| `EventBus.publish_batch(request: EventsPublishBatchRequest) -> EventsPublishBatchResponse` | `EventBus.publish_batch(events: list[EventDraft], request: EventsPublishBatchRequest \| None = None) -> EventsPublishBatchResponse` | 1 positional |
| `EventBus.record_callback_failure(request: EventsCallbackFailureRequest) -> None` | `EventBus.record_callback_failure(event_id: str, topic: str, handler_label: str, request: EventsCallbackFailureRequest \| None = None) -> None` | 3 positional |
| `EventBus.record_failure(request: EventsRecordFailureRequest) -> None` | `EventBus.record_failure(failure: Any, request: EventsRecordFailureRequest \| None = None) -> None` | 1 positional |
| `EventBus.register_callback(request: EventsCallbackRegisterRequest) -> EventsCallbackRegisterResponse` | `EventBus.register_callback(callback_id: str, request: EventsCallbackRegisterRequest \| None = None) -> str` | 1 positional, bare result |
| `EventBus.run_tool(request: EventsToolActionRequest) -> EventsToolActionResponse` | `EventBus.run_tool(name: str, request: EventsToolActionRequest \| None = None) -> EventsToolActionResponse` | 1 positional |
| `EventBus.subscribe(request: EventsSubscribeRequest) -> EventsSubscribeResponse` | `EventBus.subscribe(request: EventsSubscribeRequest \| None = None) -> str \| None` | request optional, bare result |
| `EventBus.topic_grammar() -> TopicGrammar \| None` | `EventBus.topic_grammar() -> TopicGrammar \| None` | unchanged |
| `EventBus.unregister_callback(request: EventsCallbackUnregisterRequest) -> EventsCallbackUnregisterResponse` | `EventBus.unregister_callback(registration_id: str, request: EventsCallbackUnregisterRequest \| None = None) -> bool` | 1 positional, bare result |
| `EventBus.unsubscribe(request: EventsUnsubscribeRequest) -> EventsUnsubscribeResponse` | `EventBus.unsubscribe(request: EventsUnsubscribeRequest \| None = None) -> bool` | request optional, bare result |

### `GuardrailChecker` → `Guardrail`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `GuardrailChecker.create(client: IshClient, request: GuardrailCreateRequest) -> GuardrailChecker` | `Guardrail(request: GuardrailCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `GuardrailChecker.attach(client: IshClient, handle: str) -> GuardrailChecker` | `Guardrail.attach(handle: str, client: IshClient \| None = None) -> Guardrail` | constructor |
| `GuardrailChecker.check(request: GuardrailCheckRequest) -> GuardrailCheckResponse` | `Guardrail.check(payload: str, request: GuardrailCheckRequest \| None = None) -> GuardrailViolation \| None` | 1 positional, bare result |
| `GuardrailChecker.check_all(request: GuardrailCheckAllRequest) -> GuardrailCheckAllResponse` | `Guardrail.check_all(handles: list[str], stage: GuardrailStage, payload: str, request: GuardrailCheckAllRequest \| None = None) -> StageViolation \| None` | 3 positional, bare result |
| `GuardrailChecker.close() -> None` | `Guardrail.close() -> None` | rename only |
| `GuardrailChecker.handle_id() -> str` | `Guardrail.handle_id() -> str` | rename only |

### `HttpServerPolicy`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `HttpServerPolicy.__init__(client: IshClient) -> None` | `HttpServerPolicy(client: IshClient \| None = None)` | constructor |
| `HttpServerPolicy.close() -> None` | `HttpServerPolicy.close() -> None` | unchanged |
| `HttpServerPolicy.configure_webhooks(request: ServerConfigureWebhooksRequest) -> ServerConfigureWebhooksResponse` | `HttpServerPolicy.configure_webhooks(request: ServerConfigureWebhooksRequest \| None = None) -> ServerConfigureWebhooksResponse` | request optional |
| `HttpServerPolicy.handle_id() -> str` | `HttpServerPolicy.handle_id() -> str` | unchanged |
| `HttpServerPolicy.json_body(request: ServerJsonBodyRequest) -> ServerJsonBodyResponse` | `HttpServerPolicy.json_body(data: Any, request: ServerJsonBodyRequest \| None = None) -> ServerJsonBodyResponse` | 1 positional |
| `HttpServerPolicy.notify_webhook(request: ServerNotifyWebhookRequest) -> ServerNotifyWebhookResponse` | `HttpServerPolicy.notify_webhook(url: str, snapshot_id: str, reason: str, action: Any, request: ServerNotifyWebhookRequest \| None = None) -> ServerNotifyWebhookResponse` | 4 positional |
| `HttpServerPolicy.plan_route(request: ServerRouteRequest) -> HttpRoutePlan` | `HttpServerPolicy.plan_route(method: str, target: str, request: ServerRouteRequest \| None = None) -> HttpRoutePlan` | 2 positional |
| `HttpServerPolicy.response_plan(request: ServerResponsePlanRequest) -> ServerResponsePlanResponse` | `HttpServerPolicy.response_plan(request: ServerResponsePlanRequest \| None = None) -> ServerResponsePlanResponse` | request optional |
| `HttpServerPolicy.sse_frame(request: ServerSseFrameRequest) -> ServerSseFrameResponse` | `HttpServerPolicy.sse_frame(request: ServerSseFrameRequest \| None = None) -> str` | request optional, bare result |
| `HttpServerPolicy.stream_plan(request: ServerStreamPlanRequest) -> ServerStreamPlanResponse` | `HttpServerPolicy.stream_plan(format: StreamFormat, request: ServerStreamPlanRequest \| None = None) -> ServerStreamPlanResponse` | 1 positional |
| `HttpServerPolicy.stream_record(request: ServerStreamRecordRequest) -> ServerStreamRecordResponse` | `HttpServerPolicy.stream_record(format: StreamFormat, data: Any, request: ServerStreamRecordRequest \| None = None) -> str` | 2 positional, bare result |
| `HttpServerPolicy.validate_bind(request: ServerValidateBindRequest) -> ServerValidateBindResponse` | `HttpServerPolicy.validate_bind(request: ServerValidateBindRequest \| None = None) -> ServerValidateBindResponse` | request optional |
| `HttpServerPolicy.validate_request(request: ServerValidateRequestRequest) -> ServerValidateRequestResponse` | `HttpServerPolicy.validate_request(request: ServerValidateRequestRequest \| None = None) -> ServerValidateRequestResponse` | request optional |

### `McpClient`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpClient.create(client: IshClient, request: McpTransportStartRequest) -> McpClient` | `McpClient(request: McpTransportStartRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `McpClient.attach(client: IshClient, handle: str) -> McpClient` | `McpClient.attach(handle: str, client: IshClient \| None = None) -> McpClient` | constructor |
| `McpClient.agent_tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | `McpClient.agent_tools(request: McpTransportAgentToolsRequest \| None = None, cancellation: Cancellation \| None=None) -> list[ToolDescriptor]` | request optional, bare result |
| `McpClient.call_tool(request: McpTransportCallToolRequest) -> McpTransportCallToolResponse` | `McpClient.call_tool(name: str, request: McpTransportCallToolRequest \| None = None) -> str` | 1 positional, bare result |
| `McpClient.close() -> None` | `McpClient.close() -> None` | unchanged |
| `McpClient.get_prompt(request: McpTransportGetPromptRequest) -> McpTransportGetPromptResponse` | `McpClient.get_prompt(name: str, request: McpTransportGetPromptRequest \| None = None) -> Any` | 1 positional, bare result |
| `McpClient.handle_id() -> str` | `McpClient.handle_id() -> str` | unchanged |
| `McpClient.list_prompts(request: McpTransportListPromptsRequest) -> McpTransportListPromptsResponse` | `McpClient.list_prompts(request: McpTransportListPromptsRequest \| None = None) -> list[Any]` | request optional, bare result |
| `McpClient.list_resources(request: McpTransportListResourcesRequest) -> McpTransportListResourcesResponse` | `McpClient.list_resources(request: McpTransportListResourcesRequest \| None = None) -> list[Any]` | request optional, bare result |
| `McpClient.list_tools(request: McpTransportListToolsRequest) -> McpTransportListToolsResponse` | `McpClient.list_tools(request: McpTransportListToolsRequest \| None = None) -> list[Any]` | request optional, bare result |
| `McpClient.notify(request: McpTransportNotifyRequest, cancellation: Cancellation \| None=None) -> None` | `McpClient.notify(method: str, request: McpTransportNotifyRequest \| None = None, cancellation: Cancellation \| None=None) -> None` | 1 positional |
| `McpClient.read_resource(request: McpTransportReadResourceRequest) -> McpTransportReadResourceResponse` | `McpClient.read_resource(uri: str, request: McpTransportReadResourceRequest \| None = None) -> Any` | 1 positional, bare result |
| `McpClient.request(request: McpTransportRequestRequest) -> McpTransportRequestResponse` | `McpClient.request(method: str, request: McpTransportRequestRequest \| None = None) -> Any` | 1 positional, bare result |
| `McpClient.transport() -> McpTransportKind \| None` | `McpClient.transport() -> McpTransportKind \| None` | unchanged |

### `McpServer`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpServer.create(client: IshClient, request: McpServerCreateRequest) -> McpServer` | `McpServer(request: McpServerCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `McpServer.attach(client: IshClient, handle: str) -> McpServer` | `McpServer.attach(handle: str, client: IshClient \| None = None) -> McpServer` | constructor |
| `McpServer.close() -> None` | `McpServer.close() -> None` | unchanged |
| `McpServer.configure(request: McpServerConfigureRequest) -> None` | `McpServer.configure(request: McpServerConfigureRequest \| None = None) -> None` | request optional |
| `McpServer.handle(request: McpServerHandleRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerHandleResponse` | `McpServer.handle(request_: Any, handlers: dict[str, ToolHandler], request: McpServerHandleRequest \| None = None, cancellation: Cancellation \| None=None) -> Any \| None` | 1 positional, member `request` escaped as `request_`, bare result |
| `McpServer.handle_id() -> str` | `McpServer.handle_id() -> str` | unchanged |
| `McpServer.register(request: McpServerRegisterRequest) -> McpServerRegisterResponse` | `McpServer.register(kind: str, descriptor: Any, has_handler: bool, request: McpServerRegisterRequest \| None = None) -> McpServerRegisterResponse` | 3 positional |
| `McpServer.serve_stdio(request: McpServerServeStdioRequest, handlers: dict[str, ToolHandler], cancellation: Cancellation \| None=None) -> McpServerServeStdioResponse` | `McpServer.serve_stdio(handlers: dict[str, ToolHandler], request: McpServerServeStdioRequest \| None = None, cancellation: Cancellation \| None=None) -> int` | request optional, bare result |

### `McpToolSet`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `McpToolSet.create(client: IshClient, request: McpTransportStartRequest) -> McpToolSet` | `McpToolSet(request: McpTransportStartRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `McpToolSet.borrow(client: IshClient, handle: str) -> McpToolSet` | `McpToolSet.borrow(handle: str, client: IshClient \| None = None) -> McpToolSet` | constructor |
| `McpToolSet.close() -> None` | `McpToolSet.close() -> None` | unchanged |
| `McpToolSet.handle_id() -> str` | `McpToolSet.handle_id() -> str` | unchanged |
| `McpToolSet.tools(request: McpTransportAgentToolsRequest, cancellation: Cancellation \| None=None) -> McpTransportAgentToolsResponse` | `McpToolSet.tools(request: McpTransportAgentToolsRequest \| None = None, cancellation: Cancellation \| None=None) -> list[ToolDescriptor]` | request optional, bare result |

### `MemoryStore` → `Memory`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `MemoryStore.create(client: IshClient, request: MemoryCreateRequest) -> MemoryStore` | `Memory(request: MemoryCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `MemoryStore.attach(client: IshClient, handle: str) -> MemoryStore` | `Memory.attach(handle: str, client: IshClient \| None = None) -> Memory` | constructor |
| `MemoryStore.agent_tools(request: MemoryAgentToolsRequest) -> MemoryAgentToolsResponse` | `Memory.agent_tools(request: MemoryAgentToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `MemoryStore.clear(request: MemoryClearRequest) -> None` | `Memory.clear(request: MemoryClearRequest \| None = None) -> None` | request optional |
| `MemoryStore.close() -> None` | `Memory.close() -> None` | rename only |
| `MemoryStore.get(request: MemoryGetRequest) -> MemoryGetResponse` | `Memory.get(key: str, request: MemoryGetRequest \| None = None) -> str \| None` | 1 positional, bare result |
| `MemoryStore.get_system_prompt_block(request: MemoryPromptRequest) -> MemoryPromptResponse` | `Memory.get_system_prompt_block(request: MemoryPromptRequest \| None = None) -> str` | request optional, bare result |
| `MemoryStore.handle_id() -> str` | `Memory.handle_id() -> str` | rename only |
| `MemoryStore.recall_formatted(request: MemoryRecallRequest) -> MemoryRecallResponse` | `Memory.recall_formatted(query: str, request: MemoryRecallRequest \| None = None) -> str` | 1 positional, bare result |
| `MemoryStore.search(request: MemorySearchRequest) -> MemorySearchResponse` | `Memory.search(query: str, request: MemorySearchRequest \| None = None) -> MemorySearchResponse` | 1 positional |
| `MemoryStore.store(request: MemoryStoreRequest) -> None` | `Memory.store(key: str, content: str, request: MemoryStoreRequest \| None = None) -> None` | 2 positional |

### `MetricsInterceptor`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `MetricsInterceptor.create(client: IshClient, request: MetricsCreateRequest) -> MetricsInterceptor` | `MetricsInterceptor(request: MetricsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `MetricsInterceptor.attach(client: IshClient, handle: str) -> MetricsInterceptor` | `MetricsInterceptor.attach(handle: str, client: IshClient \| None = None) -> MetricsInterceptor` | constructor |
| `MetricsInterceptor.close() -> None` | `MetricsInterceptor.close() -> None` | unchanged |
| `MetricsInterceptor.handle_id() -> str` | `MetricsInterceptor.handle_id() -> str` | unchanged |
| `MetricsInterceptor.observer(request: MetricsObserverRequest) -> MetricsObserverResponse` | `MetricsInterceptor.observer(request: MetricsObserverRequest \| None = None) -> LifecycleObserver` | request optional, bare result |
| `MetricsInterceptor.on_lifecycle(request: MetricsOnLifecycleRequest) -> None` | `MetricsInterceptor.on_lifecycle(request_: Any, request: MetricsOnLifecycleRequest \| None = None) -> None` | 1 positional, member `request` escaped as `request_` |
| `MetricsInterceptor.record_call(request: MetricsRecordCallRequest) -> None` | `MetricsInterceptor.record_call(request: MetricsRecordCallRequest \| None = None) -> None` | request optional |
| `MetricsInterceptor.record_error(request: MetricsRecordErrorRequest) -> None` | `MetricsInterceptor.record_error(request: MetricsRecordErrorRequest \| None = None) -> None` | request optional |
| `MetricsInterceptor.snapshot(request: MetricsSnapshotRequest) -> MetricsSnapshotResponse` | `MetricsInterceptor.snapshot(request: MetricsSnapshotRequest \| None = None) -> MetricsSnapshotResponse` | request optional |

### `ModelProviders`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ModelProviders.__init__(client: IshClient) -> None` | `ModelProviders(client: IshClient \| None = None)` | constructor |
| `ModelProviders.anthropic(request: ModelConfigRequest) -> ModelConfigResponse` | `ModelProviders.anthropic(request: ModelConfigRequest \| None = None) -> ModelConfig` | request optional, bare result |
| `ModelProviders.close() -> None` | `ModelProviders.close() -> None` | unchanged |
| `ModelProviders.gemini(request: ModelConfigRequest) -> ModelConfigResponse` | `ModelProviders.gemini(request: ModelConfigRequest \| None = None) -> ModelConfig` | request optional, bare result |
| `ModelProviders.handle_id() -> str` | `ModelProviders.handle_id() -> str` | unchanged |
| `ModelProviders.openai_chat(request: ModelConfigRequest) -> ModelConfigResponse` | `ModelProviders.openai_chat(request: ModelConfigRequest \| None = None) -> ModelConfig` | request optional, bare result |
| `ModelProviders.openai_compatible(request: ModelConfigRequest) -> ModelConfigResponse` | `ModelProviders.openai_compatible(request: ModelConfigRequest \| None = None) -> ModelConfig` | request optional, bare result |
| `ModelProviders.openai_responses(request: ModelConfigRequest) -> ModelConfigResponse` | `ModelProviders.openai_responses(request: ModelConfigRequest \| None = None) -> ModelConfig` | request optional, bare result |
| `ModelProviders.resolve(request: ModelConfigRequest) -> ModelConfigResponse` | `ModelProviders.resolve(request: ModelConfigRequest \| None = None) -> ModelConfig` | request optional, bare result |

### `OTelInterceptor`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `OTelInterceptor.create(client: IshClient, request: OtelExporterCreateRequest) -> OTelInterceptor` | `OTelInterceptor(request: OtelExporterCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `OTelInterceptor.attach(client: IshClient, handle: str) -> OTelInterceptor` | `OTelInterceptor.attach(handle: str, client: IshClient \| None = None) -> OTelInterceptor` | constructor |
| `OTelInterceptor.close() -> None` | `OTelInterceptor.close() -> None` | unchanged |
| `OTelInterceptor.describe(request: OtelExporterDescribeRequest) -> OtelExporterDescribeResponse` | `OTelInterceptor.describe(request: OtelExporterDescribeRequest \| None = None) -> OtelExporterDescribeResponse` | request optional |
| `OTelInterceptor.disabled() -> bool \| None` | `OTelInterceptor.disabled() -> bool \| None` | unchanged |
| `OTelInterceptor.endpoint() -> str \| None` | `OTelInterceptor.endpoint() -> str \| None` | unchanged |
| `OTelInterceptor.export_to_memory() -> bool \| None` | `OTelInterceptor.export_to_memory() -> bool \| None` | unchanged |
| `OTelInterceptor.exported_spans(request: OtelExporterSpansRequest) -> OtelExporterSpansResponse` | `OTelInterceptor.exported_spans(request: OtelExporterSpansRequest \| None = None) -> OtelExporterSpansResponse` | request optional |
| `OTelInterceptor.genai() -> bool \| None` | `OTelInterceptor.genai() -> bool \| None` | unchanged |
| `OTelInterceptor.handle_id() -> str` | `OTelInterceptor.handle_id() -> str` | unchanged |
| `OTelInterceptor.observer(request: OtelExporterObserverRequest) -> OtelExporterObserverResponse` | `OTelInterceptor.observer(request: OtelExporterObserverRequest \| None = None) -> LifecycleObserver` | request optional, bare result |
| `OTelInterceptor.on_lifecycle(request: OtelExporterOnLifecycleRequest) -> None` | `OTelInterceptor.on_lifecycle(request_: Any, request: OtelExporterOnLifecycleRequest \| None = None) -> None` | 1 positional, member `request` escaped as `request_` |
| `OTelInterceptor.preset() -> str \| None` | `OTelInterceptor.preset() -> str \| None` | unchanged |
| `OTelInterceptor.service_name() -> str \| None` | `OTelInterceptor.service_name() -> str \| None` | unchanged |
| `OTelInterceptor.trace_export_data() -> str \| None` | `OTelInterceptor.trace_export_data() -> str \| None` | unchanged |

### `ObjectTable`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ObjectTable.create(client: IshClient, request: DataObjectCreateRequest) -> ObjectTable` | `ObjectTable(request: DataObjectCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `ObjectTable.attach(client: IshClient, handle: str) -> ObjectTable` | `ObjectTable.attach(handle: str, client: IshClient \| None = None) -> ObjectTable` | constructor |
| `ObjectTable.clear(request: DataObjectClearRequest) -> None` | `ObjectTable.clear(request: DataObjectClearRequest \| None = None) -> None` | request optional |
| `ObjectTable.close() -> None` | `ObjectTable.close() -> None` | unchanged |
| `ObjectTable.contains(request: DataObjectContainsRequest) -> DataObjectContainsResponse` | `ObjectTable.contains(reference: str, request: DataObjectContainsRequest \| None = None) -> bool` | 1 positional, bare result |
| `ObjectTable.delete(request: DataObjectDeleteRequest) -> DataObjectDeleteResponse` | `ObjectTable.delete(reference: str, request: DataObjectDeleteRequest \| None = None) -> bool` | 1 positional, bare result |
| `ObjectTable.get(request: DataObjectGetRequest) -> DataObjectGetResponse` | `ObjectTable.get(reference: str, request: DataObjectGetRequest \| None = None) -> DataObjectGetResponse` | 1 positional |
| `ObjectTable.get_string(request: DataObjectGetStrRequest) -> DataObjectGetStrResponse` | `ObjectTable.get_string(reference: str, request: DataObjectGetStrRequest \| None = None) -> str \| None` | 1 positional, bare result |
| `ObjectTable.handle_id() -> str` | `ObjectTable.handle_id() -> str` | unchanged |
| `ObjectTable.len(request: DataObjectLenRequest) -> DataObjectLenResponse` | `ObjectTable.len(request: DataObjectLenRequest \| None = None) -> int` | request optional, bare result |
| `ObjectTable.store(request: DataObjectStoreRequest) -> DataObjectStoreResponse` | `ObjectTable.store(request: DataObjectStoreRequest \| None = None) -> str` | request optional, bare result |

### `PermissionsManager` → `Permissions`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PermissionsManager.create(client: IshClient, request: PermissionsCreateRequest) -> PermissionsManager` | `Permissions(request: PermissionsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `PermissionsManager.attach(client: IshClient, handle: str) -> PermissionsManager` | `Permissions.attach(handle: str, client: IshClient \| None = None) -> Permissions` | constructor |
| `PermissionsManager.check_file_tool(request: PermissionsCheckFileToolRequest) -> PermissionsCheckFileToolResponse` | `Permissions.check_file_tool(tool_name: str, path: str, request: PermissionsCheckFileToolRequest \| None = None) -> bool \| None` | 2 positional, bare result |
| `PermissionsManager.check_tool_call(request: PermissionsCheckToolCallRequest) -> PermissionsCheckToolCallResponse` | `Permissions.check_tool_call(request: PermissionsCheckToolCallRequest \| None = None) -> PermissionsCheckToolCallResponse` | request optional |
| `PermissionsManager.close() -> None` | `Permissions.close() -> None` | rename only |
| `PermissionsManager.describe(request: PermissionsDescribeRequest) -> PermissionsDescribeResponse` | `Permissions.describe(request: PermissionsDescribeRequest \| None = None) -> PermissionsDescribeResponse` | request optional |
| `PermissionsManager.explain(request: PermissionsCheckRequest) -> PermissionsCheckResponse` | `Permissions.explain(request: PermissionsCheckRequest \| None = None) -> PermissionsCheckResponse` | request optional |
| `PermissionsManager.explain_file_tool(request: PermissionsExplainFileToolRequest) -> PermissionsExplainFileToolResponse` | `Permissions.explain_file_tool(tool_name: str, path: str, request: PermissionsExplainFileToolRequest \| None = None) -> Any \| None` | 2 positional, bare result |
| `PermissionsManager.handle_id() -> str` | `Permissions.handle_id() -> str` | rename only |

### `PersistenceStore` → `Persistence`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PersistenceStore.create(client: IshClient, request: PersistenceCreateRequest) -> PersistenceStore` | `Persistence(request: PersistenceCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `PersistenceStore.attach(client: IshClient, handle: str) -> PersistenceStore` | `Persistence.attach(handle: str, client: IshClient \| None = None) -> Persistence` | constructor |
| `PersistenceStore.await_durable_ack(request: PersistenceAwaitDurableAckRequest) -> PersistenceAwaitDurableAckResponse` | `Persistence.await_durable_ack(seq: int, request: PersistenceAwaitDurableAckRequest \| None = None) -> PersistenceAwaitDurableAckResponse` | 1 positional |
| `PersistenceStore.claim_irreversible_intent(request: PersistenceIntentClaimIrreversibleRequest) -> PersistenceIntentClaimIrreversibleResponse` | `Persistence.claim_irreversible_intent(intent: SideEffectIntent, request: PersistenceIntentClaimIrreversibleRequest \| None = None) -> PersistenceIntentClaimIrreversibleResponse` | 1 positional |
| `PersistenceStore.claim_resume(request: PersistenceSnapshotClaimResumeRequest) -> PersistenceSnapshotClaimResumeResponse` | `Persistence.claim_resume(snapshot_id: str, claim_token: str, expected_revision: int, request: PersistenceSnapshotClaimResumeRequest \| None = None) -> bool` | 3 positional, bare result |
| `PersistenceStore.clear_diagnostics(request: PersistenceTelemetryRequest) -> None` | `Persistence.clear_diagnostics(action: TelemetryAction, request: PersistenceTelemetryRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.close() -> None` | `Persistence.close() -> None` | rename only |
| `PersistenceStore.commit_latency_samples(request: PersistenceLatencySamplesRequest) -> PersistenceLatencySamplesResponse` | `Persistence.commit_latency_samples(request: PersistenceLatencySamplesRequest \| None = None) -> list[float]` | request optional, bare result |
| `PersistenceStore.db_path() -> str \| None` | `Persistence.db_path() -> str \| None` | rename only |
| `PersistenceStore.diagnostics(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | `Persistence.diagnostics(action: TelemetryAction, request: PersistenceTelemetryRequest \| None = None) -> PersistenceTelemetryResponse` | 1 positional |
| `PersistenceStore.finish_resume(request: PersistenceSnapshotFinishResumeRequest) -> PersistenceSnapshotFinishResumeResponse` | `Persistence.finish_resume(snapshot_id: str, claim_token: str, status: ResumeFinishStatus, request: PersistenceSnapshotFinishResumeRequest \| None = None) -> bool` | 3 positional, bare result |
| `PersistenceStore.finish_side_effect(request: PersistenceSideEffectFinishRequest) -> None` | `Persistence.finish_side_effect(intent_id: str, request: PersistenceSideEffectFinishRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.finish_trace(request: PersistenceTraceFinishRequest) -> None` | `Persistence.finish_trace(request: PersistenceTraceFinishRequest \| None = None) -> None` | request optional |
| `PersistenceStore.flush(request: PersistenceFlushRequest) -> PersistenceFlushResponse` | `Persistence.flush(request: PersistenceFlushRequest \| None = None) -> int` | request optional, bare result |
| `PersistenceStore.get_commit_latency_percentiles(request: PersistenceTelemetryRequest) -> PersistenceTelemetryResponse` | `Persistence.get_commit_latency_percentiles(action: TelemetryAction, request: PersistenceTelemetryRequest \| None = None) -> PersistenceTelemetryResponse` | 1 positional |
| `PersistenceStore.get_intent(request: PersistenceIntentGetRequest) -> PersistenceIntentGetResponse` | `Persistence.get_intent(request: PersistenceIntentGetRequest \| None = None) -> StoredSideEffectIntent \| None` | request optional, bare result |
| `PersistenceStore.get_intent_by_idempotency_key(request: PersistenceIntentGetByKeyRequest) -> PersistenceIntentGetByKeyResponse` | `Persistence.get_intent_by_idempotency_key(request: PersistenceIntentGetByKeyRequest \| None = None) -> StoredSideEffectIntent \| None` | request optional, bare result |
| `PersistenceStore.get_resume_claim(request: PersistenceSnapshotGetResumeClaimRequest) -> PersistenceSnapshotGetResumeClaimResponse` | `Persistence.get_resume_claim(snapshot_id: str, request: PersistenceSnapshotGetResumeClaimRequest \| None = None) -> ResumeClaim \| None` | 1 positional, bare result |
| `PersistenceStore.get_ring_buffer_stats(request: PersistenceRingBufferStatsRequest) -> PersistenceRingBufferStatsResponse` | `Persistence.get_ring_buffer_stats(request: PersistenceRingBufferStatsRequest \| None = None) -> PersistenceRingBufferStatsResponse` | request optional |
| `PersistenceStore.get_session_messages(request: PersistenceSessionGetMessagesRequest) -> PersistenceSessionGetMessagesResponse` | `Persistence.get_session_messages(request: PersistenceSessionGetMessagesRequest \| None = None) -> list[StoredMessage]` | request optional, bare result |
| `PersistenceStore.get_snapshot(request: PersistenceSnapshotGetRequest) -> PersistenceSnapshotGetResponse` | `Persistence.get_snapshot(snapshot_id: str, request: PersistenceSnapshotGetRequest \| None = None) -> PersistenceSnapshotGetResponse` | 1 positional |
| `PersistenceStore.get_step(request: PersistenceStepGetRequest) -> PersistenceStepGetResponse` | `Persistence.get_step(request: PersistenceStepGetRequest \| None = None) -> StepRecord \| None` | request optional, bare result |
| `PersistenceStore.get_step_result(request: PersistenceStepResultRequest) -> PersistenceStepResultResponse` | `Persistence.get_step_result(workflow_id: str, step_name: str, request: PersistenceStepResultRequest \| None = None) -> StepResultRecord \| None` | 2 positional, bare result |
| `PersistenceStore.get_workflow_steps(request: PersistenceWorkflowStepsRequest) -> PersistenceWorkflowStepsResponse` | `Persistence.get_workflow_steps(request: PersistenceWorkflowStepsRequest \| None = None) -> PersistenceWorkflowStepsResponse` | request optional |
| `PersistenceStore.handle_id() -> str` | `Persistence.handle_id() -> str` | rename only |
| `PersistenceStore.list_spans(request: PersistenceSpanListRequest) -> PersistenceSpanListResponse` | `Persistence.list_spans(trace_id: str, request: PersistenceSpanListRequest \| None = None) -> list[Span]` | 1 positional, bare result |
| `PersistenceStore.list_spans_by_trace(request: PersistenceSpanListAllRequest) -> PersistenceSpanListAllResponse` | `Persistence.list_spans_by_trace(request: PersistenceSpanListAllRequest \| None = None) -> list[TraceSpans]` | request optional, bare result |
| `PersistenceStore.list_traces(request: PersistenceTraceListRequest) -> PersistenceTraceListResponse` | `Persistence.list_traces(request: PersistenceTraceListRequest \| None = None) -> list[TraceSummary]` | request optional, bare result |
| `PersistenceStore.list_workflows(request: PersistenceWorkflowListRequest) -> PersistenceWorkflowListResponse` | `Persistence.list_workflows(request: PersistenceWorkflowListRequest \| None = None) -> list[WorkflowSummary]` | request optional, bare result |
| `PersistenceStore.log_span(request: PersistenceSpanLogRequest) -> None` | `Persistence.log_span(span_id: str, trace_id: str, name: str, request: PersistenceSpanLogRequest \| None = None) -> None` | 3 positional |
| `PersistenceStore.prepare_side_effect(request: PersistenceSideEffectPrepareRequest) -> PersistenceSideEffectPrepareResponse` | `Persistence.prepare_side_effect(intent: Any, request: PersistenceSideEffectPrepareRequest \| None = None) -> PersistenceSideEffectPrepareResponse` | 1 positional |
| `PersistenceStore.reconcile_resume(request: PersistenceSnapshotReconcileResumeRequest) -> PersistenceSnapshotReconcileResumeResponse` | `Persistence.reconcile_resume(snapshot_id: str, resolution: ResumeResolution, process_stopped: bool, request: PersistenceSnapshotReconcileResumeRequest \| None = None) -> bool` | 3 positional, bare result |
| `PersistenceStore.record_commit_latency(request: PersistenceTelemetryRequest) -> None` | `Persistence.record_commit_latency(action: TelemetryAction, request: PersistenceTelemetryRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.record_diagnostic(request: PersistenceTelemetryRequest) -> None` | `Persistence.record_diagnostic(action: TelemetryAction, request: PersistenceTelemetryRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.resolve_side_effect_status(request: PersistenceSideEffectResolveStatusRequest) -> PersistenceSideEffectResolveStatusResponse` | `Persistence.resolve_side_effect_status(intent_id: str, request: PersistenceSideEffectResolveStatusRequest \| None = None) -> PersistenceSideEffectResolveStatusResponse` | 1 positional |
| `PersistenceStore.save_intent(request: PersistenceIntentSaveRequest) -> PersistenceIntentSaveResponse` | `Persistence.save_intent(intent: SideEffectIntent, request: PersistenceIntentSaveRequest \| None = None) -> int` | 1 positional, bare result |
| `PersistenceStore.save_session_message(request: PersistenceSessionSaveMessageRequest) -> None` | `Persistence.save_session_message(request: PersistenceSessionSaveMessageRequest \| None = None) -> None` | request optional |
| `PersistenceStore.save_snapshot(request: PersistenceSnapshotSaveRequest) -> None` | `Persistence.save_snapshot(request: PersistenceSnapshotSaveRequest \| None = None) -> None` | request optional |
| `PersistenceStore.save_snapshot_claimed(request: PersistenceSnapshotSaveClaimedRequest) -> PersistenceSnapshotSaveClaimedResponse` | `Persistence.save_snapshot_claimed(snapshot_id: str, expected_revision: int, claim_token: str, payload: Any, request: PersistenceSnapshotSaveClaimedRequest \| None = None) -> PersistenceSnapshotSaveClaimedResponse` | 4 positional |
| `PersistenceStore.save_step(request: PersistenceStepSaveRequest) -> PersistenceStepSaveResponse` | `Persistence.save_step(request: PersistenceStepSaveRequest \| None = None) -> str` | request optional, bare result |
| `PersistenceStore.set_diagnostic_capacity(request: PersistenceTelemetryRequest) -> None` | `Persistence.set_diagnostic_capacity(action: TelemetryAction, request: PersistenceTelemetryRequest \| None = None) -> None` | 1 positional |
| `PersistenceStore.start_trace(request: PersistenceTraceStartRequest) -> None` | `Persistence.start_trace(request: PersistenceTraceStartRequest \| None = None) -> None` | request optional |
| `PersistenceStore.update_intent_status(request: PersistenceIntentUpdateRequest) -> PersistenceIntentUpdateResponse` | `Persistence.update_intent_status(request: PersistenceIntentUpdateRequest \| None = None) -> int` | request optional, bare result |
| `PersistenceStore.wal_mode(request: PersistenceInfoRequest) -> PersistenceInfoResponse` | `Persistence.wal_mode(request: PersistenceInfoRequest \| None = None) -> WalMode` | request optional, bare result |

### `Plan`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Plan.create(client: IshClient, request: PlanCreateRequest) -> Plan` | `Plan(request: PlanCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `Plan.attach(client: IshClient, handle: str) -> Plan` | `Plan.attach(handle: str, client: IshClient \| None = None) -> Plan` | constructor |
| `Plan.agent_tools(request: PlanAgentToolsRequest) -> PlanAgentToolsResponse` | `Plan.agent_tools(request: PlanAgentToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `Plan.close() -> None` | `Plan.close() -> None` | unchanged |
| `Plan.handle_id() -> str` | `Plan.handle_id() -> str` | unchanged |
| `Plan.steps(request: PlanStepsRequest) -> PlanStepsResponse` | `Plan.steps(request: PlanStepsRequest \| None = None) -> list[PlanStep]` | request optional, bare result |
| `Plan.to_markdown(request: PlanMarkdownRequest) -> PlanMarkdownResponse` | `Plan.to_markdown(request: PlanMarkdownRequest \| None = None) -> PlanMarkdownResponse` | request optional |
| `Plan.update_steps(request: PlanUpdateRequest) -> PlanUpdateResponse` | `Plan.update_steps(steps: list[PlanStepUpdate], request: PlanUpdateRequest \| None = None) -> str` | 1 positional, bare result |

### `ProgressiveContext`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ProgressiveContext.borrow(client: IshClient, handle: str, options: ProgressiveContextOptions) -> ProgressiveContext` | `ProgressiveContext.borrow(handle: str, default_key: str \| None = None, client: IshClient \| None = None) -> ProgressiveContext` | constructor; `ProgressiveContextOptions` removed |
| `ProgressiveContext.agent_tools(request: ContextAgentToolsRequest) -> ContextAgentToolsResponse` | `ProgressiveContext.agent_tools(request: ContextAgentToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `ProgressiveContext.close() -> None` | `ProgressiveContext.close() -> None` | unchanged |
| `ProgressiveContext.handle_id() -> str` | `ProgressiveContext.handle_id() -> str` | unchanged |

### `PromptAssembler`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PromptAssembler.__init__(client: IshClient) -> None` | `PromptAssembler(client: IshClient \| None = None)` | constructor |
| `PromptAssembler.assemble(request: PromptAssembleRequest) -> PromptAssembleResponse` | `PromptAssembler.assemble(request: PromptAssembleRequest \| None = None) -> str` | request optional, bare result |
| `PromptAssembler.close() -> None` | `PromptAssembler.close() -> None` | unchanged |
| `PromptAssembler.handle_id() -> str` | `PromptAssembler.handle_id() -> str` | unchanged |

### `PromptCache`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `PromptCache.__init__(client: IshClient) -> None` | `PromptCache(client: IshClient \| None = None)` | constructor |
| `PromptCache.close() -> None` | `PromptCache.close() -> None` | unchanged |
| `PromptCache.handle_id() -> str` | `PromptCache.handle_id() -> str` | unchanged |
| `PromptCache.mark_cacheable_text(request: ModelCacheableTextRequest) -> ModelCacheableTextResponse` | `PromptCache.mark_cacheable_text(content: str, request: ModelCacheableTextRequest \| None = None) -> CacheableBlock` | 1 positional, bare result |

### `RemoteAgent`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `RemoteAgent.__init__(client: IshClient, options: RemoteAgentOptions) -> None` | `RemoteAgent(url: str \| None = None, api_key: str \| None = None, timeout: float \| None = None, client: IshClient \| None = None)` | constructor; `RemoteAgentOptions` removed |
| `RemoteAgent.close() -> None` | `RemoteAgent.close() -> None` | unchanged |
| `RemoteAgent.handle_id() -> str` | `RemoteAgent.handle_id() -> str` | unchanged |
| `RemoteAgent.run(request: RemoteAgentRunRequest, cancellation: Cancellation \| None=None) -> RemoteAgentRunResponse` | `RemoteAgent.run(prompt: str, request: RemoteAgentRunRequest \| None = None, cancellation: Cancellation \| None=None) -> Any` | 1 positional, bare result |

### `RunnerCheckpointStore`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `RunnerCheckpointStore.create(client: IshClient, request: PersistenceCreateRequest) -> RunnerCheckpointStore` | `RunnerCheckpointStore(request: PersistenceCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `RunnerCheckpointStore.borrow(client: IshClient, handle: str) -> RunnerCheckpointStore` | `RunnerCheckpointStore.borrow(handle: str, client: IshClient \| None = None) -> RunnerCheckpointStore` | constructor |
| `RunnerCheckpointStore.close() -> None` | `RunnerCheckpointStore.close() -> None` | unchanged |
| `RunnerCheckpointStore.flush(request: PersistenceFlushRequest) -> None` | `RunnerCheckpointStore.flush(request: PersistenceFlushRequest \| None = None) -> None` | request optional |
| `RunnerCheckpointStore.get(request: RunnerCheckpointGetRequest) -> RunnerCheckpointGetResponse` | `RunnerCheckpointStore.get(run_id: str, request: RunnerCheckpointGetRequest \| None = None) -> Any \| None` | 1 positional, bare result |
| `RunnerCheckpointStore.handle_id() -> str` | `RunnerCheckpointStore.handle_id() -> str` | unchanged |
| `RunnerCheckpointStore.reconcile(request: RunnerCheckpointReconcileRequest) -> RunnerCheckpointReconcileResponse` | `RunnerCheckpointStore.reconcile(run_id: str, expected_revision: int, sequence: int, state: Any, request: RunnerCheckpointReconcileRequest \| None = None) -> Any \| None` | 4 positional, bare result |

### `RunnerRegisters`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `RunnerRegisters.create(client: IshClient, request: RunnerRegistersCreateRequest) -> RunnerRegisters` | `RunnerRegisters(request: RunnerRegistersCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `RunnerRegisters.attach(client: IshClient, handle: str) -> RunnerRegisters` | `RunnerRegisters.attach(handle: str, client: IshClient \| None = None) -> RunnerRegisters` | constructor |
| `RunnerRegisters.close() -> None` | `RunnerRegisters.close() -> None` | unchanged |
| `RunnerRegisters.copy(request: RunnerRegistersCloneRequest) -> RunnerRegistersCloneResponse` | `RunnerRegisters.copy(request: RunnerRegistersCloneRequest \| None = None) -> str` | request optional, bare result |
| `RunnerRegisters.defer(request: RunnerRegistersDeferRequest) -> RunnerRegistersDeferResponse` | `RunnerRegisters.defer(key: str, request: RunnerRegistersDeferRequest \| None = None) -> int` | 1 positional, bare result |
| `RunnerRegisters.finish(request: RunnerRegistersFinishRequest) -> RunnerRegistersFinishResponse` | `RunnerRegisters.finish(key: str, request: RunnerRegistersFinishRequest \| None = None) -> bool` | 1 positional, bare result |
| `RunnerRegisters.get(request: RunnerRegistersGetRequest) -> RunnerRegistersGetResponse` | `RunnerRegisters.get(register: RegisterScope, request: RunnerRegistersGetRequest \| None = None) -> Any` | 1 positional, bare result |
| `RunnerRegisters.handle_id() -> str` | `RunnerRegisters.handle_id() -> str` | unchanged |
| `RunnerRegisters.publish(request: RunnerRegistersPublishRequest) -> RunnerRegistersPublishResponse` | `RunnerRegisters.publish(key: str, request: RunnerRegistersPublishRequest \| None = None) -> int` | 1 positional, bare result |
| `RunnerRegisters.set(request: RunnerRegistersSetRequest) -> None` | `RunnerRegisters.set(register: RegisterScope, request: RunnerRegistersSetRequest \| None = None) -> None` | 1 positional |

### `Sandbox`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Sandbox.create(client: IshClient, request: SandboxCreateRequest) -> Sandbox` | `Sandbox(request: SandboxCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `Sandbox.attach(client: IshClient, handle: str) -> Sandbox` | `Sandbox.attach(handle: str, client: IshClient \| None = None) -> Sandbox` | constructor |
| `Sandbox.agent_tools(request: SandboxToolsRequest) -> SandboxToolsResponse` | `Sandbox.agent_tools(request: SandboxToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `Sandbox.assess_profile(request: SandboxAssessRequest) -> SandboxAssessResponse` | `Sandbox.assess_profile(profile: Any, capabilities: Any, request: SandboxAssessRequest \| None = None) -> SandboxAssessResponse` | 2 positional |
| `Sandbox.close() -> None` | `Sandbox.close() -> None` | unchanged |
| `Sandbox.delete(request: SandboxDeleteRequest) -> SandboxDeleteResponse` | `Sandbox.delete(path: str, request: SandboxDeleteRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.edit_file(request: SandboxEditFileRequest) -> SandboxEditFileResponse` | `Sandbox.edit_file(path: str, target: str, request: SandboxEditFileRequest \| None = None) -> str` | 2 positional, bare result |
| `Sandbox.evaluate_expression(request: SandboxEvalExpressionRequest) -> SandboxEvalExpressionResponse` | `Sandbox.evaluate_expression(code: str, request: SandboxEvalExpressionRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.execute(request: SandboxExecuteRequest, cancellation: Cancellation \| None=None) -> SandboxExecuteResponse` | `Sandbox.execute(command: str, request: SandboxExecuteRequest \| None = None, cancellation: Cancellation \| None=None) -> str` | 1 positional, bare result |
| `Sandbox.execute_process(request: SandboxProcessExecuteRequest) -> ProcessExecution` | `Sandbox.execute_process(command: str, request: SandboxProcessExecuteRequest \| None = None) -> ProcessExecution` | 1 positional |
| `Sandbox.format_process_output(request: SandboxProcessFormatRequest) -> SandboxProcessFormatResponse` | `Sandbox.format_process_output(request: SandboxProcessFormatRequest \| None = None) -> SandboxProcessFormatResponse` | request optional |
| `Sandbox.glob(request: SandboxGlobRequest) -> SandboxGlobResponse` | `Sandbox.glob(request: SandboxGlobRequest \| None = None) -> str` | request optional, bare result |
| `Sandbox.grep(request: SandboxGrepRequest) -> SandboxGrepResponse` | `Sandbox.grep(query: str, request: SandboxGrepRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.handle_id() -> str` | `Sandbox.handle_id() -> str` | unchanged |
| `Sandbox.kernel_isolation_backend() -> str \| None` | `Sandbox.kernel_isolation_backend() -> str \| None` | unchanged |
| `Sandbox.list(request: SandboxLsRequest) -> SandboxLsResponse` | `Sandbox.list(request: SandboxLsRequest \| None = None) -> str` | request optional, bare result |
| `Sandbox.process_options(request: SandboxProcessOptionsRequest) -> SandboxProcessOptionsResponse` | `Sandbox.process_options(request: SandboxProcessOptionsRequest \| None = None) -> SandboxProcessOptionsResponse` | request optional |
| `Sandbox.read_file(request: SandboxReadFileRequest) -> SandboxReadFileResponse` | `Sandbox.read_file(path: str, request: SandboxReadFileRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.resolve(request: SandboxResolveRequest) -> SandboxResolveResponse` | `Sandbox.resolve(path: str, request: SandboxResolveRequest \| None = None) -> str` | 1 positional, bare result |
| `Sandbox.root_dir() -> str \| None` | `Sandbox.root_dir() -> str \| None` | unchanged |
| `Sandbox.run_wasi_module(request: SandboxWasmExecuteRequest) -> SandboxWasmExecuteResponse` | `Sandbox.run_wasi_module(module_b64: str, request: SandboxWasmExecuteRequest \| None = None) -> SandboxWasmExecuteResponse` | 1 positional |
| `Sandbox.write_file(request: SandboxWriteFileRequest) -> SandboxWriteFileResponse` | `Sandbox.write_file(path: str, request: SandboxWriteFileRequest \| None = None) -> str` | 1 positional, bare result |

### `Scratchpad`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `Scratchpad.create(client: IshClient, request: ScratchpadCreateRequest) -> Scratchpad` | `Scratchpad(request: ScratchpadCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `Scratchpad.attach(client: IshClient, handle: str) -> Scratchpad` | `Scratchpad.attach(handle: str, client: IshClient \| None = None) -> Scratchpad` | constructor |
| `Scratchpad.close() -> None` | `Scratchpad.close() -> None` | unchanged |
| `Scratchpad.export(request: ScratchpadExportRequest) -> ScratchpadExportResponse` | `Scratchpad.export(request: ScratchpadExportRequest \| None = None) -> ScratchpadExportResponse` | request optional |
| `Scratchpad.get(request: ScratchpadGetRequest) -> ScratchpadGetResponse` | `Scratchpad.get(key: str, request: ScratchpadGetRequest \| None = None) -> ScratchpadGetResponse` | 1 positional |
| `Scratchpad.handle_id() -> str` | `Scratchpad.handle_id() -> str` | unchanged |
| `Scratchpad.merge(request: ScratchpadMergeRequest) -> ScratchpadMergeResponse` | `Scratchpad.merge(entries: Any, request: ScratchpadMergeRequest \| None = None) -> ScratchpadMergeResponse` | 1 positional |
| `Scratchpad.node_id() -> str \| None` | `Scratchpad.node_id() -> str \| None` | unchanged |
| `Scratchpad.normalize_entries(request: ScratchpadNormalizeEntriesRequest) -> ScratchpadNormalizeEntriesResponse` | `Scratchpad.normalize_entries(request: ScratchpadNormalizeEntriesRequest \| None = None) -> ScratchpadNormalizeEntriesResponse` | request optional |
| `Scratchpad.set(request: ScratchpadSetRequest) -> None` | `Scratchpad.set(key: str, value: Any, request: ScratchpadSetRequest \| None = None) -> None` | 2 positional |

### `SecretMasker`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SecretMasker.create(client: IshClient, request: SecurityMaskerCreateRequest) -> SecretMasker` | `SecretMasker(request: SecurityMaskerCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `SecretMasker.attach(client: IshClient, handle: str) -> SecretMasker` | `SecretMasker.attach(handle: str, client: IshClient \| None = None) -> SecretMasker` | constructor |
| `SecretMasker.close() -> None` | `SecretMasker.close() -> None` | unchanged |
| `SecretMasker.handle_id() -> str` | `SecretMasker.handle_id() -> str` | unchanged |
| `SecretMasker.has_token(request: SecurityMaskerHasRequest) -> SecurityMaskerHasResponse` | `SecretMasker.has_token(request: SecurityMaskerHasRequest \| None = None) -> bool` | request optional, bare result |
| `SecretMasker.info(request: SecurityMaskerInfoRequest) -> SecurityMaskerInfoResponse` | `SecretMasker.info(request: SecurityMaskerInfoRequest \| None = None) -> SecurityMaskerInfoResponse` | request optional |
| `SecretMasker.is_valid_token(request: SecurityMaskerValidRequest) -> SecurityMaskerValidResponse` | `SecretMasker.is_valid_token(request: SecurityMaskerValidRequest \| None = None) -> bool` | request optional, bare result |
| `SecretMasker.mask(request: SecurityMaskerMaskRequest) -> SecurityMaskerMaskResponse` | `SecretMasker.mask(request: SecurityMaskerMaskRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.register(request: SecurityMaskerRegisterRequest) -> SecurityMaskerRegisterResponse` | `SecretMasker.register(request: SecurityMaskerRegisterRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.register_capability(request: SecurityMaskerRegisterCapabilityRequest) -> SecurityMaskerRegisterCapabilityResponse` | `SecretMasker.register_capability(request: SecurityMaskerRegisterCapabilityRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.resolve_secret_reference(request: SecurityMaskerResolveRequest) -> SecurityMaskerResolveResponse` | `SecretMasker.resolve_secret_reference(request: SecurityMaskerResolveRequest \| None = None) -> str` | request optional, bare result |
| `SecretMasker.revoke_token(request: SecurityMaskerRevokeRequest) -> SecurityMaskerRevokeResponse` | `SecretMasker.revoke_token(request: SecurityMaskerRevokeRequest \| None = None) -> bool` | request optional, bare result |
| `SecretMasker.unmask_nested(request: SecurityMaskerUnmaskNestedRequest) -> Any` | `SecretMasker.unmask_nested(request: SecurityMaskerUnmaskNestedRequest \| None = None) -> Any` | request optional |
| `SecretMasker.unmask_nested_host(request: SecurityMaskerUnmaskNestedHostRequest) -> SecurityMaskerUnmaskNestedHostResponse` | `SecretMasker.unmask_nested_host(request: SecurityMaskerUnmaskNestedHostRequest \| None = None) -> SecurityMaskerUnmaskNestedHostResponse` | request optional |
| `SecretMasker.unmask_text(request: SecurityMaskerUnmaskRequest) -> SecurityMaskerUnmaskResponse` | `SecretMasker.unmask_text(request: SecurityMaskerUnmaskRequest \| None = None) -> str` | request optional, bare result |

### `SecurityClient`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SecurityClient.__init__(client: IshClient) -> None` | `SecurityClient(client: IshClient \| None = None)` | constructor |
| `SecurityClient.check_domain(request: SecurityCheckDomainRequest) -> SecurityCheckDomainResponse` | `SecurityClient.check_domain(request: SecurityCheckDomainRequest \| None = None) -> bool` | request optional, bare result |
| `SecurityClient.close() -> None` | `SecurityClient.close() -> None` | unchanged |
| `SecurityClient.find_forged_secret(request: SecurityFindForgedSecretRequest) -> SecurityFindForgedSecretResponse` | `SecurityClient.find_forged_secret(request: SecurityFindForgedSecretRequest \| None = None) -> str \| None` | request optional, bare result |
| `SecurityClient.handle_id() -> str` | `SecurityClient.handle_id() -> str` | unchanged |
| `SecurityClient.sanitize(request: SecuritySanitizeRequest) -> SecuritySanitizeResponse` | `SecurityClient.sanitize(request: SecuritySanitizeRequest \| None = None) -> str` | request optional, bare result |

### `SkillCatalog` → `Skills`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SkillCatalog.create(client: IshClient, request: SkillsCreateRequest) -> SkillCatalog` | `Skills(request: SkillsCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `SkillCatalog.attach(client: IshClient, handle: str) -> SkillCatalog` | `Skills.attach(handle: str, client: IshClient \| None = None) -> Skills` | constructor |
| `SkillCatalog.activate(request: SkillsActivateRequest) -> SkillActivation` | `Skills.activate(name: str, request: SkillsActivateRequest \| None = None) -> SkillActivation` | 1 positional |
| `SkillCatalog.activate_stateless(request: SkillsActivateStatelessRequest) -> SkillsActivateStatelessResponse` | `Skills.activate_stateless(name: str, active_skills: list[str], request: SkillsActivateStatelessRequest \| None = None) -> SkillsActivateStatelessResponse` | 2 positional |
| `SkillCatalog.activation_transition(request: SkillsActivationTransitionRequest) -> SkillsActivationTransitionResponse` | `Skills.activation_transition(active_skills: list[str], skill_name: str, request: SkillsActivationTransitionRequest \| None = None) -> SkillsActivationTransitionResponse` | 2 positional |
| `SkillCatalog.active_skills(request: SkillsActiveRequest) -> SkillsActiveResponse` | `Skills.active_skills(request: SkillsActiveRequest \| None = None) -> list[str]` | request optional, bare result |
| `SkillCatalog.add_search_path(request: SkillsAddSearchPathRequest) -> SkillLoadResult` | `Skills.add_search_path(request: SkillsAddSearchPathRequest \| None = None) -> SkillLoadResult` | request optional |
| `SkillCatalog.agent_tools(request: SkillsAgentToolsRequest) -> SkillsAgentToolsResponse` | `Skills.agent_tools(request: SkillsAgentToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `SkillCatalog.attach_prompt(request: SkillsAttachPromptRequest) -> SkillsAttachPromptResponse` | `Skills.attach_prompt(request: SkillsAttachPromptRequest \| None = None) -> str` | request optional, bare result |
| `SkillCatalog.bind_tool(request: SkillsBindToolRequest) -> SkillsBindToolResponse` | `Skills.bind_tool(tool: Any, skill_name: str, request: SkillsBindToolRequest \| None = None) -> SkillBinding` | 2 positional, bare result |
| `SkillCatalog.close() -> None` | `Skills.close() -> None` | rename only |
| `SkillCatalog.deactivate(request: SkillsDeactivateRequest) -> SkillsDeactivateResponse` | `Skills.deactivate(name: str, request: SkillsDeactivateRequest \| None = None) -> list[str]` | 1 positional, bare result |
| `SkillCatalog.format_activation(request: SkillsActivationFormatRequest) -> SkillsActivationFormatResponse` | `Skills.format_activation(request: SkillsActivationFormatRequest \| None = None) -> SkillsActivationFormatResponse` | request optional |
| `SkillCatalog.get(request: SkillsGetRequest) -> SkillsGetResponse` | `Skills.get(name: str, request: SkillsGetRequest \| None = None) -> SkillsGetResponse` | 1 positional |
| `SkillCatalog.get_catalog_prompt(request: SkillsPromptRequest) -> SkillsPromptResponse` | `Skills.get_catalog_prompt(request: SkillsPromptRequest \| None = None) -> str` | request optional, bare result |
| `SkillCatalog.handle_id() -> str` | `Skills.handle_id() -> str` | rename only |
| `SkillCatalog.list(request: SkillsListRequest) -> SkillsListResponse` | `Skills.list(request: SkillsListRequest \| None = None) -> SkillsListResponse` | request optional |
| `SkillCatalog.list_files(request: SkillsListFilesRequest) -> SkillsListFilesResponse` | `Skills.list_files(request: SkillsListFilesRequest \| None = None) -> SkillsListFilesResponse` | request optional |
| `SkillCatalog.parse_markdown(request: SkillsParseMarkdownRequest) -> SkillsParseMarkdownResponse` | `Skills.parse_markdown(request: SkillsParseMarkdownRequest \| None = None) -> SkillsParseMarkdownResponse` | request optional |
| `SkillCatalog.read_reference(request: SkillsReadReferenceRequest) -> SkillsReadReferenceResponse` | `Skills.read_reference(request: SkillsReadReferenceRequest \| None = None) -> str` | request optional, bare result |
| `SkillCatalog.register(request: SkillsRegisterRequest) -> None` | `Skills.register(request: SkillsRegisterRequest \| None = None) -> None` | request optional |
| `SkillCatalog.remove(request: SkillsRemoveRequest) -> SkillsRemoveResponse` | `Skills.remove(request: SkillsRemoveRequest \| None = None) -> bool` | request optional, bare result |
| `SkillCatalog.search(request: SkillsSearchRequest) -> SkillsSearchResponse` | `Skills.search(request: SkillsSearchRequest \| None = None) -> SkillsSearchResponse` | request optional |

### `SubagentSupport`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `SubagentSupport.__init__(client: IshClient) -> None` | `SubagentSupport(client: IshClient \| None = None)` | constructor |
| `SubagentSupport.check_recursion(request: SubagentGuardCheckRequest) -> SubagentGuardCheckResponse` | `SubagentSupport.check_recursion(target_agent: str, depth: int, chain: list[str], max_depth: int, request: SubagentGuardCheckRequest \| None = None) -> SubagentGuardCheckResponse` | 4 positional |
| `SubagentSupport.close() -> None` | `SubagentSupport.close() -> None` | unchanged |
| `SubagentSupport.format_report(request: SubagentTaskFormatReportRequest) -> SubagentTaskFormatReportResponse` | `SubagentSupport.format_report(request: SubagentTaskFormatReportRequest \| None = None) -> SubagentTaskFormatReportResponse` | request optional |
| `SubagentSupport.handle_id() -> str` | `SubagentSupport.handle_id() -> str` | unchanged |
| `SubagentSupport.normalize_task(request: SubagentTaskNormalizeRequest) -> SubagentTaskNormalizeResponse` | `SubagentSupport.normalize_task(arguments: Any, request: SubagentTaskNormalizeRequest \| None = None) -> SubagentTaskNormalizeResponse` | 1 positional |
| `SubagentSupport.prepare_task(request: SubagentTaskPrepareRequest) -> SubagentTaskPrepareResponse` | `SubagentSupport.prepare_task(prompt: str, source_data: list[ContextBinding], request: SubagentTaskPrepareRequest \| None = None) -> SubagentTaskPrepareResponse` | 2 positional |
| `SubagentSupport.task_schema(request: SubagentTaskSchemaRequest) -> SubagentTaskSchemaResponse` | `SubagentSupport.task_schema(request: SubagentTaskSchemaRequest \| None = None) -> SubagentTaskSchemaResponse` | request optional |
| `SubagentSupport.virtualization_plan(request: SubagentTaskVirtualizationPlanRequest) -> SubagentTaskVirtualizationPlanResponse` | `SubagentSupport.virtualization_plan(text: str, request: SubagentTaskVirtualizationPlanRequest \| None = None) -> SubagentTaskVirtualizationPlanResponse` | 1 positional |
| `SubagentSupport.virtualized_reference(request: SubagentTaskVirtualizedReferenceRequest) -> SubagentTaskVirtualizedReferenceResponse` | `SubagentSupport.virtualized_reference(request: SubagentTaskVirtualizedReferenceRequest \| None = None) -> SubagentTaskVirtualizedReferenceResponse` | request optional |

### `ToolDefinitions`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `ToolDefinitions.__init__(client: IshClient) -> None` | `ToolDefinitions(client: IshClient \| None = None)` | constructor |
| `ToolDefinitions.close() -> None` | `ToolDefinitions.close() -> None` | unchanged |
| `ToolDefinitions.handle_id() -> str` | `ToolDefinitions.handle_id() -> str` | unchanged |
| `ToolDefinitions.to_openai_tool(request: ToolOpenaiToolRequest) -> ToolOpenaiToolResponse` | `ToolDefinitions.to_openai_tool(name: str, request: ToolOpenaiToolRequest \| None = None) -> OpenAiTool` | 1 positional, bare result |

### `TransactionalSideEffect`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `TransactionalSideEffect.borrow(client: IshClient, handle: str) -> TransactionalSideEffect` | `TransactionalSideEffect.borrow(handle: str, client: IshClient \| None = None) -> TransactionalSideEffect` | constructor |
| `TransactionalSideEffect.close() -> None` | `TransactionalSideEffect.close() -> None` | unchanged |
| `TransactionalSideEffect.execute(request: TransactionalSideEffectRunRequest, handler: ToolHandler, status_lookup: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> Any` | `TransactionalSideEffect.execute(intent_id: str, step_id: str, idempotency_key: str, tool_name: str, capability_tier: SideEffectCapabilityTier, handler: ToolHandler, request: TransactionalSideEffectRunRequest \| None = None, status_lookup: ToolHandler \| None=None, cancellation: Cancellation \| None=None) -> Any` | 5 positional |
| `TransactionalSideEffect.handle_id() -> str` | `TransactionalSideEffect.handle_id() -> str` | unchanged |

### `WebTools`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `WebTools.__init__(client: IshClient) -> None` | `WebTools(client: IshClient \| None = None)` | constructor |
| `WebTools.agent_tools(request: WebToolsRequest) -> WebToolsResponse` | `WebTools.agent_tools(request: WebToolsRequest \| None = None) -> list[ToolDescriptor]` | request optional, bare result |
| `WebTools.close() -> None` | `WebTools.close() -> None` | unchanged |
| `WebTools.fetch_page(request: WebFetchPageRequest) -> WebFetchPageResponse` | `WebTools.fetch_page(url: str, request: WebFetchPageRequest \| None = None) -> str` | 1 positional, bare result |
| `WebTools.handle_id() -> str` | `WebTools.handle_id() -> str` | unchanged |

### `WorkflowGraphBuilder`

| Before (0.1.8) | After (proposed) | Change |
|---|---|---|
| `WorkflowGraphBuilder.create(client: IshClient, request: WorkflowGraphCreateRequest) -> WorkflowGraphBuilder` | `WorkflowGraphBuilder(request: WorkflowGraphCreateRequest \| None = None, client: IshClient \| None = None)` | constructor |
| `WorkflowGraphBuilder.attach(client: IshClient, handle: str) -> WorkflowGraphBuilder` | `WorkflowGraphBuilder.attach(handle: str, client: IshClient \| None = None) -> WorkflowGraphBuilder` | constructor |
| `WorkflowGraphBuilder.add_conditional(request: WorkflowGraphAddConditionalRequest) -> WorkflowGraphAddConditionalResponse` | `WorkflowGraphBuilder.add_conditional(from: str, branches: list[ConditionalBranch], default: str, request: WorkflowGraphAddConditionalRequest \| None = None) -> int` | 3 positional, bare result |
| `WorkflowGraphBuilder.add_edge(request: WorkflowGraphAddEdgeRequest) -> WorkflowGraphAddEdgeResponse` | `WorkflowGraphBuilder.add_edge(from: str, to: str, request: WorkflowGraphAddEdgeRequest \| None = None) -> int` | 2 positional, bare result |
| `WorkflowGraphBuilder.add_node(request: WorkflowGraphAddNodeRequest) -> WorkflowGraphAddNodeResponse` | `WorkflowGraphBuilder.add_node(node: GraphNode, request: WorkflowGraphAddNodeRequest \| None = None) -> WorkflowGraphAddNodeResponse` | 1 positional |
| `WorkflowGraphBuilder.add_parallel(request: WorkflowGraphAddParallelRequest) -> None` | `WorkflowGraphBuilder.add_parallel(from: str, targets: list[str], request: WorkflowGraphAddParallelRequest \| None = None) -> None` | 2 positional |
| `WorkflowGraphBuilder.build(request: WorkflowGraphBuildRequest) -> WorkflowGraphBuildResponse` | `WorkflowGraphBuilder.build(request: WorkflowGraphBuildRequest \| None = None) -> WorkflowGraphBuildResponse` | request optional |
| `WorkflowGraphBuilder.close() -> None` | `WorkflowGraphBuilder.close() -> None` | unchanged |
| `WorkflowGraphBuilder.configure(request: WorkflowGraphConfigureRequest) -> None` | `WorkflowGraphBuilder.configure(request: WorkflowGraphConfigureRequest \| None = None) -> None` | request optional |
| `WorkflowGraphBuilder.handle_id() -> str` | `WorkflowGraphBuilder.handle_id() -> str` | unchanged |
| `WorkflowGraphBuilder.set_reducer(request: WorkflowGraphSetReducerRequest) -> None` | `WorkflowGraphBuilder.set_reducer(field: str, reducer: StateReducer, request: WorkflowGraphSetReducerRequest \| None = None) -> None` | 2 positional |
| `WorkflowGraphBuilder.validate(request: WorkflowGraphValidateRequest) -> WorkflowGraphValidateResponse` | `WorkflowGraphBuilder.validate(request: WorkflowGraphValidateRequest \| None = None) -> WorkflowGraphValidateResponse` | request optional |

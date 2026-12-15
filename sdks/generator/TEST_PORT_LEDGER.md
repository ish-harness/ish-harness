# Test port ledger: sdks/go -> sdks/go/tests

Every `Test` function in `sdks/go/*_test.go` (89 functions, 18 files) mapped to the generated-SDK test that carries its behaviour assertions.
Regenerate the counts by re-reading both directories; this file is hand-maintained.

| Status | Count | Meaning |
|---|---|---|
| ported | 82 | every assertion exists against the generated SDK |
| ported (partial) | 5 | every assertion on what Rust returns exists; an assertion about a hand-written sdks/go class or struct has no generated counterpart (reason given) |
| blocked | 0 | (the one blocked test is re-ported below, now that Rust plans host subagents and the SDK ships the agent-run adapter) |
| not portable | 2 | tests sdks/go internals; reason given |
| portable now, not yet ported | 0 | |

New test file `host_facades_test.go` (13 `TestHost*` functions: McpServer tools/resources/templates/prompts/completion/instructions/stdio loop/errors, A2ARouter, ACPServer, the `registered_handlers` handler table). New test files: `port_context_data_test.go`, `port_security_events_test.go`, `port_protocols_test.go`, `port_agent_async_workflow_test.go`, `port_async_fleet_test.go` (62 `TestPort*` functions). `agent_adapter_test.go` is not a port: it tests the SDK's own agent-run adapter, typed side-effect runner, policy engine binding, model cascade and ABI minor check (19 tests). Earlier ports: `facade_a_*`, `facade_b_*`, `workflow_storage_test.go`.
No facade was added to `sdks/c/abi/facades.json`: every class ported here already has a generated handle type (one operation per method) or is reached through typed `IshClient` methods.

## Inventory

### sdks/go/agent_http_server_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestAgentHttpServerDelegatesHealthAndRoutePlansToRust` | ported | `TestAgentHttpServerStartsOnAFreePortAndStops` (http_server), `TestPortHttpHealthRouteAndResponsePlansComeFromRust` (port_protocols) | The generated `AgentHttpServer` (`ish/server_gen.go`, a handle over the Rust HTTP server `ish_ffi_http_server_open`) is started on port 0 and `/health` is fetched over a real socket: status 200, body `{"status":"ok"}` come from Rust. |
| `TestAgentHttpServerUsesRustApprovalResponsePlan` | ported | `TestAgentHttpServerApprovalWithSnapshotIs202AndNotifies` (http_server), `TestPortHttpApprovalResponsePlanComesFromRust` (port_protocols) | `Run` returning `ApprovalRequiredError` becomes the `approval_required` result; Rust answers 202 over the socket with snapshot id and public base URL, and the optional `OnApprovalRequired` hook is called. |

### sdks/go/document_index_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestDocumentIndexProjectsRustRetrievalAndHandleLifetime` | ported | `TestFacadeADocumentIndexProjectsRustRetrievalAndHandleLifetime` (facade_a_docs_skills) |  |
| `TestContextStoreBlackboardToolsUsesTheRustDescriptorFilter` | ported | `TestPortContextBlackboardToolsUsesTheRustDescriptorFilter` (port_context_data) | Asserts the descriptor list Rust returns; the old method also attached Go executors to it (attaching executors is now the SDK's `AgentRequest`; covered by `agent_adapter_test.go`). |

### sdks/go/ffi_callbacks_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestExportedCallbacksRecoverBeforeReturningToC` | ported | `TestInvalidCallbackHandleReturnsFailureInsteadOfCrashing`, `TestDispatchWithoutKernelReturnsFailure` (callback_boundary) | The generated native layer routes every exported trampoline through a generated `safeDispatch` with `recover`; `native.DispatchSafe` exposes it. An invalid, stale or unset handle returns status -1 with a message (same as the C# session table) instead of panicking across cgo. The unexported cgo trampolines themselves cannot be called from a Go test; they are one-line calls of `safeDispatch`. |

### sdks/go/ish_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestClientAndAbiSchema` | ported | `TestPortClientAndAbiSchema` (port_protocols) |  |
| `TestAgentRequestPlanningOwnsDuplicateToolValidation` | ported | `TestPortDuplicateToolValidationIsOwnedByRust` (port_agent_async_workflow) | Old test called the unexported `prepareAgentRequest`, which the generated SDK does not have. `agent.run` itself rejects the request with the identical message before the model runs, and `agent.request.plan` does too; both are asserted. Nothing is prepared in Go. The SDK now has a Go-side build step (`AgentRequest`); `TestAgentDuplicateToolNamesReachRust` asserts it keeps duplicates so Rust can reject them. |
| `TestInvokeDelegatesEmptyOperationValidationToRust` | ported | `TestPortInvokeDelegatesEmptyOperationValidationToRust` (port_protocols) |  |
| `TestMcpTransportPreservesNonPositiveTimeout` | ported | `TestPortMcpTransportPreservesNonPositiveTimeout` (port_protocols) |  |
| `TestRemoteAgentLeavesURLAndTimeoutDefaultToRust` | ported (partial) | `TestPortRemoteAgentLeavesURLAndTimeoutDefaultToRust` (port_protocols) | Rust-side assertions ported (result, path `/agent/run`). The `agent.URL`/`agent.Timeout` field assertion is about the old `RemoteAgent` struct, which has no generated counterpart. |
| `TestStandaloneSubagentOperationsAreAvailableInGo` | ported | `TestPortStandaloneSubagentOperations` (port_protocols) |  |
| `TestAgentContainsModelAndToolCallbackPanics` | ported | `TestPortAgentContainsModelAndToolCallbackPanics` (port_agent_async_workflow) | Behaviour difference D1 (error wording). |
| `TestContextDocumentBM25AndScratchpad` | ported | `TestFacadeAContextSetGetDocumentsListClear` (facade_a_persistence_context)<br>`TestPortBM25AddSearchReturnsRustMetadata` (port_context_data)<br>`TestPortScratchpadSetGet` (port_context_data) |  |
| `TestContextDeleteForwardsAllOptionalRevisionValuesToRust` | ported | `TestPortContextDeleteNonScalarRevisionReachesRustValidation` (port_context_data)<br>`TestFacadeAContextDeleteExpectedRevision` (facade_a_persistence_context) | Difference D3: the typed request cannot carry a non-scalar `expected_rev`; the Rust validation is reached through the untyped `IshClient.Invoke`. |
| `TestCycleDetectorForwardsAllOptionalActionsToRust` | ported | `TestPortCycleDetectorForwardsNonScalarActionToRust` (port_context_data) | Non-scalar `action` sent through the request's open `Extra` properties (D3). |
| `TestEventBusUsesRustOperations` | ported | `TestPortEventBusUsesRustOperations` (port_security_events) |  |
| `TestObjectHostAndBlobTables` | ported | `TestPortObjectTableStoreGetString` (port_context_data)<br>`TestPortBlobTableStoreResolve` (port_context_data) |  |
| `TestMemoryAgentsMdAndSkillCatalog` | ported | `TestFacadeAMemoryStoreAndClosedHandle` (facade_a_docs_skills)<br>`TestPortAgentsMdAppendLoad` (port_context_data)<br>`TestFacadeASkillCatalogRegisterListPrompt` (facade_a_docs_skills) |  |
| `TestMemoryStorePreservesExplicitEmptyDefaultScope` | ported | `TestFacadeAMemoryStorePreservesExplicitEmptyDefaultScope` (facade_a_docs_skills) |  |
| `TestSkillActivationFormatUsesRustDefault` | ported | `TestFacadeASkillActivationFormatUsesRustDefault` (facade_a_docs_skills) |  |
| `TestListWorkflowsLeavesOmittedLimitToRust` | ported (partial) | `TestFacadeAListWorkflowsOmittedAndExplicitLimit` (facade_a_persistence_context) | Difference D8: the old test inspected a Go request-builder map; there is no such builder, so the port asserts the observable behaviour (unset limit gives Rust's default, explicit zero reaches Rust). |
| `TestClosedMemoryStoreDelegatesHandleValidationToRust` | ported | `TestFacadeAMemoryStoreAndClosedHandle` (facade_a_docs_skills) |  |
| `TestPersistentContextAndMemoryStoresSurvivePersistenceReopen` | ported | `TestFacadeAPersistentContextAndMemorySurviveReopen` (facade_a_persistence_context) |  |
| `TestPersistentStateConstructorsRequirePersistenceAndNamespace` | ported | `TestFacadeAPersistentStateConstructorsRequirePersistenceAndNamespace` (facade_a_persistence_context) |  |
| `TestPersistenceAndRunnerCheckpointRustOperations` | ported | `TestFacadeAPersistenceIntentsAndDurableAck` (facade_a_persistence_context)<br>`TestPortRunnerCheckpointGetMissing` (port_agent_async_workflow) |  |
| `TestDurableWorkflowUsesRustDefaultPersistenceMode` | ported | `TestPortPersistenceCreateWithoutPathUsesRustDefaultMode` (port_agent_async_workflow) | `NewDurableWorkflow(client, id, "")` was `persistence.create` with no path and no mode; that call is asserted. |
| `TestEvalProtocolsHttpServerMetricsAndHostModelAgent` | ported | `TestFacadeBEvalBuildSuiteArtifact` (facade_b_eval)<br>`TestPortMcpServerDispatchAndCompletionAreRustOwned` (port_protocols)<br>`TestPortMetricsRecordersReachRust` (port_security_events)<br>`TestPortAgentRunWithHostModelToolAndLifecycleCallbacks` (port_agent_async_workflow) | McpServer part: `TestHostMcpServerToolCallIsCompletedByRust`, `TestHostMcpServerResourceBytesAreEncodedByRust` (blob `AH//Cg==`) and `TestHostMcpServerInvalidResourceOutputIsNormalizedByRust` (-32603 `Resource read failed`) (host_facades) drive the generated `McpServer`. Agent part sends the raw `agent.run` payload with host model, tool and lifecycle callbacks. |
| `TestMcpServerPreservesRustDefinitionOrderForDuplicateNames` | ported | `TestHostMcpServerFirstRegistrationWinsForDuplicateNames` (host_facades)<br>`TestPortMcpServerDispatchNamesOneCallbackForDuplicateTools` (port_protocols) | The generated `McpServer.AddTool` keeps the first handler for a name, as Rust keeps the first descriptor; the response is `first`. |
| `TestMcpProtocolOmitsNilParamsForRustDefaults` | ported | `TestPortMcpProtocolOmitsNilParamsForRustDefaults` (port_protocols) |  |
| `TestEvaluationArtifactsAreValidatedByRustWithoutCaseExtraction` | ported | `TestFacadeBEvaluationArtifactsAreValidatedByRust` (facade_b_eval) |  |
| `TestAsyncJobCallbackResultUsesRustTerminalTransitions` | ported | `TestPortAsyncJobCallbackResultUsesRustTerminalTransitions` (port_agent_async_workflow) |  |
| `TestAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback` | ported | `TestPortAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback` (fleet_server), `TestPortAsyncDelegationFleetToolsRunThroughAgentRun` (port_async_fleet) | The generated `AsyncDelegationFleet` (`ish/fleet_gen.go`, over `ish_ffi_async_jobs_open_fleet`) is built with a subagent table instead of `RegisterSubagent`; Rust's six tool descriptors, the launch text and the handler receiving Rust's prompt are asserted on the real class. The older port (host tools over `async_job.*`) is kept. |

### sdks/go/ops_coverage_async_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestCoverageAsyncJobStoreUnclaimedTransitionsAndList` | ported | `TestPortAsyncJobStoreUnclaimedTransitionsAndList` (port_agent_async_workflow) |  |
| `TestCoverageAsyncJobStoreClaimedLifecycle` | ported | `TestPortAsyncJobStoreClaimedLifecycle` (port_agent_async_workflow) |  |
| `TestCoverageAsyncJobStoreReconcilesInterruptedJobs` | ported | `TestPortAsyncJobStoreReconcilesInterruptedJobs` (port_agent_async_workflow) |  |
| `TestCoverageAsyncJobStoreCancelMarksJobCancelled` | ported | `TestPortAsyncJobStoreCancelMarksJobCancelled` (port_agent_async_workflow) |  |

### sdks/go/ops_coverage_context_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestCoverageContextStoreListClearDocumentsAndStoragePath` | ported | `TestFacadeAContextSetGetDocumentsListClear` (facade_a_persistence_context)<br>`TestFacadeAContextPromptAndFileOperations` (facade_a_persistence_context) |  |
| `TestCoverageBlobTableDelete` | ported | `TestPortBlobTableDelete` (port_context_data) |  |
| `TestCoverageSkillCatalogListDeactivateAndTransition` | ported | `TestFacadeASkillCatalogRegisterListPrompt` (facade_a_docs_skills)<br>`TestFacadeASkillCatalogDeactivateAndTransition` (facade_a_docs_skills) |  |

### sdks/go/ops_coverage_eval_events_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestCoverageEvaluationClientCaseHelpers` | ported | `TestFacadeBEvaluationCaseHelpers` (facade_b_eval) |  |
| `TestCoverageEvaluationRunClaimAndRelease` | ported | `TestFacadeBEvaluationRunClaimAndRelease` (facade_b_eval) |  |
| `TestCoverageEventBusToolActionFailuresAndClearHistory` | ported | `TestPortEventBusToolActionFailuresAndClearHistory` (port_security_events) |  |

### sdks/go/ops_coverage_persistence_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestCoveragePersistenceDurableAckAndIntentLookup` | ported | `TestFacadeAPersistenceIntentsAndDurableAck` (facade_a_persistence_context) |  |
| `TestCoverageApprovalResumeInspectFinishAndReconcile` | ported | `TestPortApprovalResumeInspectBeginFinish` (port_agent_async_workflow)<br>`TestFacadeAPersistenceReconcileUncertainResume` (facade_a_persistence_context) |  |
| `TestCoverageDurableWorkflowRunStepAndReconcileClaim` | ported | `TestPortDurableWorkflowRunStepAndReconcileClaim` (port_agent_async_workflow) |  |

### sdks/go/ops_coverage_protocols_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestCoverageA2ARouterClearDropsHistory` | ported | `TestPortA2ARouterClearDropsHistory` (port_protocols)<br>`TestHostA2ARouterHistoryFullHandlerFailureAndClear` (host_facades) | The facade test adds `history_full` (Rust never calls the host), handler failure and clear. |
| `TestCoverageACPServerPromptTurnIsCompletedByRust` | ported | `TestPortACPServerPromptTurnIsCompletedByRust` (port_protocols)<br>`TestHostACPServerPromptTurnIsCompletedByRust`, `TestHostACPServerRunnerFailureAndInvalidRequest` (host_facades) | The host_facades tests drive the generated `ACPServer` (`acp.serve_rpc`); the raw-operation port stays (D5). |

### sdks/go/ops_coverage_security_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestCoverageGuardrailCreateAndCheck` | ported | `TestPortGuardrailCreateAndCheck` (port_security_events) |  |
| `TestCoveragePermissionsCheckToolCallAndRemove` | ported | `TestFacadeBPermissionsCheckToolCallAndClose` (facade_b_security) |  |
| `TestCoverageSecretMaskerRustOwnsMaskUnmaskAndRevoke` | ported | `TestPortSecretMaskerRustOwnsMaskUnmaskAndRevoke` (port_security_events) |  |
| `TestCoverageSecurityClientSanitize` | ported | `TestPortSecuritySanitize` (port_security_events) |  |
| `TestCoverageSandboxAssessProfile` | ported | `TestFacadeBSandboxAssessProfile` (facade_b_security) |  |
| `TestCoverageNativeHelpers` | ported | `TestPortNativeHelpers` (port_security_events) |  |
| `TestCoverageOtelProjectionSpanAndExporter` | ported | `TestPortOtelProjectionSpanAndExporter` (port_security_events) |  |
| `TestCoverageCycleDetectorRecordHistoryAndEvents` | ported | `TestPortCycleDetectorRecordHistoryAndEvents` (port_context_data) |  |
| `TestCoverageMcpProtocolHelpers` | ported | `TestPortMcpProtocolHelpers` (port_protocols) |  |
| `TestCoverageDurableMailboxLifecycle` | ported | `TestPortDurableMailboxLifecycle` (port_security_events) | Closes with `events.durable_mailbox.close`, as the old wrapper did (D6). |

### sdks/go/ops_mutation_context_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestMutationContextPromptAndFileWriteReturnRustValues` | ported | `TestFacadeAContextPromptAndFileOperations` (facade_a_persistence_context) |  |
| `TestMutationScratchpadMergeAndSet` | ported | `TestPortScratchpadMergeAndSet` (port_context_data) |  |
| `TestMutationObjectTableCountContainsDelete` | ported | `TestPortObjectTableCountContainsDelete` (port_context_data) |  |
| `TestMutationVoidContextOperationsRunAgainstRust` | ported | `TestPortBlobClearAndAgentsMdPitfall` (port_context_data)<br>`TestFacadeAMemoryStoreClear` (facade_a_docs_skills) |  |
| `TestMutationSkillCatalogPromptAndSearchPath` | ported | `TestFacadeASkillCatalogRegisterListPrompt` (facade_a_docs_skills)<br>`TestFacadeASkillCatalogAddSearchPath` (facade_a_docs_skills) |  |

### sdks/go/ops_mutation_persistence_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestMutationPersistenceTracesSpansMessagesAndSteps` | ported | `TestFacadeAPersistenceTracesSpansMessagesAndSteps` (facade_a_persistence_context) |  |
| `TestMutationPersistenceIntentUpdateReturnsSequence` | ported | `TestFacadeAPersistenceIntentUpdateReturnsSequence` (facade_a_persistence_context) |  |
| `TestMutationPersistenceSnapshotClaimLifecycle` | ported | `TestFacadeAPersistenceSnapshotClaimLifecycle` (facade_a_persistence_context) |  |
| `TestMutationDurableWorkflowStepKeyApproveReject` | ported | `TestPortDurableWorkflowStepKeyApproveReject` (port_agent_async_workflow) |  |
| `TestMutationMcpTransportNotifyAndClose` | ported | `TestPortMcpTransportNotifyAndClose` (port_protocols) |  |

### sdks/go/ops_mutation_security_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestMutationSecurityCheckDomainReturnsRustVerdict` | ported | `TestPortSecurityCheckDomainReturnsRustVerdict` (port_security_events) |  |
| `TestMutationPlanUpdateReturnsRustMarkdown` | ported | `TestPortPlanUpdateReturnsRustMarkdown` (port_security_events) |  |
| `TestMutationEvalParseJsonlAndListRuns` | ported | `TestFacadeBEvalParseJsonlAndListRuns` (facade_b_eval) |  |
| `TestMutationEventsPublishAndMailboxSend` | ported | `TestPortEventsPublishAndMailboxSend` (port_security_events) |  |
| `TestMutationMetricsVoidRecordersReachRust` | ported | `TestPortMetricsRecordersReachRust` (port_security_events) |  |
| `TestMutationDecisionsDecideReturnsRustAnswers` | ported | `TestPortDecisionsDecideReturnsRustAnswers` (port_security_events) |  |
| `TestMutationPromptAssembleReturnsRustPrompt` | ported | `TestPortPromptAssembleReturnsRustPrompt` (port_security_events) |  |
| `TestMutationAguiEventValidateReturnsRustEvent` | ported | `TestPortAguiEventValidateReturnsRustEvent` (port_security_events) |  |
| `TestMutationSandboxWasmExecuteReturnsExitCode` | ported | `TestFacadeBSandboxWasmExecuteReturnsExitCode` (facade_b_security) |  |

### sdks/go/protocols_context_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestA2ARouterUsesRustForMessageAndEndpointState` | ported | `TestPortA2ARouterUsesRustForMessageAndEndpointState` (port_protocols) | `TestHostA2ARouterSendRunsTheRecipientHandlerAfterRustRoutes` (host_facades) drives the generated `A2ARouter.Send` (`a2a.message.send`): Rust answers `dispatched`, the endpoint handler result is returned, history has one message, unregister reports true then false, and `unknown_recipient` never reaches the host. |
| `TestACPServerUsesRustForRPCPlanningAndSessionStatus` | ported | `TestPortACPServerUsesRustForRPCPlanningAndSessionStatus` (port_protocols)<br>`TestHostACPServerPromptTurnIsCompletedByRust` (host_facades) | The facade test also asserts the session status through `ACPServer.SessionStatus`. |
| `TestContextHelpersAndApprovalHistoryDelegateToRust` | ported | `TestPortContextCompactionAndApprovalHistoryDelegateToRust` (port_context_data) |  |

### sdks/go/storage_connector_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestConnectorPersistenceStoreRoundTrip` | ported | `TestConnectorPersistenceStoreRoundTrip` (workflow_storage) |  |
| `TestConnectorPersistenceStoreForwardsExplicitInvalidOptionsToRust` | ported | `TestConnectorOptionsAreValidatedByRust` (workflow_storage) |  |
| `TestStorageConnectorWideQueryLimitsAreLossless` | not portable | - | Tests the unexported sdks/go helper `queryStorageConnector` and its int-based legacy connector variant. The generated `StorageQuerier` takes `*uint64` only (no int variant to reject), its decoder `storageUint` is unexported, and the path cannot be observed through Rust because Rust clamps the limit to 10000 before calling the connector (probed with limits 2^64-1 and 2^63). Lossless decoding above 2^53 in the generated glue is therefore unverified. |

### sdks/go/transactional_side_effect_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestTransactionalSideEffectUsesRustRunnerForReplayAndStatusRecovery` | ported | `TestPortTransactionalSideEffectUsesRustRunnerForReplayAndStatusRecovery` (port_agent_async_workflow) | Serves Rust's tool callback (including the reserved `__ish_status_lookup` name) through `IshClient.TransactionalSideEffectRun`; the old `TransactionalSideEffectSupport` class did that dispatch (D4). |

### sdks/go/workflow_adapter_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestWorkflowAdapterUsesRustStepStateMachine` | ported | `TestWorkflowAdapterUsesRustStepStateMachine` (workflow_storage) |  |
| `TestWorkflowHostStepCancellationInterruptsRetryDelayAndPersistsFailure` | ported | `TestWorkflowHostStepCancellationInterruptsRetryDelayAndPersistsFailure` (workflow_storage) |  |

### sdks/go/workflow_control_flow_test.go

| sdks/go test | Status | Generated test(s) | Note |
|---|---|---|---|
| `TestWorkflowConditionBuildersAndDurableWorkflowBuilder` | ported | `TestConditionBuildersAndGraphBuilder` (workflow_storage) |  |
| `TestWorkflowMaxStepsZeroIsForwardedForRustValidation` | ported | `TestMaxStepsZeroIsForwardedForRustValidation` (workflow_storage) |  |
| `TestWorkflowInvalidHandlerValidationComesFromRust` | ported | `TestInvalidHandlerValidationComesFromRust` (workflow_storage)<br>`TestUnregisteredHandlerFailsBeforeRunning` (workflow_storage) |  |
| `TestDurableWorkflowRunsRustRoutingAndConnectorWAL` | ported | `TestDurableWorkflowRunsRustRoutingAndConnectorWAL` (workflow_storage) |  |

## Generated tests with no sdks/go counterpart

- `TestPortAgentRunHostPolicyDecisionIsAppliedByRust` (port_agent_async_workflow_test.go)
- `TestPortAgentStreamDeliversEventsToHost` (port_agent_async_workflow_test.go)

`TestPortAgentStreamDeliversEventsToHost` and `TestPortAgentRunHostPolicyDecisionIsAppliedByRust` cover the stream and policy-decision host callbacks, which sdks/go only exercised through the conformance runner.

## Blocked: needs planning inside agent.run

- Host subagent `task` tool and context/skill tool wiring done by the old `prepareAgentRequest` (attaching Go executors to Rust-planned tool descriptors, replacing the system prompt with the planned one). No sdks/go unit test other than the duplicate-tool one exercised it directly; it is listed here so it is not mistaken for covered. The agent-run tests in `port_agent_async_workflow_test.go` send the raw `agent.run` payload and do no preparation in Go.

## Behaviour differences between sdks/go and the generated SDK

Recorded here instead of being adapted silently. Assertions were not weakened: where the wording or shape differs, the port asserts the generated SDK's exact value and the difference is listed.

| # | Difference | Where it shows |
|---|---|---|
| D1 | A panic in a host callback is reported as `<kind> callback panicked: <value>` (kernel `dispatch`); sdks/go said `Go <kind> callback panicked: <value>`. Both stop the run and return an error. | `TestPortAgentContainsModelAndToolCallbackPanics` |
| D2 | **Closed.** `native.Dispatch` with an invalid handle used to panic before the kernel's `recover`. Fixed in the generator's native emitter (`safeDispatch`), zero kernel lines. | `TestInvalidCallbackHandleReturnsFailureInsteadOfCrashing` |
| D3 | Typed requests carry one scalar per field. A non-scalar can only be sent through a request's open `Extra` properties (`cycle_detector.before_tool`) or through untyped `IshClient.Invoke` when the request schema is closed (`context.delete`). | `TestPortCycleDetectorForwardsNonScalarActionToRust`, `TestPortContextDeleteNonScalarRevisionReachesRustValidation` |
| D4 | `McpServer`, `A2ARouter` and `ACPServer` are now generated (`host_gen.go`, driven by host-callbacks.json) and take a handler table (`HostHandlers`); the API changed: descriptors are maps, handlers receive Rust's callback action and return any JSON value, binary resource content is `ish.BinaryContent`. `AsyncDelegationFleet` and `AgentHttpServer` are generated too (`fleet_gen.go`, `server_gen.go`). Still absent as host classes that pair a Rust planning operation with a host callback: `TransactionalSideEffectSupport`, `OTelInterceptor`, `DurableWorkflow`, `ApprovalResumeSupport`. The tests call the same operations in the same order and assert what Rust returns; callback registration and lookup that lived in those classes (for example `McpServer`'s first-wins handler map) is now covered by the host_facades tests. | `port_protocols_test.go`, `port_agent_async_workflow_test.go` |
| D5 | `acp.complete_turn`'s typed request has no `handle` field; sdks/go sent one. Rust completes the turn without it. | `TestPortACPServerPromptTurnIsCompletedByRust` |
| D6 | `EventsDurableMailboxHandle.Close` calls `handle.close`; sdks/go's `DurableMailbox.Close` called `events.durable_mailbox.close`. The port calls the latter through `IshClient.EventsDurableMailboxClose`. Whether `handle.close` alone releases a durable mailbox was not tested. | `TestPortDurableMailboxLifecycle` |
| D7 | Open response schemas surface as `Extra` instead of typed fields: `async_jobs.create` (the handle is `Extra["handle"]`, so there is no `AsyncJobs` handle type and no `Close`; the tests use `IshClient.CloseHandle`), `async_jobs.reconcile`, `scratchpad.export`, `mcp.client.catalog`, `mcp.server.*`, `mcp.transport.call`, `cycle_detector.before_tool`. Operations whose `handle` is nullable in the schema (`events.subscribe/publish/history/clear_history`, `events.mailbox.*`) are not methods of the handle type and are called on `IshClient`. | async-job, scratchpad, MCP and event tests |
| D8 | No Go request builders to inspect (`persistenceWorkflowListRequest`); unset optionals are simply not sent. | `TestFacadeAListWorkflowsOmittedAndExplicitLimit` |
| D9 | JSON numbers inside `any`/`map[string]any` results decode as `json.Number`, not `float64` (sdks/go helpers such as `toInt64` hid this). Tests read them with the `num` helper. | throughout |
| D10 | `RemoteAgent`, `ModelCascade`, `SecurityClient`, `DecisionsClient`, `McpProtocol`, `Metrics`, `Plan` and similar thin classes do not exist; their operations are typed `IshClient` or handle methods. `NewModelCascade`'s providers are passed as `{"provider","name"}` maps. | `TestPortNativeHelpers` and others |

Observation, not a difference: `data.blob.clear` reports `cleared: true` but `data.blob.contains` still answers true for a blob stored before the clear (store opened with a directory). sdks/go only required `Clear` not to fail; the port additionally requires `cleared == true` and asserts nothing about `contains`.

## Unverified

- Lossless delivery of query limits above 2^53 to a `StorageQuerier` (see `TestStorageConnectorWideQueryLimitsAreLossless`).
- D6: `handle.close` on a durable mailbox handle.
- Mutation kill check: not run through `sdks/conformance/check_unit_test_mutation.py` (it drives the conformance tooling, which was off limits while a conformance run was in progress). Instead each new test was run in-process with `ISH_ABI_MUTATE=<op>` for 97 operations (one test each): 93 fail as required. The four that still pass cannot be killed by a poisoned success: `agent.request.plan` and `runner.checkpoint.get` (the asserted answers are an error and `null`, which the hook does not poison) and `crypto.info` / `abi.schema` (asserted non-empty, exactly as in sdks/go). Operations only reached through the facade tests are covered by `TestFacadeResultsChangeWhenRustMutates`.
- `TestPortMcpTransportPreservesNonPositiveTimeout` (stdio) needs `sh` and skips without it, as the original did.

---

# Test port ledger: sdks/csharp -> sdks/csharp/tests

Every test block of `sdks/csharp/tests/Program.cs` (46, identified by first line), `OpsCoverageChecks.cs` (10) and `OpsMutationChecks.cs` (9): 65 old tests. The old suite was one top-level script, so an "old test" is one self-contained block; the hook-line block at Program.cs:890-891 and the local helper functions (`Check`, `RunMockModel`, `MockToolCall`, `MockFinal`, `SystemPromptOf`, `ToolNamesOf`, `Eq`, `ExpectIshError`) are not tests.

| Status | Count | Meaning |
|---|---|---|
| ported | 59 | every assertion exists against the generated SDK |
| ported (partial) | 5 | every assertion on what Rust returns exists; an assertion about a hand-written sdks/csharp class (`McpProtocol`) or a typed-API difference has no generated counterpart (reason given) |
| blocked | 0 | |
| not portable | 1 | tests sdks/csharp internals; reason given |
| portable now, not yet ported | 0 | |

New test files: `PortContextDataTests.cs` (12), `PortProtocolTests.cs` (13), `PortWorkflowTests.cs` (12), `PortAsyncJobsTests.cs` (2), `PortSecurityEventsTests.cs` (11), `PortAgentRequestTests.cs` (12) = 62 `[Test]` methods, plus the helper `PortSupport.cs`. `AgentTests.cs` (32 tests for the new adapter paths, below) brings the suite to 117/117 (23 existing + 62 ported + 32 adapter). `PortHostTests.cs` (21 tests for the generated `McpServer`, `A2ARouter` and `ACPServer`, below) brings it to 138/138. `PortFleetTests.cs` (11) and `PortHttpServerTests.cs` (16) cover the generated `AsyncDelegationFleet` and `AgentHttpServer`.
Untyped `IshClient.Invoke` is used only where the typed request cannot carry the value: the empty operation name (Program.cs:68) and the absent `step_key` (Program.cs:302).

## API gaps (recorded, not worked around)

- `WorkflowCallbackStepRunRequest` and `WorkflowCallbackStepPrepareRequest` always send `step_key` (default `""`), and Rust accepts the empty key, so the "step_key is required" rule cannot be reached through the typed path.
- `OtelExporterCreateRequest.ServiceName` is required and always sent; an empty value is accepted.
- `CycleDetectorBeforeToolRequest.Payload` is a dictionary; the old API took a string.
- Sandbox timeout is a double in seconds; there is no millisecond helper.
- The old "abandon" reconcile resolution is not in the typed enum.
- `EvalAssertRequest` uses `Content` (the old test sent `output`).
- No generated counterpart for the `McpProtocol` host class or `DurableWorkflow` (`AsyncDelegationFleet` and `AgentHttpServer` are generated: `ish/Fleet.g.cs`, `ish/Server.g.cs`). `McpServer`, `A2ARouter` and `ACPServer` are generated (`ish/Host.g.cs`, from `host-callbacks.json`) and tested in `PortHostTests.cs`.

## Inventory

### sdks/csharp/tests/Program.cs

| old test (id and name) | Status | Generated test(s) | Note |
|---|---|---|---|
| `Program.cs:33` WorkflowCondition builders | ported | `PortWorkflowConditionBuildersEmitTheRustShape` (PortWorkflowTests) |  |
| `Program.cs:48` DocumentIndex over Rust, closed handle | ported | `PortDocumentIndexAnswersFromRustAndRefusesAClosedHandle` (PortContextDataTests) |  |
| `Program.cs:68` empty operation name | ported | `PortEmptyOperationNameIsRejectedByRust` (PortProtocolTests) | Typed operations cannot carry an empty name, so the test uses `IshClient.Invoke("", ...)` and asserts Rust's rejection. |
| `Program.cs:78` DurableWorkflow with a whitespace name | not portable |  | `DurableWorkflow` is a hand-written sdks/csharp class with no generated counterpart; the generated SDK has no workflow builder to reject a blank name. |
| `Program.cs:82` blank persistence handle for side effects | ported | `PortBlankPersistenceHandleIsRejectedByRustForSideEffects` (PortWorkflowTests)<br>`SideEffectWithABlankPersistenceHandleIsRejectedByRust` (AgentTests) | The second test goes through the generated `TransactionalSideEffect.ExecuteAsync`, like the old `TransactionalSideEffectSupport`. |
| `Program.cs:96` closed MemoryStore handle | ported | `PortClosedMemoryHandleIsRefusedByRust` (PortContextDataTests) |  |
| `Program.cs:111` context offload defaults omitted | ported | `PortContextOffloadDefaultsAreOmittedForRust` (PortAgentRequestTests) | Asserted on `IshClient.AgentPayload` (the old test used `SerializeAgentRequest`). |
| `Program.cs:121` context offload explicit override | ported | `PortContextOffloadDefaultsAreOmittedForRust` (PortAgentRequestTests) | Same test as :111. |
| `Program.cs:131` Sandbox default root equals explicit `.` | ported | `PortSandboxDefaultRootEqualsExplicitDot` (PortContextDataTests) | Uses a temporary working directory. |
| `Program.cs:135` McpProtocol complete-tool defaults | ported (partial) | `PortMcpCompleteToolDefaultsEqualExplicitDefaults` (PortProtocolTests) | The `McpProtocol` host class has no generated counterpart. Every Rust-returned value (default response equals explicit-default response) is asserted through typed operations; the wrapper's own argument defaulting is not. |
| `Program.cs:143` McpServer duplicate descriptors | ported | `PortMcpServerDuplicateNamesFirstRegistrationWins` (PortHostTests)<br>`PortMcpToolsListKeepsDuplicateDescriptorsForRust` (PortProtocolTests, raw `mcp.server.dispatch`) | The generated `McpServer` runs on `mcp.server.handle`: Rust now lists one descriptor per name (first registration wins, difference C9) and runs the first handler only; the test asserts both. |
| `Program.cs:154` McpServer callback failure | ported | `PortMcpServerToolFailureUsesRustErrorResponse` (PortHostTests)<br>`PortMcpCallbackFailureUsesRustErrorResponse` (PortProtocolTests, raw ops) | Handler exception -> Rust's `isError` response carrying the message and the request id. |
| `Program.cs:164` traceparent default flags | ported | `PortTraceparentDefaultFlagsEqualExplicitDefault` (PortProtocolTests) |  |
| `Program.cs:167` sandbox timeout omitted unless set | ported | `PortSandboxTimeoutIsOmittedUnlessSet` (PortContextDataTests) | The typed timeout is a double in seconds; there is no millisecond helper (API gap, see below). |
| `Program.cs:174` negative agent options | ported | `PortNegativeAgentOptionsReachRustNormalization` (PortAgentRequestTests) | `ContextCompaction` and `ArtifactBarrier` are `bool?` in the typed request (the old test passed JSON elements). |
| `Program.cs:197` non-portable context value | ported | `PortNonPortableContextValueNeverReachesRust` (PortContextDataTests) |  |
| `Program.cs:212` McpProtocol initialize defaults and overrides | ported (partial) | `PortMcpInitializeUsesRustDefaultsAndExplicitOverrides` (PortProtocolTests) | `McpProtocol` has no generated counterpart; Rust's initialize response is asserted for defaults and explicit overrides. |
| `Program.cs:226` CycleDetector defaults and explicit repeat threshold | ported (partial) | `PortCycleDetectorDefaultsAndExplicitRepeatThreshold` (PortSecurityEventsTests) | `CycleDetectorBeforeToolRequest.Payload` is a dictionary; the old test passed a string payload. |
| `Program.cs:252` MCP stdio transport default and explicit timeout | ported (partial) | `PortMcpStdioTransportDefaultAndExplicitTimeout` (PortProtocolTests) | The old test re-launched the test executable as an MCP peer (`--mcp-timeout-test-server`). The port spawns a python3 stdio peer instead; Rust's timeout behaviour is asserted, the exe mode is not. |
| `Program.cs:274` EventBus zero diagnostic capacity | ported | `PortEventBusRejectsZeroDiagnosticCapacity` (PortSecurityEventsTests) |  |
| `Program.cs:284` EventBus payload projection | ported | `PortEventBusPayloadProjectionIsRustOwned` (PortSecurityEventsTests) |  |
| `Program.cs:291` McpServer binary resource | ported | `PortMcpServerBinaryResourceIsBase64EncodedByRust` (PortHostTests)<br>`PortMcpResourceBytesAreEncodedByRust` (PortProtocolTests, raw ops) | Handler returns `McpServer.BinaryContent(bytes, mime)`; Rust's blob is `AH//Cg==` with the mime type and uri. The old `byte[]`-return convention is replaced by `BinaryContent` (difference C9). |
| `Program.cs:302` DurableWorkflow callback step replay and step key | ported (partial) | `PortHostCallbackStepReplaysAndRustRequiresAStepKey` (PortWorkflowTests) | Replay is asserted through `WorkflowCallbackStepRunHandler`. The typed requests cannot omit `step_key` (always sent as an empty string, which Rust accepts), so the missing-key case uses `Invoke(Ops.WorkflowCallbackStepPrepare)` and Rust's message is `workflow.callback_step.prepare requires step_key` (API gap). |
| `Program.cs:351` durable context and memory namespaces | ported | `PortDurableContextAndMemoryNamespacesPersistAndIsolate` (PortContextDataTests) |  |
| `Program.cs:401` connector persistence round trip, query limit cap | ported | `PortConnectorPersistenceRoundTripsTracesAndCapsTheQueryLimit` (PortWorkflowTests) | Uses a test connector implementing `StorageConnector` (scan mode); asserts Rust's 10000 cap. |
| `Program.cs:407` side effect replay through the intent log | ported | `PortSideEffectReplaysCompletedResultThroughRustIntentLog` (PortWorkflowTests)<br>`SideEffectRunsOnceAndReplaysTheCompletedResultThroughRust` (AgentTests) | The second test runs the old scenario through `TransactionalSideEffect.ExecuteAsync` (effect runs once, the replay throws if it runs again). It uses an in-memory `PersistenceStore`, not the connector-backed store of the old test. |
| `Program.cs:431` graph validate and run echo | ported | `PortGraphValidatesAndRunsEchoThroughRust` (PortWorkflowTests) | The graph is built as JSON (no generated workflow builder). |
| `Program.cs:445` map node options | ported | `PortMapNodeOptionsReachRustValidation` (PortWorkflowTests) |  |
| `Program.cs:459` per-step handlers serve step and map nodes | ported | `PortPerStepHandlersServeStepAndMapNodes` (PortWorkflowTests) | Uses `WorkflowGraphRunHandlers`. |
| `Program.cs:467` join node after parallel branches | ported | `PortJoinNodeRunsAfterParallelBranches` (PortWorkflowTests) |  |
| `Program.cs:478` fan-out, reducers and conditional loop | ported | `PortFanOutParallelReducersAndConditionalLoop` (PortWorkflowTests) |  |
| `Program.cs:589` context tools replace a colliding user tool | ported | `PortContextToolsReplaceACollidingUserToolAndKeepTheSystemPrompt` (PortAgentRequestTests) |  |
| `Program.cs:614` duplicate tool names | ported | `PortDuplicateToolNamesAreRejectedByRustPlanning` (PortAgentRequestTests) |  |
| `Program.cs:632` tool without a callback | ported | `PortToolWithoutAHostCallbackIsRejectedBeforeTheModelRuns` (PortAgentRequestTests) |  |
| `Program.cs:646` context refresh and key projection | ported | `PortSharedContextRefreshesThePromptAndProjectsKeys` (PortAgentRequestTests) | The expected prompt is built with `PromptAssemble` (the old `PromptAssembler`). |
| `Program.cs:667` pass-by-reference without a context | ported | `PortPassByReferenceWithoutAContextCreatesNoContextTools` (PortAgentRequestTests) |  |
| `Program.cs:671` OTel Langfuse exporter resolution | ported | `PortOtelLangfuseExporterIsResolvedByRust` (PortSecurityEventsTests) |  |
| `Program.cs:686` OTel exporter records spans, closed handle | ported | `PortOtelExporterRecordsSpansAndRefusesAClosedHandle` (PortSecurityEventsTests) |  |
| `Program.cs:709` host model callback completes a tool turn | ported | `PortHostModelCallbackCompletesAToolTurnThroughRust` (PortAgentRequestTests) |  |
| `Program.cs:764` streaming uses the host model callback | ported | `PortStreamingUsesTheSameHostModelCallbackContract` (PortAgentRequestTests) |  |
| `Program.cs:812` subagent task normalization | ported | `PortSubagentTaskArgumentsAreNormalizedByRust` (PortAgentRequestTests) |  |
| `Program.cs:820` standalone agent.request.plan with host subagents | ported | `PortStandaloneAgentRequestPlanBuildsTheHostSubagentTaskTool` (PortAgentRequestTests) |  |
| `Program.cs:829` host subagent task collision and dispatch | ported | `HostSubagentRunsThroughRustTaskToolAndAReplacedUserTaskNeverRuns` (AgentTests)<br>`ToolTableRefusesNamesNobodyRegistered`, `HostSubagentDelegationIsAmbientOnlyWhileTheHandlerRuns` (AgentTests) | Same scenario: a user `task` tool collides with a host subagent, Rust plans the host subagent's task tool, the handler receives Rust's invocation object (subagent_name, prompt, prepared_prompt, delegation) and the user tool never runs. |
| `Program.cs:862` AsyncDelegationFleet | ported | `PortAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback` (PortFleetTests)<br>`PortAsyncDelegationToolsAndLaunchActionComeFromRust` (PortAsyncJobsTests) | The generated `AsyncDelegationFleet` (`ish/Fleet.g.cs`, over `ish_ffi_async_jobs_open_fleet`) is constructed with a subagent table instead of `RegisterSubagent`; Rust's six tool descriptors, the launch text and the handler receiving Rust's prompt are asserted on the real class. |
| (new) fleet behaviours Rust owns | ported | `PortFleetLaunchRunsTheHandlerAndRustRecordsTheResult`, `PortFleetHandlerFailureFailsTheJobWithItsMessage`, `PortFleetCancelCancelsTheHandlersTokenAndTheJob`, `PortFleetCancelToolCancelsARunningJobThroughTheAgentTool`, `PortFleetDrainReportsIdleOnlyOnceEveryJobFinished`, `PortFleetListAndGetReturnRustJobRecords`, `PortFleetLaunchOfAnUnregisteredSubagentIsRustsAnswerAndRunsNoHandler`, `PortFleetCloseCancelsRunningJobsWaitsForHandlersAndIsIdempotent`, `PortFleetJobStoreIsDurableWhenADatabasePathIsGiven`, `PortFleetHandlersRunConcurrentlyOnRustThreads` (PortFleetTests) | Launch to completion, cancel (the handler's token and a `cancelled` job), drain, list/get, close (cancels running jobs, joins handlers, idempotent), durable `db_path`, concurrent handlers. A cancel that arrives before the handler started is remembered by the class but cannot be provoked deterministically from a test. |
| `examples/Program.cs:2531` httpServer (auth, health, run, stream) | ported | `PortHttpServerUsesTheRustRoutePlannerAuthAndHealth`, `PortHttpServerStreamsSseAndNdjsonFramedByRust` (PortHttpServerTests) | The generated `AgentHttpServer` (`ish/Server.g.cs`, a handle over the Rust HTTP server `ish_ffi_http_server_open`) on real sockets (port 0). The health body is Rust's `ok` plan: it does not carry `HttpAgentAdapter.Name`, so the old `http-test-agent` assertion has no counterpart. |
| `examples/Program.cs:2540` stream and events disconnect cancellation | ported | `PortHttpServerStreamProducerIsCancelledWhenTheClientLeaves`, `PortHttpServerEventProducerIsCancelledWhenTheClientLeavesAHeavyStream` (PortHttpServerTests) | The producer's token is cancelled when the client leaves (the sink write fails, or the request is aborted). |
| `examples/Program.cs:2593` timeoutServer (framing) | ported | `PortHttpServerRejectsUnsupportedOrConflictingRequestFraming`, `PortHttpServerSlowBodyIsRustsTimeoutResponse`, `PortHttpServerBodyOverTheLimitIs413AfterAuth`, `PortHttpServerDefaultsAndStopComeFromRust` (PortHttpServerTests) | 400 framing, 408 read timeout, 413 (Content-Length and chunked) after auth, Rust's defaults (host, port 8000, body limit), the bind policy, start on port 0 and an idempotent stop. |
| (new) Rust HTTP server (`ish_ffi_http_server_open`) behaviours | ported | `PortHttpServerPullStreamingServesEveryItemInOrderAndEndsWhenTheProducerFinishes`, `PortHttpServerPushAdapterBridgesThroughAChannelAndFlushesItemsAsTheyArrive`, `PortHttpServerEventsRouteStreamsBusEventsAsSse`, `PortHttpServerHandlerTheAdapterDoesNotRegisterIsRusts501`, `PortHttpServerApprovalRequiredIs202AndNotifiesTheHook`, `PortHttpServerApprovalWebhookToAPrivateTargetIsRejectedByRustAs500`, `PortHttpServerApprovalLookupAndResumeServeTheAdapterAnswers`, `PortHttpServerFailingHandlerIsARust500NotACrash`, `PortHttpServerApprovalWithoutSnapshotIdIsRusts500`, `PortHttpServerStreamProducerErrorIsRustsErrorFrame`, `PortHttpServerHandlerTimeoutCancelsTheRunAndIsRusts504`, `PortHttpServerClientDisconnectCancelsTheRunningHandler` (PortHttpServerTests) | Pull streaming one item per stream_next, the first frame before the stream ends, unlisted handler gives 501, approval 202 with the hook, a private webhook target refused by Rust (a public webhook cannot be reached offline). |
| `Program.cs:882` disposing a request keeps a caller-owned context | ported | `PortDisposingARequestKeepsACallerOwnedContextOpen` (PortAgentRequestTests) |  |
| `Program.cs:898` OTel exporter options omit unset members | ported | `PortOtelExporterOptionsOmitUnsetMembersForRust` (PortSecurityEventsTests) | `OtelExporterCreateRequest.ServiceName` is required and always sent. |

### sdks/csharp/tests/OpsCoverageChecks.cs

| old test (id and name) | Status | Generated test(s) | Note |
|---|---|---|---|
| `OpsCoverageChecks.cs:66` A2A state and MCP client helpers | ported | `PortOpsA2aStateAndMcpClientHelpers` (PortProtocolTests)<br>`PortA2ARouterUnregisterAppendHistoryAndClear` (PortHostTests) | The host test drives `A2ARouter` itself: register, unregister true then false, append, history (all, by correlation id, by limit), a removed endpoint is unknown to Rust and never runs, clear. |
| `OpsCoverageChecks.cs:99` persistence intents, approval resume, workflow steps | ported | `PortOpsPersistenceIntentsApprovalResumeAndWorkflowSteps` (PortWorkflowTests) |  |
| `OpsCoverageChecks.cs:143` async job lifecycle, claims, leases, restart | ported | `PortOpsAsyncJobLifecycleClaimsLeasesAndRestartRecovery` (PortAsyncJobsTests) |  |
| `OpsCoverageChecks.cs:213` context list, inspect, stats, storage path, compaction | ported | `PortOpsContextListInspectStatsStoragePathAndCompaction` (PortContextDataTests) |  |
| `OpsCoverageChecks.cs:235` evaluation ids, concurrency, assertions, claimed runs | ported | `PortOpsEvaluationIdsConcurrencyAssertionsAndClaimedRuns` (PortContextDataTests) |  |
| `OpsCoverageChecks.cs:265` event bus, tool action history, durable mailbox | ported | `PortOpsEventBusToolActionHistoryAndDurableMailbox` (PortSecurityEventsTests) |  |
| `OpsCoverageChecks.cs:291` utilities: cycle history, blob ids, trace context | ported | `PortOpsUtilitiesCycleHistoryBlobIdsAndTraceContext` (PortSecurityEventsTests) |  |
| `OpsCoverageChecks.cs:332` guardrails, permissions, sanitize, masker | ported | `PortOpsSecurityGuardrailsPermissionsSanitizeAndMasker` (PortSecurityEventsTests) |  |
| `OpsCoverageChecks.cs:367` skill catalog register, list, transition, deactivate | ported | `PortOpsSkillCatalogRegisterListTransitionAndDeactivate` (PortContextDataTests) |  |
| `OpsCoverageChecks.cs:381` remote agent posts prompt with bearer credential | ported | `PortOpsRemoteAgentPostsPromptWithBearerCredential` (PortProtocolTests) |  |

### sdks/csharp/tests/OpsMutationChecks.cs

| old test (id and name) | Status | Generated test(s) | Note |
|---|---|---|---|
| `OpsMutationChecks.cs:57` AG-UI timestamp and A2A dispatch status | ported | `PortOpsAguiTimestampAndA2aDispatchStatus` (PortProtocolTests)<br>`PortA2ARouterRunsTheRecipientEndpointRustRouted` (PortHostTests) | The dispatched endpoint reply (old `Eq(reply as string, "ok")`) is now asserted: the recipient's handler answer reaches the caller, another endpoint never runs, Rust records the message. |
| `OpsMutationChecks.cs:67` object table, blob table, context file values | ported | `PortOpsObjectTableBlobTableAndContextFileValues` (PortContextDataTests) |  |
| `OpsMutationChecks.cs:94` evaluation JSONL parse and listed runs | ported | `PortOpsEvaluationParseJsonlAndListedRuns` (PortContextDataTests) |  |
| `OpsMutationChecks.cs:115` mailbox sequences and event batch values | ported | `PortOpsMailboxSequencesAndEventBatchValues` (PortSecurityEventsTests) |  |
| `OpsMutationChecks.cs:131` exact values for intents, snapshots, traces, steps | ported | `PortOpsPersistenceExactValuesForIntentsSnapshotsTracesAndSteps` (PortWorkflowTests) |  |
| `OpsMutationChecks.cs:176` plan, scratchpad, domain, AGENTS.md, metrics | ported | `PortOpsPlanScratchpadDomainAgentsMdAndMetrics` (PortSecurityEventsTests) |  |
| `OpsMutationChecks.cs:209` skill search path and catalog prompt | ported | `PortOpsSkillSearchPathLoadsAndCatalogPromptListsSkills` (PortContextDataTests) |  |
| `OpsMutationChecks.cs:225` model decide returns provider answers | ported | `PortOpsModelDecideReturnsProviderAnswers` (PortProtocolTests) |  |
| `OpsMutationChecks.cs:256` MCP transport notify then list tools | ported | `PortOpsMcpTransportNotifyThenListTools` (PortProtocolTests) |  |

## Generated tests with no sdks/csharp counterpart

`AgentTests.cs` covers the agent adapter generated into the SDK (`ish/Agent.g.cs`, `ish/SideEffects.g.cs`), which the old tests only touched through Rust-facing scenarios:

| Area | Tests |
|---|---|
| tool table and result encoding | `ToolTableDispatchesToolsAndEncodesResults`, `ToolTableRefusesNamesNobodyRegistered`, `ToolTableKeepsTheFirstDeclarationOfADuplicateName` |
| host subagent dispatch, delegation | `HostSubagentDelegationIsAmbientOnlyWhileTheHandlerRuns`, `ASubagentFailureRestoresTheDelegationAndPropagates`, `HostSubagentRunsThroughRustTaskToolAndAReplacedUserTaskNeverRuns`, `ANestedRunInAHostSubagentForwardsItsDelegationAndRustRefusesTheCycle` |
| payload building | `PayloadDeclaresHostSubagentsContextAndRegisteredTools`, `PayloadWithOnlyHostSubagentsHasNoSubagentsMember`, `AnExplicitContextHandleOrDelegationOnTheRequestWins`, `ModelsAndToolsSerializeUnderTheirSchemaNames` |
| async delegates, run, stream, cancellation | `AsyncToolLifecycleAndModelDelegatesRunThroughRunAsync`, `ASynchronousLifecycleHookCanReplaceTheContext`, `AToolExecutorFailureIsReportedToTheModelAndTheRunContinues`, `AToolWithoutAnExecutorIsRejectedByRustBeforeTheModelRuns`, `StreamAsyncYieldsEventsInOrderThenFailsAfterTheLastEvent`, `StoppingAStreamEarlyCancelsTheRunInRust`, `ACancelledTokenCancelsRunAsync` |
| `Agent`, `ModelCascade` | `AgentRunsTheSameRequestWithDifferentPrompts`, `ModelCascadeIsNormalizedByRust` |
| `DataPlanePolicy` engine binding (sync and async) | `PolicyEngineAnswersAreRawJsonRustNormalizes`, `AsyncPolicyEnginesAreAwaitedAndHonourCancellation`, `RunWithPolicyBindsTheSyncAndAsyncEnginesToRustsPolicyCallback`, `StreamWithPolicyDeliversEventsInOrderAndAppliesThePolicy`, `APolicyEngineExceptionFailsTheRun` |
| `TransactionalSideEffect` (`__ish_status_lookup` versus the tool name) | `SideEffectDispatchSeparatesStatusLookupFromTheEffect`, `SideEffectDispatchRefusesWhatItCannotAnswer`, `SideEffectRunsOnceAndReplaysTheCompletedResultThroughRust`, `SideEffectStatusLookupReconcilesWithoutRerunningTheEffect`, `SideEffectCallbackFailureSurfacesTheOriginalException`, `SideEffectWithABlankPersistenceHandleIsRejectedByRust` |
| ABI minor check | `TheClientRefusesALibraryOlderThanTheMinimumAbiMinor` (asserts the loaded library satisfies the generated minimum; an older library cannot be loaded in the suite) |

`PortHostTests.cs` covers the host classes generated into `ish/Host.g.cs` (operations dispatched through `ish_ffi_call_with_handlers`). Ported from the old SDK (rows above): `PortMcpServerDuplicateNamesFirstRegistrationWins`, `PortMcpServerToolFailureUsesRustErrorResponse`, `PortMcpServerBinaryResourceIsBase64EncodedByRust`, `PortA2ARouterUnregisterAppendHistoryAndClear`, `PortA2ARouterRunsTheRecipientEndpointRustRouted`. Added (the old SDK had no unit test, or the old tests only ran in the conformance shim):

| Area | Tests |
|---|---|
| `McpServer` | `PortMcpServerInvalidResourceContentsFailWithResourceReadFailed` (-32603 "Resource read failed"), `PortMcpServerInitializeReportsNameVersionAndInstructions`, `PortMcpServerServesResourcesTemplatesPromptsAndCompletion` (handler names `resource:`/`template:`/`prompt:`/`completion`, template arguments, listings), `PortMcpServerCompletionHandlerIsOptional`, `PortMcpServerNotificationReturnsNullAndMalformedLineIsAParseError`, `PortMcpServerAcceptsRequestObjectsAndRawLines` (string, JsonElement, dictionary, async), `PortMcpServerServeStdioAnswersEveryRequestLine` (blank, notification and malformed lines, TextReader and Stream framing, cancellation), `PortMcpServerRejectsDescriptorsWithoutAKeyOrAHandler`, `PortMcpServerListedToolWithoutAHandlerIsAnErrorFromRust` |
| handler table | `PortHostHandlersTableDispatchesByNameAndRefusesUnknownNames` (only the selected handler runs, sync and async op methods) |
| `A2ARouter` | `PortA2ARouterUnknownRecipientIsReportedByRustAndRunsNoHandler`, `PortA2ARouterHistoryFullIsReportedByRustAndRunsNoHandler`, `PortA2ARouterSingleCapacityKeepsTheNewestMessage` (from the conformance runner), `PortA2ARouterEndpointFailureFailsTheSend` |
| `ACPServer` | `PortAcpServerPromptTurnIsCompletedByRust` (planning messages never run the agent; prompt and session reach the runner; session status), `PortAcpServerInvalidRequestAndRunnerFailureAreRustAnswers` |
| typed surface | `EveryOperationIsTyped` (SmokeTests) now expects the three host operations to take a `HostHandlers` table |

Fixed with these tests: a kernel use-after-free. A host callback still running in Rust after the run was cancelled from another thread called `CancellationTokenCancel` on an already freed native token (crash after `ACancelledTokenCancelsRunAsync`); the kernel now guards the token with a `Done` flag under a lock.

## Behaviour differences between sdks/csharp and the generated SDK

| id | Difference |
|---|---|
| C1 | `AgentRunRequest` members are typed from the `agent.run` schema: integers are `long?` (were `int?`), `ArtifactBarrier` and `ContextCompaction` are `bool?` (were `JsonElement?`), string lists are `IReadOnlyList<string>?` (were `string[]?`). Objects and lists of objects stay `JsonElement?`. |
| C2 | Unknown or unregistered names: `no callback registered for tool '<name>'` (from the `agent_run` dispatch spec) and `host subagent '<name>' is not registered`; both are `IshException`. The old messages were `Host subagent '<name>' is not registered.` and an empty message. |
| C3 | `AgentSubagent.RequiresApproval` is never sent for a native subagent (the subagent schema is closed); it is sent only in the `host_subagents` descriptor. |
| C4 | Policy and async engine delegates take a `CancellationToken` (`Func<JsonElement, CancellationToken, ValueTask<object?>>`). A missing engine throws `DataPlanePolicyError`; policy decisions are encoded snake_case like the old `PolicyJsonOptions`. |
| C5 | The generated `IshClient` has no per-client lifetime lock, so a host subagent may start a nested run on the same client (the old SDK needed a second client). |
| C6 | `RunWithPolicy*`/`StreamWithPolicy*` take the generated `DataPlanePolicy` facade, which now carries the engine (constructor with an engine, `WithAsyncPolicy`); there is no separate `Func<..., ValueTask<JsonElement>>` overload shape. |
| C7 | Context mounting takes an `IAgentContext` (`Handle`, `StorageDirectory`); the generated `ContextStore` implements it. Its storage directory stays unset until Rust's `context.create` takes `storage_dir` (phase R2). |
| C8 | `TransactionalSideEffect.Execute` rethrows the original callback exception (as the old support class did); a Rust failure is an `IshException`. |
| C9 | `McpServer`, `A2ARouter` and `ACPServer` are generated from `host-callbacks.json` and run on `mcp.server.handle`, `a2a.message.send` and `acp.serve_rpc`. Registration takes JSON descriptors (`AddTool`, `AddResource`, `AddTemplate`, `AddPrompt`) and `HostHandler` delegates `(JsonElement args, CancellationToken) -> object?` instead of the typed `McpServerTool`/`McpServerResource`/... records; handlers are synchronous (the old ones were `ValueTask`). A handler receives Rust's whole callback action (`uri`, `arguments`, ...), so a resource handler reads `uri` itself. Binary resource contents are `McpServer.BinaryContent(bytes, mime)` (was a returned `byte[]`). Rust lists one descriptor per name (first registration wins; the old SDK listed both). `A2ARouter` is built from `maxMessages`/`maxBytes`; `Send(message)` returns `A2aMessageSendResponse` (status, result, error) and `Request(...)` creates the message first; `SendAsync` and the old `RequestAsync`/`SessionStatus` shape moved accordingly. `ACPServer` takes `(prompt, sessionId, token) -> string` and `HandleRPC(line)` returns Rust's JSON-RPC response (was `HandleMessageAsync`). `RunStdioAsync` is `ServeStdio` (TextReader/TextWriter, Stream or console). |

---

# Java: sdks/java -> sdks/java/src/test

Every `@Test` method in `sdks/java/src/test/java/io/github/ishharness/*.java` except `ConformanceRunner` (147 methods, 8 files) mapped to the generated-SDK test that carries its behaviour assertions. This file is hand-maintained.

| Status | Count | Meaning |
|---|---|---|
| ported | 100 | every assertion exists against the generated SDK |
| ported (partial) | 43 | every assertion on what Rust returns exists; an assertion about a hand-written sdks/java class has no generated counterpart (reason given) |
| blocked | 2 | needs generated-SDK functionality that does not exist yet (reason given) |
| not portable | 2 | tests sdks/java internals; reason given |
| portable now, not yet ported | 0 | |

New test files (sdks/java/src/test/java/io/github/ishharness): `PortA*` through `PortF*` (ports), `AgentAdapterTest` (23 tests) and `NativeLocatorTest` (6 tests) for the generated adapter and native locator, which have no sdks/java counterpart in this form. Earlier tests: `SmokeTest`, `CallbackTest`, `WorkflowStorageTest`, `MutationTest`.

## Inventory


### sdks/java/src/test/java/io/github/ishharness/DocumentIndexTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `projectsRustRetrievalAndHandleLifetime` | ported | `projectsRustRetrievalAndHandleLifetime` (PortFDocumentIndexTest) |  |

### sdks/java/src/test/java/io/github/ishharness/IshClientTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `asyncDelegationFleetUsesRustToolsAndSchedulesHostCallback` | ported | `asyncDelegationFleetUsesRustToolsAndSchedulesHostCallback` (PortAsyncFleetTest) | generated AsyncDelegationFleet (ish_ffi_async_jobs_open_fleet): fleet.addTools(request), the model calls launch_subagent, the host handler runs on a Rust thread and Rust records the job completed |
| `memoryStoreUsesRustHandleErrorAfterClose` | ported | `memoryStoreUsesRustHandleErrorAfterClose` (PortAStateTest) |  |
| `nativeResourcePathCoversEverySupportedPlatform` | ported | `nativeResourcePathCoversEverySupportedPlatform` (PortAStateTest) | uses `NativeLocator.resourcePath` |
| `bundledNativeRuntimeCanBeExtractedAndLoadedWhenPackaged` | ported | `bundledNativeRuntimeCanBeExtractedAndLoadedWhenPackaged` (PortAStateTest) | skipped (assumption) when no native runtime is bundled in the jar, as in the old test; uses `NativeLocator.extractBundled` |
| `agentRequestUsesRustForMaxUnfoldedCallsValidation` | ported | `agentRequestUsesRustForMaxUnfoldedCallsValidation` (PortAAgentTest) |  |
| `agentRequestUsesRustForCostRateValidation` | ported | `agentRequestUsesRustForCostRateValidation` (PortAAgentTest) |  |
| `agentRequestForwardsNegativeOptionsToRustNormalization` | ported | `agentRequestForwardsNegativeOptionsToRustNormalization` (PortAAgentTest) |  |
| `sandboxNoTimeoutRequestsOmitTimeoutForRustDefault` | ported (partial) | `sandboxNoTimeoutRequestsOmitTimeoutForRustDefault` (PortAPolicyTest) | the old `Sandbox.putTimeout` static helper does not exist; the same property is asserted on the serialized `SandboxProcessExecuteRequest` (unset timeout is not sent, explicit one is) and a run without timeout succeeds in Rust |
| `eventBusPublishesRustProjectedPayloadWithoutHostCallbackDispatch` | ported | `eventBusPublishesRustProjectedPayloadWithoutHostCallbackDispatch` (PortAEventsTest) | old `EventBus` replaced by `EventsHandle`; `diagnostic_capacity` 0 is rejected by Rust |
| `workflowConditionBuildersUseCanonicalRustJsonShape` | ported | `workflowConditionBuildersUseCanonicalRustJsonShape` (PortAStateTest) | also validates the condition inside a graph through Rust |
| `mcpProtocolDefersOptionalMetadataAndResponseValidationToRust` | ported | `mcpProtocolDefersOptionalMetadataAndResponseValidationToRust` (PortAEventsTest) | old `McpProtocol` replaced by typed `mcp.client.*` operations |
| `revisionedContextWritesPreservePortableValues` | ported | `revisionedContextWritesPreservePortableValues` (PortAStateTest) |  |
| `cycleDetectorUsesRustDefaultsAndExplicitOverrides` | ported | `cycleDetectorUsesRustDefaultsAndExplicitOverrides` (PortAEventsTest) | typed `payload` is a Map (old test sent a string payload); the old comparison against a raw `cycle_detector.create` handle is a comparison between two default handles |
| `storageConnectorReceivesUnsignedValuesWithoutNarrowing` | not portable |  | tests only the old hand-written `StorageConnector` interface (BigInteger `putIfUnsigned`/`queryWide` signatures) with a local anonymous class, no Rust involved. The generated `StorageConnector.putIf` takes `BigInteger` by type, and Rust applies query limits to `scan` results; the wide-limit path from Rust is covered by `connectorBackedPersistenceRoundTripsAndCloses` |
| `connectorBackedPersistenceRoundTripsAndCloses` | ported | `connectorBackedPersistenceRoundTripsAndCloses` (PortAStateTest) | the typed `PersistenceTraceListRequest.limit` is `Long`, so the 2^63 limit is sent through `ish.invoke("persistence.trace.list")`; connector serves only `scan`, and the test observes Rust's capped limit (10000) |
| `connectorPersistenceUsesRustDefaultsForOmittedOptions` | ported | `connectorPersistenceUsesRustDefaultsForOmittedOptions` (PortAStateTest) |  |
| `workflowAdapterReplaysThroughRustStepStateMachine` | ported | `workflowAdapterReplaysThroughRustStepStateMachine` (PortAStateTest) | `PersistenceStore.fromWorkflowAdapter` + `DurableWorkflow.runHostStepSync` map to `openWorkflowStepStore` + `workflowCallbackStepRunHandler` |
| `durableStateNamespaceValidationComesFromRust` | ported | `durableStateNamespaceValidationComesFromRust` (PortAStateTest) |  |
| `durableContextAndMemoryStoresReopenByNamespace` | ported | `durableContextAndMemoryStoresReopenByNamespace` (PortAStateTest) |  |
| `workflowGraphRoutesAndPersistsThroughRust` | ported | `workflowGraphRoutesAndPersistsThroughRust` (PortAStateTest) |  |
| `workflowPerStepCallbackOverloadsCoverStepsJoinsAndMaps` | ported (partial) | `workflowPerStepCallbacksCoverStepsJoinsAndMaps` (PortAStateTest) | step/map/join/parallel graph results from Rust are asserted; the per-step lambda overloads of the old `DurableWorkflow.addStep/addMapStep/addJoinStep` do not exist (generated SDK registers per-handler `StepHandler`s in a map) |
| `workflowMapStepOptionsArePassedToRustValidation` | ported | `workflowMapStepOptionsArePassedToRustValidation` (PortAStateTest) |  |
| `workflowGraphOrdersMapAndParallelReducersAndRunsBoundedLoop` | ported | `workflowGraphOrdersMapAndParallelReducersAndRunsBoundedLoop` (PortAStateTest) |  |
| `nativeLibraryLoadsAndExposesTheRustAbi` | ported | `nativeLibraryLoadsAndExposesTheRustAbi` (PortAStateTest) |  |
| `hostModelProviderReceivesSharedRequestAndUsesRustToolOrchestration` | ported | `hostModelProviderReceivesSharedRequestAndUsesRustToolOrchestration` (PortAAgentTest) |  |
| `duplicateToolRegistrationIsValidatedByRustPlanning` | ported (partial) | `duplicateToolRegistrationIsRefusedAndRustPlanningRejectsDuplicateToolDefinitions` (PortAAgentTest) | the generated `AgentRequest.tool` throws `IllegalArgumentException("Duplicate tool name")` in Java at registration, so the Rust-planning rejection can no longer be reached through `AgentRequest`; it is asserted through a raw `agent.run` request with duplicate tool definitions instead (Rust answers `Duplicate tool name: lookup` before the model runs) |
| `hostSubagentRoutesThroughRustPlannedTaskAndReplacesUserTaskTool` | ported | `hostSubagentRoutesThroughRustPlannedTaskAndReplacesUserTaskTool` (PortAAgentTest) |  |
| `standaloneAgentRequestPlanOperationPlansHostSubagentTask` | ported | `standaloneAgentRequestPlanOperationPlansHostSubagentTask` (PortAAgentTest) |  |
| `unknownHostSubagentNameIsAnsweredByRustWithoutCallingTheHost` | ported | `unknownHostSubagentNameIsAnsweredByRustWithoutCallingTheHost` (PortAAgentTest) |  |
| `toolWithoutHostCallbackFailsBeforeTheFirstModelCall` | ported | `toolWithoutHostCallbackFailsBeforeTheFirstModelCall` (PortAAgentTest) |  |
| `emptySkillMetadataValidationIsDeferredToRustPlanning` | ported | `emptySkillMetadataValidationIsDeferredToRustPlanning` (PortAAgentTest) |  |
| `knownSecretsBuilderDoesNotApplyJavaOnlyNullElementPolicy` | ported | `knownSecretsBuilderDoesNotApplyJavaOnlyNullElementPolicy` (PortAAgentTest) |  |
| `sandboxDeleteDefaultIsNonRecursive` | ported | `sandboxDeleteDefaultIsNonRecursive` (PortAPolicyTest) |  |
| `sandboxSupportsPartialReadGlobGrepDefaultsAndZeroTimeout` | ported | `sandboxSupportsPartialReadGlobGrepDefaultsAndZeroTimeout` (PortAPolicyTest) |  |
| `boundedMailboxTelemetryTagsAreMappedByRust` | ported | `boundedMailboxTelemetryTagsAreMappedByRust` (PortAEventsTest) |  |
| `genAiInterceptorPresetUsesRustLifecycleSpanBuilder` | ported (partial) | `genAiInterceptorPresetUsesRustLifecycleSpanBuilder` (PortAEventsTest) | the old `OTelGenAIInterceptor` / `OTelInterceptor` classes have no generated counterpart; the test drives `otel.exporter.create` / `on_lifecycle` / `spans` / `resolve_exporter` directly (every Rust assertion is kept) |
| `hostToolReceivesRunCancellationToken` | ported | `hostToolReceivesRunCancellationToken` (PortAAgentTest) |  |
| `eventBusDefaultsAreResolvedByRustWhenSdkOptionsAreOmitted` | ported | `eventBusDefaultsAreResolvedByRustWhenSdkOptionsAreOmitted` (PortAEventsTest) |  |
| `mailboxesEnforceAggregateTenantBacklogQuotaInRust` | ported | `mailboxesEnforceAggregateTenantBacklogQuotaInRust` (PortAEventsTest) |  |
| `eventInboxSupportsRustTimestampBoundaryAndMailboxOptionsOverrideIndependently` | ported | `eventInboxSupportsRustTimestampBoundary` (PortAEventsTest)<br>`mailboxOptionsOverrideIndependentlyAndA2aHistoryStartsEmpty` (PortAEventsTest) | old `BoundedMailbox.withOptions` / `DurableMailbox.withOptions` / `A2ARouter` map to the typed create requests and `A2aHandle` |
| `agentStructuredOutputRepairUsesRustRetryBound` | ported | `agentStructuredOutputRepairUsesRustRetryBound` (PortAAgentTest) |  |
| `agentArtifactBarrierRetriesMissingArtifactThroughRust` | ported | `agentArtifactBarrierRetriesMissingArtifactThroughRust` (PortAAgentTest) |  |
| `dataPlanePolicyExposesRawHostCallbackResultForRustNormalization` | ported | `dataPlanePolicyExposesRawHostCallbackResultForRustNormalization` (PortAPolicyTest) | `PolicyDecision` record replaced by returning a Map; additionally normalised through Rust |
| `dataPlanePolicyUsesRustAllowDefaultAndHonorsExplicitOverrides` | ported | `dataPlanePolicyUsesRustAllowDefaultAndHonorsExplicitOverrides` (PortAPolicyTest) |  |
| `policyCallbackNormalizationIsExposedByRustOperations` | ported | `policyCallbackNormalizationIsExposedByRustOperations` (PortAPolicyTest) |  |
| `agentRunCombinesCustomPolicySanitizationWithHostToolsInRust` | ported | `agentRunCombinesCustomPolicySanitizationWithHostToolsInRust` (PortAPolicyTest) |  |
| `agentRunFailsClosedWhenHostPolicyCallbackThrows` | ported | `agentRunFailsClosedWhenHostPolicyCallbackThrows` (PortBAgentTest) | note: the old message assertion ("access") is replaced by the generated engine's text ("Custom policy callback failed") plus the host IllegalStateException in the cause chain; run fails closed, tool never runs |
| `cancellationInterruptsPendingAsyncPolicyCallbackBeforeToolDispatch` | ported | `cancellationInterruptsPendingAsyncPolicyCallbackBeforeToolDispatch` (PortBAgentTest) |  |
| `persistenceStoreExposesSharedTraceSpanSessionAndWorkflowRecords` | ported | `persistenceStoreExposesSharedTraceSpanSessionAndWorkflowRecords` (PortBStoreTest) |  |
| `persistenceStoreAppliesRustDefaultsForOmittedTraceAndListArguments` | ported | `persistenceStoreAppliesRustDefaultsForOmittedTraceAndListArguments` (PortBStoreTest) |  |
| `persistenceStoreResolvesModeDefaultsAndPathErrorsInRust` | ported | `persistenceStoreResolvesModeDefaultsAndPathErrorsInRust` (PortBStoreTest) |  |
| `runnerCheckpointStoreReadsAndReconcilesThroughSharedRustOperations` | ported | `runnerCheckpointReadsAndReconcilesThroughSharedRustOperations` (PortBStoreTest) | old RunnerCheckpointStore class has no facade; ops called directly |
| `clientSchemaAndValidationUseSharedRustAbi` | ported | `clientSchemaAndValidationUseSharedRustAbi` (PortBStoreTest) |  |
| `typedCryptoHelpersUseSharedRustOperations` | ported | `typedCryptoOperationsUseSharedRust` (PortBStoreTest) |  |
| `contextStoreProvidesProgressiveDocumentRetrieval` | ported | `contextStoreProvidesProgressiveDocumentRetrieval` (PortBStoreTest) |  |
| `progressiveContextExposesTheSameSingleRustBlackboardToolAsPython` | ported (partial) | `contextExposesTheSameSingleRustBlackboardToolAndByteDefaults` (PortBStoreTest) | old ProgressiveContext class has no generated counterpart; the tool list is asserted through `context.agent_tools` (blackboard_only, default_key) |
| `passByReferenceRequiresCallerOwnedContext` | ported | `passByReferenceRequiresCallerOwnedContext` (PortBStoreTest) |  |
| `httpServerPolicyUsesSharedRustBindAndRequestChecks` | ported | `httpServerPolicyUsesSharedRustBindAndRequestChecks` (PortBHttpPolicyTest) |  |
| `agentHttpServerUsesSharedRustRouteAndSecurityPolicy` | ported | `agentHttpServerUsesSharedRustRouteAndSecurityPolicy` (PortAgentHttpServerTest) | live generated AgentHttpServer on port 0: auth 401, health, run with token, wrong token, 404 |
| `agentHttpServerPropagatesRustWebhookValidationFailure` | ported | `agentHttpServerPropagatesRustWebhookValidationFailure` (PortAgentHttpServerTest) | live server: ApprovalRequiredException + blank webhook_url option gives Rust's 500 |
| `agentHttpServerWritesSharedErrorFramesWhenStreamingCallbackFails` | ported | `agentHttpServerWritesSharedErrorFramesWhenStreamingCallbackFails` (PortAgentHttpServerTest) | live SSE: first frame, then Rust's error frame when the iterator throws |
| `agentHttpServerSignalsStreamingCallbackAfterClientDisconnect` | ported | `agentHttpServerSignalsStreamingCallbackAfterClientDisconnect` (PortAgentHttpServerTest) | raw socket closed mid-stream: Rust cancels the producer's CancellationToken |
| `agentHttpServerSignalsEventCallbackAfterClientDisconnect` | ported | `agentHttpServerSignalsEventCallbackAfterClientDisconnect` (PortAgentHttpServerTest) | as above for /events |
| `agentHttpServerTimesOutIncompleteRequestBodies` | ported | `agentHttpServerTimesOutIncompleteRequestBodies` (PortAgentHttpServerTest) | live server: Rust's 408 for a short Content-Length body |
| `agentHttpServerUsesRustPolicyForTransferFraming` | ported | `agentHttpServerUsesRustPolicyForTransferFraming` (PortAgentHttpServerTest) | a chunked body is served and Content-Length plus Transfer-Encoding is Rust's 400 (Rust owns the socket) |
| `agentKnownSecretsMaskHostToolObservationsThroughRust` | ported | `agentKnownSecretsMaskHostToolObservationsThroughRust` (PortBAgentTest) |  |
| `agentTombstonesOversizedPriorObservationsAndRetainsNewest` | ported | `agentTombstonesOversizedPriorObservationsAndRetainsNewest` (PortBAgentTest) |  |
| `agentVirtualizesHostToolObservationsIntoReadableRustBlobReferences` | ported | `agentVirtualizesHostToolObservationsIntoReadableRustBlobReferences` (PortBAgentTest) | blob table is the generated DataBlobHandle |
| `agentTripsSharedRustCircuitBreakerAfterThreeIdenticalCalls` | ported | `agentTripsSharedRustCircuitBreakerAfterThreeIdenticalCalls` (PortBAgentTest) |  |
| `agentEnforcesCostBudgetFromSharedRatesAndProvenance` | ported | `agentEnforcesCostBudgetFromSharedRatesAndProvenance` (PortBAgentTest) |  |
| `agentPricesCachedPromptTokensWithSharedCachedRate` | ported | `agentPricesCachedPromptTokensWithSharedCachedRate` (PortBAgentTest) |  |
| `agentPricesAnthropicCacheWriteTokensWithSharedCacheWriteRate` | ported | `agentPricesAnthropicCacheWriteTokensWithSharedCacheWriteRate` (PortBAgentTest) |  |
| `agentEnforcesTokenBudgetThroughSharedRustPolicy` | ported | `agentEnforcesTokenBudgetThroughSharedRustPolicy` (PortCAgentTest) |  |
| `agentCompactsOnlyAfterHistoryExceedsConfiguredThreshold` | ported | `agentCompactsOnlyAfterHistoryExceedsConfiguredThreshold` (PortCAgentTest) |  |
| `agentCompactsLongHistoryWithSharedRustAnchorAndHorizonPolicy` | ported | `agentCompactsLongHistoryWithSharedRustAnchorAndHorizonPolicy` (PortCAgentTest) |  |
| `modelProviderOptionsLeaveModelNameSemanticsToRust` | ported (partial) | `modelProviderNormalizationLeavesModelNameSemanticsToRust` (PortCModelTest)<br>`emptyModelNameIsRejectedWhenBuildingACascade` (PortCModelTest)<br>`providerSettingsOutsideRuntimeBoundsAreDeferredToRust` (PortCModelTest) | Rust-visible assertions (empty model gets a Rust default, NaN temperature round-trips as "NaN", empty model refused by the cascade) are ported. Missing: assertions about the old hand-written `ModelProviderOptions` builder (`toJson()` values, `new ModelProviderOptions(null)` NPE); no generated counterpart. NaN case uses raw `ish.invoke` because `ModelProviderNormalizeRequest` / `Response` have no `temperature` member. |
| `durableHostStepWithOmittedKeyUsesRustError` | ported (partial) | `durableHostStepWithOmittedKeyUsesRustError` (PortCWorkflowTest) | Uses `WorkflowCallbackStepRunRequest` with `stepKey(null)` and `runWorkflowStepAsync` in place of `DurableWorkflow.runHostStep`; Rust error and callback-not-invoked asserted. `HostStepOptions` default object has no counterpart. |
| `durableHostStepPositionDoesNotGenerateKeyInJava` | ported (partial) | `durableHostStepPositionDoesNotGenerateKeyInJava` (PortCWorkflowTest) | Same shape as above, with `position(0)`; no Java key generation. |
| `modelCascadeBuildsRustProviderConfiguration` | ported (partial) | `modelCascadeBuildsRustProviderConfiguration` (PortCModelTest)<br>`providerSettingsOutsideRuntimeBoundsAreDeferredToRust` (PortCModelTest) | Cascade contents, typed options, empty/nested cascade errors and `abi.validate` ported. Missing: old `ModelProviderOptions` Java builder serialisation of out-of-range values (timeout -1, retry 11, ...); instead the Rust behaviour for those values is asserted (a zero output budget is refused unless deferred, a negative price is always refused). |
| `durableWorkflowUsesRustDefaultPositionAndExplicitHostStepKey` | ported | `durableWorkflowUsesRustDefaultPositionAndExplicitHostStepKey` (PortCWorkflowTest) | Uses `workflowRunStep`, `workflowStepKey`, `persistenceWorkflowSteps` and the host step through `runWorkflowStepAsync`. |
| `durableWorkflowRunsHostCallbackAndReplaysFromRustWhenNativeLibraryIsConfigured` | ported | `durableWorkflowRunsHostCallbackAndReplaysFromRust` (PortCWorkflowTest) |  |
| `durableWorkflowHostCallbackSharesApprovalAndRetryWithRustWhenNativeLibraryIsConfigured` | ported | `durableWorkflowHostCallbackSharesApprovalAndRetryWithRust` (PortCWorkflowTest) |  |
| `durableWorkflowTerminalHostCallbackFailureRequiresExplicitReconciliationWhenNativeLibraryIsConfigured` | ported | `durableWorkflowTerminalHostCallbackFailureRequiresExplicitReconciliation` (PortCWorkflowTest) | The host failure message is asserted with `contains` (the cause is the host exception or an IshException wrapping it). |
| `durableWorkflowAtomicallyClaimsHostStepAcrossPersistenceHandlesWhenNativeLibraryIsConfigured` | ported | `durableWorkflowAtomicallyClaimsHostStepAcrossPersistenceHandles` (PortCWorkflowTest) |  |
| `durableWorkflowDelegatesMissingWorkflowIdValidationToRust` | ported (partial) | `durableWorkflowDelegatesMissingWorkflowIdValidationToRust` (PortCWorkflowTest) | Uses `workflowGraphRunHandlers` with a null workflow id; the old `DurableWorkflow` builder (`entry`/`addStep`/`addEdge`) is replaced by `WorkflowGraphBuilder`. |
| `runnerCheckpointStoreUsesRustPersistenceDefaultsWhenPathIsOmitted` | ported (partial) | `runnerCheckpointStoreUsesRustPersistenceDefaultsWhenPathIsOmitted` (PortCCheckpointTest) | Old test only asserted a non-blank handle of the hand-written `RunnerCheckpointStore`; there is no generated facade, so the handle comes from `PersistenceStore` and is probed with `runnerCheckpointGet` (weak assertion). |
| `agentResumesCompletedRunnerCheckpointWithoutAnotherModelRequestWhenNativeLibraryIsConfigured` | ported | `agentResumesCompletedRunnerCheckpointWithoutAnotherModelRequest` (PortCCheckpointTest) | `RunnerCheckpointStore.get` replaced by `ops.runnerCheckpointGet`. |
| `agentResumesReconciledModelInFlightCheckpointWhenNativeLibraryIsConfigured` | ported | `agentResumesReconciledModelInFlightCheckpoint` (PortCCheckpointTest) | `RunnerCheckpointStore.reconcile` replaced by `ops.runnerCheckpointReconcile`. |
| `runnerCheckpointStoreReconcilesAndResumesModelInFlightRunWhenNativeLibraryIsConfigured` | ported | `runnerCheckpointStoreReconcilesAndResumesModelInFlightRun` (PortCCheckpointTest) | Identical body to the previous old test; shares a helper with it. |
| `durableWorkflowCancellationStopsRetriesAndPersistsFailedClaimWhenNativeLibraryIsConfigured` | ported | `durableWorkflowCancellationStopsRetriesAndPersistsFailedClaim` (PortCWorkflowTest) |  |
| `agentRequestUsesTheRustAbiShape` | ported (partial) | `agentRequestUsesTheRustAbiShape` (PortCAgentTest)<br>`agentRequestShapeIsAcceptedByRustAbiValidation` (PortCAgentTest) | Every `toJson()` assertion ported against the generated `AgentRequest`. The old test never involved Rust (adapter shape only); an added test sends a subset through `abi.validate`. |
| `beforeModelLifecycleFailurePreventsModelDispatch` | ported | `beforeModelLifecycleFailurePreventsModelDispatch` (PortCAgentTest) |  |
| `modelErrorObserverFailureDoesNotReplaceProviderError` | ported | `modelErrorObserverFailureDoesNotReplaceProviderErrorTest` (PortDAgentTest) |  |
| `toolLifecycleFailuresPreserveTheRustDispatchBoundary` | ported | `toolLifecycleFailuresPreserveTheRustDispatchBoundaryTest` (PortDAgentTest) |  |
| `agentRunAppliesSharedContextOffloadToHostToolOutputWhenNativeLibraryIsConfigured` | ported | `agentRunAppliesSharedContextOffloadToHostToolOutputTest` (PortDAgentTest) |  |
| `modelChunkLifecycleFailureIsBestEffort` | ported | `modelChunkLifecycleFailureIsBestEffortTest` (PortDAgentTest) |  |
| `agentRunPreservesZipCartesianAndRustOperationFanOutMetadataWhenNativeLibraryIsConfigured` | ported | `agentRunPreservesZipCartesianAndRustOperationFanOutMetadataTest` (PortDAgentTest) |  |
| `agentRunCountsHostCallbackExceptionsAsRecoverableFailedFanOutChildren` | ported | `agentRunCountsHostCallbackExceptionsAsRecoverableFailedFanOutChildrenTest` (PortDAgentTest) |  |
| `agentRunEnforcesSharedFanOutLimitBeforeHostCallbackWhenNativeLibraryIsConfigured` | ported | `agentRunEnforcesSharedFanOutLimitBeforeHostCallbackTest` (PortDAgentTest) |  |
| `agentRunApprovalBlocksFanOutBeforeHostCallbackWhenNativeLibraryIsConfigured` | ported | `agentRunApprovalBlocksFanOutBeforeHostCallbackTest` (PortDAgentTest) |  |
| `structuredOutputRetriesForwardValuesToRustForNormalization` | ported | `structuredOutputRetriesForwardValuesToRustForNormalizationTest` (PortDAgentTest) |  |
| `budgetBehaviorSettersDoNotValidateLocally` | ported | `budgetBehaviorSettersDoNotValidateLocallyTest` (PortDAgentTest) |  |
| `otelExporterTimeoutDefaultIsOwnedByRust` | not portable |  | tests defaults of the hand-written `OTelInterceptor.Options` record (null timeout/service name/headers), which has no generated counterpart; the generated side only has the OtelExporterHandle ops |
| `evalCaseUsesSharedRustFieldNames` | ported (partial) | `evalAssertRequestUsesSharedRustFieldNamesTest` (PortDEvalApprovalTest) | old `EvaluationClient.EvalCase` builder has no generated counterpart; wire names asserted on `EvalAssertRequest`; `id` and `input` members are not covered (not members of that record) |
| `evaluationArtifactValidationIsOwnedByRust` | ported | `evaluationArtifactValidationIsOwnedByRustTest` (PortDEvalApprovalTest) |  |
| `approvalResumeBlankSnapshotIdValidationComesFromRust` | ported (partial) | `approvalResumeBlankSnapshotIdValidationComesFromRustTest` (PortDEvalApprovalTest) | issued as `approval.resume.begin` via `ish.invoke`; Rust error message asserted; no generated `ApprovalResumeSupport` class (file-backed persistence replaced by an in-memory handle) |
| `approvalResumeSupportUsesSharedRustClaimLifecycleWhenNativeLibraryIsConfigured` | ported (partial) | `approvalResumeUsesSharedRustClaimLifecycleTest` (PortDEvalApprovalTest) | all Rust results asserted through `approval.resume.*` ops; the old `Session` object's local revision/snapshot mirroring is not covered (no generated counterpart) |
| `transactionalSideEffectSupportDelegatesHandleValidationToRust` | ported | `transactionalSideEffectDelegatesHandleValidationToRustTest` (PortDEvalApprovalTest) |  |
| `transactionalSideEffectSupportUsesSharedCapabilityTierRecovery` | ported | `transactionalSideEffectUsesSharedCapabilityTierRecoveryTest` (PortDEvalApprovalTest) |  |
| `skillCatalogUsesRustSharedOperationsWhenNativeLibraryIsConfigured` | ported (partial) | `environmentFingerprintDetectsFileDrift`, `secretInputPathsAreResolvedFromSchemaByRust`, `traceContextParseFormatAndDeriveChild`, `aguiEventIsValidatedAndEncodedAsSse`, `otelSpanProjectionAndIdGenerationAndModelCapabilities`, `evaluationConcurrencyIsNormalizedByRust`, `evaluationCaseArtifactDiffReplayAndPersistedRunsRoundTrip` (PortEUtilitiesTest)<br>`skillCatalogRegistersSearchesAndFormatsPrompts`, `skillReferenceFilesDefaultToTheReferencesSubdirectory`, `skillActivationTransitionsApplyLruCapacityInRust`, `skillSearchPathLoadsSkillManifestFromDisk`, `skillCatalogAttachedToAgentRequestExposesRustPlannedTools`, `memoryStoreRecallsSearchesAndExposesAgentTools`, `asyncJobStoreLaunchesAndCompletesJobs`, `durableWorkflowStepsAreHashedAndRepeatedStepsGetDistinctKeys`, `eventBusPublishesPollsAndUnsubscribes`, `mqttEventBusMatchesSingleLevelWildcardOnly`, `boundedMailboxSendsPopsAndReportsStats`, `durableMailboxClaimAndAckRoundTrip` (PortEServicesTest)<br>`clientRequestAndCompletionsDifferByModernResultType`, `structuredToolResultsAreValidatedAgainstTheOutputSchema`, `catalogPagesCarryNextCursorAndContinuationIsDecidedByRust`, `serverToolCallReturnsStructuredContentFromTheHostCallback`, `serverResourceTemplatePromptAndCompletionRequestsAreEncodedByRust`, `binaryResourceBytesAreBase64EncodedByRust`, `serverListsToolsForALineOfStdioInput` (PortEMcpTest)<br>`webToolsAreDescribedByRustAndBlockNonHttpUrls`, `sandboxFileToolsAndProcessExecutionRunInRust`, `sandboxToolDescriptorsAcceptTheSandboxHandleAsBasePayload`, `permissionsRulesAndDefaultModeAreEvaluatedByRust`, `dataPlanePolicyAllowsByDefaultAndSanitizerMasksKnownSecrets`, `secretCapabilityTokensResolveOnlyForTheAllowedPrincipalTargetAndPath`, `domainAllowListIsEnforcedByRust`, `a2aRouterDispatchesToTheRegisteredHostEndpointAndRecordsHistory`, `acpServerInitializesCreatesSessionsAndCompletesPromptTurns` (PortESandboxSecurityTest)<br>`contextDocumentsAreInspectedSearchedAndReadByRust`, `contextLineOperationsFormatSliceGrepAndEditDocuments`, `planNormalizesStepsAndCycleDetectorFlagsRepeatedCalls`, `metricsSnapshotCountsRecordedCallsAndGuardrailsReportViolations`, `bm25IndexReturnsDocumentMetadataForMatchingQuery`, `contextCompactionPromptAssemblyAndCacheableTextAreRustOwned`, `largeOutputIsOffloadedToDiskWithAPreview`, `agentsMdMemoryAppendsGuidanceAndPitfalls`, `objectAndBlobTablesRoundTripBinaryAndTextData`, `lwwScratchpadResolvesConflictsByTimestampThenNodeId` (PortEContextDataTest) | Every value Rust returns is asserted through `ish.invoke` on the generated operations (this one old test is split over 5 files; the old Java wrapper classes it exercised are replaced by direct operation calls). The `McpServer` (tool/resource/template/prompt/completion/instructions, binary blob `AH//Cg==`, `runStdio` loop), `A2ARouter` (endpoint callback, history) and `ACPServer` (prompt turn, `sessionStatus`) assertions are now carried by the generated host classes: `mcpServerServesToolResourceTemplatePromptAndCompletionThroughRust`, `mcpServerEncodesBinaryResourceAsBlob`, `mcpServerStdioLoopSendsEveryLineRawAndWritesOneLinePerResponse`, `a2aRouterRoutesToEndpointHandlersAndRustOwnsHistory`, `acpServerRunsTheAgentTurnRustAsksFor` (PortHostFacadesTest). Not covered, because it is Java-only plumbing with no generated counterpart: `ACPServer.handleMessage` returning a `CompletionStage` (the generated `handleRPC`/`handleRPCAsync` take its place; the host answer is a `Runner` returning a `String`), `AGUIEvent` object and `NativeUtilities.OtlpSpanOptions` / `EnvironmentFingerprint` records, `McpProtocol` helper wrappers, `SkillCatalog.attachTools` / `MemoryStore.attachTools` (replaced by `skillCatalogHandle`/`maxActiveSkills` and `operationTool(descriptor)`), `DataTables.BlobData`, `Plan.PlanStep` record equality. The generated SDK has no `SecretMasker`, `DurableWorkflow`, `EventBus`, `Plan` etc. facade classes (only handles via ops). |
| `evaluationRunPrepareClaimPreventsDuplicateRunAcrossHandles` | ported | `evaluationRunPrepareClaimPreventsDuplicateRunAcrossHandles` (PortEUtilitiesTest) |  |
| `subagentSupportUsesRustTaskAndContextContractsWhenNativeLibraryIsConfigured` | ported | `subagentTaskSchemaNormalizationPreparationAndRecursionGuardsComeFromRust` (PortEAgentTest) |  |
| `portableSubagentBuilderPreservesNestedDescriptionsAndOptions` | ported (partial) | `portableSubagentBuilderPreservesNestedDescriptionsAndOptions` (PortEAgentTest) | The old fluent `ModelProviderOptions` (timeout, retryAttempts, maxOutputTokens) has no generated counterpart; the child model is built as a JSON object with the same members. `AgentSubagent.model(ModelConfig)` exists but that record has no `model`/`timeout`/`max_output_tokens` members (open schema `extra`). |
| `agentRunRejectsInvalidPortableSubagentLimitsThroughSharedRust` | ported | `agentRunRejectsInvalidPortableSubagentLimitsThroughSharedRust` (PortEAgentTest) |  |
| `agentRunUsesRustSpeculativeDraftingAndReadOnlyGating` | ported | `agentRunUsesRustSpeculativeDraftingAndReadOnlyGating` (PortEAgentTest) | Uses a local HTTP model server as the old test did, not the host model callback. |
| `agentRunDispatchesPortableSubagentUsingChildModel` | ported | `agentRunDispatchesPortableSubagentUsingChildModel` (PortEAgentTest) | Trace spans are read with `persistence.span.list` on a handle from `persistence.create`. |
| `runAgentCancellationInterruptsPortableChildModelCall` | ported | `runAgentCancellationInterruptsPortableChildModelCall` (PortEAgentTest) |  |
| `mcpTransportClientRunsRustOwnedStdioLifecycleWhenNativeLibraryIsConfigured` | ported | `stdioTransportRunsRustOwnedLifecycleAndRejectsClosedHandles` (PortEMcpTransportTest) | Peer is a nested `main` class in the test; operations are called directly (no `McpTransportClient` wrapper). |
| `mcpTransportTimeoutDefaultsAndExplicitOverridesAreAppliedByRust` | ported | `transportTimeoutDefaultsAndExplicitOverridesAreAppliedByRust` (PortEMcpTransportTest) |  |
| `contextStoreUsesRustRootedFileOperations` | ported | `contextRevisionChecksRejectStaleWritesAndRootedFilesStayInsideTheStorageDirectory` (PortEContextDataTest) | Also asserts the written file exists on disk and the escape file does not. |

### sdks/java/src/test/java/io/github/ishharness/OpsCoverageJobsTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `unclaimedJobLifecycleIsOwnedByRust` | ported (partial) | `unclaimedJobLifecycleIsOwnedByRust` (PortFJobsTest) | every Rust value asserted via `ish.invoke("async_jobs.*")`; old `AsyncJobStore` wrapper (null mapping for a missing job, list helper) has no generated facade |
| `claimedJobLifecycleRequiresMatchingClaimToken` | ported (partial) | `claimedJobLifecycleRequiresMatchingClaimToken` (PortFJobsTest) | same: no `AsyncJobStore` facade, raw ops used |

### sdks/java/src/test/java/io/github/ishharness/OpsCoveragePersistenceTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `approvalInspectAndReconcileResumeFollowRustClaimState` | ported (partial) | `approvalInspectAndReconcileResumeFollowRustClaimState` (PortFPersistenceTest) | `ApprovalResumeSupport`/`Session` wrapper not generated; ops `approval.resume.inspect/begin` and `persistence.snapshot.reconcile_resume` called directly (the "bogus" resolution needs a raw string, the typed enum rejects it) |
| `workflowReconcileClaimResolvesUncertainHostStep` | ported (partial) | `workflowReconcileClaimResolvesUncertainHostStep` (PortFPersistenceTest) | `DurableWorkflow` wrapper absent; uses `runWorkflowStepAsync` + `workflow.reconcile_claim` + `persistence.workflow.steps` via invoke |

### sdks/java/src/test/java/io/github/ishharness/OpsCoverageProtocolsTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `mcpClientAndServerHelpersAreRustOwned` | ported (partial) | `mcpClientAndServerHelpersAreRustOwned` (PortFProtocolsTest) | `McpProtocol` wrapper absent; raw `mcp.client.*`/`mcp.server.error` ops |
| `evaluationAssertAggregateAndValidateAreRustOwned` | ported (partial) | `evaluationAssertAggregateAndValidateAreRustOwned` (PortFProtocolsTest) | typed `EvaluationClient` takes request records; raw ops used, `EvalCase` builder not covered |

### sdks/java/src/test/java/io/github/ishharness/OpsCoverageStoresTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `a2aRouterClearAndUnregisterEndpoint` | ported | `a2aRouterClearAndUnregisterEndpoint` (PortFStoresTest)<br>`a2aRouterClearAndUnregisterEndpoint` (PortHostFacadesTest) | PortFStoresTest asserts the raw `a2a.*` values; PortHostFacadesTest runs the generated `A2ARouter`: host endpoint echo (`action == "ping"`), history, unregister true then false (the message is `unknown_recipient` afterwards), clear. Also added: `a2aRouterRoutesToEndpointHandlersAndRustOwnsHistory` (unknown_recipient records nothing, `sendAsync`), `a2aRouterReportsHistoryFullAndHandlerFailures` (history_full never calls the handler, failing handler text, null handler refused, endpoint Rust knows but the table lacks) |
| `contextListAndClear` | ported | `contextListAndClear` (PortFStoresTest) |  |
| `blobDeleteRemovesStoredReference` | ported (partial) | `blobDeleteRemovesStoredReference` (PortFStoresTest) | `DataTables.BlobTable` wrapper absent; raw `data.blob.*` ops |
| `eventBusToolActionHistoryAndDiagnostics` | ported (partial) | `eventBusToolActionHistoryAndDiagnostics` (PortFStoresTest) | `EventBus` wrapper absent; raw `events.*` ops |
| `cycleDetectorRecordsEventsAndHistory` | ported (partial) | `cycleDetectorRecordsEventsAndHistory` (PortFStoresTest) | `CycleDetector` wrapper absent; raw `cycle_detector.*` ops |
| `skillCatalogListsRegisteredSkills` | ported | `skillCatalogListsRegisteredSkills` (PortFStoresTest) |  |
| `permissionsCheckToolCallIsRustDecision` | ported (partial) | `permissionsCheckToolCallIsRustDecision` (PortFStoresTest) | raw invoke: generated `PermissionsCheckToolCallResponse` has no members, so its decision cannot be read typed |
| `securitySanitizeAndUnmask` | ported (partial) | `securitySanitizeAndUnmask` (PortFStoresTest) | `SecurityClient`/`SecretMasker` wrappers absent; raw `security.*` ops |
| `remoteAgentRunPostsPromptToConfiguredEndpoint` | ported (partial) | `remoteAgentRunPostsPromptToConfiguredEndpoint` (PortFStoresTest) | `RemoteAgent` wrapper absent; raw `remote_agent.run` op |

### sdks/java/src/test/java/io/github/ishharness/OpsMutationAcksTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `blobTableClearAcknowledged` | ported (partial) | `blobTableClearAcknowledged` (PortFMutationTest) | `BlobTable` wrapper absent; raw ops |
| `metricsLifecycleRecorded` | ported (partial) | `metricsLifecycleRecorded` (PortFMutationTest) | `Metrics` wrapper absent; raw `metrics.*` ops; assertion is non-empty snapshot as in the old test |
| `workflowRejectAcknowledged` | ported (partial) | `workflowRejectAcknowledged` (PortFMutationTest) | `DurableWorkflow` wrapper absent; approval pause via `runWorkflowStepAsync(requiresApproval)`, plus `rejected == true` asserted |

### sdks/java/src/test/java/io/github/ishharness/OpsMutationValuesTest.java

| sdks/java test | Status | Generated test(s) | Note |
|---|---|---|---|
| `a2aAppendMessageReportsAppended` | ported | `a2aAppendMessageReportsAppended` (PortFMutationTest)<br>`a2aAppendMessageReportsAppended` (PortHostFacadesTest) | PortFMutationTest uses raw `a2a.*` ops; PortHostFacadesTest uses the generated `A2ARouter` (`createMessage`/`appendMessage`/`history`, correlation id filter) |
| `contextPromptIsRustRendering` | ported | `contextPromptIsRustRendering` (PortFMutationTest) |  |
| `objectTableCountsAndMembership` | ported (partial) | `objectTableCountsAndMembership` (PortFMutationTest) | `DataTables.ObjectTable` wrapper absent; raw `data.object.*` ops |
| `parseJsonlReturnsCases` | ported (partial) | `parseJsonlReturnsCases` (PortFMutationTest) | raw `eval.parse_jsonl`; `EvalCase.toJson()` wrapper not covered |
| `publishBatchReturnsRustEvents` | ported (partial) | `publishBatchReturnsRustEvents` (PortFMutationTest) | `EventBus` wrapper absent; raw op |
| `modelDecideReturnsProviderAnswers` | ported (partial) | `modelDecideReturnsProviderAnswers` (PortFMutationTest) | `DecisionsClient` wrapper absent; raw `model.decide` |
| `updateIntentStatusReturnsSequence` | ported (partial) | `updateIntentStatusReturnsSequence` (PortFMutationTest) | `PersistenceStore.SideEffectIntent` record absent; raw `persistence.intent.*` ops |
| `skillAttachPromptCombinesPromptAndCatalog` | ported | `skillAttachPromptCombinesPromptAndCatalog` (PortFMutationTest) | `skills.attachTools` replaced by `AgentRequest.skillCatalogHandle` |

## Blocked and not portable

- `storageConnectorReceivesUnsignedValuesWithoutNarrowing` (not portable): tests only the old hand-written `StorageConnector` interface (BigInteger `putIfUnsigned`/`queryWide` signatures) with a local anonymous class, no Rust involved. The generated `StorageConnector.putIf` takes `BigInteger` by type, and Rust applies query limits to `scan` results; the wide-limit path from Rust is covered by `connectorBackedPersistenceRoundTripsAndCloses`
- `otelExporterTimeoutDefaultIsOwnedByRust` (not portable): tests defaults of the hand-written `OTelInterceptor.Options` record (null timeout/service name/headers), which has no generated counterpart; the generated side only has the OtelExporterHandle ops

## Generated tests with no sdks/java counterpart

- `AgentAdapterTest` (23 tests): tool table and `registered_tools`, host-subagent declaration and dispatch over `__ish_host_subagent`, the two callback error messages, result encoding, delegation propagation, lifecycle best-effort, `runAgentAsync`/`streamAgentAsync`, `Agent`, `ModelCascade`, policy callbacks (sync and async), `DataPlanePolicyEngine` errors and cancellation, setters.
- `PortAsyncFleetTest` (9 tests, the old fleet test among them): the generated `AsyncDelegationFleet` over `ish_ffi_async_jobs_open_fleet` and `async_fleet.*`: launch runs the handler and Rust records the result, a failing handler fails the job, an unknown subagent is refused by Rust, cancel interrupts the handler and Rust records `cancelled`, a handler polling `Job.isCancelled`, close cancels every running handler and is idempotent, concurrent handlers on Rust threads, durable `db_path`, a blank subagent name.
- `PortAgentHttpServerTest` (21 tests, the seven old AgentHttpServer tests among them): the generated `AgentHttpServer`/`HttpAgentAdapter` as a handle over the Rust HTTP server (`ish_ffi_http_server_open`, `http_server.*`) with real sockets on port 0: Rust's default settings and stop idempotence, start/address, run refused without a run handler, 202 approval with resume URL, host hook, lookup and resume routes, an approval without snapshot_id is a 500, the webhook validation 500, the SSE error frame after a failing iterator (and the iterator closed), NDJSON order, events with the topic, client disconnect cancelling the stream/events/run tokens, the hard handler timeout 504, the default handler deadline 500, 408, 413 before the agent runs, chunked framing, a non-UTF-8 body 400, 501 for a missing handler and the head-only events stream, a failing run is a 500.
- `PortHostFacadesTest` (16 tests): the generated `McpServer`, `A2ARouter` and `ACPServer` host classes over `ish_ffi_call_with_handlers` (see the behaviour differences below for the old-to-new API map).
- `NativeLocatorTest` (6 tests): lookup order (explicit, `ISH_NATIVE_LIBRARY`, `java.library.path`, jar extraction) and the "Could not find" error, probed in child JVMs, including a real jar with the library at `native/<platform>/`.

## Behaviour differences between sdks/java and the generated SDK

- Every failure is `io.github.ishharness.IshException` (the old `IshClient.IshException` is gone); a host-callback failure that fails a run carries the host exception as its cause.
- `DataPlanePolicy` with a host engine is now `DataPlanePolicyEngine`; the policy-failure message wording follows the generated engine ("Custom policy callback failed", "No custom policy engine is configured").
- `McpServer`, `A2ARouter` and `ACPServer` are generated host classes (generator `targets/java_host.py`, driven by `host-callbacks.json`): handlers are `HostHandler` (args map in, any JSON value out) registered per descriptor / endpoint, `McpServer.runStdio` is `serveStdio(Reader, Writer)` (plus an `InputStream`/`OutputStream` overload; every non-empty line goes to Rust raw), binary resources use `McpServer.binaryContent` (`{base64, mime_type}`, not `{bytes: [...]}`), `ACPServer.handleMessage` is `handleRPC` (plus `handleRPCAsync`), and `A2ARouter.request(...)` is `createMessage` + `send` (plus `sendAsync`). New tests (16, PortHostFacadesTest): `mcpServerServesToolResourceTemplatePromptAndCompletionThroughRust`, `mcpServerHandlerReceivesRustsCallbackAction`, `mcpServerEncodesBinaryResourceAsBlob`, `mcpServerReportsInvalidResourceContentsAsReadFailure`, `mcpServerKeepsRustsFirstDescriptorAndTheFirstHandlerForDuplicateNames`, `mcpServerToolFailureIsAToolErrorResultAndMissingHandlersAreRustErrors`, `mcpServerRejectsDescriptorsWithoutAKeyOrHandler`, `mcpServerNotificationsHaveNoResponseAndMalformedLinesAreParseErrors`, `mcpServerStdioLoopSendsEveryLineRawAndWritesOneLinePerResponse`, `a2aRouterRoutesToEndpointHandlersAndRustOwnsHistory`, `a2aRouterClearAndUnregisterEndpoint`, `a2aAppendMessageReportsAppended`, `a2aRouterReportsHistoryFullAndHandlerFailures`, `acpServerRunsTheAgentTurnRustAsksFor`, `acpServerFailsTheCallWhenTheRunnerFails`, `hostOperationsAlwaysSendTheRegisteredHandlerNames`. The conformance shim (`Protocols.java`) now adapts these classes instead of looping over `mcp.server.dispatch` / `acp.handle_rpc` / `a2a.message.route`.
- Old hand-written helper classes without a facade (`OTelInterceptor`, ...) have no generated class; their Rust-visible assertions are made through typed operations (`ported (partial)`).
- Facade methods take typed request records and are one per Rust operation, so call shapes differ from the old helpers.

## Unverified

- Mutation kill check (`check_unit_test_mutation.py`) was not run for the Java ports.
- Tests that need a runtime bundled in a published jar are skipped when none is present (1 skipped in the full run).

## Go: AsyncDelegationFleet and AgentHttpServer (added 2026-12-08)

`sdks/go/tests/fleet_server_test.go`: the fleet (`ish/fleet_gen.go`) is covered by launch/complete/fail/list/get/drain, cancel stopping the handler context (Rust records `cancelled`), close cancelling running jobs and waiting for them, tools running through a real `agent.run`, and a blank subagent name refused by Rust. The server (`ish/server_gen.go`, since 2026-12-10 a handle over the Rust HTTP server `ish_ffi_http_server_open`; Rust owns the socket) is covered in `sdks/go/tests/http_server_test.go` over real sockets on port 0: Rust's resolved defaults (127.0.0.1, port 8000, 1 MiB body) and an idempotent stop, start/address/stop, run success, auth 401 (first `Authorization` header wins), body limit 413 (declared length refused from the head, chunked measured after auth), invalid UTF-8 400, handler error 500, approval 202 with snapshot and hook, approval without snapshot 500, SSE/NDJSON pull streaming in order, the producer error frame, `/events` without a handler (200 head only), 501/404, lookup and resume (and resume needing approval again), the events keepalive, client disconnect cancelling the running handler and the producer, the hard handler timeout (504, run and stream), the default handler deadline from the request timeout (500 `context deadline exceeded`, 15 s by default), and stop cancelling running handlers. The `server.handle_request` transport-error facts test (`TestHostFactsGetRustsCanonicalResponses`) is removed with the operation; the socket tests assert the same 500/504 answers.

## Async host handlers and per-request handler timeout (added 2026-12-08)

Closes two gaps against the old SDKs.

Old tests and examples this covers:

| Old | Status | New test(s) | Notes |
|---|---|---|---|
| `sdks/csharp` `McpServer` handlers `Func<JsonElement, CancellationToken, ValueTask<object?>>` | ported (new overloads) | `McpAsyncHandlersAwaitAndReceiveTheCallsToken`, `McpAsyncHandlerFailureIsTheHandlersFailure`, `McpAsyncHandlerObservesACancelledCall`, `McpAsyncFixedHandlerSetterWorks` (PortAsyncHandlerTests) | `AddTool/AddResource/AddTemplate/AddPrompt/Set*` and `RegisterEndpoint` gained a `Func<JsonElement, CancellationToken, ValueTask<object?>>` overload; the generated code blocks the native callback thread on the returned task. |
| `sdks/csharp` `A2AEndpoint` `Func<JsonElement, ValueTask<object?>>` | ported | `A2AAsyncEndpointHandlerRuns` | The old form had no token; the new one gets the call's. |
| `sdks/csharp` `ACPServer(Func<string, Task<string>>)` | ported | `AcpAsyncRunnerIsAwaitedWithTheCallsToken` | `ACPServer.Async(client, runner)` (a constructor overload is ambiguous with throw-only lambdas). |
| `sdks/csharp` workflow step handlers (`DurableWorkflow.RunHostStepAsync`, `Func<JsonElement, CancellationToken, Task<JsonElement>>`) | ported | `WorkflowAsyncStepHandlersAreAwaited`, `WorkflowAsyncStepHandlersRunThroughTheAsyncEntryPoint`, `WorkflowAsyncCallbackStepGetsTheCallsToken` | `AsyncStepHandler` and `WorkflowGraphRunHandlers/Async`, `WorkflowCallbackStepRunHandler/Async` overloads. `ish_ffi_workflow_graph_run` has no native cancellation token: the call's token reaches the handlers only; the callback-step entry point is natively cancelable. |
| `sdks/java` `McpServer`/`AgentProtocols`/`ACPServer` `CompletionStage` handlers | ported | `mcpAsyncToolHandlerIsAwaited`, `mcpAsyncFailureIsTheHandlersFailureWithTheCauseUnwrapped`, `mcpAsyncResourceAndFixedSettersWork`, `a2aAsyncEndpointRuns`, `acpAsyncRunnerIsAwaited`, `workflowAsyncStepHandlerIsAwaited` (PortAsyncHandlerTest) | `HostHandler.async`, `StepHandler.async`, `ACPServer.Runner.async` and `add*Async`/`set*Async`/`registerEndpointAsync` (a lambda overload would be ambiguous in Java). |
| `sdks/go` `ServeHTTP` `context.WithTimeout(r.Context(), s.timeout)` | ported (as an explicit option) | `TestHandlerTimeoutCancelsASlowRunAndRustAnswers504`, `TestHandlerTimeoutEndsASlowStream`, `TestDefaultHandlerContextIsBoundedByTheRequestTimeout`, `TestDefaultHandlerDeadlineUsesRustsRequestTimeout` (http_server_test.go), `TestHandlerTimeoutIsRustsOptionAndRustRejectsNegatives` (review_fixes_test.go) | `HttpServerOpenRequest.HandlerTimeoutMs` (Rust's option; Rust sends `deadline_ms` when it is unset). |
| `sdks/csharp` `AgentHttpServer(requestTimeout)`, `sdks/java` `AgentHttpServer(requestTimeout)` | ported (new option; the old ones bounded only the body read, which `RequestTimeout` still does) | `PortHttpServerHandlerTimeoutCancelsTheRunAndIsRusts504` (PortHttpServerTests), `HandlerTimeoutIsRustsAndRustRejectsNegatives` (ReviewFixesTests); `handlerTimeoutBoundsASlowRunAndRustAnswers`, `handlerTimeoutMustBePositive` (PortAsyncHandlerTest) | C#: `HttpServerOpenRequest.HandlerTimeoutMs` (`Settings.HandlerTimeoutMs`). Java: `AgentHttpServer.setHandlerTimeout(Duration)`. |

Handler timeout behaviour (all three languages, documented by the tests): the timer starts once the request body has been read, is off by default, and must be positive. When it elapses the native cancellation token of that `server.handle_request` call is cancelled and the handlers are told: Go cancels the handler `context`; C# cancels the `CancellationToken` every handler gets; Java (handlers have no context argument) stops the event producers and interrupts a thread blocked inside a host handler. A handler that stops with an error is a Rust-framed 500 carrying the handler's message (`context canceled`, `A task was canceled.`, the Java handler's interrupt message); a stream that already sent its head keeps the frames written so far and ends. The server keeps serving afterwards.

Not reachable from the old SDKs: the old Java and C# servers never bounded handler time (only the body read), so there was no old default to match; the new option defaults to unbounded. The Go old default (the Rust request timeout also bounding handlers) is not kept, because it would cut long agent runs by default.

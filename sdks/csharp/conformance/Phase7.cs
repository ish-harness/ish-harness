// Port of run_case's final result assembly (sdks/conformance/rust/src/main.rs lines 7804-7996).
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static partial class Runner
{
    /// <summary>`value.get(key).cloned().unwrap_or(fallback)`: a present member (JSON null included) wins over the fallback.</summary>
    private static JsonNode? Phase7Member(JsonNode? value, string key, JsonNode? fallback) =>
        value is JsonObject o && o.TryGetPropertyValue(key, out var member) ? Js.Clone(member) : fallback;

    public static JsonNode? Phase7(Ctx c)
    {
        c.FinalContent = c.StreamedContent is { } streamed
            ? JsonValue.Create(streamed)
            : Phase7Member(c.Result, "content", null);

        if (c.Kind == "tool_metadata_batch")
        {
            List<string> v;
            lock (c.State.Gate) v = c.State.ToolMetadataArguments.ToList();
            v.Sort(StringComparer.Ordinal);
            c.ToolArgsOut = Js.ArrOf(v.Select(s => (object?)s));
        }
        else
        {
            lock (c.State.Gate) c.ToolArgsOut = Js.ArrOf(c.State.ToolArguments.Select(a => (object?)Js.Clone(a)));
        }

        if (c.ImplicitContextResults is { } ic)
        {
            c.ToolCallsOut = Js.Node(
                (Js.U64(Js.At(ic, "first_tool_calls")) ?? 0UL)
                + (Js.U64(Js.At(ic, "second_tool_calls")) ?? 0UL));
        }
        else
        {
            c.ToolCallsOut = Phase7Member(c.Result, "tool_calls_count", Js.Node(0));
        }

        if (c.Kind == "tool_metadata_batch")
        {
            object maxActive;
            lock (c.State.Gate) maxActive = c.State.ToolMetadataMaxActive;
            c.ToolMetadataResults = Js.Obj(("max_active_calls", maxActive));
        }
        else
        {
            c.ToolMetadataResults = null;
        }
        // The Rust host's "original error" is the failure it named: the run's error carries its callback id.
        if (c.Kind == "tool_errors")
        {
            ulong? toolFailureId;
            lock (c.State.Gate) toolFailureId = c.State.ToolFailureId;
            c.ToolErrorResults = UErrors.ToolErrorResults(
                c.RaisedError,
                toolFailureId,
                c.RaisedCallbackId,
                c.RaisedCode);
        }
        else
        {
            c.ToolErrorResults = null;
        }
        c.UErrorResults = c.Kind switch
        {
            "host_tool_approval" => UErrors.HostToolApproval(),
            "stream_pull" => UErrors.StreamPull(),
            "cancel_code" => UErrors.CancelCode(),
            "queued_tool_after_cancel" => UErrors.QueuedToolAfterCancel(),
            "tool_timeout_code" => UErrors.ToolTimeoutCode(),
            "host_failure_codes" => UErrors.HostFailureCodes(),
            "workflow_pending_raise" => UErrors.WorkflowPendingRaise(),
            "event_bus_wait" => UErrors.EventBusWait(),
            "json_numbers" => UErrors.JsonNumbers(c.TestCase),
            "cancellation_wait" => UErrors.CancellationWait(c.TestCase),
            "wire_contract" => UErrors.WireContract(),
            _ => null,
        };
        // The leftover agent surface: one result object per case kind, the same in every runner.
        c.LeftoverResults = c.Kind switch
        {
            "agent_workflows" => Leftovers.AgentWorkflows(),
            "agent_resume_claim" => Leftovers.AgentResumeClaim(),
            "agent_stream_policy" => Leftovers.AgentStreamPolicy(),
            "agent_sse" => Leftovers.AgentSse(),
            "agent_sse_forms" => Leftovers.AgentSseForms(),
            "agent_history" => Leftovers.AgentHistory(),
            "agent_call_forms" => Leftovers.AgentCallForms(),
            "agent_registration_forms" => Leftovers.AgentRegistrationForms(),
            "agent_stream_forms" => Leftovers.AgentStreamForms(),
            "agent_policy_forms" => Leftovers.AgentPolicyForms(),
            "host_handler_forms" => Leftovers.HostHandlerForms(),
            "refused_handler_notice" => Leftovers.RefusedHandlerNotice(),
            "callable_requirements" => Leftovers.CallableRequirements(),
            "host_argument_checks" => Leftovers.HostArgumentChecks(),
            "required_member_missing" => Leftovers.RequiredMemberMissing(),
            "host_primitive_without_descriptor" => Leftovers.HostPrimitiveWithoutDescriptor(),
            "json_schema_members" => Leftovers.JsonSchemaMembers(),
            _ => null,
        };
        c.LeftoverResult = name => c.Kind == name ? Js.Clone(c.LeftoverResults) : null;
        var newKind = NewKinds.Run(c.Kind, c.TestCase);
        c.NewKindResult = name => c.Kind == name ? Js.Clone(newKind) : null;

        c.MetricSrc = c.StreamMetrics ?? c.Result;
        c.PromptTokens = Phase7Member(c.MetricSrc, "prompt_tokens", Js.Node(0));
        c.CompletionTokens = Phase7Member(c.MetricSrc, "completion_tokens", Js.Node(0));
        c.TotalTokens = Phase7Member(c.MetricSrc, "total_tokens", Js.Node(0));
        c.TotalCostUsd = Phase7Member(c.MetricSrc, "total_cost_usd", Js.Node(0));
        c.TraceId = Phase7Member(c.Result, "trace_id", null);
        c.Verification = Phase7Member(c.MetricSrc, "verification", null);
        c.OperationSequenceResults = RunOperationSequence(c.TestCase);
        c.Abi = Host.Invoke("abi.schema", Js.Obj());
        lock (c.State.Gate) c.EventsOut = c.State.Events.Select(s => (JsonNode?)JsonValue.Create(s)).ToList();

        foreach (var h in c.OwnedHandles)
        {
            try
            {
                Host.Invoke("handle.close", Js.Obj(("handle", h)));
            }
            catch (InvokeError)
            {
            }
        }

        JsonObject? hostSubagentResults;
        lock (c.State.Gate) hostSubagentResults = c.State.HostSubagentResults is { } map ? (JsonObject)map.DeepClone() : null;
        return Js.Obj(
            ("content", c.FinalContent),
            ("trace_id", c.TraceId),
            ("stream_summary", c.StreamSummary),
            ("error", c.Failed),
            ("error_message", c.ErrorMessage),
            ("events", c.EventsOut),
            ("tool_arguments", c.ToolArgsOut),
            ("tool_calls", c.ToolCallsOut),
            ("implicit_context_results", c.ImplicitContextResults),
            ("trace_context_results", c.TraceContextResults),
            ("storage_connector_results", c.StorageConnectorResults),
            ("checkpoint_results", c.CheckpointResults),
            ("tool_metadata_results", c.ToolMetadataResults),
            ("tool_error_results", c.ToolErrorResults),
            ("host_tool_approval_results", c.Kind == "host_tool_approval" ? Js.Clone(c.UErrorResults) : null),
            ("stream_pull_results", c.Kind == "stream_pull" ? Js.Clone(c.UErrorResults) : null),
            ("cancel_code_results", c.Kind == "cancel_code" ? Js.Clone(c.UErrorResults) : null),
            ("queued_tool_after_cancel_results", c.Kind == "queued_tool_after_cancel" ? Js.Clone(c.UErrorResults) : null),
            ("tool_timeout_code_results", c.Kind == "tool_timeout_code" ? Js.Clone(c.UErrorResults) : null),
            ("host_failure_codes_results", c.Kind == "host_failure_codes" ? Js.Clone(c.UErrorResults) : null),
            ("workflow_pending_raise_results", c.Kind == "workflow_pending_raise" ? Js.Clone(c.UErrorResults) : null),
            ("event_bus_wait_results", c.Kind == "event_bus_wait" ? Js.Clone(c.UErrorResults) : null),
            ("json_numbers_results", c.Kind == "json_numbers" ? Js.Clone(c.UErrorResults) : null),
            ("cancellation_wait_results", c.Kind == "cancellation_wait" ? Js.Clone(c.UErrorResults) : null),
            ("wire_contract_results", c.Kind == "wire_contract" ? Js.Clone(c.UErrorResults) : null),
            ("agent_workflows_results", c.LeftoverResult("agent_workflows")),
            ("agent_resume_claim_results", c.LeftoverResult("agent_resume_claim")),
            ("agent_stream_policy_results", c.LeftoverResult("agent_stream_policy")),
            ("agent_sse_results", c.LeftoverResult("agent_sse")),
            ("agent_sse_forms_results", c.LeftoverResult("agent_sse_forms")),
            ("agent_history_results", c.LeftoverResult("agent_history")),
            ("agent_call_forms_results", c.LeftoverResult("agent_call_forms")),
            ("agent_registration_forms_results", c.LeftoverResult("agent_registration_forms")),
            ("agent_stream_forms_results", c.LeftoverResult("agent_stream_forms")),
            ("agent_policy_forms_results", c.LeftoverResult("agent_policy_forms")),
            ("host_handler_forms_results", c.LeftoverResult("host_handler_forms")),
            ("refused_handler_notice_results", c.LeftoverResult("refused_handler_notice")),
            ("callable_requirements_results", c.LeftoverResult("callable_requirements")),
            ("host_argument_checks_results", c.LeftoverResult("host_argument_checks")),
            ("required_member_missing_results", c.LeftoverResult("required_member_missing")),
            ("host_primitive_without_descriptor_results", c.LeftoverResult("host_primitive_without_descriptor")),
            ("json_schema_members_results", c.LeftoverResult("json_schema_members")),
            ("no_client_results", c.NewKindResult("no_client")),
            ("facade_required_positional_results", c.NewKindResult("facade_required_positional")),
            ("facade_bare_result_results", c.NewKindResult("facade_bare_result")),
            ("mailbox_path_results", c.NewKindResult("mailbox_path")),
            ("store_warnings_results", c.NewKindResult("store_warnings")),
            ("public_surface_results", c.NewKindResult("public_surface")),
            ("public_runs_results", c.NewKindResult("public_runs")),
            ("side_effect_idempotency_results", c.NewKindResult("side_effect_idempotency")),
            ("workflow_run_graph_results", c.NewKindResult("workflow_run_graph")),
            ("first_use_error_results", c.NewKindResult("first_use_error")),
            ("filled_members_results", c.NewKindResult("filled_members")),
            ("agent_run_forms_results", c.NewKindResult("agent_run_forms")),
            ("agent_stream_definition_results", c.NewKindResult("agent_stream_definition")),
            ("async_tool_blocking_run_results", c.NewKindResult("async_tool_blocking_run")),
            ("function_answers_later_results", c.NewKindResult("function_answers_later")),
            ("agent_borrows_context_results", c.NewKindResult("agent_borrows_context")),
            ("agent_skill_paths_results", c.NewKindResult("agent_skill_paths")),
            ("tool_skill_catalog_results", c.NewKindResult("tool_skill_catalog")),
            ("eval_suite_store_results", c.NewKindResult("eval_suite_store")),
            ("stream_result_early_results", c.NewKindResult("stream_result_early")),
            ("optional_function_option_results", c.NewKindResult("optional_function_option")),
            ("sandbox_call_of_a_host_tool_results", c.NewKindResult("sandbox_call_of_a_host_tool")),
            ("function_less_host_values_results", c.NewKindResult("function_less_host_values")),
            ("agent_run_options_results", c.NewKindResult("agent_run_options")),
            ("agent_run_host_overrides_results", c.NewKindResult("agent_run_host_overrides")),
            ("fleet_registered_order_results", c.NewKindResult("fleet_registered_order")),
            ("fleet_drains_to_completed_results", c.NewKindResult("fleet_drains_to_completed")),
            ("host_subagent_usage_results", c.NewKindResult("host_subagent_usage")),
            ("fleet_job_usage_results", c.NewKindResult("fleet_job_usage")),
            ("stream_attempts_results", c.NewKindResult("stream_attempts")),
            ("chunk_refused_results", c.NewKindResult("chunk_refused")),
            ("pinned_close_results", c.NewKindResult("pinned_close")),
            ("sandbox_backend_results", c.NewKindResult("sandbox_backend")),
            ("sandbox_backend_sessions_results", c.NewKindResult("sandbox_backend_sessions")),
            ("sandbox_container_options_results", c.NewKindResult("sandbox_container_options")),
            ("wasi_module_bytes_results", c.NewKindResult("wasi_module_bytes")),
            ("prompt_tokens", c.PromptTokens),
            ("completion_tokens", c.CompletionTokens),
            ("total_tokens", c.TotalTokens),
            ("total_cost_usd", c.TotalCostUsd),
            ("state", c.StateVal),
            ("durable_state_results", c.DurableStateResults),
            ("context_result_publication", c.ContextResultPublication),
            ("decision_results", c.DecisionResults),
            ("otel_metrics_snapshot", c.OtelMetricsSnapshot),
            ("otel_direct_metrics_snapshot", c.OtelDirectMetricsSnapshot),
            ("otel_direct_metrics_closed_rejected", c.OtelDirectMetricsClosedRejected),
            ("document_results", c.DocumentResults),
            ("sandbox_web_results", c.SandboxWebResults),
            ("sandbox_kernel_isolation_results", c.SandboxKernelIsolationResults),
            ("protocol_results", c.ProtocolResults),
            ("protocol_event_probes", c.ProtocolEventProbes),
            ("skill_results", c.SkillResults),
            ("skill_bundle_results", c.SkillBundleResults),
            ("skill_limit_results", c.SkillLimitResults),
            ("prompt_results", c.PromptResults),
            ("data_plane_results", c.DataPlaneResults),
            ("portable_helper_results", c.PortableHelperResults),
            ("operation_sequence_results", c.OperationSequenceResults),
            ("abi_validation_probe_results", c.AbiValidationProbeResults),
            ("security_results", c.SecurityResults),
            ("plan_results", c.PlanResults),
            ("memory_results", c.MemoryResults),
            ("event_results", c.EventResults),
            ("mailbox_a2a_limit_results", c.MailboxA2aLimitResults),
            ("workflow_results", c.WorkflowResults),
            ("evaluation_results", c.EvaluationResults),
            ("persistence_results", c.PersistenceResults),
            ("persistence_limit_results", c.PersistenceLimitResults),
            ("http_server_policy_results", c.HttpServerPolicyResults),
            ("host_model_results", c.HostModelResults),
            ("host_subagent_results", hostSubagentResults),
            ("model_config_errors", c.ModelConfigErrors),
            ("verification", c.Verification),
            ("abi", c.Abi)
        );
    }
}

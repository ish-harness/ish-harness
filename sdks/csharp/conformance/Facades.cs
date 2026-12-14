// Port of sdks/conformance/rust/src/main.rs lines 24-434: the workflow/facade probe states, graph_run, facade_entry,
// facade_method_results, EngineProbe/invoke_with_engine and SideEffectProbe/side_effect_entry.
using System.Text.Json.Nodes;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public sealed class WorkflowGraphProbeState
{
    public readonly object Gate = new();
    public Dictionary<string, ulong> Calls = new();
}

public sealed class WorkflowCallbackStepProbeState
{
    public readonly object Gate = new();
    public ulong Calls;
}

/// <summary>Host step of the facade-method cases: counts its calls and answers `Output`, or fails with "boom" when unset.</summary>
public sealed class FacadeStepProbe
{
    public readonly object Gate = new();
    public ulong Calls;
    public JsonNode? Output;
}

/// <summary>Host policy engine of the data_policy_engine case: records each request and answers with `Answer`.</summary>
public sealed class EngineProbe
{
    public readonly object Gate = new();
    public List<JsonNode?> Seen = new();
    public Func<JsonNode?, JsonNode?> Answer;

    public EngineProbe(List<JsonNode?> seen, Func<JsonNode?, JsonNode?> answer)
    {
        Seen = seen;
        Answer = answer;
    }
}

/// <summary>Host callback of the facade_surface_side_effect case: records each (name, input) and answers the tool with
/// `{"charged":"fresh"}` and the reserved status lookup with `Lookup` (JSON null: a confirmed miss).</summary>
public sealed class SideEffectProbe
{
    public readonly object Gate = new();
    public List<(string, JsonNode?)> Calls = new();
    public JsonNode? Lookup;

    public SideEffectProbe(List<(string, JsonNode?)> calls, JsonNode? lookup)
    {
        Calls = calls;
        Lookup = lookup;
    }
}

public static partial class Runner
{
    /// <summary>Host step of the workflow_callback_step_lifecycle case: the first call fails, the second answers.</summary>
    public static ToolHandler WorkflowCallbackStepProbe(WorkflowCallbackStepProbeState state) =>
        Host.ToolHandlerOf((name, _input) =>
        {
            if (name != "callback_lifecycle")
            {
                throw new IshException(null, "unexpected workflow callback name");
            }
            lock (state.Gate)
            {
                state.Calls += 1;
                if (state.Calls == 1)
                {
                    throw new IshException(null, "retry once");
                }
            }
            return Js.Obj(("answer", 42));
        });

    /// <summary>Host steps of the graph workflow cases; every call is counted by step name.</summary>
    public static ToolHandler WorkflowGraphProbeStep(WorkflowGraphProbeState state) =>
        Host.ToolHandlerOf((name, input) =>
        {
            lock (state.Gate)
            {
                state.Calls[name] = (state.Calls.TryGetValue(name, out var n) ? n : 0) + 1;
            }
            return name switch
            {
                "map_item" => Js.Clone(Js.At(input, "item")),
                "branch_a" => Js.Obj(("ordered", Js.Arr("a")), ("sum", 1)),
                "branch_b" => Js.Obj(("ordered", Js.Arr("b")), ("sum", 2)),
                "draft" => Js.Obj(("score", (Js.F64(Js.At(input, "score")) ?? 0.0) + 0.4)),
                _ => Js.Obj(),
            };
        });

    /// <summary>One DurableWorkflow.run_graph of `request` (its handle member names the store) with the probe's host steps.</summary>
    public static JsonNode? GraphRun(JsonNode? request, WorkflowGraphProbeState probe)
    {
        var workflow = DurableWorkflow.Borrow(Host.Client(), HandleText(request), new DurableWorkflowOptions());
        WorkflowGraphRunRequest typedRequest;
        try
        {
            typedRequest = Host.Typed<WorkflowGraphRunRequest>(Js.Clone(request));
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
        try
        {
            return Host.ToJson(workflow.RunGraph(
                typedRequest,
                new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal),
                WorkflowGraphProbeStep(probe)));
        }
        catch (IshException error)
        {
            throw new InvokeError(error.Message);
        }
    }

    public static ToolHandler FacadeStepProbeHandler(FacadeStepProbe probe) =>
        Host.ToolHandlerOf((_name, _input) =>
        {
            lock (probe.Gate)
            {
                probe.Calls += 1;
            }
            var output = Js.Clone(probe.Output);
            if (output is null)
            {
                throw new IshException(null, "boom");
            }
            return output;
        });

    public static string HandleText(JsonNode? request) => Js.Str(Js.At(request, "handle")) ?? "";

    /// <summary>Run a host-callback entry point (graph or callback step) through DurableWorkflow with `FacadeStepProbeHandler`; the
    /// response data or the error.</summary>
    public static JsonNode? FacadeEntry(bool graph, JsonNode? request, FacadeStepProbe probe)
    {
        var workflow = DurableWorkflow.Borrow(Host.Client(), HandleText(request), new DurableWorkflowOptions());
        var handler = FacadeStepProbeHandler(probe);
        if (graph)
        {
            WorkflowGraphRunRequest typedRequest;
            try
            {
                typedRequest = Host.Typed<WorkflowGraphRunRequest>(Js.Clone(request));
            }
            catch (IshException error)
            {
                throw InvokeError.From(error);
            }
            try
            {
                return Host.ToJson(workflow.RunGraph(
                    typedRequest,
                    new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal),
                    handler));
            }
            catch (IshException error)
            {
                throw new InvokeError(error.Message);
            }
        }
        else
        {
            WorkflowCallbackStepRunRequest typedRequest;
            try
            {
                typedRequest = Host.Typed<WorkflowCallbackStepRunRequest>(Js.Clone(request));
            }
            catch (IshException error)
            {
                throw InvokeError.From(error);
            }
            try
            {
                return Host.ToJson(workflow.RunHostStep(typedRequest, handler));
            }
            catch (IshException error)
            {
                throw new InvokeError(error.Message);
            }
        }
    }

    /// <summary>The facade-method conformance cases: PersistenceStore diagnostics, ApprovalResumeSession and DurableWorkflow.</summary>
    public static JsonNode? FacadeMethodResults(string kind)
    {
        var store = Js.Str(Js.At(Host.Invoke("persistence.create", Js.Obj()), "handle")) ?? "";
        Func<JsonNode?, JsonNode?> telemetry = extra =>
        {
            var request = Js.Obj(("handle", store));
            foreach (var (key, value) in (Js.AsObject(extra)?.DeepClone() as JsonObject ?? new JsonObject()).ToList())
            {
                request[key] = Js.Clone(value);
            }
            return Host.Invoke("persistence.telemetry", request);
        };
        JsonNode? result;
        switch (kind)
        {
            case "persistence_diagnostics":
            {
                telemetry(Js.Obj(("action", "configure"), ("diagnostic_capacity", 2)));
                var ops = new[] { "write", "flush", "close" };
                for (var index = 0; index < ops.Length; index++)
                {
                    var operation = ops[index];
                    telemetry(Js.Obj(("action", "record_diagnostic"), ("operation", operation), ("error_type", "IOError"),
                        ("message", $"{operation} failed"), ("timestamp", (double)(index + 1))));
                }
                var diagnostics = Js.Clone(Js.At(telemetry(Js.Obj(("action", "diagnostics"))), "diagnostics"));
                var rows = Js.AsArray(diagnostics)?.ToList() ?? new List<JsonNode?>();
                telemetry(Js.Obj(("action", "clear_diagnostics")));
                var after = Js.AsArray(Js.At(telemetry(Js.Obj(("action", "diagnostics"))), "diagnostics"))?.Count ?? 0;
                foreach (var elapsed in new[] { 10.0, 20.0, 30.0, 40.0 })
                {
                    telemetry(Js.Obj(("action", "record_latency"), ("elapsed_ms", elapsed)));
                }
                var percentiles = telemetry(Js.Obj(("action", "latency_percentiles")));
                var samples = Host.Invoke("persistence.latency_samples", Js.Obj(("handle", store)));
                var walMode = Host.Invoke("persistence.info", Js.Obj(("handle", store)));
                result = Js.Obj(
                    ("diagnostic_operations", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "operation"))))),
                    ("diagnostic_messages", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "message"))))),
                    ("diagnostic_timestamps", Js.ArrOf(rows.Select(r => (object?)Js.Clone(Js.At(r, "timestamp"))))),
                    ("diagnostics_after_clear", after),
                    ("latency_percentiles", percentiles),
                    ("latency_samples", Js.Clone(Js.At(samples, "samples"))),
                    ("wal_mode", Js.Clone(Js.At(walMode, "wal_mode"))));
                break;
            }
            case "approval_resume_session":
            {
                Host.Invoke(
                    "persistence.snapshot.save",
                    Js.Obj(("handle", store), ("snapshot_id", "snap_session"), ("payload", Js.Obj(
                        ("snapshot_id", "snap_session"), ("trace_id", "tr_session"), ("status", "pending_approval"), ("step_index", 0),
                        ("history_json", "[]"), ("pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]")))));
                var begin = Js.Obj(("persistence_handle", store), ("snapshot_id", "snap_session"));
                var session = Js.Str(Js.At(Host.Invoke("approval.resume.session.begin", Js.Clone(begin)), "handle")) ?? "";
                var first = Host.Invoke("approval.resume.session.state", Js.Obj(("handle", session)));
                bool secondClaimRefused;
                try
                {
                    Host.Invoke("approval.resume.session.begin", begin);
                    secondClaimRefused = false;
                }
                catch (InvokeError)
                {
                    secondClaimRefused = true;
                }
                var history = Js.Clone(Js.Get(first, "plan", "history"));
                var saved = new JsonArray();
                for (var i = 0; i < 2; i++)
                {
                    saved.Add(Js.Clone(Js.At(
                        Host.Invoke("approval.resume.session.save_progress", Js.Obj(("handle", session), ("history", history))),
                        "revision")));
                }
                var now = Host.Invoke("approval.resume.session.state", Js.Obj(("handle", session)));
                var finished = Js.Clone(Js.At(
                    Host.Invoke("approval.resume.session.finish", Js.Obj(("handle", session), ("status", "completed"))),
                    "finished"));
                bool secondFinishRefused;
                try
                {
                    Host.Invoke("approval.resume.session.finish", Js.Obj(("handle", session)));
                    secondFinishRefused = false;
                }
                catch (InvokeError e)
                {
                    secondFinishRefused = e.Message.Contains("already finished");
                }
                var claim = Host.Invoke(
                    "persistence.snapshot.get_resume_claim",
                    Js.Obj(("handle", store), ("snapshot_id", "snap_session")));
                Host.Invoke("handle.close", Js.Obj(("handle", session)));
                bool closedSessionRefused;
                try
                {
                    Host.Invoke("approval.resume.session.state", Js.Obj(("handle", session)));
                    closedSessionRefused = false;
                }
                catch (InvokeError e)
                {
                    closedSessionRefused = e.Message.Contains("Invalid approval session handle");
                }
                result = Js.Obj(
                    ("first_revision", Js.Clone(Js.At(first, "revision"))),
                    ("claim_token_present", Js.Str(Js.At(first, "claim_token")) is { } t && t.Length != 0),
                    ("finished_initially", Js.Clone(Js.At(first, "finished"))),
                    ("plan_status", Js.Clone(Js.Get(first, "plan", "status"))),
                    ("plan_action_ids", Js.ArrOf((Js.AsArray(Js.Get(first, "plan", "actions"))?.ToList() ?? new List<JsonNode?>())
                        .Select(a => (object?)Js.Clone(Js.At(a, "id"))))),
                    ("second_claim_refused", secondClaimRefused),
                    ("saved_revisions", saved),
                    ("state_revision", Js.Clone(Js.At(now, "revision"))),
                    ("claim_token_stable", Js.Eq(Js.At(now, "claim_token"), Js.At(first, "claim_token"))),
                    ("finished", finished),
                    ("second_finish_refused", secondFinishRefused),
                    ("claim_status", Js.Clone(Js.Get(claim, "claim", "status"))),
                    ("closed_session_refused", closedSessionRefused));
                break;
            }
            default:
            {
                var wf = "wf-methods";
                var stepKey = Host.Invoke(
                    "workflow.step_key",
                    Js.Obj(("step_name", "charge"), ("position", 0), ("input", Js.Obj(("amount", 7)))));
                var retry = Host.Invoke(
                    "workflow.retry_policy",
                    Js.Obj(("retries", 2), ("backoff_seconds", 0.5), ("backoff_factor", 2.0), ("failed_attempt", 1)));
                var decision = Host.Invoke(
                    "workflow.step_decision",
                    Js.Obj(("status", "completed"), ("input", Js.Obj(("a", 1))), ("stored_input", Js.Obj(("a", 1))), ("stored_output", Js.Obj(("ok", true)))));
                var runStep = Host.Invoke(
                    "workflow.run_step",
                    Js.Obj(("handle", store), ("workflow_id", wf), ("operation", "crypto.sha256"), ("step_name", "hash"), ("input", Js.Obj(("text", "hello")))));
                var charge = Js.Obj(("handle", store), ("workflow_id", wf), ("step_name", "charge"), ("step_key", "charge-1"), ("input", Js.Obj(("amount", 7))));
                bool hostStepFailed;
                try
                {
                    FacadeEntry(false, charge, new FacadeStepProbe());
                    hostStepFailed = false;
                }
                catch (InvokeError)
                {
                    hostStepFailed = true;
                }
                var reconcile = Host.Invoke(
                    "workflow.reconcile_claim",
                    Js.Obj(("handle", store), ("workflow_id", wf), ("step_name", "charge"), ("step_key", "charge-1"),
                        ("resolution", "completed"), ("output", Js.Obj(("receipt", "r-1"))), ("process_stopped", true), ("safe_to_retry", false)));
                var listed = Host.Invoke(
                    "persistence.workflow.steps",
                    Js.Obj(("handle", store), ("workflow_id", wf)));
                var claimStatus = Js.Clone(Js.At(
                    (Js.AsArray(Js.At(listed, "execution_claims"))?.ToList() ?? new List<JsonNode?>())
                        .FirstOrDefault(c => Js.Str(Js.At(c, "step_key")) == "charge-1"),
                    "status"));
                var replayProbe = new FacadeStepProbe { Output = Js.Obj(("x", 1)) };
                var replay = FacadeEntry(false, charge, replayProbe);
                ulong replayCalls;
                lock (replayProbe.Gate)
                {
                    replayCalls = replayProbe.Calls;
                }
                var steps = Host.Invoke(
                    "persistence.workflow.steps",
                    Js.Obj(("handle", store), ("workflow_id", wf)));
                var stepStatuses = (Js.AsArray(Js.At(steps, "steps"))?.ToList() ?? new List<JsonNode?>())
                    .Select(s => $"{Js.Str(Js.At(s, "step_name")) ?? ""}:{Js.Str(Js.At(s, "status")) ?? ""}")
                    .ToList();
                stepStatuses.Sort(string.CompareOrdinal);
                Func<string, string, JsonNode?> graph = (node, workflowId) =>
                    Js.Obj(("handle", store), ("workflow_id", workflowId), ("initial_state", Js.Obj()), ("graph", Js.Obj(
                        ("entry", node), ("nodes", Js.Arr(Js.Obj(("id", node), ("kind", "step"), ("handler", node), ("requires_approval", true)))),
                        ("edges", Js.Obj((node, Js.Arr("END")))), ("parallel_edges", Js.Obj()), ("conditional_edges", Js.Obj()), ("reducers", Js.Obj()))));
                var deploy = new FacadeStepProbe { Output = Js.Obj(("deployed", true)) };
                var paused = FacadeEntry(true, graph("deploy", "wf-approve"), deploy);
                Host.Invoke(
                    "workflow.approve",
                    Js.Obj(("handle", store), ("snapshot_id", Js.Clone(Js.At(paused, "snapshot_id")))));
                var approved = FacadeEntry(true, graph("deploy", "wf-approve"), deploy);
                var publish = new FacadeStepProbe { Output = Js.Obj(("published", true)) };
                var pending = FacadeEntry(true, graph("publish", "wf-reject"), publish);
                Host.Invoke(
                    "workflow.reject",
                    Js.Obj(("handle", store), ("snapshot_id", Js.Clone(Js.At(pending, "snapshot_id"))), ("feedback", "not now")));
                var rejected = FacadeEntry(true, graph("publish", "wf-reject"), publish);
                var gate = FacadeEntry(
                    true,
                    graph("gate", "wf-raise"),
                    new FacadeStepProbe { Output = Js.Obj() });
                ulong deployCalls;
                lock (deploy.Gate)
                {
                    deployCalls = deploy.Calls;
                }
                result = Js.Obj(
                    ("workflow_id", wf),
                    ("step_key", Js.Clone(Js.At(stepKey, "step_key"))),
                    ("retry_policy", retry),
                    ("decision", Js.Clone(Js.At(decision, "decision"))),
                    ("decision_output", Js.Clone(Js.At(decision, "output"))),
                    ("run_step_status", Js.Clone(Js.At(runStep, "status"))),
                    ("run_step_output", Js.Clone(Js.At(runStep, "output"))),
                    ("host_step_failed", hostStepFailed),
                    ("reconcile_resolved", Js.Clone(Js.At(reconcile, "resolved"))),
                    ("reconcile_resolution", Js.Clone(Js.At(reconcile, "resolution"))),
                    ("claim_status", claimStatus),
                    ("replay_output", Js.Clone(Js.At(replay, "output"))),
                    ("replay_callback_calls", replayCalls),
                    ("step_statuses", Js.ArrOf(stepStatuses)),
                    ("pending_status", Js.Clone(Js.At(paused, "status"))),
                    ("pending_node", Js.Clone(Js.At(paused, "node_id"))),
                    ("approved_status", Js.Clone(Js.At(approved, "status"))),
                    ("approved_state", Js.Clone(Js.At(approved, "state"))),
                    ("approved_callback_calls", deployCalls),
                    ("rejected_rerun_status", Js.Clone(Js.At(rejected, "status"))),
                    ("raised_approval_required", Js.Str(Js.At(gate, "status")) == "pending_approval" && Js.At(gate, "approval") is JsonObject));
                break;
            }
        }
        Host.Invoke("handle.close", Js.Obj(("handle", store)));
        return result;
    }

    /// <summary>Run a host-handler operation of the policy (check, sanitize, unmask) through DataPlanePolicy; `engine` (when
    /// given) serves "policy_engine".</summary>
    public static JsonNode? InvokeWithEngine(DataPlanePolicy policy, string op, JsonNode? payload, EngineProbe? engine)
    {
        ToolHandler? handler = engine is { } probe
            ? Host.ToolHandlerOf((_name, args) =>
            {
                var output = probe.Answer(args);
                lock (probe.Gate)
                {
                    probe.Seen.Add(Js.Clone(args));
                }
                return output;
            })
            : null;
        try
        {
            switch (op)
            {
                case "data_policy.engine.check":
                {
                    var request = Host.Typed<DataPolicyEngineCheckRequest>(payload);
                    return Host.ToJson(policy.CheckWithEngine(request, handler));
                }
                case "data_policy.engine.sanitize":
                {
                    var request = Host.Typed<DataPolicyEngineSanitizeRequest>(payload);
                    var sanitized = policy.SanitizeWithEngine(request, handler);
                    return Js.Obj(("sanitized", sanitized));
                }
                case "data_policy.engine.unmask":
                {
                    var request = Host.Typed<DataPolicyEngineUnmaskRequest>(payload);
                    var value = Js.FromEl(policy.UnmaskWithEngine(request, handler));
                    return Js.Obj(("value", value));
                }
                default:
                    throw new IshException(null, $"not a policy engine operation: {op}");
            }
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
    }

    /// <summary>TransactionalSideEffect.execute with the probe; the response data or the coded error.</summary>
    public static JsonNode? SideEffectEntry(JsonNode? request, SideEffectProbe probe)
    {
        var requestCopy = Js.Clone(request);
        JsonNode? registered = null;
        if (requestCopy is JsonObject obj && obj.Remove("registered_handlers", out var removed))
        {
            registered = removed;
        }
        var hasLookup = Js.AsArray(registered) is { } names && names.Any(name => Js.Str(name) == "__ish_status_lookup");
        var effect = TransactionalSideEffect.Borrow(Host.Client(), HandleText(requestCopy));
        var tool = Host.ToolHandlerOf((name, input) =>
        {
            lock (probe.Gate)
            {
                probe.Calls.Add((name, Js.Clone(input)));
            }
            return Js.Obj(("charged", "fresh"));
        });
        var lookup = Js.Clone(probe.Lookup);
        ToolHandler? statusLookup = hasLookup
            ? Host.ToolHandlerOf((name, input) =>
            {
                lock (probe.Gate)
                {
                    probe.Calls.Add((name, Js.Clone(input)));
                }
                return Js.Clone(lookup);
            })
            : null;
        try
        {
            var typedRequest = Host.Typed<TransactionalSideEffectRunRequest>(requestCopy);
            return Js.FromEl(effect.Execute(typedRequest, tool, statusLookup));
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
    }
}

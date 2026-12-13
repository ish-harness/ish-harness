// FacadeCases.cs is test-harness glue: the facade-method conformance cases (PersistenceStore diagnostics,
// ApprovalResumeSession, DurableWorkflow methods) run through the generated facades.

using System.Text.Json;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

internal static class FacadeCases
{
    private static JsonElement Wire(object? value) => JsonDocument.Parse(JsonSerializer.Serialize(value, Gen.IshJson.Options)).RootElement.Clone();

    public static JsonElement Run(IshClient client, string kind)
    {
        using var store = new Gen.PersistenceStore(client.G);
        return Wire(kind switch
        {
            "persistence_diagnostics" => Diagnostics(store),
            "approval_resume_session" => Session(client.G, store),
            _ => Workflow(client.G, store),
        });
    }

    private static object Diagnostics(Gen.PersistenceStore store)
    {
        store.SetDiagnosticCapacity(new() { DiagnosticCapacity = 2 });
        var ops = new[] { "write", "flush", "close" };
        for (var i = 0; i < ops.Length; i++)
            store.RecordDiagnostic(new() { Operation = ops[i], ErrorType = "IOError", Message = $"{ops[i]} failed", Timestamp = i + 1 });
        var rows = Wire(store.Diagnostics().Extra?["diagnostics"]).EnumerateArray().ToList();
        store.ClearDiagnostics();
        var after = Wire(store.Diagnostics().Extra?["diagnostics"]).GetArrayLength();
        foreach (var ms in new[] { 10.0, 20.0, 30.0, 40.0 }) store.RecordCommitLatency(new() { ElapsedMs = ms });
        return new Dictionary<string, object?>
        {
            ["diagnostic_operations"] = rows.Select(r => r.GetProperty("operation")).ToList(),
            ["diagnostic_messages"] = rows.Select(r => r.GetProperty("message")).ToList(),
            ["diagnostic_timestamps"] = rows.Select(r => r.GetProperty("timestamp")).ToList(),
            ["diagnostics_after_clear"] = after,
            ["latency_percentiles"] = store.GetCommitLatencyPercentiles().Extra,
            ["latency_samples"] = store.CommitLatencySamples(),
            ["wal_mode"] = store.WalMode(),
        };
    }

    private static bool Refused(Action action, string? message = null)
    {
        try { action(); return false; }
        catch (Gen.IshException error) { return message is null || error.Message.Contains(message, StringComparison.Ordinal); }
    }

    private static object Session(Gen.IshClient client, Gen.PersistenceStore store)
    {
        store.SaveSnapshot(new()
        {
            SnapshotId = "snap_session",
            Payload = new Dictionary<string, object?>
            {
                ["snapshot_id"] = "snap_session", ["trace_id"] = "tr_session", ["status"] = "pending_approval", ["step_index"] = 0,
                ["history_json"] = "[]", ["pending_actions_json"] = "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]",
            },
        });
        var begin = new Gen.ApprovalResumeSessionBeginRequest { SnapshotId = "snap_session" };
        var session = new Gen.ApprovalResumeSession(client, begin, store);
        var first = session.State();
        var secondClaimRefused = Refused(() => new Gen.ApprovalResumeSession(client, begin, store));
        var history = JsonSerializer.Deserialize<List<Dictionary<string, object?>>>(JsonSerializer.Serialize(first.Plan["history"], Gen.IshJson.Options), Gen.IshJson.Options)!
            .Select(item => (IReadOnlyDictionary<string, object?>)item).ToList();
        var saved = new List<long?>();
        for (var i = 0; i < 2; i++) saved.Add(session.SaveProgress(new() { History = history }).Revision);
        var now = session.State();
        var finished = session.Finish(new() { Status = Gen.ApprovalResumeSessionFinishRequestStatus.Completed });
        var secondFinishRefused = Refused(() => session.Finish(), "already finished");
        var claim = store.GetResumeClaim(new() { SnapshotId = "snap_session" });
        session.Dispose();
        var closedRefused = Refused(() => session.State(), "Invalid approval session handle");
        var plan = Wire(first.Plan);
        return new Dictionary<string, object?>
        {
            ["first_revision"] = first.Revision,
            ["claim_token_present"] = first.ClaimToken.Length > 0,
            ["finished_initially"] = first.Finished,
            ["plan_status"] = plan.GetProperty("status"),
            ["plan_action_ids"] = plan.GetProperty("actions").EnumerateArray().Select(a => a.GetProperty("id")).ToList(),
            ["second_claim_refused"] = secondClaimRefused,
            ["saved_revisions"] = saved,
            ["state_revision"] = now.Revision,
            ["claim_token_stable"] = now.ClaimToken == first.ClaimToken,
            ["finished"] = finished,
            ["second_finish_refused"] = secondFinishRefused,
            ["claim_status"] = claim?.Status,
            ["closed_session_refused"] = closedRefused,
        };
    }

    private static Gen.DurableWorkflow ApprovalGraph(Gen.IshClient client, Gen.PersistenceStore store, string workflowId, string node, object output, Action counted)
    {
        var workflow = new Gen.DurableWorkflow(client, workflowId, store);
        return workflow.AddStep(node, (JsonElement _) => { counted(); return output; }, new Gen.WorkflowStepOptions { RequiresApproval = true })
            .Entry(node).AddEdge(node, "END");
    }

    private static object Workflow(Gen.IshClient client, Gen.PersistenceStore store)
    {
        var wf = new Gen.DurableWorkflow(client, "wf-methods", store);
        var amount = new Dictionary<string, object?> { ["amount"] = 7 };
        var stepKey = wf.StepKey(new() { StepName = "charge", Position = 0, Input = amount });
        var retry = wf.RetryPolicy(new() { Retries = 2, BackoffSeconds = 0.5, BackoffFactor = 2.0, FailedAttempt = 1 });
        var decision = wf.DecideStep(new()
        {
            Status = "completed", Input = new Dictionary<string, object?> { ["a"] = 1 },
            StoredInput = new Dictionary<string, object?> { ["a"] = 1 }, StoredOutput = new Dictionary<string, object?> { ["ok"] = true },
        });
        var runStep = wf.RunStep(new() { Operation = "crypto.sha256", StepName = "hash", Input = new Dictionary<string, object?> { ["text"] = "hello" } });
        var charge = new Gen.WorkflowCallbackStepRunRequest { StepName = "charge", StepKey = "charge-1", Input = amount };
        bool hostFailed;
        try { wf.RunHostStep(charge, (JsonElement _) => throw new InvalidOperationException("boom")); hostFailed = false; }
        catch (Exception) { hostFailed = true; }
        var reconcile = wf.ReconcileClaim(new()
        {
            StepName = "charge", StepKey = "charge-1", Resolution = Gen.WorkflowReconcileClaimRequestResolution.Completed,
            Output = new Dictionary<string, object?> { ["receipt"] = "r-1" }, ProcessStopped = true, SafeToRetry = false,
        });
        var claimStatus = wf.ExecutionClaims().FirstOrDefault(c => c.StepKey == "charge-1")?.Status;
        var replayCalls = 0;
        var replay = wf.RunHostStep(charge, (JsonElement _) => { replayCalls++; return new Dictionary<string, object?> { ["x"] = 1 }; });
        var statuses = wf.Steps().Select(s => $"{s.StepName}:{s.Status}").OrderBy(s => s, StringComparer.Ordinal).ToList();
        var deployCalls = 0;
        var deploy = ApprovalGraph(client, store, "wf-approve", "deploy", new Dictionary<string, object?> { ["deployed"] = true }, () => deployCalls++);
        var paused = deploy.Run(new Dictionary<string, object?>());
        deploy.Approve(new() { SnapshotId = paused.SnapshotId! });
        var approved = deploy.Run(new Dictionary<string, object?>());
        var publish = ApprovalGraph(client, store, "wf-reject", "publish", new Dictionary<string, object?> { ["published"] = true }, () => { });
        var pending = publish.Run(new Dictionary<string, object?>());
        publish.Reject(new() { SnapshotId = pending.SnapshotId!, Feedback = "not now" });
        var rejected = publish.Run(new Dictionary<string, object?>());
        var gate = ApprovalGraph(client, store, "wf-raise", "gate", new Dictionary<string, object?>(), () => { });
        gate.RaiseOnPendingApproval(true);
        bool raised;
        try { gate.Run(new Dictionary<string, object?>()); raised = false; }
        catch (Gen.ApprovalRequiredException) { raised = true; }
        return new Dictionary<string, object?>
        {
            ["workflow_id"] = wf.WorkflowId,
            ["step_key"] = stepKey,
            ["retry_policy"] = new Dictionary<string, object?> { ["max_attempts"] = retry.MaxAttempts, ["delay_after_failure"] = retry.DelayAfterFailure },
            ["decision"] = decision.Decision,
            ["decision_output"] = decision.Output,
            ["run_step_status"] = runStep.Status,
            ["run_step_output"] = runStep.Output,
            ["host_step_failed"] = hostFailed,
            ["reconcile_resolved"] = reconcile.Resolved,
            ["reconcile_resolution"] = reconcile.Resolution,
            ["claim_status"] = claimStatus,
            ["replay_output"] = replay.Output,
            ["replay_callback_calls"] = replayCalls,
            ["step_statuses"] = statuses,
            ["pending_status"] = paused.Status,
            ["pending_node"] = paused.NodeId,
            ["approved_status"] = approved.Status,
            ["approved_state"] = approved.State,
            ["approved_callback_calls"] = deployCalls,
            ["rejected_rerun_status"] = rejected.Status,
            ["raised_approval_required"] = raised,
        };
    }
}

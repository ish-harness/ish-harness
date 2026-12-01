using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness;

public sealed record ApprovalResumeContext(JsonObject Snapshot, JsonObject Plan, JsonArray History,
    JsonObject EnvironmentDrift, string? EnvironmentWarning);

public sealed class ApprovalEnvironmentDriftException : Exception
{
    public ApprovalEnvironmentDriftException(JsonObject drift)
        : base($"Environmental drift: {drift.Count} files modified.") => Drift = drift;
    public JsonObject Drift { get; }
}

/// <summary>Continuation signal describing a new human approval pause.</summary>
public sealed class ApprovalRequiredException : Exception
{
    public ApprovalRequiredException(string reason, JsonObject action, string? snapshotId = null,
        JsonArray? history = null, JsonObject? sourceData = null, JsonObject? inheritedSourceData = null)
        : base($"Approval required: {reason}")
    {
        Reason = reason;
        Action = (JsonObject)(action?.DeepClone() ?? throw new ArgumentNullException(nameof(action)));
        SnapshotId = snapshotId;
        History = history is null ? null : (JsonArray)history.DeepClone();
        SourceData = sourceData is null ? new JsonObject() : (JsonObject)sourceData.DeepClone();
        InheritedSourceData = inheritedSourceData is null ? new JsonObject() : (JsonObject)inheritedSourceData.DeepClone();
    }

    public string Reason { get; }
    public JsonObject Action { get; }
    public string? SnapshotId { get; }
    public JsonArray? History { get; }
    public JsonObject SourceData { get; }
    public JsonObject InheritedSourceData { get; }
}

/// <summary>Approval snapshot state claimed by Rust for a resume attempt.</summary>
public sealed class ApprovalResumeSession
{
    internal ApprovalResumeSession(JsonObject snapshot, JsonObject plan, long revision, string claimToken)
    {
        Snapshot = snapshot;
        Plan = plan;
        Revision = revision;
        ClaimToken = claimToken;
    }

    public JsonObject Snapshot { get; internal set; }
    public JsonObject Plan { get; }
    public long Revision { get; internal set; }
    public string ClaimToken { get; }
}

/// <summary>Rust-backed approval plan, atomic claim, progress save, and claim finalization.</summary>
public sealed class ApprovalResumeSupport
{
    private readonly IshClient _client;
    private readonly string _persistenceHandle;
    private readonly TransactionalSideEffectSupport _sideEffects;

    public ApprovalResumeSupport(IshClient client, string persistenceHandle)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        ArgumentException.ThrowIfNullOrWhiteSpace(persistenceHandle);
        _persistenceHandle = persistenceHandle;
        _sideEffects = new TransactionalSideEffectSupport(client, persistenceHandle);
    }

    public ApprovalResumeSession Begin(string snapshotId, long? expectedRevision = null,
        bool approved = true, string? feedback = null)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(snapshotId);
        var response = _client.Call("approval.resume.begin", new
        {
            handle = _persistenceHandle,
            snapshot_id = snapshotId,
            expected_revision = expectedRevision,
            approved,
            feedback,
        });
        return new ApprovalResumeSession(
            JsonNode.Parse(response.GetProperty("snapshot").GetRawText())!.AsObject(),
            JsonNode.Parse(response.GetProperty("plan").GetRawText())!.AsObject(),
            response.GetProperty("revision").GetInt64(),
            response.GetProperty("claim_token").GetString()!);
    }

    public void SaveProgress(ApprovalResumeSession session, JsonArray history)
    {
        ArgumentNullException.ThrowIfNull(session);
        ArgumentNullException.ThrowIfNull(history);
        var saved = _client.Call("approval.resume.save_progress", new
        {
            handle = _persistenceHandle,
            snapshot_id = session.Plan["snapshot_id"]!.GetValue<string>(),
            expected_revision = session.Revision,
            claim_token = session.ClaimToken,
            approved = session.Plan["approved"]?.GetValue<bool>() ?? true,
            history,
        });
        if (!saved.GetProperty("saved").GetBoolean())
            throw new IshException("Approval snapshot changed or resume claim was lost.");
        session.Revision = saved.GetProperty("revision").GetInt64();
        session.Snapshot = JsonNode.Parse(saved.GetProperty("snapshot").GetRawText())!.AsObject();
    }

    public void Finish(ApprovalResumeSession session, string status = "completed")
    {
        ArgumentNullException.ThrowIfNull(session);
        var result = _client.Call("approval.resume.finish", new
        {
            handle = _persistenceHandle,
            snapshot_id = session.Plan["snapshot_id"]!.GetValue<string>(),
            claim_token = session.ClaimToken,
            status,
        });
        _ = result.GetProperty("finished").GetBoolean();
    }

    private string ExecuteIrreversibleAction(JsonObject action, Func<JsonObject, string> executeAction)
    {
        var intentId = action["intent_id"]!.GetValue<string>();
        var id = action["id"]!.GetValue<string>();
        var name = action["name"]!.GetValue<string>();
        var arguments = action["arguments"] as JsonObject ?? new JsonObject();
        var request = new TransactionalSideEffectRequest(
            intentId, id, action["idempotency_key"]!.GetValue<string>(), name,
            arguments.DeepClone(), SideEffectCapabilityTier.Neither);
        var result = _sideEffects.ExecuteAsync(request,
            (_, _, _, _) => Task.FromResult<JsonNode?>(JsonValue.Create(executeAction(action))))
            .ConfigureAwait(false).GetAwaiter().GetResult();
        return result?.GetValue<string>() ?? "";
    }

    /// <summary>Run the shared resume lifecycle around host tool and continuation callbacks.</summary>
    public T Resume<T>(string snapshotId, Func<ApprovalResumeContext, T> continueRun,
        Func<JsonObject, string>? executeAction = null, long? expectedRevision = null,
        bool approved = true, string? feedback = null, bool verifyEnvironment = true,
        string onDrift = "warn", string baseDir = ".")
    {
        ArgumentNullException.ThrowIfNull(continueRun);
        var inspection = _client.Call("approval.resume.inspect", new
        {
            handle = _persistenceHandle,
            snapshot_id = snapshotId,
            verify_environment = verifyEnvironment,
            on_drift = onDrift,
            base_dir = baseDir,
        });
        var drift = JsonNode.Parse(inspection.GetProperty("drift").GetRawText())!.AsObject();
        if (inspection.GetProperty("blocked").GetBoolean())
            throw new ApprovalEnvironmentDriftException(drift);
        var revision = expectedRevision ?? inspection.GetProperty("revision").GetInt64();
        var session = Begin(snapshotId, revision, approved, feedback);
        var history = JsonNode.Parse(session.Plan["history"]?.ToJsonString() ?? "[]")!.AsArray();
        var warning = inspection.GetProperty("warning").ValueKind == JsonValueKind.String
            ? inspection.GetProperty("warning").GetString()
            : null;
        JsonArray? preparedHistory = null;
        try
        {
            var actionResults = new JsonArray();
            if (session.Plan["actions"] is JsonArray actions)
            {
                foreach (var item in actions)
                {
                    var action = item?.AsObject() ?? throw new IshException("Resume plan contains an invalid action.");
                    var name = action["name"]?.GetValue<string>() ?? "";
                    var id = action["id"]?.GetValue<string>() ?? "";
                    if (executeAction is not null)
                        actionResults.Add(new JsonObject
                        {
                            ["id"] = id,
                            ["content"] = ExecuteIrreversibleAction(action, executeAction),
                        });
                }
            }
            var historyPlan = _client.Call("approval.resume.history", new
            {
                history,
                warning,
                actions = session.Plan["actions"],
                action_results = actionResults,
            });
            preparedHistory = JsonNode.Parse(historyPlan.GetProperty("history").GetRawText())!.AsArray();
            SaveProgress(session, preparedHistory);
            var result = continueRun(new ApprovalResumeContext(session.Snapshot, session.Plan, preparedHistory, drift, warning));
            Settle(session, "completed");
            return result;
        }
        catch (ApprovalRequiredException error)
        {
            var request = SettlementRequest(session, "approval_required");
            request["previous_snapshot_id"] = snapshotId;
            request["next_snapshot_id"] = error.SnapshotId;
            request["trace_id"] = session.Plan["trace_id"]?.GetValue<string>() ?? "tr_default";
            request["history"] = error.History?.DeepClone()
                ?? preparedHistory?.DeepClone()
                ?? new JsonArray();
            request["action"] = error.Action.DeepClone();
            request["source_data"] = error.SourceData.DeepClone();
            request["inherited_source_data"] = error.InheritedSourceData.DeepClone();
            _client.Call("approval.resume.settle", request);
            throw;
        }
        catch
        {
            try { Settle(session, "failed"); }
            catch { /* Preserve the original callback or continuation failure. */ }
            throw;
        }
    }

    private void Settle(ApprovalResumeSession session, string outcome) =>
        _client.Call("approval.resume.settle", SettlementRequest(session, outcome));

    private JsonObject SettlementRequest(ApprovalResumeSession session, string outcome) => new()
    {
        ["handle"] = _persistenceHandle,
        ["snapshot_id"] = session.Plan["snapshot_id"]!.GetValue<string>(),
        ["claim_token"] = session.ClaimToken,
        ["outcome"] = outcome,
    };
}

using System.Text.Json;

namespace Ish.Harness;

/// <summary>Direct DTO wrappers for Rust approval resume operations.</summary>
public sealed class ApprovalResumeSupport
{
    private readonly IshClient _client;
    private readonly string _persistenceHandle;

    public ApprovalResumeSupport(IshClient client, string persistenceHandle)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _persistenceHandle = persistenceHandle;
    }

    public JsonElement Begin(string snapshotId, long? expectedRevision = null,
        bool? approved = null, string? feedback = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle,
            ["snapshot_id"] = snapshotId,
        };
        if (expectedRevision.HasValue) request["expected_revision"] = expectedRevision.Value;
        if (approved.HasValue) request["approved"] = approved.Value;
        if (feedback is not null) request["feedback"] = feedback;
        return _client.Call("approval.resume.begin", request);
    }

    public JsonElement Inspect(string snapshotId, bool? verifyEnvironment = null,
        string? onDrift = null, string? baseDir = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle,
            ["snapshot_id"] = snapshotId,
        };
        if (verifyEnvironment.HasValue) request["verify_environment"] = verifyEnvironment.Value;
        if (onDrift is not null) request["on_drift"] = onDrift;
        if (baseDir is not null) request["base_dir"] = baseDir;
        return _client.Call("approval.resume.inspect", request);
    }

    public JsonElement History(JsonElement history, JsonElement? warning = null,
        JsonElement? actions = null, JsonElement? actionResults = null)
    {
        var request = new Dictionary<string, object?> { ["history"] = history };
        if (warning.HasValue) request["warning"] = warning.Value;
        if (actions.HasValue) request["actions"] = actions.Value;
        if (actionResults.HasValue) request["action_results"] = actionResults.Value;
        return _client.Call("approval.resume.history", request);
    }

    public JsonElement SaveProgress(string snapshotId, long expectedRevision, string claimToken,
        JsonElement history, bool? approved = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle,
            ["snapshot_id"] = snapshotId,
            ["expected_revision"] = expectedRevision,
            ["claim_token"] = claimToken,
            ["history"] = history,
        };
        if (approved.HasValue) request["approved"] = approved.Value;
        return _client.Call("approval.resume.save_progress", request);
    }

    public JsonElement Finish(string snapshotId, string claimToken, string? status = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle,
            ["snapshot_id"] = snapshotId,
            ["claim_token"] = claimToken,
        };
        if (status is not null) request["status"] = status;
        return _client.Call("approval.resume.finish", request);
    }

    public JsonElement Settle(string snapshotId, string claimToken, string outcome,
        JsonElement? details = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle,
            ["snapshot_id"] = snapshotId,
            ["claim_token"] = claimToken,
            ["outcome"] = outcome,
        };
        if (details.HasValue) request["details"] = details.Value;
        return _client.Call("approval.resume.settle", request);
    }
}

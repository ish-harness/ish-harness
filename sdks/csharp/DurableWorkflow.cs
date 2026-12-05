using System.Text.Json;

namespace Ish.Harness;

public sealed record HostDurableStepOptions(int? Position = null, string? StepKey = null,
    bool? RequiresApproval = null, int? Retries = null, double? BackoffSeconds = null, double? BackoffFactor = null);

/// <summary>Runs operation-backed durable workflow steps through the shared Rust workflow engine.</summary>
public sealed partial class DurableWorkflow : IDisposable
{
    private readonly IshClient _client;
    private readonly string _workflowId;
    private readonly string _persistenceHandle;
    private readonly bool _ownsPersistence;
    private volatile bool _disposed;

    public DurableWorkflow(IshClient client, string workflowId, string? databasePath = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _workflowId = workflowId;
        // Rust selects Memory for an omitted path and DiskSync for a supplied
        // path. Leave the mode unset so the shared runtime owns that policy.
        var request = new Dictionary<string, object?>();
        if (databasePath is not null) request["path"] = databasePath;
        var created = _client.Call("persistence.create", request);
        _persistenceHandle = created.GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a workflow persistence handle.");
        _ownsPersistence = true;
    }

    public DurableWorkflow(IshClient client, string workflowId, PersistenceStore persistence)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _workflowId = workflowId;
        _persistenceHandle = (persistence ?? throw new ArgumentNullException(nameof(persistence))).Handle;
        _ownsPersistence = false;
    }

    public JsonElement RunStep(
        string stepName,
        string operation,
        JsonElement input,
        int? position = null,
        string? stepKey = null,
        JsonElement? basePayload = null,
        bool? requiresApproval = null,
        int? retries = null,
        double? backoffSeconds = null,
        double? backoffFactor = null)
    {
        var payload = new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle,
            ["workflow_id"] = _workflowId,
            ["step_name"] = stepName,
            ["operation"] = operation,
            ["input"] = input,
        };
        AddIf(payload, "position", position);
        AddIf(payload, "step_key", stepKey);
        AddIf(payload, "base_payload", basePayload);
        AddIf(payload, "requires_approval", requiresApproval);
        AddIf(payload, "retries", retries);
        AddIf(payload, "backoff_seconds", backoffSeconds);
        AddIf(payload, "backoff_factor", backoffFactor);
        return _client.Call("workflow.run_step", payload);
    }

    /// <summary>Passes a host callback to Rust's durable workflow step runner.</summary>
    public async Task<JsonElement> RunHostStepAsync(string stepName, JsonElement input,
        Func<JsonElement, CancellationToken, Task<JsonElement>> execute,
        HostDurableStepOptions? options = null, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(execute);
        cancellationToken.ThrowIfCancellationRequested();
        var stepKey = options?.StepKey;
        var request = JsonSerializer.Serialize(new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle,
            ["workflow_id"] = _workflowId,
            ["step_name"] = stepName,
            ["step_key"] = stepKey,
            ["position"] = options?.Position,
            ["input"] = input,
            ["requires_approval"] = options?.RequiresApproval,
            ["retries"] = options?.Retries,
            ["backoff_seconds"] = options?.BackoffSeconds,
            ["backoff_factor"] = options?.BackoffFactor,
        }, IshClient.JsonDefaults.Options);
        return await _client.RunWorkflowCallbackStepAsync(request,
            (_, callbackInput, token) => execute(callbackInput, token), cancellationToken).ConfigureAwait(false);
    }

    public string StepKey(string stepName, int position, JsonElement input)
    {
        return _client.Call("workflow.step_key", new { step_name = stepName, position, input })
            .GetProperty("step_key").GetString()!;
    }

    public JsonElement DecideStep(string? status, JsonElement? storedInput, JsonElement? storedOutput,
        JsonElement input, bool? requiresApproval = null)
    {
        var payload = new Dictionary<string, object?> { ["input"] = input };
        AddIf(payload, "requires_approval", requiresApproval);
        AddIf(payload, "status", status);
        AddIf(payload, "stored_input", storedInput);
        AddIf(payload, "stored_output", storedOutput);
        return _client.Call("workflow.step_decision", payload);
    }

    public JsonElement RetryPolicy(int retries, double? backoffSeconds = null, double? backoffFactor = null,
        int? failedAttempt = null)
    {
        var payload = new Dictionary<string, object?> { ["retries"] = retries };
        AddIf(payload, "backoff_seconds", backoffSeconds);
        AddIf(payload, "backoff_factor", backoffFactor);
        AddIf(payload, "failed_attempt", failedAttempt);
        return _client.Call("workflow.retry_policy", payload);
    }

    public void Approve(string snapshotId)
    {
        _client.Call("workflow.approve", new { handle = _persistenceHandle, snapshot_id = snapshotId });
    }

    public void Reject(string snapshotId, string? feedback = null)
    {
        _client.Call("workflow.reject", new { handle = _persistenceHandle, snapshot_id = snapshotId, feedback });
    }

    public JsonElement ReconcileClaim(string workflowId, string stepName, string stepKey, string resolution,
        JsonElement? output = null, bool? processStopped = null, bool? safeToRetry = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["handle"] = _persistenceHandle, ["workflow_id"] = workflowId,
            ["step_name"] = stepName, ["step_key"] = stepKey, ["resolution"] = resolution,
        };
        AddIf(request, "output", output);
        AddIf(request, "process_stopped", processStopped);
        AddIf(request, "safe_to_retry", safeToRetry);
        return _client.Call("workflow.reconcile_claim", request);
    }

    public IReadOnlyList<JsonElement> Steps()
    {
        return _client.Call("persistence.workflow.steps", new { handle = _persistenceHandle, workflow_id = _workflowId })
            .GetProperty("steps").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public IReadOnlyList<JsonElement> ExecutionClaims()
    {
        return _client.Call("persistence.workflow.steps", new { handle = _persistenceHandle, workflow_id = _workflowId })
            .GetProperty("execution_claims").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public void Dispose()
    {
        if (_disposed) return;
        if (_ownsPersistence) _client.Call("handle.close", new { handle = _persistenceHandle });
        _disposed = true;
    }

    private static void AddIf<T>(IDictionary<string, object?> payload, string key, T? value)
    {
        if (value is not null) payload[key] = value;
    }
}

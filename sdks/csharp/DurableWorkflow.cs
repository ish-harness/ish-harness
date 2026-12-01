using System.Text.Json;

namespace Ish.Harness;

public sealed record HostDurableStepOptions(int? Position = null, string? StepKey = null,
    bool RequiresApproval = false, int Retries = 0, double BackoffSeconds = 0.5, double BackoffFactor = 2.0);

public sealed class WorkflowStepApprovalRequiredException : Exception
{
    public WorkflowStepApprovalRequiredException(string stepName, string snapshotId)
        : base($"Workflow step '{stepName}' requires approval (snapshot {snapshotId}).")
    {
        StepName = stepName;
        SnapshotId = snapshotId;
    }

    public string StepName { get; }
    public string SnapshotId { get; }
}

/// <summary>Runs operation-backed durable workflow steps through the shared Rust workflow engine.</summary>
public sealed partial class DurableWorkflow : IDisposable
{
    private readonly IshClient _client;
    private readonly string _workflowId;
    private readonly string _persistenceHandle;
    private readonly bool _ownsPersistence;
    private readonly object _positionsLock = new();
    private string? _positionsHandle;
    private volatile bool _disposed;

    public DurableWorkflow(IshClient client, string workflowId, string? databasePath = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        ArgumentException.ThrowIfNullOrWhiteSpace(workflowId);
        _workflowId = workflowId;
        var created = _client.Call("persistence.create", databasePath is null
            ? new { mode = "Memory" }
            : new { path = databasePath, mode = "DiskSync" });
        _persistenceHandle = created.GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a workflow persistence handle.");
        _ownsPersistence = true;
    }

    public DurableWorkflow(IshClient client, string workflowId, PersistenceStore persistence)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        ArgumentException.ThrowIfNullOrWhiteSpace(workflowId);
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
        EnsureOpen();
        if (position is null && stepKey is null) position = NextStepPosition(stepName);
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

    /// <summary>Run a host callback with the Rust-owned durable step state machine.</summary>
    public async Task<JsonElement> RunHostStepAsync(string stepName, JsonElement input,
        Func<JsonElement, CancellationToken, Task<JsonElement>> execute,
        HostDurableStepOptions? options = null, CancellationToken cancellationToken = default)
    {
        EnsureOpen();
        ArgumentException.ThrowIfNullOrWhiteSpace(stepName);
        ArgumentNullException.ThrowIfNull(execute);
        cancellationToken.ThrowIfCancellationRequested();
        var stepKey = options?.StepKey;
        if (stepKey is null)
        {
            var position = options?.Position ?? NextStepPosition(stepName);
            stepKey = StepKey(stepName, position, input);
        }
        cancellationToken.ThrowIfCancellationRequested();
        var request = JsonSerializer.Serialize(new
        {
            handle = _persistenceHandle,
            workflow_id = _workflowId,
            step_name = stepName,
            step_key = stepKey,
            input,
            requires_approval = options?.RequiresApproval,
            retries = options?.Retries,
            backoff_seconds = options?.BackoffSeconds,
            backoff_factor = options?.BackoffFactor,
        }, IshClient.JsonDefaults.Options);
        var result = await _client.RunWorkflowCallbackStepAsync(request,
            (callbackName, callbackInput, token) =>
            {
                if (!StringComparer.Ordinal.Equals(callbackName, stepName))
                    throw new IshException($"Rust invoked unexpected workflow step '{callbackName}'.");
                return execute(callbackInput, token);
            }, cancellationToken).ConfigureAwait(false);
        if (result.GetProperty("status").GetString() == "pending_approval")
            throw new WorkflowStepApprovalRequiredException(stepName,
                result.GetProperty("snapshot_id").GetString() ?? "");
        return result.GetProperty("output").Clone();
    }

    public string StepKey(string stepName, int position, JsonElement input)
    {
        EnsureOpen();
        return _client.Call("workflow.step_key", new { step_name = stepName, position, input })
            .GetProperty("step_key").GetString() ?? "";
    }

    public JsonElement DecideStep(string? status, JsonElement? storedInput, JsonElement? storedOutput,
        JsonElement input, bool requiresApproval = false)
    {
        EnsureOpen();
        var payload = new Dictionary<string, object?> { ["input"] = input, ["requires_approval"] = requiresApproval };
        AddIf(payload, "status", status);
        AddIf(payload, "stored_input", storedInput);
        AddIf(payload, "stored_output", storedOutput);
        return _client.Call("workflow.step_decision", payload);
    }

    public JsonElement RetryPolicy(int retries, double backoffSeconds = 0.5, double backoffFactor = 2,
        int? failedAttempt = null)
    {
        EnsureOpen();
        var payload = new Dictionary<string, object?>
        {
            ["retries"] = retries,
            ["backoff_seconds"] = backoffSeconds,
            ["backoff_factor"] = backoffFactor
        };
        AddIf(payload, "failed_attempt", failedAttempt);
        return _client.Call("workflow.retry_policy", payload);
    }

    public void Approve(string snapshotId)
    {
        EnsureOpen();
        _client.Call("workflow.approve", new { handle = _persistenceHandle, snapshot_id = snapshotId });
    }

    public void Reject(string snapshotId, string? feedback = null)
    {
        EnsureOpen();
        _client.Call("workflow.reject", new { handle = _persistenceHandle, snapshot_id = snapshotId, feedback });
    }

    public JsonElement ReconcileClaim(string workflowId, string stepName, string stepKey, string resolution,
        JsonElement? output = null, bool processStopped = false, bool safeToRetry = false)
    {
        EnsureOpen();
        return _client.Call("workflow.reconcile_claim", new
        {
            handle = _persistenceHandle,
            workflow_id = workflowId,
            step_name = stepName,
            step_key = stepKey,
            resolution,
            output,
            process_stopped = processStopped,
            safe_to_retry = safeToRetry
        });
    }

    public IReadOnlyList<JsonElement> Steps()
    {
        EnsureOpen();
        return _client.Call("persistence.workflow.steps", new { handle = _persistenceHandle, workflow_id = _workflowId })
            .GetProperty("steps").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public IReadOnlyList<JsonElement> ExecutionClaims()
    {
        EnsureOpen();
        return _client.Call("persistence.workflow.steps", new { handle = _persistenceHandle, workflow_id = _workflowId })
            .GetProperty("execution_claims").EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public void Dispose()
    {
        if (_disposed) return;
        if (_ownsPersistence) _client.Call("handle.close", new { handle = _persistenceHandle });
        lock (_positionsLock)
        {
            if (_disposed) return;
            if (_positionsHandle is not null) _client.Call("handle.close", new { handle = _positionsHandle });
            _disposed = true;
        }
    }

    private int NextStepPosition(string stepName)
    {
        ArgumentNullException.ThrowIfNull(stepName);
        lock (_positionsLock)
        {
            EnsureOpen();
            _positionsHandle ??= _client.Call("workflow.positions.create")
                .GetProperty("handle").GetString()
                ?? throw new IshException("Rust did not return a workflow positions handle.");
            return _client.Call("workflow.positions.next", new { handle = _positionsHandle, step_name = stepName })
                .GetProperty("position").GetInt32();
        }
    }

    private static void AddIf<T>(IDictionary<string, object?> payload, string key, T? value)
    {
        if (value is not null) payload[key] = value;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);
}

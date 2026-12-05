using System.Text.Json;

namespace Ish.Harness;

/// <summary>Durable asynchronous delegation jobs managed by the shared Rust state machine.</summary>
public sealed class AsyncJobStore : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    internal string Handle => _handle;

    public AsyncJobStore(IshClient client, string? databasePath = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var created = _client.Call("async_jobs.create", databasePath is null ? new { } : new { db_path = databasePath });
        _handle = created.GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return an async job store handle.");
    }

    public JsonElement Launch(string subagentName, string prompt) =>
        Job("async_jobs.launch", new { subagent_name = subagentName, prompt });

    public JsonElement? Get(string jobId)
    {
        var result = _client.Call("async_jobs.get", new { handle = _handle, job_id = jobId }).GetProperty("job");
        return result.ValueKind == JsonValueKind.Null ? null : result.Clone();
    }

    public IReadOnlyList<JsonElement> List()
    {
        return _client.Call("async_jobs.list", new { handle = _handle }).GetProperty("jobs")
            .EnumerateArray().Select(item => item.Clone()).ToArray();
    }

    public JsonElement Update(string jobId, string message) => Job("async_jobs.update", new { job_id = jobId, message });
    public JsonElement Complete(string jobId, string result) => Job("async_jobs.complete", new { job_id = jobId, result });
    public JsonElement Fail(string jobId, string error) => Job("async_jobs.fail", new { job_id = jobId, error });
    public JsonElement Cancel(string jobId) => Job("async_jobs.cancel", new { job_id = jobId });
    internal JsonElement RecordCallbackResult(string jobId, string result, string? error, bool cancelled)
    {
        var payload = new Dictionary<string, object?>
        {
            ["handle"] = _handle,
            ["job_id"] = jobId,
            ["cancelled"] = cancelled,
        };
        if (!cancelled)
        {
            if (error is not null) payload["error"] = error;
            else payload["result"] = result;
        }
        return _client.Call("async_jobs.callback_result", payload);
    }

    internal JsonElement ToolAction(string toolName, JsonElement arguments, IReadOnlyList<string> subagents)
    {
        return _client.Call("async_jobs.tool_action", new
        {
            handle = _handle,
            tool_name = toolName,
            arguments,
            subagents,
        });
    }
    public JsonElement Reconcile(string jobId, string outcome, string detail) =>
        Job("async_jobs.reconcile", new { job_id = jobId, outcome, detail });

    public JsonElement? Claim(string workerId, double? leaseSeconds = null)
    {
        var payload = new Dictionary<string, object> { ["handle"] = _handle, ["worker_id"] = workerId };
        if (leaseSeconds.HasValue) payload["lease_seconds"] = leaseSeconds.Value;
        var result = _client.Call("async_jobs.claim", payload)
            .GetProperty("job");
        return result.ValueKind == JsonValueKind.Null ? null : result.Clone();
    }

    public JsonElement Renew(string jobId, string workerId, string claimToken, double? leaseSeconds = null)
    {
        var payload = new Dictionary<string, object> { ["job_id"] = jobId, ["worker_id"] = workerId, ["claim_token"] = claimToken };
        if (leaseSeconds.HasValue) payload["lease_seconds"] = leaseSeconds.Value;
        return Job("async_jobs.renew", payload);
    }

    public void Release(string jobId, string workerId, string claimToken)
    {
        _client.Call("async_jobs.release", new { handle = _handle, job_id = jobId, worker_id = workerId, claim_token = claimToken });
    }

    public JsonElement CompleteClaimed(string jobId, string workerId, string claimToken, string result) =>
        Job("async_jobs.complete_claimed", new { job_id = jobId, worker_id = workerId, claim_token = claimToken, result });
    public JsonElement FailClaimed(string jobId, string workerId, string claimToken, string error) =>
        Job("async_jobs.fail_claimed", new { job_id = jobId, worker_id = workerId, claim_token = claimToken, error });
    public JsonElement CancelClaimed(string jobId, string workerId, string claimToken) =>
        Job("async_jobs.cancel_claimed", new { job_id = jobId, worker_id = workerId, claim_token = claimToken });
    public JsonElement UpdateClaimed(string jobId, string workerId, string claimToken, string message) =>
        Job("async_jobs.update_claimed", new { job_id = jobId, worker_id = workerId, claim_token = claimToken, message });

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

    private JsonElement Job(string operation, object payload)
    {
        var request = JsonSerializer.SerializeToElement(payload, IshClient.JsonDefaults.Options);
        var combined = new Dictionary<string, JsonElement> { ["handle"] = JsonSerializer.SerializeToElement(_handle) };
        foreach (var property in request.EnumerateObject()) combined[property.Name] = property.Value;
        return _client.Call(operation, combined).GetProperty("job").Clone();
    }

}

using System.Collections.Concurrent;
using System.Text.Json;

namespace Ish.Harness;

/// <summary>Host callback scheduler backed by Rust-owned async delegation actions and job state.</summary>
public sealed class AsyncDelegationFleet : IDisposable
{
    private readonly IshClient _client;
    private readonly AsyncJobStore _jobs;
    private readonly object _lifecycle = new();
    private readonly ConcurrentDictionary<string, Func<CancellationToken, string, ValueTask<string>>> _callbacks = new();
    private readonly ConcurrentDictionary<string, (CancellationTokenSource Cancellation, Task Task)> _tasks = new();
    private int _disposed;

    public AsyncDelegationFleet(IshClient client, string? databasePath = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _jobs = new AsyncJobStore(client, databasePath);
    }

    public void RegisterSubagent(string name, Func<CancellationToken, string, ValueTask<string>> callback)
    {
        _client.Call("async_job.format", new { action = "validate_name", subagent_name = name });
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        _callbacks[name] = callback ?? throw new ArgumentNullException(nameof(callback));
    }

    /// <summary>Returns Rust-defined tool schemas with host callback adapters attached.</summary>
    public IReadOnlyList<AgentTool> GetTools()
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        var result = _client.Call("async_job.tool_definitions", new { });
        var definitions = JsonSerializer.Deserialize<AgentTool[]>(result.GetProperty("tools").GetRawText(), IshClient.JsonDefaults.Options)
            ?? [];
        return definitions.Select(definition => definition with
        {
            Execute = (arguments, cancellationToken) => ExecuteToolAsync(
                definition.Name, arguments, cancellationToken),
        }).ToArray();
    }

    private ValueTask<object?> ExecuteToolAsync(string name, JsonElement arguments, CancellationToken cancellationToken)
    {
        lock (_lifecycle)
        {
            ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
            cancellationToken.ThrowIfCancellationRequested();
            var names = _callbacks.Keys.ToArray();
            var result = _jobs.ToolAction(name, arguments, names);
            var action = result.GetProperty("action").GetString();
            if (action == "launch")
            {
                Start(result.GetProperty("job").Clone());
            }
            else if (action == "cancel"
                && result.TryGetProperty("cancel_callback", out var cancelCallback)
                && cancelCallback.ValueKind == JsonValueKind.True)
            {
                Cancel(result.GetProperty("job").GetProperty("job_id").GetString() ?? "");
            }
            return ValueTask.FromResult<object?>(result.GetProperty("text").GetString());
        }
    }

    private void Start(JsonElement job)
    {
        var jobId = job.GetProperty("job_id").GetString() ?? "";
        var name = job.GetProperty("subagent_name").GetString() ?? "";
        var prompt = job.GetProperty("prompt").GetString() ?? "";
        var cancellation = new CancellationTokenSource();
        var ready = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var task = Task.Run(async () =>
        {
            await ready.Task.ConfigureAwait(false);
            string? result = null;
            string? error = null;
            var cancelled = false;
            try
            {
                if (!_callbacks.TryGetValue(name, out var callback))
                    throw new InvalidOperationException("Host subagent callback is not registered.");
                result = await callback(cancellation.Token, prompt).ConfigureAwait(false);
            }
            catch (OperationCanceledException) when (cancellation.IsCancellationRequested)
            {
                cancelled = true;
            }
            catch (Exception exception)
            {
                error = exception.Message;
            }
            try { _jobs.RecordCallbackResult(jobId, result ?? "", error, cancelled); }
            finally
            {
                _tasks.TryRemove(jobId, out _);
                cancellation.Dispose();
            }
        });
        _tasks[jobId] = (cancellation, task);
        ready.SetResult();
    }

    private void Cancel(string jobId)
    {
        if (_tasks.TryGetValue(jobId, out var task)) CancelSource(task.Cancellation);
    }

    private static void CancelSource(CancellationTokenSource cancellation)
    {
        try { cancellation.Cancel(); }
        catch (ObjectDisposedException) { }
    }

    public void Dispose()
    {
        lock (_lifecycle)
        {
            if (Interlocked.Exchange(ref _disposed, 1) != 0) return;
        }
        foreach (var (jobId, task) in _tasks.ToArray())
        {
            try { _jobs.Cancel(jobId); } catch { }
            CancelSource(task.Cancellation);
        }
        try { Task.WaitAll(_tasks.Values.Select(item => item.Task).ToArray()); } catch { }
        _jobs.Dispose();
    }
}

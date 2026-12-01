using System.Collections.Concurrent;
using System.Text.Json;

namespace Ish.Harness;

/// <summary>Schedules host-language subagents while Rust owns durable job state.</summary>
public sealed class AsyncDelegationFleet : IAsyncDisposable
{
    private readonly IshClient _jobClient;
    private readonly AsyncJobStore _jobs;
    private readonly ConcurrentDictionary<string, Func<string, CancellationToken, Task<string>>> _subagents = new();
    private readonly ConcurrentDictionary<string, (CancellationTokenSource Cancellation, Task Task)> _tasks = new();
    private readonly object _lifecycleLock = new();
    private bool _closed;
    private Exception? _transitionFailure;

    public AsyncDelegationFleet(IshClient client, string? databasePath = null,
        IEnumerable<KeyValuePair<string, Func<string, CancellationToken, Task<string>>>>? subagents = null)
    {
        _jobClient = (client ?? throw new ArgumentNullException(nameof(client))).CreateCallbackClient();
        _jobs = new AsyncJobStore(_jobClient, databasePath);
        if (subagents is not null)
            foreach (var item in subagents) RegisterSubagent(item.Key, item.Value);
    }

    public void RegisterSubagent(string name, Func<string, CancellationToken, Task<string>> execute)
    {
        lock (_lifecycleLock)
        {
            EnsureOpen();
            ArgumentNullException.ThrowIfNull(execute);
            _jobClient.Call("async_job.format", new { action = "validate_name", subagent_name = name });
            _subagents[name] = execute;
        }
    }

    public string Launch(string subagentName, string prompt)
    {
        lock (_lifecycleLock)
        {
            EnsureOpen();
            if (!_subagents.ContainsKey(subagentName))
                return Format("unknown_subagent", new() { ["subagent_name"] = subagentName, ["available"] = _subagents.Keys.ToArray() });
            var job = _jobs.Launch(subagentName, prompt);
            var jobId = job.GetProperty("job_id").GetString()!;
            var cancellation = new CancellationTokenSource();
            var task = RunJobAsync(jobId, subagentName, job.GetProperty("prompt").GetString()!, cancellation);
            _tasks[jobId] = (cancellation, task);
            return Format("launch", new() { ["subagent_name"] = subagentName, ["job_id"] = jobId });
        }
    }

    public JsonElement? Get(string jobId) { lock (_lifecycleLock) { EnsureOpen(); return _jobs.Get(jobId); } }
    public IReadOnlyList<JsonElement> List() { lock (_lifecycleLock) { EnsureOpen(); return _jobs.List(); } }
    public JsonElement Update(string jobId, string message) { lock (_lifecycleLock) { EnsureOpen(); return _jobs.Update(jobId, message); } }
    public JsonElement Reconcile(string jobId, string outcome, string detail) { lock (_lifecycleLock) { EnsureOpen(); return _jobs.Reconcile(jobId, outcome, detail); } }

    public string Cancel(string jobId)
    {
        lock (_lifecycleLock)
        {
            EnsureOpen();
            var transition = _jobs.RecordCallbackResult(jobId, "", error: null, cancelled: true);
            if (transition.GetProperty("job").ValueKind == JsonValueKind.Null)
                return Format("describe", new() { ["job_id"] = jobId, ["job"] = null });
            var status = transition.GetProperty("status").GetString() ?? "";
            if (!transition.GetProperty("updated").GetBoolean() || !_tasks.TryGetValue(jobId, out var running))
                return Format("already_finished", new() { ["job_id"] = jobId, ["status"] = status });
            running.Cancellation.Cancel();
            return Format("cancelled", new() { ["job_id"] = jobId });
        }
    }

    public IReadOnlyList<AgentTool> GetTools()
    {
        EnsureOpen();
        var definitions = _jobClient.Call("async_job.tool_definitions").GetProperty("tools")
            .EnumerateArray()
            .ToDictionary(item => item.GetProperty("name").GetString()!, item => item.Clone());
        return
        [
            Tool(definitions["launch_subagent"],
                args => Launch(Text(args, "subagent_name"), Text(args, "prompt"))),
            Tool(definitions["check_subagent"], args => Describe(Text(args, "job_id"))),
            Tool(definitions["update_subagent"],
                args => Update(Text(args, "job_id"), Text(args, "message")).GetRawText()),
            Tool(definitions["cancel_subagent"], args => Cancel(Text(args, "job_id"))),
            Tool(definitions["list_subagents"], _ => DescribeAll()),
            Tool(definitions["reconcile_subagent"],
                args => Reconcile(Text(args, "job_id"), Text(args, "outcome"), Text(args, "detail")).GetRawText())
        ];
    }

    public async ValueTask DisposeAsync()
    {
        KeyValuePair<string, (CancellationTokenSource Cancellation, Task Task)>[] running;
        lock (_lifecycleLock)
        {
            if (_closed) return;
            _closed = true;
            running = _tasks.ToArray();
        }
        foreach (var (jobId, state) in running)
        {
            try
            {
                var transition = _jobs.RecordCallbackResult(jobId, "", error: null, cancelled: true);
                if (transition.GetProperty("updated").GetBoolean()) state.Cancellation.Cancel();
            }
            catch (Exception error)
            {
                Interlocked.CompareExchange(ref _transitionFailure, error, null);
                state.Cancellation.Cancel();
            }
        }
        try { await Task.WhenAll(running.Select(item => item.Value.Task)).ConfigureAwait(false); }
        catch { /* The infrastructure failure is returned after native handles close. */ }
        foreach (var item in running) item.Value.Cancellation.Dispose();
        _tasks.Clear();
        lock (_lifecycleLock)
        {
            _jobs.Dispose();
            _jobClient.Dispose();
        }
        if (_transitionFailure is not null)
            throw new InvalidOperationException("Failed to persist an async subagent callback transition.", _transitionFailure);
    }

    private async Task RunJobAsync(string jobId, string name, string prompt, CancellationTokenSource cancellation)
    {
        await Task.Yield();
        string? result = null;
        string? callbackError = null;
        var cancelled = false;
        try
        {
            result = await _subagents[name](prompt, cancellation.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (cancellation.IsCancellationRequested)
        {
            cancelled = true;
        }
        catch (Exception error)
        {
            callbackError = error.Message;
        }
        try { _jobs.RecordCallbackResult(jobId, result ?? "", callbackError, cancelled); }
        catch (Exception transitionError) { Interlocked.CompareExchange(ref _transitionFailure, transitionError, null); }
        finally { _tasks.TryRemove(jobId, out _); }
    }

    private string Describe(string jobId)
    {
        var job = _jobs.Get(jobId);
        return Format("describe", new() { ["job_id"] = jobId, ["job"] = job });
    }

    private string DescribeAll()
    {
        return Format("describe_all", new() { ["jobs"] = _jobs.List() });
    }

    private string Format(string action, Dictionary<string, object?> payload)
    {
        return _jobClient.Call("async_job.format", FormatRequest(action, payload)).GetProperty("text").GetString() ?? "";
    }

    internal static Dictionary<string, object?> FormatRequest(string action, Dictionary<string, object?> payload)
    {
        payload["action"] = action;
        return payload;
    }

    private static AgentTool Tool(JsonElement definition, Func<JsonElement, object?> execute)
    {
        return new()
        {
            Name = definition.GetProperty("name").GetString()!,
            Description = definition.GetProperty("description").GetString() ?? "",
            Parameters = definition.GetProperty("parameters").Clone(),
            Execute = (args, _) => ValueTask.FromResult(execute(args))
        };
    }
    private static string Text(JsonElement value, string name) => value.TryGetProperty(name, out var property) ? property.ToString() : "";
    private void EnsureOpen() { if (_closed) throw new ObjectDisposedException(nameof(AsyncDelegationFleet)); }
}

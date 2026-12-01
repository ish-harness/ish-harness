using System.Text.Json;

namespace Ish.Harness;

/// <summary>Inspect and explicitly reconcile durable Rust runner checkpoints.</summary>
public sealed class RunnerCheckpointStore : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }

    public RunnerCheckpointStore(IshClient client, string databasePath)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        ArgumentException.ThrowIfNullOrWhiteSpace(databasePath);
        Handle = _client.Call("persistence.create", new { path = databasePath, mode = "DiskSync" })
            .GetProperty("handle").GetString()!;
    }

    public JsonElement? Get(string runId)
    {
        EnsureOpen();
        var checkpoint = _client.Call("runner.checkpoint.get", new { handle = Handle, run_id = runId })
            .GetProperty("checkpoint");
        return checkpoint.ValueKind == JsonValueKind.Null ? null : checkpoint.Clone();
    }

    public JsonElement Reconcile(string runId, ulong expectedRevision, ulong sequence, JsonElement state)
    {
        EnsureOpen();
        return _client.Call("runner.checkpoint.reconcile", new
        {
            handle = Handle,
            run_id = runId,
            expected_revision = expectedRevision,
            sequence,
            state
        }).GetProperty("checkpoint").Clone();
    }

    public void Flush()
    {
        EnsureOpen();
        _client.Call("persistence.flush", new { handle = Handle });
    }

    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_closed, this);
}

using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness;

public sealed record WasiResult(int ExitCode, bool TimedOut, bool OutputTruncated, byte[] Stdout, byte[] Stderr);
public sealed record ProcessExecution(string Stdout, string Stderr, int? ExitCode, bool TimedOut,
    string? IsolationBackend = null);

/// <summary>Rust-backed filesystem sandbox, capability assessment, and WASI execution.</summary>
public sealed class Sandbox : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }
    public string? KernelIsolationBackend { get; }

    public Sandbox(IshClient client, string rootDir = ".")
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var created = _client.Call("sandbox.create", new { root_dir = rootDir });
        Handle = created.GetProperty("handle").GetString()!;
        KernelIsolationBackend = created.TryGetProperty("kernel_isolation_backend", out var backend) &&
            backend.ValueKind == JsonValueKind.String ? backend.GetString() : null;
    }
    public string ReadFile(string path, int offset = 1, int limit = 2000) => Output("sandbox.read_file", new { handle = Handle, path, offset, limit });
    public string EvaluateExpression(string code)
    {
        EnsureOpen();
        return _client.Call("sandbox.eval_expression", new { code }).GetProperty("output").GetString() ?? string.Empty;
    }
    public JsonElement ProcessOptions(JsonObject? options = null) { EnsureOpen(); return _client.Call("sandbox.process.options", options ?? new JsonObject()); }
    public string FormatProcessOutput(JsonObject options) { EnsureOpen(); return _client.Call("sandbox.process.format", options).GetProperty("text").GetString() ?? string.Empty; }
    public string WriteFile(string path, string content) => Output("sandbox.write_file", new { handle = Handle, path, content });
    public string EditFile(string path, string target, string replacement) => Output("sandbox.edit_file", new { handle = Handle, path, target, replacement });
    public string Delete(string path, bool recursive = false) => Output("sandbox.delete", new { handle = Handle, path, recursive });
    public string List(string path = ".") => Output("sandbox.ls", new { handle = Handle, path });
    public string Glob(string pattern = "*", string path = ".") => Output("sandbox.glob", new { handle = Handle, pattern, path });
    public string Grep(string query, string path = ".", bool caseSensitive = true) =>
        Output("sandbox.grep", new { handle = Handle, query, path, case_sensitive = caseSensitive });

    /// <summary>Returns Rust-generated filesystem tools bound to this sandbox handle.</summary>
    public IReadOnlyList<AgentTool> AgentTools()
    {
        EnsureOpen();
        var result = _client.Call("sandbox.tools", new { });
        var options = new JsonSerializerOptions
        {
            PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
            PropertyNameCaseInsensitive = true,
        };
        var tools = new List<AgentTool>();
        foreach (var descriptor in result.GetProperty("tools").EnumerateArray())
        {
            var portable = JsonNode.Parse(descriptor.GetRawText())!.AsObject();
            var payload = portable["base_payload"] as JsonObject ?? new JsonObject();
            payload["handle"] = Handle;
            portable["base_payload"] = payload;
            var tool = JsonSerializer.Deserialize<AgentTool>(portable.ToJsonString(), options)
                ?? throw new IshException("Rust returned an empty sandbox tool descriptor.");
            tools.Add(tool);
        }
        return tools;
    }

    public ProcessExecution ExecuteProcess(string command, TimeSpan? timeout = null,
        ulong? cpuTimeSeconds = null, ulong? memoryBytes = null)
    {
        EnsureOpen();
        var timeoutMs = TimeoutMilliseconds(timeout);
        var result = _client.Call("sandbox.process.execute", new
        {
            handle = Handle,
            command,
            timeout_ms = timeoutMs,
            cpu_time_seconds = cpuTimeSeconds,
            memory_bytes = memoryBytes,
        });
        return new ProcessExecution(result.GetProperty("stdout").GetString() ?? "",
            result.GetProperty("stderr").GetString() ?? "",
            result.GetProperty("exit_code").ValueKind == JsonValueKind.Null ? null : result.GetProperty("exit_code").GetInt32(),
            result.GetProperty("timed_out").GetBoolean(),
            result.TryGetProperty("isolation_backend", out var backend) && backend.ValueKind == JsonValueKind.String
                ? backend.GetString() : null);
    }

    public ProcessExecution ExecuteProcessSandbox(string command, TimeSpan? timeout = null,
        ulong? cpuTimeSeconds = null, ulong? memoryBytes = null)
    {
        EnsureOpen();
        var timeoutMs = TimeoutMilliseconds(timeout);
        var result = _client.Call("sandbox.process.execute", new
        {
            handle = Handle,
            command,
            timeout_ms = timeoutMs,
            process_sandbox = true,
            cpu_time_seconds = cpuTimeSeconds is > 0 ? cpuTimeSeconds : null,
            memory_bytes = memoryBytes is > 0 ? memoryBytes : null,
            disable_cpu_limit = cpuTimeSeconds == 0,
            disable_memory_limit = memoryBytes == 0,
        });
        return ToProcessExecution(result);
    }

    public ProcessExecution ExecuteKernelProcess(string command, TimeSpan? timeout = null,
        ulong? cpuTimeSeconds = null, ulong? memoryBytes = null, bool network = true, bool processSandbox = false)
    {
        EnsureOpen();
        var timeoutMs = TimeoutMilliseconds(timeout);
        var result = _client.Call("sandbox.process.execute", new
        {
            handle = Handle,
            command,
            timeout_ms = timeoutMs,
            kernel_isolation = true,
            network,
            process_sandbox = processSandbox,
            cpu_time_seconds = cpuTimeSeconds is > 0 ? cpuTimeSeconds : null,
            memory_bytes = memoryBytes is > 0 ? memoryBytes : null,
            disable_cpu_limit = cpuTimeSeconds == 0,
            disable_memory_limit = memoryBytes == 0,
        });
        return ToProcessExecution(result);
    }

    private static ProcessExecution ToProcessExecution(JsonElement result)
    {
        return new ProcessExecution(result.GetProperty("stdout").GetString() ?? "",
            result.GetProperty("stderr").GetString() ?? "",
            result.GetProperty("exit_code").ValueKind == JsonValueKind.Null ? null : result.GetProperty("exit_code").GetInt32(),
            result.GetProperty("timed_out").GetBoolean(),
            result.TryGetProperty("isolation_backend", out var backend) && backend.ValueKind == JsonValueKind.String
                ? backend.GetString() : null);
    }

    internal static long? TimeoutMilliseconds(TimeSpan? timeout) =>
        timeout.HasValue ? checked((long)timeout.Value.TotalMilliseconds) : null;

    public JsonElement AssessProfile(JsonElement profile, JsonElement capabilities)
    {
        EnsureOpen();
        return _client.Call("sandbox.assess", new { profile, capabilities });
    }
    public WasiResult RunWasiModule(byte[] module, JsonElement? profile = null, string[]? args = null,
        Dictionary<string, string>? env = null, byte[]? stdin = null, ulong? fuelLimit = null)
    {
        EnsureOpen();
        var request = new Dictionary<string, object?>
        {
            ["module_b64"] = Convert.ToBase64String(module),
            ["args"] = args ?? [],
            ["env"] = env ?? new Dictionary<string, string>(),
            ["stdin_b64"] = Convert.ToBase64String(stdin ?? [])
        };
        if (profile.HasValue) request["profile"] = profile.Value;
        if (fuelLimit.HasValue) request["fuel_limit"] = fuelLimit.Value;
        var result = _client.Call("sandbox.wasm.execute", request);
        return new WasiResult(result.GetProperty("exit_code").GetInt32(), result.GetProperty("timed_out").GetBoolean(),
            result.GetProperty("output_truncated").GetBoolean(), Convert.FromBase64String(result.GetProperty("stdout_b64").GetString()!),
            Convert.FromBase64String(result.GetProperty("stderr_b64").GetString()!));
    }
    private string Output(string operation, object request)
    {
        EnsureOpen();
        return _client.Call(operation, request).GetProperty("output").GetString() ?? "";
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }
    private void EnsureOpen()
    {
        if (_closed) throw new ObjectDisposedException(nameof(Sandbox));
    }
}

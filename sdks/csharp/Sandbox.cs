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

    public Sandbox(IshClient client, string? rootDir = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        var request = new Dictionary<string, object?>();
        if (rootDir is not null) request["root_dir"] = rootDir;
        var created = _client.Call("sandbox.create", request);
        Handle = created.GetProperty("handle").GetString()!;
        KernelIsolationBackend = created.TryGetProperty("kernel_isolation_backend", out var backend) &&
            backend.ValueKind == JsonValueKind.String ? backend.GetString() : null;
    }
    public string ReadFile(string path, int? offset = null, int? limit = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["path"] = path };
        if (offset.HasValue) request["offset"] = offset.Value;
        if (limit.HasValue) request["limit"] = limit.Value;
        return Output("sandbox.read_file", request);
    }
    public string EvaluateExpression(string code)
    {
        return _client.Call("sandbox.eval_expression", new { code }).GetProperty("output").GetString()!;
    }
    public JsonElement ProcessOptions(JsonObject? options = null) { return _client.Call("sandbox.process.options", options ?? new JsonObject()); }
    public string FormatProcessOutput(JsonObject options) { return _client.Call("sandbox.process.format", options).GetProperty("text").GetString()!; }
    public string WriteFile(string path, string content) => Output("sandbox.write_file", new { handle = Handle, path, content });
    public string EditFile(string path, string target, string replacement) => Output("sandbox.edit_file", new { handle = Handle, path, target, replacement });
    public string Delete(string path, bool? recursive = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["path"] = path };
        if (recursive.HasValue) request["recursive"] = recursive.Value;
        return Output("sandbox.delete", request);
    }
    public string List(string? path = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle };
        if (path is not null) request["path"] = path;
        return Output("sandbox.ls", request);
    }
    public string Glob(string? pattern = null, string? path = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle };
        if (pattern is not null) request["pattern"] = pattern;
        if (path is not null) request["path"] = path;
        return Output("sandbox.glob", request);
    }
    public string Grep(string query, string? path = null, bool? caseSensitive = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["query"] = query };
        if (path is not null) request["path"] = path;
        if (caseSensitive.HasValue) request["case_sensitive"] = caseSensitive.Value;
        return Output("sandbox.grep", request);
    }

    /// <summary>Returns Rust-generated filesystem tools bound to this sandbox handle.</summary>
    public IReadOnlyList<AgentTool> AgentTools()
    {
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
        var timeoutMs = TimeoutMilliseconds(timeout);
        var result = _client.Call("sandbox.process.execute", new
        {
            handle = Handle,
            command,
            timeout_ms = timeoutMs,
            cpu_time_seconds = cpuTimeSeconds,
            memory_bytes = memoryBytes,
        });
        return new ProcessExecution(result.GetProperty("stdout").GetString()!,
            result.GetProperty("stderr").GetString()!,
            result.GetProperty("exit_code").ValueKind == JsonValueKind.Null ? null : result.GetProperty("exit_code").GetInt32(),
            result.GetProperty("timed_out").GetBoolean(),
            result.TryGetProperty("isolation_backend", out var backend) && backend.ValueKind == JsonValueKind.String
                ? backend.GetString() : null);
    }

    public ProcessExecution ExecuteProcessSandbox(string command, TimeSpan? timeout = null,
        ulong? cpuTimeSeconds = null, ulong? memoryBytes = null)
    {
        var timeoutMs = TimeoutMilliseconds(timeout);
        var result = _client.Call("sandbox.process.execute", new
        {
            handle = Handle,
            command,
            timeout_ms = timeoutMs,
            process_sandbox = true,
            cpu_time_seconds = cpuTimeSeconds,
            memory_bytes = memoryBytes,
        });
        return ToProcessExecution(result);
    }

    public ProcessExecution ExecuteKernelProcess(string command, TimeSpan? timeout = null,
        ulong? cpuTimeSeconds = null, ulong? memoryBytes = null, bool? network = null, bool? processSandbox = null)
    {
        var timeoutMs = TimeoutMilliseconds(timeout);
        var request = new Dictionary<string, object?>
        {
            ["handle"] = Handle,
            ["command"] = command,
            ["timeout_ms"] = timeoutMs,
            ["kernel_isolation"] = true,
        };
        if (network.HasValue) request["network"] = network.Value;
        if (processSandbox.HasValue) request["process_sandbox"] = processSandbox.Value;
        if (cpuTimeSeconds.HasValue) request["cpu_time_seconds"] = cpuTimeSeconds.Value;
        if (memoryBytes.HasValue) request["memory_bytes"] = memoryBytes.Value;
        var result = _client.Call("sandbox.process.execute", request);
        return ToProcessExecution(result);
    }

    private static ProcessExecution ToProcessExecution(JsonElement result)
    {
        return new ProcessExecution(result.GetProperty("stdout").GetString()!,
            result.GetProperty("stderr").GetString()!,
            result.GetProperty("exit_code").ValueKind == JsonValueKind.Null ? null : result.GetProperty("exit_code").GetInt32(),
            result.GetProperty("timed_out").GetBoolean(),
            result.TryGetProperty("isolation_backend", out var backend) && backend.ValueKind == JsonValueKind.String
                ? backend.GetString() : null);
    }

    internal static long? TimeoutMilliseconds(TimeSpan? timeout) =>
        timeout.HasValue ? checked((long)timeout.Value.TotalMilliseconds) : null;

    public JsonElement AssessProfile(JsonElement profile, JsonElement capabilities)
    {
        return _client.Call("sandbox.assess", new { profile, capabilities });
    }
    public WasiResult RunWasiModule(byte[] module, JsonElement? profile = null, string[]? args = null,
        Dictionary<string, string>? env = null, byte[]? stdin = null, ulong? fuelLimit = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["module_b64"] = Convert.ToBase64String(module),
        };
        if (args is not null) request["args"] = args;
        if (env is not null) request["env"] = env;
        if (stdin is not null) request["stdin_b64"] = Convert.ToBase64String(stdin);
        if (profile.HasValue) request["profile"] = profile.Value;
        if (fuelLimit.HasValue) request["fuel_limit"] = fuelLimit.Value;
        var result = _client.Call("sandbox.wasm.execute", request);
        return new WasiResult(result.GetProperty("exit_code").GetInt32(), result.GetProperty("timed_out").GetBoolean(),
            result.GetProperty("output_truncated").GetBoolean(), Convert.FromBase64String(result.GetProperty("stdout_b64").GetString()!),
            Convert.FromBase64String(result.GetProperty("stderr_b64").GetString()!));
    }
    private string Output(string operation, object request)
    {
        return _client.Call(operation, request).GetProperty("output").GetString()!;
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }

}

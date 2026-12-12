// Shim.Utilities.cs is TEST-HARNESS GLUE, not SDK code (see Shim.cs). Adapters over the generated facades
// (Sandbox, EvaluationClient, HttpServerPolicy) and typed client methods for the stateless helper operations.
// Each member builds the generated request record (J.Req) and returns what the runner reads; none of them decides anything.

using System.Text.Json;
using Ish.Harness;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

public sealed record WasiResult(int ExitCode, bool TimedOut, bool OutputTruncated, byte[] Stdout, byte[] Stderr);
public sealed record ProcessExecution(string Stdout, string Stderr, int? ExitCode, bool TimedOut, string? IsolationBackend = null);

public sealed class Sandbox : IDisposable
{
    private readonly Gen.Sandbox _f;
    private readonly Gen.IshClient _client;
    public string? KernelIsolationBackend { get; }

    public Sandbox(IshClient client, string? rootDir = null)
    {
        var created = client.G.SandboxCreate(J.Req<SandboxCreateRequest>(new { root_dir = rootDir }));
        KernelIsolationBackend = J.El(created).TryGetProperty("kernel_isolation_backend", out var backend) && backend.ValueKind == JsonValueKind.String ? backend.GetString() : null;
        (_client, _f) = (client.G, Gen.Sandbox.FromHandle(client.G, created.Handle));
    }

    public string ReadFile(string path, int? offset = null, int? limit = null) => _f.ReadFile(J.Req<SandboxReadFileRequest>(new { path, offset, limit }));
    public string WriteFile(string path, string content) => _f.WriteFile(J.Req<SandboxWriteFileRequest>(new { path, content }));
    public string EditFile(string path, string target, string replacement) => _f.EditFile(J.Req<SandboxEditFileRequest>(new { path, target, replacement }));
    public string Delete(string path, bool? recursive = null) => _f.Delete(J.Req<SandboxDeleteRequest>(new { path, recursive }));
    public string List(string? path = null) => _f.List(J.Req<SandboxLsRequest>(new { path }));
    public string Glob(string? pattern = null, string? path = null) => _f.Glob(J.Req<SandboxGlobRequest>(new { pattern, path }));
    public string Grep(string query, string? path = null) => _f.Grep(J.Req<SandboxGrepRequest>(new { query, path }));

    public IReadOnlyList<AgentTool> AgentTools() =>
        AgentTool.FromDescriptors(_client.SandboxTools(new SandboxToolsRequest()).Tools)
            .Select(tool => tool with { BasePayload = J.Value(new Dictionary<string, object?>(
                tool.BasePayload is { ValueKind: JsonValueKind.Object } bp ? bp.Deserialize<Dictionary<string, object?>>()! : []) { ["handle"] = _f.Handle }) })
            .ToArray();

    public ProcessExecution ExecuteProcess(string command, TimeSpan? timeout = null) => Process(command, timeout, null, null, null);
    public ProcessExecution ExecuteProcessSandbox(string command, TimeSpan? timeout = null) => Process(command, timeout, null, true, null);
    public ProcessExecution ExecuteKernelProcess(string command, TimeSpan? timeout = null, bool? network = null) => Process(command, timeout, network, null, true);

    private ProcessExecution Process(string command, TimeSpan? timeout, bool? network, bool? processSandbox, bool? kernelIsolation)
    {
        var result = _f.ExecuteProcess(J.Req<SandboxProcessExecuteRequest>(new
        {
            command, timeout_ms = timeout.HasValue ? checked((long)timeout.Value.TotalMilliseconds) : (long?)null,
            network, process_sandbox = processSandbox, kernel_isolation = kernelIsolation,
        }));
        var json = J.El(result);
        return new ProcessExecution(result.Stdout, result.Stderr, json.TryGetProperty("exit_code", out var code) && code.ValueKind == JsonValueKind.Number ? code.GetInt32() : null,
            result.TimedOut, json.TryGetProperty("isolation_backend", out var backend) && backend.ValueKind == JsonValueKind.String ? backend.GetString() : null);
    }

    public WasiResult RunWasiModule(byte[] module)
    {
        var result = _f.RunWasiModule(J.Req<SandboxWasmExecuteRequest>(new { module_b64 = Convert.ToBase64String(module) }));
        return new WasiResult(checked((int)result.ExitCode!.Value), result.TimedOut, result.OutputTruncated, Convert.FromBase64String(result.StdoutB64), Convert.FromBase64String(result.StderrB64));
    }

    public void Dispose() => _f.Dispose();
}

public static class WebTools
{
    public static string FetchPage(IshClient client, string url, int? maxChars = null) =>
        client.G.WebFetchPage(J.Req<WebFetchPageRequest>(new { url, max_chars = maxChars })).Output;

    public static IReadOnlyList<AgentTool> AgentTools(IshClient client) => AgentTool.FromDescriptors(client.G.WebTools(new WebToolsRequest()).Tools);
}

public static class NativeUtilities
{
    public sealed record EnvironmentFingerprint(IReadOnlyDictionary<string, string> FileHashes, double Timestamp);

    public static EnvironmentFingerprint CaptureEnvironmentFingerprint(IshClient client, string? baseDir = null, long? maxFiles = null)
    {
        var result = client.G.EnvFingerprint(J.Req<EnvFingerprintRequest>(new { base_dir = baseDir, max_files = maxFiles }));
        return new EnvironmentFingerprint(result.FileHashes, result.Timestamp);
    }

    public static IReadOnlyDictionary<string, (string Expected, string Current)> VerifyEnvironmentIntegrity(
        IshClient client, IReadOnlyDictionary<string, string> fileHashes, string? baseDir = null) =>
        J.El(client.G.EnvVerify(J.Req<EnvVerifyRequest>(new { file_hashes = fileHashes, base_dir = baseDir }))).GetProperty("drift").EnumerateObject()
            .ToDictionary(entry => entry.Name, entry => (entry.Value[0].GetString()!, entry.Value[1].GetString()!), StringComparer.Ordinal);
}

public static class ContextOffloader
{
    public static string? Offload(IshClient client, string output, int? maxBytes = null, string? directory = null,
        string? entityName = null, string? spanId = null, int? previewChars = null) =>
        client.G.ContextOffloadOutput(new ContextOffloadOutputRequest
        { Output = output, MaxBytes = maxBytes, Directory = directory, EntityName = entityName, SpanId = spanId, PreviewChars = previewChars }).Offloaded;
}

public static class PromptAssembler
{
    public static string Assemble(IshClient client, string? baseInstructions = null,
        IReadOnlyList<(string Name, string Description)>? subagents = null,
        IReadOnlyList<(string Key, string Value)>? contextProjections = null, string? contextBlock = null) =>
        client.G.PromptAssemble(J.Req<PromptAssembleRequest>(new
        {
            base_instructions = baseInstructions, context_block = contextBlock,
            subagents = subagents?.Select(pair => new { name = pair.Name, description = pair.Description }).ToArray(),
            context_projections = contextProjections?.Select(pair => new { key = pair.Key, value = pair.Value }).ToArray(),
        })).Prompt;
}

public static class PromptCache
{
    public static JsonElement MarkCacheableText(IshClient client, string content) =>
        J.El(client.G.ModelCacheableText(J.Req<ModelCacheableTextRequest>(new { content }))).GetProperty("block").Clone();
}

public sealed class DecisionsClient(IshClient client, string? provider = null, string? model = null, string? baseUrl = null, string? apiKey = null)
{
    public JsonElement Decide(string input, JsonElement questions, IReadOnlyDictionary<string, object?>? options = null)
    {
        var request = new Dictionary<string, object?> { ["input"] = input, ["questions"] = questions, ["provider"] = provider, ["model"] = model, ["base_url"] = baseUrl, ["api_key"] = apiKey };
        foreach (var item in options ?? new Dictionary<string, object?>()) request[item.Key] = item.Value;
        return J.El(client.G.ModelDecide(J.Req<ModelDecideRequest>(request)));
    }
}

public sealed class EvaluationClient(IshClient client)
{
    private readonly Gen.EvaluationClient _f = new(client.G);
    private static IReadOnlyList<JsonElement> Items(JsonElement array) => array.EnumerateArray().Select(item => item.Clone()).ToArray();

    public JsonElement BuildArtifact(IReadOnlyList<JsonElement> cases) => J.El(_f.BuildSuite(J.Req<EvalSuiteRequest>(new { cases })));
    public JsonElement AggregateByTag(JsonElement artifact) => J.El(_f.AggregateByTag(J.Req<EvalAggregateByTagRequest>(new { artifact })));
    public JsonElement QualityGate(JsonElement artifact, JsonElement policy) => J.El(_f.QualityGate(J.Req<EvalQualityGateRequest>(new { artifact, policy })));
    public JsonElement ReplayArtifact(JsonElement artifact) => J.El(_f.ReplayArtifact(J.Req<EvalReplayArtifactRequest>(new { artifact }))).GetProperty("artifact").Clone();
    public IReadOnlyList<JsonElement> ParseJsonl(string text) => Items(J.El(_f.ParseJsonl(J.Req<EvalParseJsonlRequest>(new { text }))));
    public string FormatScoreboard(JsonElement suite) => _f.FormatScoreboard(J.Req<EvalFormatScoreboardRequest>(new { suite }));
    public JsonElement Diff(JsonElement before, JsonElement after) =>
        J.El(_f.Diff(J.Req<EvalDiffRequest>(new { before_artifact_json = before.GetRawText(), after_artifact_json = after.GetRawText() })));
    public void SaveRun(string handle, string runId, JsonElement artifact) =>
        _f.SaveRun(J.Req<EvalRunSaveRequest>(new { handle, run_id = runId, artifact_json = artifact.GetRawText() }));
    public JsonElement? GetRun(string handle, string runId) =>
        _f.GetRun(J.Req<EvalRunGetRequest>(new { handle, run_id = runId })) is { } encoded ? JsonDocument.Parse(encoded).RootElement.Clone() : null;
    public IReadOnlyList<JsonElement> ListRuns(string handle) => Items(J.El(_f.ListRuns(J.Req<EvalRunListRequest>(new { handle }))));
}

public sealed record HttpRequestValidation(bool Allowed, int Status, string? Error);
public sealed record HttpRoutePlan(string Action, string? Prompt, bool Ndjson, string? Topic, string? SnapshotId, bool? Approved, JsonElement? Feedback, string? Path);

public sealed class HttpServerPolicy(IshClient client)
{
    private readonly Gen.HttpServerPolicy _f = new(client.G);

    public void ValidateBind(string? host = null, bool? hasAuthToken = null) =>
        _f.ValidateBind(J.Req<ServerValidateBindRequest>(new { host, has_auth_token = hasAuthToken }));

    public HttpRequestValidation ValidateRequest(string? authorization = null, string? authToken = null, long? contentLength = null,
        long? maxBodyBytes = null, string? transferEncoding = null, bool? hasContentLength = null) =>
        J.El(_f.ValidateRequest(J.Req<ServerValidateRequestRequest>(new
        {
            authorization, auth_token = authToken, content_length = contentLength, max_body_bytes = maxBodyBytes,
            transfer_encoding = transferEncoding, has_content_length = hasContentLength,
        }))).Deserialize<HttpRequestValidation>(J.Wire)!;

    public HttpRoutePlan PlanRoute(string method, string target, string? body = null, string? accept = null) =>
        J.El(_f.PlanRoute(J.Req<ServerRouteRequest>(new { method, target, body, accept }))).Deserialize<HttpRoutePlan>(J.Wire)!;
}

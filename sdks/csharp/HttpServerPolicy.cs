using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness;

/// <summary>Rust-owned bind-address and HTTP request security policy.</summary>
public sealed class HttpServerPolicy
{
    private readonly IshClient _client;

    public HttpServerPolicy(IshClient client) =>
        _client = client ?? throw new ArgumentNullException(nameof(client));

    public void ValidateBind(string? host = null, bool? hasAuthToken = null) =>
        _ = ValidateBindOptions(host, hasAuthToken);

    internal double ValidateBindOptions(string? host, bool? hasAuthToken, double? requestTimeoutSeconds = null)
        => ValidateBindPlan(host, hasAuthToken, requestTimeoutSeconds).RequestTimeoutSeconds;

    internal (double RequestTimeoutSeconds, long MaxBodyBytes) ValidateBindPlan(
        string? host,
        bool? hasAuthToken,
        double? requestTimeoutSeconds = null)
    {
        var request = new Dictionary<string, object?>();
        if (host is not null) request["host"] = host;
        if (hasAuthToken.HasValue) request["has_auth_token"] = hasAuthToken.Value;
        if (requestTimeoutSeconds.HasValue) request["request_timeout_seconds"] = requestTimeoutSeconds.Value;
        var result = _client.Call("server.validate_bind", request);
        return (
            result.GetProperty("request_timeout_seconds").GetDouble(),
            result.GetProperty("max_body_bytes").GetInt64());
    }

    public HttpRequestValidation ValidateRequest(string authorization = "", string? authToken = null,
        long? contentLength = null, long? maxBodyBytes = null,
        string? transferEncoding = null, bool? hasContentLength = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["authorization"] = authorization,
            ["auth_token"] = authToken,
        };
        if (contentLength.HasValue) request["content_length"] = contentLength.Value;
        if (maxBodyBytes.HasValue) request["max_body_bytes"] = maxBodyBytes.Value;
        if (transferEncoding is not null) request["transfer_encoding"] = transferEncoding;
        if (hasContentLength.HasValue) request["has_content_length"] = hasContentLength.Value;
        var result = _client.Call("server.validate_request", request);
        return new HttpRequestValidation(
            result.GetProperty("allowed").GetBoolean(),
            result.GetProperty("status").GetInt32(),
            result.TryGetProperty("error", out var error) ? error.GetString() : null);
    }

    public HttpRoutePlan PlanRoute(string method, string target, string body = "", string accept = "")
    {
        var result = _client.Call("server.route", new { method, target, body, accept });
        return new HttpRoutePlan(
            result.GetProperty("action").GetString()!,
            result.TryGetProperty("prompt", out var prompt) ? prompt.GetString() : null,
            result.TryGetProperty("ndjson", out var ndjson) && ndjson.GetBoolean(),
            result.TryGetProperty("topic", out var topic) ? topic.GetString() : null,
            result.TryGetProperty("snapshot_id", out var snapshotId) ? snapshotId.GetString() : null,
            result.TryGetProperty("approved", out var approved) && approved.GetBoolean(),
            result.TryGetProperty("feedback", out var feedback) ? feedback : default,
            result.TryGetProperty("path", out var path) ? path.GetString() : null);
    }

    internal JsonNode PlanStatusBody(int status, string error)
    {
        var plan = _client.Call("server.response_plan", new { status, data = new { error } });
        return JsonNode.Parse(plan.GetProperty("body").GetString() ?? "{}") ?? new JsonObject();
    }

    internal JsonNode PlanHealthBody()
    {
        var plan = _client.Call("server.response_plan", new { outcome = "health" });
        return JsonNode.Parse(plan.GetProperty("data").GetRawText()) ?? new JsonObject();
    }
}

public sealed record HttpRequestValidation(bool Allowed, int Status, string? Error);
public sealed record HttpRoutePlan(string Action, string? Prompt, bool Ndjson, string? Topic,
    string? SnapshotId, bool Approved, JsonElement Feedback, string? Path);

using System.Text.Json;
using System.Text.Json.Serialization;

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

    public HttpRequestValidation ValidateRequest(string? authorization = null, string? authToken = null,
        long? contentLength = null, long? maxBodyBytes = null,
        string? transferEncoding = null, bool? hasContentLength = null)
    {
        return Call<HttpRequestValidation>("server.validate_request", new
        {
            authorization,
            auth_token = authToken,
            content_length = contentLength,
            max_body_bytes = maxBodyBytes,
            transfer_encoding = transferEncoding,
            has_content_length = hasContentLength,
        });
    }

    public HttpRoutePlan PlanRoute(string method, string target, string? body = null, string? accept = null)
    {
        return Call<HttpRoutePlan>("server.route", new { method, target, body, accept });
    }

    private T Call<T>(string operation, object payload) =>
        JsonSerializer.Deserialize<T>(_client.Call(operation, payload).GetRawText(), IshClient.JsonDefaults.Options)!;
}

public sealed record HttpRequestValidation(
    [property: JsonPropertyName("allowed")] bool Allowed,
    [property: JsonPropertyName("status")] int Status,
    [property: JsonPropertyName("error")] string? Error);
public sealed record HttpRoutePlan(
    [property: JsonPropertyName("action")] string Action,
    [property: JsonPropertyName("prompt")] string? Prompt,
    [property: JsonPropertyName("ndjson")] bool Ndjson,
    [property: JsonPropertyName("topic")] string? Topic,
    [property: JsonPropertyName("snapshot_id")] string? SnapshotId,
    [property: JsonPropertyName("approved")] bool? Approved,
    [property: JsonPropertyName("feedback")] JsonElement? Feedback,
    [property: JsonPropertyName("path")] string? Path);

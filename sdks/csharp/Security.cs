using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness;

public sealed record PermissionRule(IReadOnlyList<string> Paths, IReadOnlyList<string>? Operations = null, string? Mode = null);
public sealed record RegisterAccessRule(string? AgentPattern = null, string? SourceToolPattern = null,
    string? TargetToolPattern = null, string? Mode = null);
public sealed record PolicyDecision(bool Allowed, string? Reason = null, string? SanitizedPayload = null);
public sealed class DataPlanePolicyError : Exception
{
    public DataPlanePolicyError(string message, Exception? inner = null) : base(message, inner) { }
}

/// <summary>Rust-owned filesystem permission manager.</summary>
public sealed class PermissionsManager : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }
    public PermissionsManager(IshClient client, IReadOnlyList<PermissionRule>? rules = null, string? defaultMode = null)
    {
        _client = client;
        var request = new Dictionary<string, object?>();
        if (rules is { Count: > 0 }) request["rules"] = rules;
        if (defaultMode is not null) request["default_mode"] = defaultMode;
        Handle = _client.Call("permissions.create", request)
            .GetProperty("handle").GetString()!;
    }
    public JsonElement Explain(string operation, string path)
    {
        return _client.Call("permissions.check", new { handle = Handle, operation, path });
    }
    public bool Check(string operation, string path) => Explain(operation, path).GetProperty("allowed").GetBoolean();
    public bool? CheckFileTool(string toolName, string path)
    {
        var allowed = _client.Call("permissions.check_file_tool", new { handle = Handle, tool_name = toolName, path })
            .GetProperty("allowed");
        return allowed.ValueKind == JsonValueKind.Null ? null : allowed.GetBoolean();
    }
    public JsonElement? ExplainFileTool(string toolName, string path)
    {
        var decision = _client.Call("permissions.explain_file_tool", new { handle = Handle, tool_name = toolName, path })
            .GetProperty("decision");
        return decision.ValueKind == JsonValueKind.Null ? null : decision.Clone();
    }
    public JsonElement CheckToolCall(string toolName, JsonObject inputPayload)
    {
        return _client.Call("permissions.check_tool_call", new { handle = Handle, tool_name = toolName, input_payload = inputPayload });
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("permissions.remove", new { handle = Handle });
        _closed = true;
    }

}

/// <summary>Rust-owned register access and data sanitization policy.</summary>
public sealed class DataPlanePolicy : IDisposable
{
    private static readonly JsonSerializerOptions PolicyJsonOptions = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower
    };
    private readonly IshClient _client;
    private readonly Func<JsonElement, object?>? _policyEngine;
    private readonly Func<JsonElement, ValueTask<object?>>? _asyncPolicyEngine;
    private bool _closed;
    public string Handle { get; }
    public DataPlanePolicy(IshClient client, IReadOnlyList<RegisterAccessRule>? rules = null,
        string? defaultMode = null, bool? maskSecrets = null, bool? maskPii = null,
        IReadOnlyList<string[]>? customPatterns = null, Func<JsonElement, object?>? policyEngine = null)
        : this(client, rules, defaultMode, maskSecrets, maskPii, customPatterns, policyEngine, null) { }

    private DataPlanePolicy(IshClient client, IReadOnlyList<RegisterAccessRule>? rules,
        string? defaultMode, bool? maskSecrets, bool? maskPii, IReadOnlyList<string[]>? customPatterns,
        Func<JsonElement, object?>? policyEngine,
        Func<JsonElement, ValueTask<object?>>? asyncPolicyEngine)
    {
        _client = client;
        _policyEngine = policyEngine;
        _asyncPolicyEngine = asyncPolicyEngine;
        var payload = new Dictionary<string, object?>();
        if (rules is { Count: > 0 }) payload["rules"] = rules;
        if (maskSecrets.HasValue) payload["mask_secrets"] = maskSecrets.Value;
        if (maskPii.HasValue) payload["mask_pii"] = maskPii.Value;
        if (customPatterns is { Count: > 0 }) payload["custom_patterns"] = customPatterns;
        if (defaultMode is not null) payload["default_mode"] = defaultMode;
        Handle = _client.Call("data_policy.create", payload).GetProperty("handle").GetString()!;
    }

    /// <summary>Create a policy whose host decision callback may complete asynchronously.</summary>
    public static DataPlanePolicy WithAsyncPolicy(IshClient client,
        Func<JsonElement, ValueTask<object?>> policyEngine,
        IReadOnlyList<RegisterAccessRule>? rules = null, string? defaultMode = null,
        bool? maskSecrets = null, bool? maskPii = null, IReadOnlyList<string[]>? customPatterns = null) =>
        new(client, rules, defaultMode, maskSecrets, maskPii, customPatterns, null,
            policyEngine ?? throw new ArgumentNullException(nameof(policyEngine)));

    public bool Check(string agentName, string sourceTool, string targetTool)
    {
        return _client.Call("data_policy.check", new { handle = Handle, agent_name = agentName, source_tool = sourceTool, target_tool = targetTool })
            .GetProperty("allowed").GetBoolean();
    }
    /// <summary>Returns the raw host decision for Rust to normalize during an agent run.</summary>
    public JsonElement EvaluateHostCallback(JsonElement request)
        => EvaluateHostCallback(request, CancellationToken.None);

    internal JsonElement EvaluateHostCallback(JsonElement request, CancellationToken cancellationToken)
    {
        if (_policyEngine is null && _asyncPolicyEngine is null) throw new DataPlanePolicyError("No custom policy engine is configured");
        cancellationToken.ThrowIfCancellationRequested();
        var result = _asyncPolicyEngine is not null
            ? _asyncPolicyEngine(request).AsTask().WaitAsync(cancellationToken).GetAwaiter().GetResult()
            : _policyEngine!(request);
        cancellationToken.ThrowIfCancellationRequested();
        return JsonSerializer.SerializeToElement(result, PolicyJsonOptions);
    }
    public string Sanitize(string payload)
    {
        return _client.Call("data_policy.sanitize", new { handle = Handle, payload }).GetProperty("sanitized").GetString()!;
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }

}

/// <summary>Rust-owned portable string masking and secret-reference operations.</summary>
public sealed class SecretMasker : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }
    public SecretMasker(IshClient client, IReadOnlyList<string>? knownSecrets = null,
        string? sessionId = null, string? tenantId = null, double? defaultTtlSecs = null)
    {
        _client = client;
        var payload = new Dictionary<string, object?>();
        if (knownSecrets is { Count: > 0 }) payload["known_secrets"] = knownSecrets;
        if (sessionId is not null) payload["session_id"] = sessionId;
        if (tenantId is not null) payload["tenant_id"] = tenantId;
        // Let Rust supply the shared default; only send a value when the caller
        // actually overrides it. Explicitly passing 3600 has the same result.
        if (defaultTtlSecs.HasValue) payload["default_ttl_secs"] = defaultTtlSecs.Value;
        Handle = _client.Call("security.masker.create", payload)
            .GetProperty("handle").GetString()!;
    }
    public string SessionId => Info().GetProperty("session_id").GetString()!;
    public string TenantId => Info().GetProperty("tenant_id").GetString()!;
    public double DefaultTtlSecs => Info().GetProperty("default_ttl_secs").GetDouble();
    public bool HasToken(string token) { return _client.Call("security.masker.has", new { handle = Handle, token }).GetProperty("has_token").GetBoolean(); }
    public bool IsValidToken(string token) { return _client.Call("security.masker.valid", new { handle = Handle, token }).GetProperty("valid").GetBoolean(); }
    public string Register(string secret, string? provenance = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["secret"] = secret };
        if (provenance is not null) request["provenance"] = provenance;
        return _client.Call("security.masker.register", request)
            .GetProperty("reference").GetString()!;
    }
    public string RegisterCapability(string secret, string? provenance = null, string? callingPrincipal = null,
        IReadOnlyList<string>? allowedTargets = null, IReadOnlyList<string>? allowedArgumentPaths = null, double? ttlSecs = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["secret"] = secret };
        if (provenance is not null) request["provenance"] = provenance;
        if (callingPrincipal is not null) request["calling_principal"] = callingPrincipal;
        if (allowedTargets is not null) request["allowed_targets"] = allowedTargets;
        if (allowedArgumentPaths is not null) request["allowed_argument_paths"] = allowedArgumentPaths;
        if (ttlSecs.HasValue) request["ttl_secs"] = ttlSecs.Value;
        return _client.Call("security.masker.register_capability", request).GetProperty("reference").GetString()!;
    }
    public string Mask(string text, string? provenance = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["text"] = text };
        if (provenance is not null) request["provenance"] = provenance;
        return _client.Call("security.masker.mask", request).GetProperty("text").GetString()!;
    }
    public string Unmask(string text, string? principal = null, string? targetTool = null, string? policyHandle = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["text"] = text };
        if (principal is not null) request["principal"] = principal;
        if (targetTool is not null) request["target_tool"] = targetTool;
        if (policyHandle is not null) request["policy_handle"] = policyHandle;
        return _client.Call("security.masker.unmask", request).GetProperty("text").GetString()!;
    }
    public string ResolveSecretReference(string token, string? principal = null, string? targetTool = null, string? argumentPath = null, string? policyHandle = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["token"] = token };
        if (principal is not null) request["principal"] = principal;
        if (targetTool is not null) request["target_tool"] = targetTool;
        if (argumentPath is not null) request["argument_path"] = argumentPath;
        if (policyHandle is not null) request["policy_handle"] = policyHandle;
        return _client.Call("security.masker.resolve", request).GetProperty("secret").GetString()!;
    }
    public JsonElement UnmaskNested(JsonElement value, string? principal = null, string? targetTool = null, string? argumentPath = null, string? policyHandle = null, bool? failClosed = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = Handle, ["value"] = value };
        if (principal is not null) request["principal"] = principal;
        if (targetTool is not null) request["target_tool"] = targetTool;
        if (argumentPath is not null) request["argument_path"] = argumentPath;
        if (policyHandle is not null) request["policy_handle"] = policyHandle;
        if (failClosed.HasValue) request["fail_closed"] = failClosed.Value;
        return _client.Call("security.masker.unmask_nested", request);
    }
    public bool Revoke(string token)
    {
        return _client.Call("security.masker.revoke", new { handle = Handle, token }).GetProperty("revoked").GetBoolean();
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }

    private JsonElement Info() { return _client.Call("security.masker.info", new { handle = Handle }); }
}

public sealed class SecurityClient
{
    private readonly IshClient _client;
    public SecurityClient(IshClient client) => _client = client;
    public string Sanitize(string payload, bool? maskSecrets = null, bool? maskPii = null)
    {
        var request = new Dictionary<string, object?> { ["payload"] = payload };
        if (maskSecrets.HasValue) request["mask_secrets"] = maskSecrets.Value;
        if (maskPii.HasValue) request["mask_pii"] = maskPii.Value;
        return _client.Call("security.sanitize", request).GetProperty("sanitized").GetString()!;
    }
    public bool CheckDomain(string url, IReadOnlyList<string>? allowedDomains = null, bool? defaultAllow = null)
    {
        var request = new Dictionary<string, object?> { ["url"] = url };
        if (allowedDomains is not null) request["allowed_domains"] = allowedDomains;
        if (defaultAllow.HasValue) request["default_allow"] = defaultAllow.Value;
        return _client.Call("security.check_domain", request).GetProperty("allowed").GetBoolean();
    }
}

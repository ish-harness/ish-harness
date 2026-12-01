using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness;

public sealed record PermissionRule(IReadOnlyList<string> Paths, IReadOnlyList<string>? Operations = null, string? Mode = null);
public sealed record RegisterAccessRule(string AgentPattern = "*", string SourceToolPattern = "*",
    string? TargetToolPattern = null, string Mode = "allow");
public sealed record PolicyDecision(bool Allowed, string? Reason = null, string? SanitizedPayload = null);
public sealed class DataPlanePolicyError : Exception
{
    public DataPlanePolicyError(string message, Exception? inner = null) : base(message, inner) { }
}
public sealed class DataPlanePolicyViolationException : Exception
{
    public string AgentName { get; }
    public string SourceTool { get; }
    public DataPlanePolicyViolationException(string message, string agentName = "agent", string sourceTool = "unknown")
        : base(message) => (AgentName, SourceTool) = (agentName, sourceTool);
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
        Handle = _client.Call("permissions.create", new { rules = rules ?? [], default_mode = defaultMode })
            .GetProperty("handle").GetString()!;
    }
    public JsonElement Explain(string operation, string path)
    {
        EnsureOpen();
        return _client.Call("permissions.check", new { handle = Handle, operation, path });
    }
    public bool Check(string operation, string path) => Explain(operation, path).GetProperty("allowed").GetBoolean();
    public bool? CheckFileTool(string toolName, string path)
    {
        EnsureOpen();
        var allowed = _client.Call("permissions.check_file_tool", new { handle = Handle, tool_name = toolName, path })
            .GetProperty("allowed");
        return allowed.ValueKind == JsonValueKind.Null ? null : allowed.GetBoolean();
    }
    public JsonElement? ExplainFileTool(string toolName, string path)
    {
        EnsureOpen();
        var decision = _client.Call("permissions.explain_file_tool", new { handle = Handle, tool_name = toolName, path })
            .GetProperty("decision");
        return decision.ValueKind == JsonValueKind.Null ? null : decision.Clone();
    }
    public JsonElement CheckToolCall(string toolName, JsonObject inputPayload)
    {
        EnsureOpen();
        return _client.Call("permissions.check_tool_call", new { handle = Handle, tool_name = toolName, input_payload = inputPayload });
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("permissions.remove", new { handle = Handle });
        _closed = true;
    }
    private void EnsureOpen() { if (_closed) throw new ObjectDisposedException(nameof(PermissionsManager)); }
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
        string? defaultMode = null, bool maskSecrets = false, bool maskPii = false,
        IReadOnlyList<string[]>? customPatterns = null, Func<JsonElement, object?>? policyEngine = null)
        : this(client, rules, defaultMode, maskSecrets, maskPii, customPatterns, policyEngine, null) { }

    private DataPlanePolicy(IshClient client, IReadOnlyList<RegisterAccessRule>? rules,
        string? defaultMode, bool maskSecrets, bool maskPii, IReadOnlyList<string[]>? customPatterns,
        Func<JsonElement, object?>? policyEngine,
        Func<JsonElement, ValueTask<object?>>? asyncPolicyEngine)
    {
        _client = client;
        _policyEngine = policyEngine;
        _asyncPolicyEngine = asyncPolicyEngine;
        var payload = new Dictionary<string, object?>
        {
            ["rules"] = rules ?? [],
            ["mask_secrets"] = maskSecrets,
            ["mask_pii"] = maskPii,
            ["custom_patterns"] = customPatterns ?? []
        };
        if (defaultMode is not null) payload["default_mode"] = defaultMode;
        Handle = _client.Call("data_policy.create", payload).GetProperty("handle").GetString()!;
    }

    /// <summary>Create a policy whose host decision callback may complete asynchronously.</summary>
    public static DataPlanePolicy WithAsyncPolicy(IshClient client,
        Func<JsonElement, ValueTask<object?>> policyEngine,
        IReadOnlyList<RegisterAccessRule>? rules = null, string? defaultMode = null,
        bool maskSecrets = false, bool maskPii = false, IReadOnlyList<string[]>? customPatterns = null) =>
        new(client, rules, defaultMode, maskSecrets, maskPii, customPatterns, null,
            policyEngine ?? throw new ArgumentNullException(nameof(policyEngine)));

    private object? InvokePolicyEngine(JsonElement request)
    {
        if (_policyEngine is not null) return _policyEngine(request);
        if (_asyncPolicyEngine is not null)
            return _asyncPolicyEngine(request).AsTask().GetAwaiter().GetResult();
        throw new DataPlanePolicyError("No custom policy engine is configured");
    }
    public bool Check(string agentName, string sourceTool, string targetTool, string? payload = null)
    {
        EnsureOpen();
        if (_policyEngine is not null || _asyncPolicyEngine is not null)
        {
            try
            {
                var payloadLength = _client.Call("data_policy.payload_length", new { payload })
                    .GetProperty("payload_length");
                var request = JsonSerializer.SerializeToElement(new
                {
                    calling_agent = agentName,
                    source_tool = sourceTool,
                    target_tool = targetTool,
                    payload_length = payloadLength
                }, PolicyJsonOptions);
                return NormalizeCallbackResult("authorize", InvokePolicyEngine(request)).GetProperty("allowed").GetBoolean();
            }
            catch { return false; }
        }
        return _client.Call("data_policy.check", new { handle = Handle, agent_name = agentName, source_tool = sourceTool, target_tool = targetTool })
            .GetProperty("allowed").GetBoolean();
    }
    /// <summary>Authorization callback suitable for IshClient.RunWithPolicy.</summary>
    public bool Authorize(JsonElement request)
    {
        EnsureOpen();
        if (_policyEngine is null && _asyncPolicyEngine is null) throw new DataPlanePolicyError("No custom policy engine is configured");
        try { return NormalizeCallbackResult("authorize", InvokePolicyEngine(request)).GetProperty("allowed").GetBoolean(); }
        catch { return false; }
    }
    /// <summary>Returns the raw host decision for Rust to normalize during an agent run.</summary>
    public JsonElement EvaluateHostCallback(JsonElement request)
        => EvaluateHostCallback(request, CancellationToken.None);

    internal JsonElement EvaluateHostCallback(JsonElement request, CancellationToken cancellationToken)
    {
        EnsureOpen();
        if (_policyEngine is null && _asyncPolicyEngine is null) throw new DataPlanePolicyError("No custom policy engine is configured");
        try
        {
            cancellationToken.ThrowIfCancellationRequested();
            var result = _asyncPolicyEngine is not null
                ? _asyncPolicyEngine(request).AsTask().WaitAsync(cancellationToken).GetAwaiter().GetResult()
                : _policyEngine!(request);
            cancellationToken.ThrowIfCancellationRequested();
            return JsonSerializer.SerializeToElement(result, PolicyJsonOptions);
        }
        catch (OperationCanceledException error) when (cancellationToken.IsCancellationRequested)
        {
            throw new DataPlanePolicyError("StreamCancelled: execution cancelled", error);
        }
        catch (Exception error)
        {
            if (request.TryGetProperty("action", out var action) && action.GetString() == "authorize")
                return JsonSerializer.SerializeToElement(false, PolicyJsonOptions);
            throw new DataPlanePolicyError("Custom policy callback failed", error);
        }
    }
    public string Sanitize(string payload, string? callingAgent = null, string? sourceTool = null, string? targetTool = null)
    {
        EnsureOpen();
        if (string.IsNullOrEmpty(payload)) return payload;
        if (_policyEngine is not null || _asyncPolicyEngine is not null)
        {
            object? result;
            try
            {
                var request = JsonSerializer.SerializeToElement(new
                {
                    action = "sanitize",
                    calling_agent = callingAgent,
                    source_tool = sourceTool,
                    target_tool = targetTool,
                    payload
                }, PolicyJsonOptions);
                result = InvokePolicyEngine(request);
            }
            catch (Exception error) { throw new DataPlanePolicyError("Custom sanitization callback failed", error); }
            var decision = NormalizeCallbackResult("sanitize", result);
            if (!decision.GetProperty("allowed").GetBoolean())
                throw new DataPlanePolicyViolationException(
                    decision.TryGetProperty("reason", out var reason) && !string.IsNullOrEmpty(reason.GetString())
                        ? reason.GetString()! : "Custom policy denied sanitization",
                    callingAgent ?? "agent", sourceTool ?? "unknown");
            if (decision.TryGetProperty("sanitized_payload", out var sanitized) && sanitized.ValueKind == JsonValueKind.String)
                return sanitized.GetString()!;
        }
        return _client.Call("data_policy.sanitize", new { handle = Handle, payload }).GetProperty("sanitized").GetString() ?? "";
    }
    private JsonElement NormalizeCallbackResult(string action, object? result)
    {
        try { return _client.Call("data_policy.normalize_callback_result", new { action, result }); }
        catch (DataPlanePolicyError) { throw; }
        catch (Exception error) { throw new DataPlanePolicyError("Invalid custom policy callback result", error); }
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }
    private void EnsureOpen() { if (_closed) throw new ObjectDisposedException(nameof(DataPlanePolicy)); }
}

/// <summary>Rust-owned portable string masking and secret-reference operations.</summary>
public sealed class SecretMasker : IDisposable
{
    private readonly IshClient _client;
    private bool _closed;
    public string Handle { get; }
    public SecretMasker(IshClient client, IReadOnlyList<string>? knownSecrets = null,
        string? sessionId = null, string? tenantId = null, double defaultTtlSecs = 3600)
    {
        _client = client;
        var payload = new Dictionary<string, object?>
        {
            ["known_secrets"] = knownSecrets ?? [],
            ["session_id"] = sessionId,
            ["tenant_id"] = tenantId
        };
        // Let Rust supply the shared default; only send a value when the caller
        // actually overrides it. Explicitly passing 3600 has the same result.
        if (defaultTtlSecs != 3600)
            payload["default_ttl_secs"] = defaultTtlSecs;
        Handle = _client.Call("security.masker.create", payload)
            .GetProperty("handle").GetString()!;
    }
    public string SessionId => Info().GetProperty("session_id").GetString() ?? "";
    public string TenantId => Info().GetProperty("tenant_id").GetString() ?? "";
    public double DefaultTtlSecs => Info().GetProperty("default_ttl_secs").GetDouble();
    public bool HasToken(string token) { EnsureOpen(); return _client.Call("security.masker.has", new { handle = Handle, token }).GetProperty("has_token").GetBoolean(); }
    public bool IsValidToken(string token) { EnsureOpen(); return _client.Call("security.masker.valid", new { handle = Handle, token }).GetProperty("valid").GetBoolean(); }
    public string Register(string secret, string provenance = "system")
    {
        EnsureOpen();
        return _client.Call("security.masker.register", new { handle = Handle, secret, provenance })
            .GetProperty("reference").GetString()!;
    }
    public string RegisterCapability(string secret, string provenance = "system", string callingPrincipal = "*",
        IReadOnlyList<string>? allowedTargets = null, IReadOnlyList<string>? allowedArgumentPaths = null, double? ttlSecs = null)
    {
        EnsureOpen();
        return _client.Call("security.masker.register_capability", new
        {
            handle = Handle,
            secret,
            provenance,
            calling_principal = callingPrincipal,
            allowed_targets = allowedTargets ?? ["*"],
            allowed_argument_paths = allowedArgumentPaths ?? ["*"],
            ttl_secs = ttlSecs
        }).GetProperty("reference").GetString()!;
    }
    public string Mask(string text, string provenance = "unknown")
    {
        EnsureOpen();
        return _client.Call("security.masker.mask", new { handle = Handle, text, provenance }).GetProperty("text").GetString() ?? "";
    }
    public string Unmask(string text, string principal = "agent", string targetTool = "*", string? policyHandle = null)
    {
        EnsureOpen();
        return _client.Call("security.masker.unmask", new { handle = Handle, text, principal, target_tool = targetTool, policy_handle = policyHandle }).GetProperty("text").GetString() ?? "";
    }
    public string ResolveSecretReference(string token, string principal = "agent", string targetTool = "*", string argumentPath = "*", string? policyHandle = null)
    {
        EnsureOpen();
        return _client.Call("security.masker.resolve", new { handle = Handle, token, principal, target_tool = targetTool, argument_path = argumentPath, policy_handle = policyHandle }).GetProperty("secret").GetString() ?? "";
    }
    public JsonElement UnmaskNested(JsonElement value, string principal = "agent", string targetTool = "*", string argumentPath = "", string? policyHandle = null, bool failClosed = false)
    {
        EnsureOpen();
        return _client.Call("security.masker.unmask_nested", new { handle = Handle, value, principal, target_tool = targetTool, argument_path = argumentPath, policy_handle = policyHandle, fail_closed = failClosed });
    }
    public bool Revoke(string token)
    {
        EnsureOpen();
        return _client.Call("security.masker.revoke", new { handle = Handle, token }).GetProperty("revoked").GetBoolean();
    }
    public void Dispose()
    {
        if (_closed) return;
        _client.Call("handle.close", new { handle = Handle });
        _closed = true;
    }
    private void EnsureOpen() { if (_closed) throw new ObjectDisposedException(nameof(SecretMasker)); }
    private JsonElement Info() { EnsureOpen(); return _client.Call("security.masker.info", new { handle = Handle }); }
}

public sealed class SecurityClient
{
    private readonly IshClient _client;
    public SecurityClient(IshClient client) => _client = client;
    public string Sanitize(string payload, bool maskSecrets = true, bool maskPii = true) =>
        _client.Call("security.sanitize", new { payload, mask_secrets = maskSecrets, mask_pii = maskPii })
            .GetProperty("sanitized").GetString() ?? "";
    public bool CheckDomain(string url, IReadOnlyList<string>? allowedDomains = null, bool defaultAllow = false) =>
        _client.Call("security.check_domain", new { url, allowed_domains = allowedDomains ?? [], default_allow = defaultAllow })
            .GetProperty("allowed").GetBoolean();
}

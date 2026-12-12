// Shim.Security.cs is TEST-HARNESS GLUE, not SDK code (see Shim.cs). Positional adapters over the generated facades
// (PermissionsManager, DataPlanePolicy) and typed handle (SecurityMaskerHandle) and typed client methods.
// Each member builds the generated request record (J.Req) and returns what the runner reads; none of them decides anything.

using System.Text.Json;
using Ish.Harness;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

public sealed record PermissionRule(IReadOnlyList<string> Paths, IReadOnlyList<string>? Operations = null, string? Mode = null);
public sealed record RegisterAccessRule(string? AgentPattern = null, string? SourceToolPattern = null,
    string? TargetToolPattern = null, string? Mode = null);

public sealed class PermissionsManager : IDisposable
{
    private readonly Gen.PermissionsManager _f;
    public string Handle => _f.Handle;

    public PermissionsManager(IshClient client, IReadOnlyList<PermissionRule>? rules = null, string? defaultMode = null) =>
        _f = new Gen.PermissionsManager(client.G, J.Req<PermissionsCreateRequest>(
            new { rules = rules is { Count: > 0 } ? rules : null, default_mode = defaultMode }));

    public JsonElement Explain(string operation, string path) => J.El(_f.Explain(J.Req<PermissionsCheckRequest>(new { operation, path })));
    public bool Check(string operation, string path) => _f.Check(J.Req<PermissionsCheckRequest>(new { operation, path }));
    public bool? CheckFileTool(string toolName, string path) => _f.CheckFileTool(J.Req<PermissionsCheckFileToolRequest>(new { tool_name = toolName, path }));
    public JsonElement? ExplainFileTool(string toolName, string path) =>
        J.ElOrNull(_f.ExplainFileTool(J.Req<PermissionsExplainFileToolRequest>(new { tool_name = toolName, path })));
    public void Dispose() => _f.Dispose();
}

public sealed class DataPlanePolicy : IDisposable
{
    internal Gen.DataPlanePolicy Facade { get; }
    public string Handle => Facade.Handle;

    public DataPlanePolicy(IshClient client, IReadOnlyList<RegisterAccessRule>? rules = null, string? defaultMode = null,
        bool? maskSecrets = null, bool? maskPii = null, IReadOnlyList<string[]>? customPatterns = null,
        Func<JsonElement, object?>? policyEngine = null, Func<JsonElement, ValueTask<object?>>? asyncPolicyEngine = null)
    {
        var request = J.Req<DataPolicyCreateRequest>(new
        {
            rules = rules is { Count: > 0 } ? rules : null, mask_secrets = maskSecrets, mask_pii = maskPii,
            custom_patterns = customPatterns is { Count: > 0 } ? customPatterns : null, default_mode = defaultMode,
        });
        Facade = asyncPolicyEngine is not null ? Gen.DataPlanePolicy.WithAsyncPolicy(client.G, (input, _) => asyncPolicyEngine(input), request)
            : policyEngine is not null ? new Gen.DataPlanePolicy(client.G, request, policyEngine)
            : new Gen.DataPlanePolicy(client.G, request);
    }

    public bool Check(string agentName, string sourceTool, string targetTool) =>
        Facade.Check(J.Req<DataPolicyCheckRequest>(new { agent_name = agentName, source_tool = sourceTool, target_tool = targetTool }));

    public string Sanitize(string payload) => Facade.Sanitize(J.Req<DataPolicySanitizeRequest>(new { payload }));

    public JsonElement EvaluateHostCallback(JsonElement request) => Facade.EvaluateHostCallback(request);

    public void Dispose() => Facade.Dispose();
}

public sealed class SecretMasker : IDisposable
{
    private readonly SecurityMaskerHandle _h;
    private readonly IshClient _client;
    public string Handle => _h.Id;

    public SecretMasker(IshClient client, IReadOnlyList<string>? knownSecrets = null, string? sessionId = null,
        string? tenantId = null, double? defaultTtlSecs = null)
    {
        _client = client;
        _h = client.G.SecurityMaskerCreateHandle(J.Req<SecurityMaskerCreateRequest>(new
        {
            known_secrets = knownSecrets is { Count: > 0 } ? knownSecrets : null,
            session_id = sessionId, tenant_id = tenantId, default_ttl_secs = defaultTtlSecs,
        }));
    }

    private SecurityMaskerInfoResponse Info() => _client.G.SecurityMaskerInfo(new SecurityMaskerInfoRequest { Handle = Handle });
    public string SessionId => Info().SessionId;
    public string TenantId => Info().TenantId;
    public double DefaultTtlSecs => Info().DefaultTtlSecs;
    public bool HasToken(string token) => _h.Has(J.Req<SecurityMaskerHasRequest>(new { token })).HasToken;
    public bool IsValidToken(string token) => _h.Valid(J.Req<SecurityMaskerValidRequest>(new { token })).Valid;
    public string Register(string secret, string? provenance = null) =>
        _h.Register(J.Req<SecurityMaskerRegisterRequest>(new { secret, provenance })).Reference;
    public string ResolveSecretReference(string token) => _h.Resolve(J.Req<SecurityMaskerResolveRequest>(new { token })).Secret;
    public void Dispose() => _h.Dispose();
}

public sealed class SecurityClient(IshClient client)
{
    public bool CheckDomain(string url, IReadOnlyList<string>? allowedDomains = null, bool? defaultAllow = null) =>
        client.G.SecurityCheckDomain(J.Req<SecurityCheckDomainRequest>(new { url, allowed_domains = allowedDomains, default_allow = defaultAllow })).Allowed;
}

using System.Net;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Http;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;

namespace Ish.Harness;

/// <summary>Host callbacks used by the Rust-routed agent HTTP server adapter.</summary>
public sealed class HttpAgentAdapter
{
    public required string Name { get; init; }
    public required Func<string, CancellationToken, ValueTask<JsonNode?>> RunAsync { get; init; }
    public Func<string, CancellationToken, IAsyncEnumerable<JsonNode>>? StreamAsync { get; init; }
    public Func<string, CancellationToken, IAsyncEnumerable<JsonNode>>? EventsAsync { get; init; }
    public Func<string, CancellationToken, ValueTask<JsonNode?>>? LookupApprovalAsync { get; init; }
    public Func<string, bool, JsonNode?, CancellationToken, ValueTask<JsonNode?>>? ResumeAsync { get; init; }
}

/// <summary>Kestrel transport adapter. Rust owns bind/auth/body policy and route planning.</summary>
public sealed class AgentHttpServer : IAsyncDisposable
{
    private readonly IshClient _client;
    private readonly HttpServerPolicy _policy;
    private readonly HttpAgentAdapter _agent;
    private readonly string _host;
    private readonly int _port;
    private readonly string? _authToken;
    private readonly long _maxBodyBytes;
    private readonly TimeSpan _requestTimeout;
    private readonly string? _webhookUrl;
    private readonly string? _publicBaseUrl;
    private readonly double? _webhookTimeoutSeconds;
    private WebApplication? _app;
    private Uri? _baseAddress;

    public AgentHttpServer(IshClient client, HttpAgentAdapter agent, string host,
        int port, string? authToken = null, long? maxBodyBytes = null,
        TimeSpan? requestTimeout = null, string? webhookUrl = null,
        string? publicBaseUrl = null, double? webhookTimeoutSeconds = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _policy = new HttpServerPolicy(_client);
        _agent = agent ?? throw new ArgumentNullException(nameof(agent));
        _host = host;
        _port = port;
        _authToken = authToken;
        _webhookUrl = webhookUrl;
        _publicBaseUrl = publicBaseUrl;
        _webhookTimeoutSeconds = webhookTimeoutSeconds;
        var bindPlan = _policy.ValidateBindPlan(host, authToken is not null, requestTimeout?.TotalSeconds);
        _maxBodyBytes = maxBodyBytes ?? bindPlan.MaxBodyBytes;
        _requestTimeout = TimeSpan.FromSeconds(bindPlan.RequestTimeoutSeconds);
    }

    public Uri? BaseAddress => _baseAddress;

    public async Task<Uri> StartAsync(CancellationToken cancellationToken = default)
    {
        if (_app is not null) throw new InvalidOperationException("HTTP server has already started.");
        IPAddress[] resolvedAddresses = IPAddress.TryParse(_host, out var parsedAddress)
            ? [parsedAddress]
            : Dns.GetHostAddresses(_host);
        var address = resolvedAddresses.FirstOrDefault(item => item.AddressFamily == System.Net.Sockets.AddressFamily.InterNetwork)
            ?? resolvedAddresses.FirstOrDefault()
            ?? throw new ArgumentException("Host did not resolve to an IP address.", nameof(_host));
        var builder = WebApplication.CreateSlimBuilder();
        builder.WebHost.ConfigureKestrel(options => options.Listen(address, _port));
        var app = builder.Build();
        app.Map("/{**path}", HandleAsync);
        await app.StartAsync(cancellationToken).ConfigureAwait(false);
        var server = app.Services.GetRequiredService<Microsoft.AspNetCore.Hosting.Server.IServer>();
        var addresses = server.Features.Get<Microsoft.AspNetCore.Hosting.Server.Features.IServerAddressesFeature>()?.Addresses;
        var bound = addresses?.FirstOrDefault();
        if (bound is null)
        {
            await app.DisposeAsync().ConfigureAwait(false);
            throw new InvalidOperationException("Kestrel did not report its bound HTTP address.");
        }
        _app = app;
        _baseAddress = new Uri(bound.EndsWith('/') ? bound : bound + "/");
        return _baseAddress;
    }

    public async Task StopAsync(CancellationToken cancellationToken = default)
    {
        if (_app is null) return;
        var app = _app;
        _app = null;
        _baseAddress = null;
        await app.StopAsync(cancellationToken).ConfigureAwait(false);
        await app.DisposeAsync().ConfigureAwait(false);
    }

    private async Task HandleAsync(HttpContext context)
    {
        var cancellationToken = context.RequestAborted;
        try
        {
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(_requestTimeout);
            var contentLength = context.Request.ContentLength ?? 0;
            var transferEncoding = context.Request.Headers["Transfer-Encoding"].ToString();
            var hasContentLength = context.Request.Headers.ContainsKey("Content-Length");
            var validation = _policy.ValidateRequest(context.Request.Headers.Authorization.ToString(), _authToken,
                contentLength, _maxBodyBytes, transferEncoding, hasContentLength);
            if (!validation.Allowed)
            {
                await SendPlanAsync(context, _client.Call("server.response_plan", new
                {
                    status = validation.Status,
                    data = new { error = validation.Error },
                }), cancellationToken);
                return;
            }
            var body = await ReadBodyAsync(context.Request.Body, _maxBodyBytes, timeout.Token).ConfigureAwait(false);
            var route = _policy.PlanRoute(context.Request.Method,
                context.Request.Path + context.Request.QueryString, body, context.Request.Headers.Accept.ToString());
            switch (route.Action)
            {
                case "health":
                    await SendPlanAsync(context, _client.Call("server.response_plan", new { outcome = "health" }), cancellationToken);
                    return;
                case "run": await RunAsync(context, route, cancellationToken).ConfigureAwait(false); return;
                case "stream": await StreamAsync(context, route.Prompt!, route.Ndjson, cancellationToken).ConfigureAwait(false); return;
                case "events": await EventsAsync(context, route.Topic!, cancellationToken).ConfigureAwait(false); return;
                case "not_found":
                    await SendPlanAsync(context, _client.Call("server.response_plan", new
                    {
                        outcome = "not_found", path = route.Path,
                    }), cancellationToken);
                    return;
                case "approval_lookup":
                    if (_agent.LookupApprovalAsync is null)
                    {
                        throw new InvalidOperationException("Rust routed to an unregistered approval lookup callback.");
                    }
                    await SendOutcomeAsync(context, "ok", await _agent.LookupApprovalAsync(route.SnapshotId!, cancellationToken), cancellationToken);
                    return;
                case "approval_resume":
                    if (_agent.ResumeAsync is null)
                    {
                        throw new InvalidOperationException("Rust routed to an unregistered approval resume callback.");
                    }
                    var feedback = route.Feedback is null || route.Feedback.Value.ValueKind == JsonValueKind.Null
                        ? null : JsonNode.Parse(route.Feedback.Value.GetRawText());
                    await SendOutcomeAsync(context, "ok",
                        await _agent.ResumeAsync(route.SnapshotId!, route.Approved!.Value, feedback, cancellationToken), cancellationToken);
                    return;
                default:
                    throw new IshException($"Rust returned unsupported HTTP route action '{route.Action}'.");
            }
        }
        catch (RequestBodyTooLargeException exception)
        {
            var validation = _policy.ValidateRequest(
                authorization: context.Request.Headers.Authorization.ToString(),
                authToken: _authToken,
                contentLength: exception.ObservedLength,
                maxBodyBytes: _maxBodyBytes,
                transferEncoding: context.Request.Headers["Transfer-Encoding"].ToString(),
                hasContentLength: context.Request.Headers.ContainsKey("Content-Length"));
            if (validation.Allowed)
            {
                throw new InvalidOperationException("Rust accepted a request body that exceeded its configured limit.");
            }
            await SendPlanAsync(context, _client.Call("server.response_plan", new
            {
                status = validation.Status,
                data = new { error = validation.Error },
            }), cancellationToken).ConfigureAwait(false);
        }
        catch (ApprovalRequiredException approval)
        {
            await SendApprovalRequiredAsync(context, approval, cancellationToken).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested) { }
    }

    private async Task RunAsync(HttpContext context, HttpRoutePlan route, CancellationToken token)
    {
        await SendOutcomeAsync(context, "ok", await _agent.RunAsync(route.Prompt!, token), token);
    }

    private async Task StreamAsync(HttpContext context, string prompt, bool ndjson, CancellationToken token)
    {
        if (_agent.StreamAsync is null) throw new InvalidOperationException("Rust routed to an unregistered stream callback.");
        var plan = _client.Call("server.stream_plan", new { format = ndjson ? "ndjson" : "sse" });
        context.Response.StatusCode = plan.GetProperty("status").GetInt32();
        context.Response.ContentType = plan.GetProperty("content_type").GetString();
        context.Response.Headers.CacheControl = plan.GetProperty("cache_control").GetString();
        context.Response.Headers.Connection = plan.GetProperty("connection").GetString();
        await foreach (var item in _agent.StreamAsync(prompt, token).WithCancellation(token))
        {
            var frame = _client.Call("server.stream_record", new
            {
                format = ndjson ? "ndjson" : "sse",
                event_source = ndjson ? null : "agent",
                data = item,
            }).GetProperty("record").GetString()!;
            await context.Response.WriteAsync(frame, token);
            await context.Response.Body.FlushAsync(token);
        }
    }

    private async Task EventsAsync(HttpContext context, string topic, CancellationToken token)
    {
        if (_agent.EventsAsync is null) throw new InvalidOperationException("Rust routed to an unregistered event callback.");
        var plan = _client.Call("server.stream_plan", new { format = "sse" });
        context.Response.StatusCode = plan.GetProperty("status").GetInt32();
        context.Response.ContentType = plan.GetProperty("content_type").GetString();
        context.Response.Headers.CacheControl = plan.GetProperty("cache_control").GetString();
        context.Response.Headers.Connection = plan.GetProperty("connection").GetString();
        await foreach (var item in _agent.EventsAsync(topic, token).WithCancellation(token))
        {
            var record = _client.Call("server.stream_record", new
            {
                format = "sse", event_source = "bus", data = item,
            }).GetProperty("record").GetString()!;
            await context.Response.WriteAsync(record, token);
            await context.Response.Body.FlushAsync(token);
        }
    }

    private static async Task<string> ReadBodyAsync(Stream body, long maxBodyBytes, CancellationToken token)
    {
        using var output = new MemoryStream();
        var buffer = new byte[8192];
        while (true)
        {
            var count = await body.ReadAsync(buffer, token).ConfigureAwait(false);
            if (count == 0) break;
            var observedLength = output.Length + count;
            if (observedLength > maxBodyBytes)
            {
                throw new RequestBodyTooLargeException(observedLength);
            }
            output.Write(buffer, 0, count);
        }
        return Encoding.UTF8.GetString(output.ToArray());
    }

    private sealed class RequestBodyTooLargeException(long observedLength)
        : Exception("Request body exceeded the Rust-configured limit.")
    {
        public long ObservedLength { get; } = observedLength;
    }

    private Task SendOutcomeAsync(HttpContext context, string outcome, JsonNode? value, CancellationToken token)
        => SendPlanAsync(context, _client.Call("server.response_plan", new { outcome, data = value }), token);

    private async Task SendApprovalRequiredAsync(
        HttpContext context, ApprovalRequiredException approval, CancellationToken token)
    {
        var responseRequest = new Dictionary<string, object?>
        {
            ["outcome"] = "approval_required",
            ["snapshot_id"] = approval.SnapshotId,
            ["reason"] = approval.Reason,
            ["action"] = approval.Action,
        };
        if (_publicBaseUrl is not null) responseRequest["public_base_url"] = _publicBaseUrl;
        var responsePlan = _client.Call("server.response_plan", responseRequest);
        if (!string.IsNullOrWhiteSpace(_webhookUrl))
        {
            var webhook = new Dictionary<string, object?>
            {
                ["url"] = _webhookUrl,
                ["host"] = _baseAddress?.Host ?? _host,
                ["port"] = _baseAddress?.Port ?? _port,
                ["snapshot_id"] = approval.SnapshotId,
                ["reason"] = approval.Reason,
                ["action"] = approval.Action,
            };
            if (_publicBaseUrl is not null) webhook["public_base_url"] = _publicBaseUrl;
            if (_webhookTimeoutSeconds is not null) webhook["timeout_seconds"] = _webhookTimeoutSeconds;
            _client.Call("server.notify_webhook", webhook);
        }
        await SendPlanAsync(context, responsePlan, token).ConfigureAwait(false);
    }

    private async Task SendPlanAsync(HttpContext context, JsonElement encoded, CancellationToken token)
    {
        context.Response.StatusCode = encoded.GetProperty("status").GetInt32();
        context.Response.ContentType = encoded.GetProperty("content_type").GetString();
        context.Response.Headers.Connection = encoded.GetProperty("connection").GetString();
        await context.Response.WriteAsync(encoded.GetProperty("body").GetString()!, token).ConfigureAwait(false);
    }

    public async ValueTask DisposeAsync() => await StopAsync().ConfigureAwait(false);
}

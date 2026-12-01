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
    public Func<ApprovalRequiredException, ValueTask>? OnApprovalRequiredAsync { get; init; }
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
    private WebApplication? _app;
    private Uri? _baseAddress;
    public string? WebhookUrl { get; set; }
    public string? PublicBaseUrl { get; set; }
    private TimeSpan? _webhookTimeout;
    public TimeSpan WebhookTimeout
    {
        get => _webhookTimeout ?? TimeSpan.FromSeconds(5);
        set => _webhookTimeout = value;
    }

    public AgentHttpServer(IshClient client, HttpAgentAdapter agent, string host = "127.0.0.1",
        int port = 8000, string? authToken = null, long? maxBodyBytes = null,
        TimeSpan? requestTimeout = null)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _policy = new HttpServerPolicy(_client);
        _agent = agent ?? throw new ArgumentNullException(nameof(agent));
        _host = host;
        _port = port;
        _authToken = authToken;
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
                await SendJsonAsync(context, validation.Status,
                    new JsonObject { ["error"] = validation.Error ?? "Request rejected" }, cancellationToken);
                return;
            }
            var body = await ReadBodyAsync(context.Request.Body, _maxBodyBytes, timeout.Token).ConfigureAwait(false);
            var route = _policy.PlanRoute(context.Request.Method,
                context.Request.Path + context.Request.QueryString, body, context.Request.Headers.Accept.ToString());
            switch (route.Action)
            {
                case "health":
                    await SendJsonAsync(context, 200, _policy.PlanHealthBody(), cancellationToken);
                    return;
                case "run": await RunAsync(context, route, cancellationToken).ConfigureAwait(false); return;
                case "stream": await StreamAsync(context, route.Prompt ?? "", route.Ndjson, cancellationToken).ConfigureAwait(false); return;
                case "events": await EventsAsync(context, route.Topic ?? "*", cancellationToken).ConfigureAwait(false); return;
                case "approval_lookup":
                    if (_agent.LookupApprovalAsync is null)
                    {
                        await SendJsonAsync(context, 501, _policy.PlanStatusBody(501, "Approval lookup is not configured"), cancellationToken);
                        return;
                    }
                    try { await SendJsonAsync(context, 200, await _agent.LookupApprovalAsync(route.SnapshotId ?? "", cancellationToken), cancellationToken); }
                    catch (Exception error) { await SendJsonAsync(context, 404, _policy.PlanStatusBody(404, error.Message), cancellationToken); }
                    return;
                case "approval_resume":
                    if (_agent.ResumeAsync is null)
                    {
                        await SendJsonAsync(context, 501, _policy.PlanStatusBody(501, "Approval resume is not configured"), cancellationToken);
                        return;
                    }
                    try
                    {
                        var feedback = route.Feedback.ValueKind == JsonValueKind.Null
                            ? null : JsonNode.Parse(route.Feedback.GetRawText());
                        await SendJsonAsync(context, 200,
                            await _agent.ResumeAsync(route.SnapshotId ?? "", route.Approved, feedback, cancellationToken), cancellationToken);
                    }
                    catch (Exception error) { await SendJsonAsync(context, 500, _policy.PlanStatusBody(500, error.Message), cancellationToken); }
                    return;
                default:
                    await SendJsonAsync(context, 404, new JsonObject { ["path"] = route.Path ?? context.Request.Path.Value ?? "/" }, cancellationToken);
                    return;
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested) { }
        catch (OperationCanceledException) { await SendJsonAsync(context, 408, _policy.PlanStatusBody(408, "Request timed out"), cancellationToken); }
        catch (InvalidDataException error)
        {
            if (!context.Response.HasStarted)
                await SendJsonAsync(context, 413, _policy.PlanStatusBody(413, error.Message), cancellationToken);
        }
        catch (Exception error)
        {
            if (!context.Response.HasStarted)
                await SendJsonAsync(context, 500, _policy.PlanStatusBody(500, error.Message), cancellationToken);
        }
    }

    private async Task RunAsync(HttpContext context, HttpRoutePlan route, CancellationToken token)
    {
        try { await SendJsonAsync(context, 200, await _agent.RunAsync(route.Prompt ?? "", token), token); }
        catch (ApprovalRequiredException error)
        {
            if (_agent.OnApprovalRequiredAsync is not null) await _agent.OnApprovalRequiredAsync(error);
            var bound = _baseAddress;
            var publicBaseUrl = PublicBaseUrl;
            if (string.IsNullOrWhiteSpace(publicBaseUrl))
                publicBaseUrl = bound?.GetLeftPart(UriPartial.Authority) ?? $"http://{_host}:{_port}";
            var approvalPlan = _client.Call("server.response_plan", new
            {
                outcome = "approval_required", public_base_url = publicBaseUrl,
                snapshot_id = error.SnapshotId, reason = error.Reason,
                action = error.Action.DeepClone(),
            });
            if (!string.IsNullOrWhiteSpace(WebhookUrl))
            {
                try
                {
                    _client.Call("server.notify_webhook", new
                    {
                        url = WebhookUrl, host = _host,
                        port = bound?.Port ?? _port,
                        public_base_url = publicBaseUrl,
                        snapshot_id = error.SnapshotId, reason = error.Reason,
                        action = error.Action.DeepClone(), timeout_seconds = _webhookTimeout?.TotalSeconds,
                    });
                }
                catch { /* best-effort webhook notification */ }
            }
            var response = JsonNode.Parse(approvalPlan.GetProperty("data").GetRawText());
            await SendJsonAsync(context, approvalPlan.GetProperty("status").GetInt32(), response, token);
        }
        catch (Exception error) { await SendJsonAsync(context, 500, _policy.PlanStatusBody(500, error.Message), token); }
    }

    private async Task StreamAsync(HttpContext context, string prompt, bool ndjson, CancellationToken token)
    {
        if (_agent.StreamAsync is null) { await SendJsonAsync(context, 501, _policy.PlanStatusBody(501, "Agent streaming is not configured"), token); return; }
        var plan = _client.Call("server.stream_plan", new { format = ndjson ? "ndjson" : "sse" });
        context.Response.StatusCode = plan.GetProperty("status").GetInt32();
        context.Response.ContentType = plan.GetProperty("content_type").GetString();
        context.Response.Headers.CacheControl = plan.GetProperty("cache_control").GetString();
        context.Response.Headers.Connection = plan.GetProperty("connection").GetString();
        try
        {
            await foreach (var item in _agent.StreamAsync(prompt, token).WithCancellation(token))
            {
                var frame = _client.Call("server.stream_record", new
                {
                    format = ndjson ? "ndjson" : "sse",
                    event_source = ndjson ? null : "agent",
                    data = item,
                }).GetProperty("record").GetString() ?? string.Empty;
                await context.Response.WriteAsync(frame, token);
                await context.Response.Body.FlushAsync(token);
            }
        }
        catch (Exception error) when (!token.IsCancellationRequested)
        {
            var frame = _client.Call("server.stream_record", new
            {
                format = ndjson ? "ndjson" : "sse",
                event_source = "error",
                data = new JsonObject { ["error"] = error.Message },
            }).GetProperty("record").GetString() ?? string.Empty;
            try { await context.Response.WriteAsync(frame, token); await context.Response.Body.FlushAsync(token); }
            catch (Exception) { }
        }
    }

    private string EncodeSse(JsonNode? data, string? eventType = null)
    {
        if (eventType is null && data is JsonObject values && values["event_type"] is JsonValue value &&
            value.TryGetValue<string>(out var parsedEventType))
            eventType = parsedEventType;
        return _client.Call("server.stream_record", new { format = "sse", event_type = eventType, data })
            .GetProperty("record").GetString() ?? string.Empty;
    }

    private async Task EventsAsync(HttpContext context, string topic, CancellationToken token)
    {
        if (_agent.EventsAsync is null) { await SendJsonAsync(context, 501, _policy.PlanStatusBody(501, "Agent event stream is not configured"), token); return; }
        var plan = _client.Call("server.stream_plan", new { format = "sse" });
        context.Response.StatusCode = plan.GetProperty("status").GetInt32();
        context.Response.ContentType = plan.GetProperty("content_type").GetString();
        context.Response.Headers.CacheControl = plan.GetProperty("cache_control").GetString();
        context.Response.Headers.Connection = plan.GetProperty("connection").GetString();
        try
        {
            await foreach (var item in _agent.EventsAsync(topic, token).WithCancellation(token))
            {
                var record = _client.Call("server.stream_record", new
                {
                    format = "sse", event_source = "bus", data = item,
                }).GetProperty("record").GetString() ?? string.Empty;
                await context.Response.WriteAsync(record, token);
                await context.Response.Body.FlushAsync(token);
            }
        }
        catch (OperationCanceledException) when (token.IsCancellationRequested) { }
        catch (Exception) { }
    }

    private static async Task<string> ReadBodyAsync(Stream body, long limit, CancellationToken token)
    {
        using var output = new MemoryStream();
        var buffer = new byte[8192];
        while (true)
        {
            var count = await body.ReadAsync(buffer, token).ConfigureAwait(false);
            if (count == 0) break;
            if (output.Length + count > limit) throw new InvalidDataException("Request body too large");
            output.Write(buffer, 0, count);
        }
        return Encoding.UTF8.GetString(output.ToArray());
    }

    private async Task SendJsonAsync(HttpContext context, int status, JsonNode? value, CancellationToken token)
    {
        if (context.Response.HasStarted) return;
        var encoded = _client.Call("server.response_plan", new { status, data = value });
        context.Response.StatusCode = encoded.GetProperty("status").GetInt32();
        context.Response.ContentType = encoded.GetProperty("content_type").GetString();
        context.Response.Headers.Connection = encoded.GetProperty("connection").GetString();
        await context.Response.WriteAsync(encoded.GetProperty("body").GetString() ?? "null", token).ConfigureAwait(false);
    }

    public async ValueTask DisposeAsync() => await StopAsync().ConfigureAwait(false);
}

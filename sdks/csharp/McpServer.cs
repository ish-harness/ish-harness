using System.Text.Json;

namespace Ish.Harness;

public sealed record McpServerTool(
    string Name,
    Func<JsonElement, CancellationToken, ValueTask<object?>> Handler,
    string? Description = null,
    JsonElement? InputSchema = null,
    JsonElement? OutputSchema = null);

public sealed record McpServerResource(
    string Uri,
    string Name,
    Func<string, CancellationToken, ValueTask<object?>> Read,
    string? Description = null,
    string? MimeType = null);

public sealed record McpServerResourceTemplate(
    string UriTemplate,
    string Name,
    Func<JsonElement, CancellationToken, ValueTask<object?>> Read,
    string? Description = null,
    string? MimeType = null);

public sealed record McpServerPrompt(
    string Name,
    Func<JsonElement, CancellationToken, ValueTask<object?>> Handler,
    IReadOnlyList<JsonElement>? Arguments = null,
    string? Description = null);

/// <summary>Host-callback MCP server adapter with protocol behavior delegated to Rust.</summary>
public sealed class McpServer
{
    private readonly McpProtocol _protocol;
    private readonly string? _name;
    private readonly string? _version;
    private readonly string? _instructions;
    private readonly IReadOnlyList<McpServerTool> _tools;
    private readonly IReadOnlyList<McpServerResource> _resources;
    private readonly IReadOnlyList<McpServerResourceTemplate> _templates;
    private readonly IReadOnlyList<McpServerPrompt> _prompts;
    private readonly Func<JsonElement, JsonElement, JsonElement, CancellationToken, ValueTask<object?>>? _completion;
    private readonly Dictionary<string, Func<JsonElement, CancellationToken, ValueTask<JsonElement>>> _callbacks;

    public McpServer(IshClient client, IEnumerable<McpServerTool>? tools = null,
        IEnumerable<McpServerResource>? resources = null,
        IEnumerable<McpServerResourceTemplate>? resourceTemplates = null,
        IEnumerable<McpServerPrompt>? prompts = null,
        string? name = null, string? version = null, string? instructions = null,
        Func<JsonElement, JsonElement, JsonElement, CancellationToken, ValueTask<object?>>? completionHandler = null)
    {
        _protocol = new McpProtocol(client ?? throw new ArgumentNullException(nameof(client)));
        _name = name;
        _version = version;
        _instructions = instructions;
        _tools = tools?.ToArray() ?? [];
        _resources = resources?.ToArray() ?? [];
        _templates = resourceTemplates?.ToArray() ?? [];
        _prompts = prompts?.ToArray() ?? [];
        _completion = completionHandler;
        _callbacks = new Dictionary<string, Func<JsonElement, CancellationToken, ValueTask<JsonElement>>>();
        foreach (var tool in _tools)
            _callbacks.TryAdd($"tool:{tool.Name}", async (action, token) => Serialize(await tool.Handler(action.GetProperty("arguments"), token).ConfigureAwait(false)));
        foreach (var resource in _resources)
            _callbacks.TryAdd($"resource:{resource.Uri}", async (action, token) => EncodeResource(await resource.Read(resource.Uri, token).ConfigureAwait(false), resource.MimeType));
        foreach (var template in _templates)
            _callbacks.TryAdd($"template:{template.UriTemplate}", async (action, token) => EncodeResource(await template.Read(action.GetProperty("arguments"), token).ConfigureAwait(false), template.MimeType));
        foreach (var prompt in _prompts)
            _callbacks.TryAdd($"prompt:{prompt.Name}", async (action, token) => Serialize(await prompt.Handler(action.GetProperty("arguments"), token).ConfigureAwait(false)));
        if (_completion is not null)
            _callbacks.TryAdd("completion", async (action, token) => Serialize(await _completion(action.GetProperty("reference"), action.GetProperty("argument"), action.GetProperty("context"), token).ConfigureAwait(false)));
    }

    public async ValueTask<JsonElement?> HandleRequestAsync(JsonElement request, CancellationToken cancellationToken = default)
    {
        var action = _protocol.ServerDispatch(request,
            _tools.Select(tool =>
            {
                var descriptor = new Dictionary<string, object?> { ["name"] = tool.Name };
                if (tool.Description is not null) descriptor["description"] = tool.Description;
                if (tool.InputSchema is JsonElement schema) descriptor["inputSchema"] = schema;
                if (tool.OutputSchema is JsonElement outputSchema) descriptor["outputSchema"] = outputSchema;
                return Serialize(descriptor);
            }).ToArray(),
            _resources.Select(item => Serialize(new
            {
                uri = item.Uri,
                name = item.Name,
                description = item.Description,
                mimeType = item.MimeType,
            })).ToArray(),
            _templates.Select(item => Serialize(new
            {
                uriTemplate = item.UriTemplate,
                name = item.Name,
                description = item.Description,
                mimeType = item.MimeType,
            })).ToArray(),
            _prompts.Select(item =>
            {
                var descriptor = new Dictionary<string, object?> { ["name"] = item.Name };
                if (item.Arguments is not null) descriptor["arguments"] = item.Arguments;
                if (item.Description is not null) descriptor["description"] = item.Description;
                return Serialize(descriptor);
            }).ToArray(), _instructions, _name, _version);

        var actionName = action.GetProperty("action").GetString();
        if (actionName is "ignore" or "respond")
            return actionName == "ignore" ? null : action.GetProperty("response").Clone();
        if (!_callbacks.TryGetValue(action.GetProperty("callback_id").GetString() ?? "", out var callback))
            return _protocol.CompleteCallback(action, Serialize<object?>(null), true, "host callback is not registered", _name, _version);
        var (result, error) = await InvokeCallback(callback, action, cancellationToken).ConfigureAwait(false);
        return _protocol.CompleteCallback(action, result, error is not null, error ?? "", _name, _version);
    }

    private static async ValueTask<(JsonElement Result, string? Error)> InvokeCallback(
        Func<JsonElement, CancellationToken, ValueTask<JsonElement>> callback,
        JsonElement action,
        CancellationToken cancellationToken)
    {
        try { return (await callback(action, cancellationToken).ConfigureAwait(false), null); }
        catch (Exception error) { return (Serialize<object?>(null), error.Message); }
    }

    private static JsonElement EncodeResource(object? value, string? mimeType) =>
        value is byte[] bytes
            ? Serialize(new { bytes = bytes.Select(item => (int)item).ToArray(), mime_type = mimeType })
            : Serialize(value);

    public async Task RunStdioAsync(Stream input, Stream output, CancellationToken cancellationToken = default)
    {
        using var reader = new StreamReader(input, leaveOpen: true);
        using var writer = new StreamWriter(output, leaveOpen: true) { AutoFlush = true };
        while (await reader.ReadLineAsync(cancellationToken).ConfigureAwait(false) is { } line)
        {
            if (string.IsNullOrWhiteSpace(line)) continue;
            var parseAction = _protocol.ServerDispatchRaw(line, _name, _version);
            var parseActionName = parseAction.GetProperty("action").GetString();
            var responseValue = parseActionName == "respond" ? parseAction.GetProperty("response") : default;
            JsonElement? response;
            if (parseActionName == "respond")
            {
                response = responseValue.Clone();
            }
            else if (parseActionName == "ignore") response = null;
            else
            {
                using (var request = JsonDocument.Parse(line))
                response = await HandleRequestAsync(request.RootElement, cancellationToken).ConfigureAwait(false);
            }
            if (response.HasValue) await writer.WriteLineAsync(response.Value.GetRawText().AsMemory(), cancellationToken).ConfigureAwait(false);
        }
    }

    public Task RunStdioAsync(CancellationToken cancellationToken = default) =>
        RunStdioAsync(Console.OpenStandardInput(), Console.OpenStandardOutput(), cancellationToken);

    private static JsonElement Serialize<T>(T value) => JsonSerializer.SerializeToElement(value, IshClient.JsonDefaults.Options);
}

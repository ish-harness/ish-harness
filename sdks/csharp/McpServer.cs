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
    private readonly IReadOnlyDictionary<string, McpServerTool> _tools;
    private readonly IReadOnlyDictionary<string, McpServerResource> _resources;
    private readonly IReadOnlyDictionary<string, McpServerResourceTemplate> _templates;
    private readonly IReadOnlyDictionary<string, McpServerPrompt> _prompts;
    private readonly Func<JsonElement, JsonElement, JsonElement, CancellationToken, ValueTask<object?>>? _completion;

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
        _tools = (tools ?? []).ToDictionary(item => item.Name, StringComparer.Ordinal);
        _resources = (resources ?? []).ToDictionary(item => item.Uri, StringComparer.Ordinal);
        _templates = (resourceTemplates ?? []).ToDictionary(item => item.UriTemplate, StringComparer.Ordinal);
        _prompts = (prompts ?? []).ToDictionary(item => item.Name, StringComparer.Ordinal);
        _completion = completionHandler;
    }

    public async ValueTask<JsonElement?> HandleRequestAsync(JsonElement request, CancellationToken cancellationToken = default)
    {
        var action = _protocol.ServerDispatch(request,
            _tools.Values.Select(tool =>
            {
                var descriptor = new Dictionary<string, object?> { ["name"] = tool.Name };
                if (tool.Description is not null) descriptor["description"] = tool.Description;
                if (tool.InputSchema is JsonElement schema) descriptor["inputSchema"] = schema;
                if (tool.OutputSchema is JsonElement outputSchema) descriptor["outputSchema"] = outputSchema;
                return Serialize(descriptor);
            }).ToArray(),
            _resources.Values.Select(item => Serialize(new
            {
                uri = item.Uri,
                name = item.Name,
                description = item.Description,
                mimeType = item.MimeType,
            })).ToArray(),
            _templates.Values.Select(item => Serialize(new
            {
                uriTemplate = item.UriTemplate,
                name = item.Name,
                description = item.Description,
                mimeType = item.MimeType,
            })).ToArray(),
            _prompts.Values.Select(item => Serialize(new
            {
                name = item.Name,
                arguments = item.Arguments ?? [],
                description = item.Description,
            })).ToArray(), _instructions, _name, _version);

        var actionName = action.GetProperty("action").GetString();
        if (actionName == "ignore") return null;
        if (actionName == "respond") return action.GetProperty("response").Clone();
        var id = action.GetProperty("id");
        var modern = action.TryGetProperty("modern", out var modernValue) && modernValue.ValueKind == JsonValueKind.True;
        if (actionName == "complete")
        {
            try
            {
                var result = _completion is null
                    ? Serialize(new { completion = new { values = Array.Empty<string>() } })
                    : Serialize(await _completion(action.GetProperty("reference"), action.GetProperty("argument"),
                        action.GetProperty("context"), cancellationToken).ConfigureAwait(false));
                return _protocol.CompleteResult(id, result, "completion", modern, serverName: _name, serverVersion: _version);
            }
            catch
            {
                return _protocol.CallbackError(id, "completion");
            }
        }
        if (actionName is "read_resource" or "get_prompt")
        {
            try
            {
                if (actionName == "read_resource")
                {
                    var uri = action.GetProperty("uri").GetString() ?? "";
                    var templateUri = action.TryGetProperty("template_uri", out var templateValue) ? templateValue.GetString() : null;
                    object? value;
                    string? mimeType;
                    if (templateUri is not null && _templates.TryGetValue(templateUri, out var template))
                    {
                        value = await template.Read(action.GetProperty("arguments"), cancellationToken).ConfigureAwait(false);
                        mimeType = template.MimeType;
                    }
                    else if (_resources.TryGetValue(uri, out var resource))
                    {
                        value = await resource.Read(uri, cancellationToken).ConfigureAwait(false);
                        mimeType = resource.MimeType;
                    }
                    else throw new KeyNotFoundException("MCP resource callback was not registered.");

                    JsonElement result;
                    if (value is byte[] bytes)
                        result = Serialize(new { bytes = bytes.Select(value => (int)value).ToArray(), mime_type = mimeType });
                    else result = Serialize(value);
                    return _protocol.CompleteResult(id, result, "resource", modern, resourceUri: uri,
                        serverName: _name, serverVersion: _version);
                }

                var promptName = action.GetProperty("name").GetString() ?? "";
                if (!_prompts.TryGetValue(promptName, out var prompt)) throw new KeyNotFoundException("MCP prompt callback was not registered.");
                var promptResult = Serialize(await prompt.Handler(action.GetProperty("arguments"), cancellationToken).ConfigureAwait(false));
                return _protocol.CompleteResult(id, promptResult, "prompt", modern,
                    promptDescription: prompt.Description, serverName: _name, serverVersion: _version);
            }
            catch
            {
                return _protocol.CallbackError(id, actionName == "read_resource" ? "resource" : "prompt");
            }
        }

        var toolName = action.GetProperty("name").GetString() ?? "";
        if (!_tools.TryGetValue(toolName, out var tool))
            return _protocol.CompleteToolError(id, "unknown_tool", toolName, modern, _name, _version);
        try
        {
            var outputSchema = action.GetProperty("output_schema");
            var value = Serialize(await tool.Handler(action.GetProperty("arguments"), cancellationToken).ConfigureAwait(false));
            return _protocol.CompleteToolValue(id, value,
                outputSchema.ValueKind == JsonValueKind.Object ? outputSchema : null,
                modern: modern, serverName: _name, serverVersion: _version);
        }
        catch (Exception error)
        {
            return _protocol.CompleteToolError(id, "execution", error.Message, modern, _name, _version);
        }
    }

    public async Task RunStdioAsync(Stream input, Stream output, CancellationToken cancellationToken = default)
    {
        using var reader = new StreamReader(input, leaveOpen: true);
        using var writer = new StreamWriter(output, leaveOpen: true) { AutoFlush = true };
        while (await reader.ReadLineAsync(cancellationToken).ConfigureAwait(false) is { } line)
        {
            if (string.IsNullOrWhiteSpace(line)) continue;
            JsonElement? response;
            try
            {
                var parseAction = _protocol.ServerDispatchRaw(line, _name, _version);
                var parseError = parseAction.GetProperty("action").GetString() == "respond"
                    ? parseAction.GetProperty("response")
                    : default;
                if (parseError.ValueKind == JsonValueKind.Object &&
                    parseError.TryGetProperty("error", out var error) &&
                    error.TryGetProperty("code", out var code) && code.GetInt32() == -32700)
                {
                    response = parseError.Clone();
                }
                else
                {
                using var request = JsonDocument.Parse(line);
                response = await HandleRequestAsync(request.RootElement, cancellationToken).ConfigureAwait(false);
                }
            }
            catch (JsonException)
            {
                response = null;
            }
            if (response.HasValue) await writer.WriteLineAsync(response.Value.GetRawText().AsMemory(), cancellationToken).ConfigureAwait(false);
        }
    }

    public Task RunStdioAsync(CancellationToken cancellationToken = default) =>
        RunStdioAsync(Console.OpenStandardInput(), Console.OpenStandardOutput(), cancellationToken);

    private static JsonElement Serialize<T>(T value) => JsonSerializer.SerializeToElement(value);
}

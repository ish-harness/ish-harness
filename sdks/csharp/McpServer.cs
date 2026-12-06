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
        if (actionName == "ignore") return null;
        if (actionName == "respond") return action.GetProperty("response").Clone();
        var id = action.GetProperty("id");
        bool? modern = action.TryGetProperty("modern", out var modernValue) ? modernValue.GetBoolean() : null;
        if (actionName == "complete")
        {
            if (_completion is null) return _protocol.CallbackError(id, "completion");
            JsonElement result;
            try
            {
                result = Serialize(await _completion(action.GetProperty("reference"), action.GetProperty("argument"),
                    action.GetProperty("context"), cancellationToken).ConfigureAwait(false));
            }
            catch
            {
                return _protocol.CallbackError(id, "completion");
            }
            return CompleteCallbackResult(id, result, "completion", modern);
        }
        if (actionName is "read_resource" or "get_prompt")
        {
            if (actionName == "read_resource")
            {
                var uri = action.GetProperty("uri").GetString()!;
                var templateUri = action.TryGetProperty("template_uri", out var templateValue) ? templateValue.GetString() : null;
                object? resourceValue;
                string? mimeType;
                var template = templateUri is null ? null : _templates.FirstOrDefault(item => item.UriTemplate == templateUri);
                var resource = _resources.FirstOrDefault(item => item.Uri == uri);
                if (template is not null)
                {
                    try { resourceValue = await template.Read(action.GetProperty("arguments"), cancellationToken).ConfigureAwait(false); }
                    catch { return _protocol.CallbackError(id, "resource"); }
                    mimeType = template.MimeType;
                }
                else if (resource is not null)
                {
                    try { resourceValue = await resource.Read(uri, cancellationToken).ConfigureAwait(false); }
                    catch { return _protocol.CallbackError(id, "resource"); }
                    mimeType = resource.MimeType;
                }
                else return _protocol.CallbackError(id, "resource");

                var result = resourceValue is byte[] bytes
                    ? Serialize(new { bytes = bytes.Select(item => (int)item).ToArray(), mime_type = mimeType })
                    : Serialize(resourceValue);
                return CompleteCallbackResult(id, result, "resource", modern, resourceUri: uri);
            }
            var promptName = action.GetProperty("name").GetString()!;
            var prompt = _prompts.FirstOrDefault(item => item.Name == promptName);
            if (prompt is null) return _protocol.CallbackError(id, "prompt");
            JsonElement promptResult;
            try { promptResult = Serialize(await prompt.Handler(action.GetProperty("arguments"), cancellationToken).ConfigureAwait(false)); }
            catch { return _protocol.CallbackError(id, "prompt"); }
            return CompleteCallbackResult(id, promptResult, "prompt", modern,
                promptDescription: prompt.Description);
        }

        if (actionName != "call_tool") throw new IshException($"Rust returned unsupported MCP callback action '{actionName}'.");
        var toolName = action.GetProperty("name").GetString()!;
        var tool = _tools.FirstOrDefault(item => item.Name == toolName);
        var outputSchema = action.TryGetProperty("output_schema", out var schema) ? schema : (JsonElement?)null;
        if (tool is null)
            return _protocol.CompleteToolError(id, "unknown_tool", toolName, outputSchema, modern, _name, _version);
        JsonElement value;
        try { value = Serialize(await tool.Handler(action.GetProperty("arguments"), cancellationToken).ConfigureAwait(false)); }
        catch (Exception error)
        {
            return _protocol.CompleteToolError(id, "execution", error.Message, outputSchema, modern, _name, _version);
        }
        return _protocol.CompleteToolValue(id, value, outputSchema,
            modern: modern, serverName: _name, serverVersion: _version);
    }

    private JsonElement CompleteCallbackResult(JsonElement id, JsonElement result, string kind,
        bool? modern, string? resourceUri = null, string? promptDescription = null)
    {
        return _protocol.CompleteResult(id, result, kind, modern, resourceUri: resourceUri,
            promptDescription: promptDescription, serverName: _name, serverVersion: _version);
    }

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

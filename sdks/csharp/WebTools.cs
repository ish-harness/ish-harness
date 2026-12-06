using System.Text.Json;

namespace Ish.Harness;

/// <summary>Web-fetch helpers backed by the shared Rust runtime.</summary>
public static class WebTools
{
    public static string FetchPage(
        IshClient client,
        string url,
        int? maxChars = null,
        double? timeoutSeconds = null,
        int? maxRedirects = null,
        string? userAgent = null,
        long? maxResponseBytes = null)
    {
        ArgumentNullException.ThrowIfNull(client);
        var payload = new Dictionary<string, object?> { ["url"] = url };
        if (maxChars.HasValue) payload["max_chars"] = maxChars.Value;
        if (timeoutSeconds is not null) payload["timeout_seconds"] = timeoutSeconds.Value;
        if (maxRedirects is not null) payload["max_redirects"] = maxRedirects.Value;
        if (userAgent is not null) payload["user_agent"] = userAgent;
        if (maxResponseBytes is not null) payload["max_response_bytes"] = maxResponseBytes.Value;
        return client.Call("web.fetch_page", payload)
            .GetProperty("output").GetString()!;
    }

    /// <summary>Returns Rust-generated web tools for an agent request.</summary>
    public static IReadOnlyList<AgentTool> AgentTools(IshClient client)
    {
        ArgumentNullException.ThrowIfNull(client);
        var result = client.Call("web.tools", new { });
        var options = new JsonSerializerOptions
        {
            PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
            PropertyNameCaseInsensitive = true,
        };
        var tools = new List<AgentTool>();
        foreach (var descriptor in result.GetProperty("tools").EnumerateArray())
        {
            var tool = JsonSerializer.Deserialize<AgentTool>(descriptor.GetRawText(), options)
                ?? throw new IshException("Rust returned an empty web tool descriptor.");
            tools.Add(tool);
        }
        return tools;
    }
}

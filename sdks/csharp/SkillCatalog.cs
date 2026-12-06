using System.Text.Json;

namespace Ish.Harness;

public sealed record SkillLoadResult(IReadOnlyList<string> Loaded, IReadOnlyList<(string Path, string Message)> Diagnostics);
public sealed record SkillActivationTransition(IReadOnlyList<string> ActiveSkills, IReadOnlyList<string> Evicted);
public sealed record SkillActivation(string Name, string Description, string Content,
    IReadOnlyList<string> ActiveSkills, IReadOnlyList<string> Evicted);

/// <summary>Skill catalog backed by the shared Rust skill operations.</summary>
public sealed class SkillCatalog : IDisposable
{
    private readonly IshClient _client;
    private readonly string _handle;
    private bool _disposed;

    public SkillCatalog(IshClient client)
    {
        _client = client ?? throw new ArgumentNullException(nameof(client));
        _handle = _client.Call("skills.create").GetProperty("handle").GetString()
            ?? throw new IshException("Rust did not return a skill catalog handle.");
    }

    public void Register(string name, string description, string content)
    {
        _client.Call("skills.register", new { handle = _handle, name, description, content });
    }

    public SkillLoadResult AddSearchPath(string path)
    {
        var result = _client.Call("skills.add_search_path", new { handle = _handle, path });
        var loaded = result.GetProperty("loaded").EnumerateArray()
            .Select(item => item.GetString()!).ToArray();
        var diagnostics = result.GetProperty("diagnostics").EnumerateArray()
            .Select(item => (item[0].GetString()!, item[1].GetString()!)).ToArray();
        return new SkillLoadResult(loaded, diagnostics);
    }

    public bool Remove(string name)
    {
        return _client.Call("skills.remove", new { handle = _handle, name }).GetProperty("removed").GetBoolean();
    }

    public string? Get(string name)
    {
        var result = _client.Call("skills.get", new { handle = _handle, name });
        return result.GetProperty("content").ValueKind is JsonValueKind.Null or JsonValueKind.Undefined
            ? null
            : result.GetProperty("content").GetString();
    }

    public IReadOnlyList<(string Name, string Description)> List()
    {
        return _client.Call("skills.list", new { handle = _handle }).GetProperty("skills")
            .EnumerateArray()
            .Select(item => (item[0].GetString()!, item[1].GetString()!))
            .ToArray();
    }

    public IReadOnlyList<string> Search(string query, int? limit = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["query"] = query };
        if (limit.HasValue) request["limit"] = limit.Value;
        return _client.Call("skills.search", request)
            .GetProperty("skills").EnumerateArray().Select(item => item.GetString()!).ToArray();
    }

    public string GetCatalogPrompt(int? maxItems = null, string? catalogFormat = null)
    {
        var payload = new Dictionary<string, object?> { ["handle"] = _handle };
        if (maxItems is not null) payload["max_items"] = maxItems.Value;
        if (catalogFormat is not null) payload["catalog_format"] = catalogFormat;
        return _client.Call("skills.prompt", payload)
            .GetProperty("prompt").GetString()!;
    }

    /// <summary>Creates Rust-owned skill search/read tools for an AgentRunRequest.</summary>
    public IReadOnlyList<AgentTool> AgentTools(int? maxActive = null)
    {
        var payload = new Dictionary<string, object?> { ["handle"] = _handle };
        if (maxActive.HasValue) payload["max_active"] = maxActive.Value;
        var descriptors = _client.Call("skills.agent_tools", payload).GetProperty("tools");
        return JsonSerializer.Deserialize<AgentTool[]>(descriptors.GetRawText(), IshClient.JsonDefaults.Options)
            ?? throw new IshException("Rust returned an invalid skill tool catalog.");
    }

    /// <summary>Activates a skill in the Rust catalog and returns its instructions and LRU transition.</summary>
    public SkillActivation ActivateCurrent(string name, int? maxActive = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["name"] = name };
        if (maxActive.HasValue) request["max_active"] = maxActive.Value;
        var result = _client.Call("skills.activate", request);
        return new SkillActivation(
            result.GetProperty("name").GetString()!,
            result.GetProperty("description").GetString()!,
            result.GetProperty("content").GetString()!,
            result.GetProperty("active_skills").EnumerateArray().Select(item => item.GetString()!).ToArray(),
            result.GetProperty("evicted").EnumerateArray().Select(item => item.GetString()!).ToArray());
    }

    public IReadOnlyList<string> ActiveSkills()
    {
        return _client.Call("skills.active", new { handle = _handle }).GetProperty("active_skills")
            .EnumerateArray().Select(item => item.GetString()!).ToArray();
    }

    public IReadOnlyList<string> DeactivateCurrent(string name)
    {
        return _client.Call("skills.deactivate", new { handle = _handle, name }).GetProperty("active_skills")
            .EnumerateArray().Select(item => item.GetString()!).ToArray();
    }

    /// <summary>Uses Rust to update active-skill recency and apply an optional capacity.</summary>
    public SkillActivationTransition ActivationTransition(IReadOnlyList<string> activeSkills,
        string skillName, int? maxActive = null, string? action = null)
    {
        var request = new Dictionary<string, object?>
        {
            ["active_skills"] = activeSkills,
            ["skill_name"] = skillName,
        };
        if (action is not null) request["action"] = action;
        if (maxActive.HasValue) request["max_active"] = maxActive.Value;
        var result = _client.Call("skills.activation.transition", request);
        return new SkillActivationTransition(
            result.GetProperty("active_skills").EnumerateArray().Select(item => item.GetString()!).ToArray(),
            result.GetProperty("evicted").EnumerateArray().Select(item => item.GetString()!).ToArray());
    }

    /// <summary>Resolves a skill and applies the shared Rust activation/capacity transition.</summary>
    public SkillActivation Activate(string name, IReadOnlyList<string> activeSkills, int? maxActive = null)
    {
        var request = new Dictionary<string, object?> { ["handle"] = _handle, ["name"] = name, ["active_skills"] = activeSkills };
        if (maxActive.HasValue) request["max_active"] = maxActive.Value;
        var result = _client.Call("skills.activate_stateless", request);
        return new SkillActivation(name, result.GetProperty("description").GetString()!,
            result.GetProperty("content").GetString()!,
            result.GetProperty("active_skills").EnumerateArray().Select(item => item.GetString()!).ToArray(),
            result.GetProperty("evicted").EnumerateArray().Select(item => item.GetString()!).ToArray());
    }
    public JsonElement FormatActivation(string name, string content, bool? includeContent = null,
        IReadOnlyList<string>? tools = null, IReadOnlyList<string>? subagents = null, bool? memory = null)
    {
        var request = new Dictionary<string, object?> { ["name"] = name, ["content"] = content };
        if (includeContent.HasValue) request["include_content"] = includeContent.Value;
        if (tools is not null) request["tools"] = tools;
        if (subagents is not null) request["subagents"] = subagents;
        if (memory.HasValue) request["memory"] = memory.Value;
        return _client.Call("skills.activation.format", request);
    }

    public IReadOnlyList<string> ListFiles(string skillDirectory, string? subdirectory = null)
    {
        var request = new Dictionary<string, object?> { ["skill_dir"] = skillDirectory };
        if (subdirectory is not null) request["subdir"] = subdirectory;
        return _client.Call("skills.list_files", request)
            .GetProperty("files").EnumerateArray().Select(item => item.GetString()!).ToArray();
    }

    public string ReadReference(string skillDirectory, string skillName, string relativePath)
    {
        return _client.Call("skills.read_reference", new
        {
            skill_dir = skillDirectory,
            skill_name = skillName,
            relative_path = relativePath
        }).GetProperty("content").GetString()!;
    }

    public (JsonElement Frontmatter, string Body) ParseMarkdown(string content)
    {
        var result = _client.Call("skills.parse_markdown", new { content });
        return (result.GetProperty("frontmatter").Clone(), result.GetProperty("body").GetString()!);
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

}

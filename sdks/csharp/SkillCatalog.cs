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
        EnsureOpen();
        _client.Call("skills.register", new { handle = _handle, name, description, content });
    }

    public SkillLoadResult AddSearchPath(string path)
    {
        EnsureOpen();
        var result = _client.Call("skills.add_search_path", new { handle = _handle, path });
        var loaded = result.GetProperty("loaded").EnumerateArray()
            .Select(item => item.GetString() ?? "").ToArray();
        var diagnostics = result.GetProperty("diagnostics").EnumerateArray()
            .Select(item => (item[0].GetString() ?? "", item[1].GetString() ?? "")).ToArray();
        return new SkillLoadResult(loaded, diagnostics);
    }

    public bool Remove(string name)
    {
        EnsureOpen();
        return _client.Call("skills.remove", new { handle = _handle, name }).GetProperty("removed").GetBoolean();
    }

    public string? Get(string name)
    {
        EnsureOpen();
        var result = _client.Call("skills.get", new { handle = _handle, name });
        return result.GetProperty("content").ValueKind is JsonValueKind.Null or JsonValueKind.Undefined
            ? null
            : result.GetProperty("content").GetString();
    }

    public IReadOnlyList<(string Name, string Description)> List()
    {
        EnsureOpen();
        return _client.Call("skills.list", new { handle = _handle }).GetProperty("skills")
            .EnumerateArray()
            .Select(item => (item[0].GetString() ?? "", item[1].GetString() ?? ""))
            .ToArray();
    }

    public IReadOnlyList<string> Search(string query, int limit = 10)
    {
        EnsureOpen();
        return _client.Call("skills.search", new { handle = _handle, query, limit })
            .GetProperty("skills").EnumerateArray().Select(item => item.GetString() ?? "").ToArray();
    }

    public string GetCatalogPrompt(int? maxItems = null, string? catalogFormat = null)
    {
        EnsureOpen();
        var payload = new Dictionary<string, object?> { ["handle"] = _handle };
        if (maxItems is not null) payload["max_items"] = maxItems.Value;
        if (catalogFormat is not null) payload["catalog_format"] = catalogFormat;
        return _client.Call("skills.prompt", payload)
            .GetProperty("prompt").GetString() ?? "";
    }

    /// <summary>Creates Rust-owned skill search/read tools for an AgentRunRequest.</summary>
    public IReadOnlyList<AgentTool> AgentTools(int? maxActive = null)
    {
        EnsureOpen();
        var descriptors = _client.Call("skills.agent_tools", new { handle = _handle, max_active = maxActive }).GetProperty("tools");
        return JsonSerializer.Deserialize<AgentTool[]>(descriptors.GetRawText(), IshClient.JsonDefaults.Options)
            ?? throw new IshException("Rust returned an invalid skill tool catalog.");
    }

    /// <summary>Attach the shared catalog prompt, native skill tools, and activation handle to a run.</summary>
    public AgentRunRequest AttachToAgent(AgentRunRequest request, int? maxActive = null)
    {
        EnsureOpen();
        ArgumentNullException.ThrowIfNull(request);
        var prompt = GetCatalogPrompt();
        var systemPrompt = request.SystemPrompt ?? string.Empty;
        systemPrompt = _client.Call("skills.attach_prompt", new { prompt = systemPrompt, catalog_prompt = prompt })
            .GetProperty("prompt").GetString() ?? "";
        return request with
        {
            SkillCatalogHandle = _handle,
            SystemPrompt = systemPrompt,
            Tools = [.. (request.Tools ?? []), .. AgentTools(maxActive)],
        };
    }

    /// <summary>Bind a Rust or host callback tool to this catalog's activation state.</summary>
    public AgentTool BindTool(AgentTool tool, string skillName)
    {
        EnsureOpen();
        ArgumentNullException.ThrowIfNull(tool);
        ArgumentException.ThrowIfNullOrWhiteSpace(skillName);
        if (Get(skillName) is null) throw new KeyNotFoundException($"Skill '{skillName}' not found.");
        return tool with { RequiresSkill = skillName, SkillCatalogHandle = _handle };
    }

    /// <summary>Activates a skill in the Rust catalog and returns its instructions and LRU transition.</summary>
    public SkillActivation ActivateCurrent(string name, int? maxActive = null)
    {
        EnsureOpen();
        var result = _client.Call("skills.activate", new { handle = _handle, name, max_active = maxActive });
        return new SkillActivation(
            result.GetProperty("name").GetString() ?? "",
            result.GetProperty("description").GetString() ?? "",
            result.GetProperty("content").GetString() ?? "",
            result.GetProperty("active_skills").EnumerateArray().Select(item => item.GetString() ?? "").ToArray(),
            result.GetProperty("evicted").EnumerateArray().Select(item => item.GetString() ?? "").ToArray());
    }

    public IReadOnlyList<string> ActiveSkills()
    {
        EnsureOpen();
        return _client.Call("skills.active", new { handle = _handle }).GetProperty("active_skills")
            .EnumerateArray().Select(item => item.GetString() ?? "").ToArray();
    }

    public IReadOnlyList<string> DeactivateCurrent(string name)
    {
        EnsureOpen();
        return _client.Call("skills.deactivate", new { handle = _handle, name }).GetProperty("active_skills")
            .EnumerateArray().Select(item => item.GetString() ?? "").ToArray();
    }

    /// <summary>Uses Rust to update active-skill recency and apply an optional capacity.</summary>
    public SkillActivationTransition ActivationTransition(IReadOnlyList<string> activeSkills,
        string skillName, int? maxActive = null, string action = "activate")
    {
        EnsureOpen();
        var result = _client.Call("skills.activation.transition", new
        {
            action,
            active_skills = activeSkills,
            skill_name = skillName,
            max_active = maxActive,
        });
        return new SkillActivationTransition(
            result.GetProperty("active_skills").EnumerateArray().Select(item => item.GetString() ?? "").ToArray(),
            result.GetProperty("evicted").EnumerateArray().Select(item => item.GetString() ?? "").ToArray());
    }

    /// <summary>Resolves a skill and applies the shared Rust activation/capacity transition.</summary>
    public SkillActivation Activate(string name, IReadOnlyList<string> activeSkills, int? maxActive = null)
    {
        EnsureOpen();
        var result = _client.Call("skills.activate_stateless", new { handle = _handle, name, active_skills = activeSkills, max_active = maxActive });
        return new SkillActivation(name, result.GetProperty("description").GetString() ?? "",
            result.GetProperty("content").GetString() ?? "",
            result.GetProperty("active_skills").EnumerateArray().Select(item => item.GetString() ?? "").ToArray(),
            result.GetProperty("evicted").EnumerateArray().Select(item => item.GetString() ?? "").ToArray());
    }
    public JsonElement FormatActivation(string name, string content, bool includeContent = true,
        IReadOnlyList<string>? tools = null, IReadOnlyList<string>? subagents = null, bool memory = false)
    {
        EnsureOpen();
        return _client.Call("skills.activation.format", new { name, content, include_content = includeContent, tools = tools ?? [], subagents = subagents ?? [], memory });
    }

    public IReadOnlyList<string> ListFiles(string skillDirectory, string subdirectory = "references")
    {
        EnsureOpen();
        return _client.Call("skills.list_files", new { skill_dir = skillDirectory, subdir = subdirectory })
            .GetProperty("files").EnumerateArray().Select(item => item.GetString() ?? "").ToArray();
    }

    public string ReadReference(string skillDirectory, string skillName, string relativePath)
    {
        EnsureOpen();
        return _client.Call("skills.read_reference", new
        {
            skill_dir = skillDirectory,
            skill_name = skillName,
            relative_path = relativePath
        }).GetProperty("content").GetString() ?? "";
    }

    public (JsonElement Frontmatter, string Body) ParseMarkdown(string content)
    {
        EnsureOpen();
        var result = _client.Call("skills.parse_markdown", new { content });
        return (result.GetProperty("frontmatter").Clone(), result.GetProperty("body").GetString() ?? "");
    }

    public void Dispose()
    {
        if (_disposed) return;
        _client.Call("handle.close", new { handle = _handle });
        _disposed = true;
    }

    private void EnsureOpen() => ObjectDisposedException.ThrowIf(_disposed, this);

}

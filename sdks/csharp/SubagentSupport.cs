using System.Text.Json;

namespace Ish.Harness;

/// <summary>Shared Rust-backed task schema, normalization, and context scoping for subagent adapters.</summary>
public sealed class SubagentSupport
{
    private readonly IshClient _client;

    public SubagentSupport(IshClient client) => _client = client ?? throw new ArgumentNullException(nameof(client));

    public JsonElement TaskSchema(IReadOnlyDictionary<string, string> subagents) =>
        _client.Call("subagent.task.schema", new { subagents }).GetProperty("parameters").Clone();

    public JsonElement NormalizeTask(JsonElement arguments) =>
        _client.Call("subagent.task.normalize", new { arguments });

    public JsonElement CheckRecursion(string targetAgent, long depth, IEnumerable<string> chain, long maxDepth) =>
        _client.Call("subagent.guard.check", new
        {
            target_agent = targetAgent,
            depth,
            chain = chain.ToArray(),
            max_depth = maxDepth
        });

    public SubagentTaskPreparation PrepareTask(string prompt, IEnumerable<KeyValuePair<string, string>> sourceData,
        bool? passByReference = null, string? subagentInstructions = null)
    {
        var data = sourceData.Select(item => new { key = item.Key, value = item.Value }).ToArray();
        var request = new Dictionary<string, object?> { ["prompt"] = prompt, ["source_data"] = data };
        if (passByReference.HasValue) request["pass_by_reference"] = passByReference.Value;
        if (subagentInstructions is not null) request["subagent_instructions"] = subagentInstructions;
        var result = _client.Call("subagent.task.prepare", request);
        return new SubagentTaskPreparation(
            result.GetProperty("prompt").GetString()!,
            result.GetProperty("source_data").Clone(),
            result.GetProperty("context_keys").EnumerateArray().Select(key => key.GetString()!).ToArray());
    }

}

public sealed record SubagentTaskPreparation(string Prompt, JsonElement SourceData, IReadOnlyList<string> ContextKeys);

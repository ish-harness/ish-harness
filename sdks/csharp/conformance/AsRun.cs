#nullable enable
using System.Text.Json;
using System.Text.Json.Nodes;

namespace Ish.Harness.Conformance;

/// <summary>An `agent.run` step goes the way Python's runner sends it. Python's Agent takes the options it has, whatever their values,
/// and every other payload is written to Rust itself; a typed SDK takes an option only when its value has the member's type. On the
/// wire the two are one, so a payload that is not surely held by the typed request is written as it is.</summary>
internal static class AsRun
{
    private static readonly Lazy<JsonNode> Types = new(() => JsonNode.Parse(File.ReadAllText(Path.Combine(
        Path.GetDirectoryName(Path.GetFullPath(Environment.GetEnvironmentVariable("ISH_CONFORMANCE_FILLED_MEMBERS")!))!,
        "..", "generator", "describe", "api.json")))!["types"]!);

    /// <summary>The type of the member Python's Agent takes as the run option of this wire key.</summary>
    private static JsonNode? Option(string key) =>
        key is "tools" or "workflows" or "host_subagents" or "host_persistence" or "user_prompt" ? null
        : Types.Value["AgentRunRequest"]!["fields"]!.AsArray().FirstOrDefault(field => Js.Str(field!["key"]) == key)?["type"];

    /// <summary>Python's truth of a JSON value.</summary>
    public static bool Truthy(JsonNode? value) => value switch
    {
        null => false,
        JsonObject members => members.Count > 0,
        JsonArray items => items.Count > 0,
        _ => value.GetValueKind() switch
        {
            JsonValueKind.False => false,
            JsonValueKind.String => value.GetValue<string>().Length > 0,
            JsonValueKind.Number => double.Parse(value.ToJsonString(), System.Globalization.CultureInfo.InvariantCulture) != 0,
            _ => true,
        },
    };

    /// <summary>Whether Python's Agent takes the run: the prompt is text, every other member is an option, and there is no descriptor.</summary>
    public static bool Expressible(JsonObject payload) => payload.All(member => member.Key switch
    {
        "user_prompt" => Js.Str(member.Value) is not null,
        "tools" or "workflows" => !Truthy(member.Value),
        _ => Option(member.Key) is not null,
    });

    /// <summary>The members of an expressible run that are set: Python's Agent leaves a null option unset.</summary>
    public static JsonObject Members(JsonObject payload) => new(payload
        .Where(member => member.Value is not null && member.Key is not ("tools" or "workflows"))
        .Select(member => KeyValuePair.Create(member.Key, member.Value?.DeepClone())));

    /// <summary>Whether the typed request surely holds the payload.</summary>
    public static bool Held(JsonNode? sent) => sent is JsonObject payload && Expressible(payload)
        && Members(payload).All(member => member.Key == "user_prompt" || Fits(Option(member.Key)!, member.Value!));

    private static bool Fits(JsonNode kind, JsonNode? value)
    {
        if (value is null) return Js.Str(kind["k"]) == "json";
        var is_ = value.GetValueKind();
        // A typed SDK may leave an empty text or list out.
        if (value is JsonArray { Count: 0 } || Js.Str(value) == "") return false;
        return Js.Str(kind["k"]) switch
        {
            "json" => true,
            "string" or "class" => is_ == JsonValueKind.String,
            "boolean" => is_ is JsonValueKind.True or JsonValueKind.False,
            "integer" => is_ == JsonValueKind.Number && ulong.TryParse(value.ToJsonString(), out _),
            "number" => is_ == JsonValueKind.Number,
            "json_object" => value is JsonObject,
            "list" => value is JsonArray items && items.All(item => Fits(kind["of"]!, item)),
            "map" => value is JsonObject members && members.All(member => Fits(kind["of"]!, member.Value)),
            "type" => FitsType(Js.Str(kind["name"])!, value),
            _ => false,
        };
    }

    private static bool FitsType(string name, JsonNode value)
    {
        var described = Types.Value[name]!;
        if (Js.Str(value) is { } text)
            return described["string_shorthand"] is not null || (described["values"] as JsonArray ?? new JsonArray()).Any(one => Js.Str(one!["value"]) == text);
        if (value is not JsonObject members) return false;
        switch (Js.Str(described["kind"]))
        {
            case "union":
                var variant = described["variants"]!.AsArray().Select(Js.Str).FirstOrDefault(candidate =>
                    described["guards"]?[candidate!] is JsonObject guard && guard.Count > 0
                    && guard.All(tag => tag.Value!.AsArray().Any(wanted => Js.Str(wanted) == Js.Str(members[tag.Key]))));
                return variant is not null && FitsType(variant, value);
            case "struct":
                var known = 0;
                foreach (var field in described["fields"]!.AsArray())
                {
                    if (!members.TryGetPropertyValue(Js.Str(field!["key"])!, out var member))
                    {
                        if (field["required"]?.GetValue<bool>() == true) return false;
                    }
                    else if (member is null || !Fits(field["type"]!, member)) return false;
                    else known++;
                }
                return known == members.Count;
            default:
                return false;
        }
    }

    /// <summary>What Python's runner makes primitives of: the members of `payload.get(name) or []`, which of a text are its
    /// characters and of an object its names; Python cannot walk a number or `true`, and its runner stops there.</summary>
    public static IEnumerable<JsonNode?> Descriptors(JsonNode? held)
    {
        if (!Truthy(held)) return [];
        return held switch
        {
            JsonArray items => items,
            JsonObject members => members.Select(member => (JsonNode?)JsonValue.Create(member.Key)),
            _ => Js.Str(held) is { } text ? text.EnumerateRunes().Select(one => (JsonNode?)JsonValue.Create(one.ToString()))
                : throw new InvalidOperationException("the descriptors of a run are no list"),
        };
    }
}

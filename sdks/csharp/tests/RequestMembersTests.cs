using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>Every member of every operation's request type, filled, is what the SDK's codec writes: no conformance step would see one
/// lost.</summary>
public static class RequestMembersTests
{
    [Test]
    public static void EveryRequestTypeKeepsEveryMember()
    {
        var api = JsonNode.Parse(File.ReadAllText(DescriptionFile()))!;
        var types = api["types"]!.AsObject();
        var sdk = typeof(A2aClearRequest).Assembly.GetTypes().ToLookup(type => type.Name);
        var decode = typeof(Codec).GetMethod("Decode", BindingFlags.NonPublic | BindingFlags.Static)!;
        var problems = new List<string>();
        foreach (var method in api["operation_methods"]!.AsArray())
        foreach (var empty in new[] { false, true })
        {
            if ((string?)method!["request"] is not { } name) continue;
            var given = Fill(types, types[name]!, 0, empty);
            try
            {
                var request = decode.MakeGenericMethod(sdk[name].Single()).Invoke(null, [JsonSerializer.SerializeToElement(given)]);
                Lost(given, JsonNode.Parse(Codec.ToElement(request).GetRawText()), name, problems);
            }
            catch (Exception error)
            {
                problems.Add($"{name}: {(error.InnerException ?? error).Message} for {given.ToJsonString()}");
            }
        }
        Check.That(problems.Count == 0, string.Join("\n", problems));
    }

    private static string DescriptionFile()
    {
        for (var folder = new DirectoryInfo(AppContext.BaseDirectory); folder is not null; folder = folder.Parent)
            if (Path.Combine(folder.FullName, "generator", "describe", "api.json") is var file && File.Exists(file)) return file;
        throw new FileNotFoundException("sdks/generator/describe/api.json");
    }

    // every member a caller writes; below three levels only the required ones, so that a type holding itself ends
    // with `empties`, a member whose empty value is a value holds it
    private static JsonObject Fill(JsonObject types, JsonNode described, int depth, bool empties)
    {
        var filled = new JsonObject();
        foreach (var member in described["fields"]!.AsArray())
        {
            if ((string?)member!["key"] is not { } key || (string?)member["render"] == "filled") continue;
            if (depth > 2 && member["required"]?.GetValue<bool>() != true) continue;
            if (member["const"] is { } constant) filled[key] = constant.DeepClone();
            else if (empties && member["empty_is_a_value"]?.GetValue<bool>() == true && Empty((string)member["type"]!["k"]!) is { } value) filled[key] = value;
            else if (!Held(member["type"]!)) filled[key] = Sample(types, member["type"]!, depth, empties);
        }
        return filled;
    }

    // an object of the SDK or a callback: no JSON holds it
    private static bool Held(JsonNode kind) => (string?)kind["k"] is "cancellation" or "class" || kind["of"] is { } of && Held(of);

    private static JsonNode? Empty(string kind) => kind switch
    {
        "string" => "",
        "integer" or "number" => 0,
        "boolean" => false,
        "list" => new JsonArray(),
        "map" or "json_object" => new JsonObject(),
        _ => null,
    };

    private static JsonNode Sample(JsonObject types, JsonNode kind, int depth, bool empties)
    {
        switch ((string)kind["k"]!)
        {
            case "string": return "x";
            case "integer": return 1;
            case "number": return 1.5;
            case "boolean": return true;
            case "bytes": return "YWI=";
            case "list": return depth > 3 ? new JsonArray() : new JsonArray(Sample(types, kind["of"]!, depth, empties));
            case "map": return new JsonObject { ["k"] = Sample(types, kind["of"]!, depth, empties) };
            case "type":
                var described = types[(string)kind["name"]!]!;
                if ((string?)described["kind"] == "enum") return described["values"]![0]!["value"]!.DeepClone();
                if ((string?)described["kind"] == "union") described = types[(string)described["variants"]![0]!]!;
                return Fill(types, described, depth + 1, empties);
            default: return new JsonObject { ["k"] = 1 };
        }
    }

    // the members of `given` that `sent` does not have, and the plain values it changed
    private static void Lost(JsonNode? given, JsonNode? sent, string at, List<string> problems)
    {
        if (given is JsonObject members)
        {
            foreach (var (key, value) in members)
                if (sent is JsonObject held && held.ContainsKey(key)) Lost(value, held[key], $"{at}.{key}", problems);
                else problems.Add($"{at}.{key} is lost");
        }
        else if (given is JsonArray entries)
        {
            if (sent is not JsonArray list || list.Count != entries.Count) problems.Add($"{at} is lost");
            else for (var index = 0; index < entries.Count; index++) Lost(entries[index], list[index], at, problems);
        }
        else if (!JsonNode.DeepEquals(given, sent)) problems.Add($"{at} = {sent?.ToJsonString() ?? "null"}");
    }
}

using System.Collections;
using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>Every declared member of every operation's response type, filled, is read back by a public property: a type that cannot show a
/// member Rust sends is found here. The values are written by sdks/generator/targets/member_samples.py.</summary>
public static class ResponseMembersTests
{
    [Test]
    public static void EveryResponseTypeShowsEveryMember()
    {
        var sdks = Sdks();
        var types = JsonNode.Parse(File.ReadAllText(Path.Combine(sdks, "generator", "describe", "api.json")))!["types"]!.AsObject();
        var samples = JsonNode.Parse(File.ReadAllText(Path.Combine(sdks, "conformance", "member_samples", "responses.json")))!.AsArray();
        var sdk = typeof(A2aClearResponse).Assembly.GetTypes().Where(type => type.IsPublic).ToLookup(type => type.Name);
        var decode = typeof(Codec).GetMethod("Decode", BindingFlags.NonPublic | BindingFlags.Static)!;
        var problems = new List<string>();
        foreach (var sample in samples)
        {
            var name = (string)sample!["type"]!;
            try
            {
                var response = decode.MakeGenericMethod(sdk[name].Single()).Invoke(null, [JsonSerializer.SerializeToElement(sample["value"])]);
                Read(types, name, sample["value"], response, name, problems);
            }
            catch (Exception error)
            {
                problems.Add($"{name}: {(error.InnerException ?? error).Message}");
            }
        }
        Check.That(samples.Count > 400 && problems.Count == 0, string.Join("\n", problems.Take(60)));
    }

    private static string Sdks()
    {
        for (var folder = new DirectoryInfo(AppContext.BaseDirectory); folder is not null; folder = folder.Parent)
            if (File.Exists(Path.Combine(folder.FullName, "generator", "describe", "api.json"))) return folder.FullName;
        throw new FileNotFoundException("sdks/generator/describe/api.json");
    }

    // what a caller reads from `got` for the sample `want` of the described type `kind` (empty: no described type)
    private static void Read(JsonObject types, string kind, JsonNode? want, object? got, string at, List<string> problems)
    {
        if (got is null)
        {
            problems.Add($"{at} is not set");
            return;
        }
        var described = types[kind];
        if ((string?)described?["kind"] == "union") described = types[(string)described!["variants"]![0]!];
        // a map of a described type before the type itself: `kind` is then what its values are
        if (want is JsonObject entries && got is IDictionary map && map.Count == entries.Count)
        {
            foreach (var (key, value) in entries) Read(types, kind, value, map[key], $"{at}.{key}", problems);
        }
        else if (want is JsonObject members && got is not IDictionary && described?["fields"] is JsonArray fields)
        {
            var properties = got.GetType().GetProperties(BindingFlags.Public | BindingFlags.Instance)
                .Where(property => property.GetCustomAttribute<JsonPropertyNameAttribute>() is not null)
                .ToDictionary(property => property.GetCustomAttribute<JsonPropertyNameAttribute>()!.Name);
            foreach (var (key, value) in members)
            {
                var field = fields.First(item => (string?)item!["key"] == key)!;
                if (field["shown"]?.GetValue<bool>() == false) continue; // the SDK's class holds it; no caller reads it
                var of = (string?)field["type"]!["name"] ?? (string?)field["type"]!["of"]?["name"] ?? "";
                if (properties.TryGetValue(key, out var property)) Read(types, of, value, property.GetValue(got), $"{at}.{key}", problems);
                else problems.Add($"{at}.{key} has no public property");
            }
        }
        else if (want is JsonArray list && got is not byte[] && got is IEnumerable held && held.Cast<object?>().ToList() is var items && items.Count == list.Count)
        {
            for (var index = 0; index < items.Count; index++) Read(types, kind, list[index], items[index], at, problems);
        }
        else
        {
            var written = JsonNode.Parse(Codec.ToElement(got).GetRawText());
            if (!JsonNode.DeepEquals(want, written)) problems.Add($"{at} reads {written?.ToJsonString()} for {want?.ToJsonString()}");
        }
    }
}

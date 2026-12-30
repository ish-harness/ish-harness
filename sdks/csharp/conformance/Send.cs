#nullable enable
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Reflection;
using System.Text.Json.Serialization;
using Ish.Harness;
using Ish.Harness.Errors;

namespace Ish.Harness.Conformance;

/// <summary>The typed send of one operation, as every runner has it: the payload becomes the SDK's request type, that request goes to Rust,
/// and Rust's answer is decoded as the SDK's response type. Whether a step may send its payload as written is decided before anything
/// is sent, from building the request alone (<see cref="Unholdable"/>). A request that loses a member its type declares, and an answer
/// the response type cannot read, fail the run: no expected error answers for them.</summary>
internal static class Send
{
    /// <param name="refused">The step wants an error from Rust.</param>
    public static JsonElement Typed<TRequest, TResponse>(string operation, JsonElement payload, Cancellation? cancel, bool refused)
    {
        var sent = Build<TRequest>(operation, payload, refused);
        // What the generated operation does with its request. The request type has no member for those the SDK fills (its classes
        // write them below the type), so where the payload has one, the typed JSON with it added is what is sent.
        var data = Runtime.NativeCall(operation, sent, cancel);
        _ = Answered<TResponse>(operation, data);
        return data;
    }

    /// <summary>The JSON of the SDK's request of a payload; a payload it cannot hold is <see cref="Unholdable"/>.</summary>
    private static string Build<TRequest>(string operation, JsonElement payload, bool refused)
    {
        try
        {
            var request = Request<TRequest>(payload);
            var sent = Js.FromEl(Codec.ToElement(request));
            var found = new Comparison(operation, refused);
            found.Whole(RequestKind(operation), Js.FromEl(payload), sent, "");
            if (found.AsWritten is { } unheld) throw new Unholdable($"the typed request of {operation} does not hold `{unheld}` as the payload has it");
            return found.Filled ? Codec.Encode(sent) : Codec.Encode(request);
        }
        catch (IshException error) when (error.Code == "decode_failed" && error is not Unholdable)
        {
            throw new Unholdable(error.Message);
        }
    }

    /// <summary>Rust's answer as the SDK's response type reads it. One it cannot read fails the run.</summary>
    public static T Answered<T>(string operation, JsonElement data)
    {
        try
        {
            return Codec.Decode<T>(data);
        }
        catch (IshException error)
        {
            throw new InvalidOperationException($"the response type of {operation} cannot read the answer: {error.Message}", error);
        }
    }

    /// <summary>The three outcomes a step depends on, checked at every start of the runner.</summary>
    public static void SelfCheck()
    {
        static void Throws<TError>(string what, Action act) where TError : Exception
        {
            try { act(); }
            catch (TError) { return; }
            throw new InvalidOperationException($"the typed send: {what}");
        }
        static JsonElement Json(string text) => JsonDocument.Parse(text).RootElement.Clone();
        Throws<Unholdable>("a payload the request cannot hold is not unholdable", () => Build<Ish.Harness.Types.AbiValidateRequest>("abi.validate", Json("""{"no_such_member":1}"""), false));
        Throws<Unholdable>("a run request that cannot be built is not unholdable", () => AgentRun.Run(Js.Obj(("user_prompt", "x"), ("memory_handle", true)), new AgentHandlers(), null, false));
        Throws<InvalidOperationException>("a lost member does not fail the run", () => new Comparison("abi.validate", true).Whole("AbiValidateRequest", Js.FromEl(Json("""{"operation":"x"}""")), new JsonObject(), ""));
        Throws<InvalidOperationException>("an unreadable answer does not fail the run", () => Answered<int>("abi.schema", Json("{}")));
    }

    /// <summary>The SDK's request of a payload. A member that holds an SDK object takes the object, which JSON cannot name: the runner
    /// gives it an object over the payload's handle id, which it does not own.</summary>
    private static TRequest Request<TRequest>(JsonElement payload)
    {
        if (payload.ValueKind != JsonValueKind.Object) return Codec.Decode<TRequest>(payload);
        var rest = (JsonObject)Js.FromEl(payload)!;
        var held = new List<(PropertyInfo Property, object Value)>();
        foreach (var property in typeof(TRequest).GetProperties(BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance))
        {
            if (property.GetCustomAttribute<JsonPropertyNameAttribute>()?.Name is not { } key || !rest.TryGetPropertyValue(key, out var given)) continue;
            var type = property.PropertyType;
            if (Borrower(type) is { } one && Js.Str(given) is { } id) held.Add((property, Borrowed(one, id)));
            else if (type.IsGenericType && type.GetGenericArguments() is [var item] && Borrower(item) is { } many && given is JsonArray ids && ids.All(value => Js.Str(value) is not null))
            {
                var list = Array.CreateInstance(item, ids.Count);
                for (var index = 0; index < ids.Count; index++) list.SetValue(Borrowed(many, Js.Str(ids[index])!), index);
                held.Add((property, list));
            }
            else if (Borrower(type) is null) continue;
            // a member the class fills itself is not the request's to write: it goes as the payload has it
            rest.Remove(key);
        }
        var request = Codec.Decode<TRequest>(Js.El(rest));
        foreach (var (property, value) in held.Where(item => item.Property.IsDefined(typeof(JsonConverterAttribute)))) property.SetValue(request, value);
        return request;
    }

    /// <summary>The constructor of a class over its handle; null for a type that is none.</summary>
    private static ConstructorInfo? Borrower(Type type) =>
        type.GetConstructor(BindingFlags.NonPublic | BindingFlags.Instance, [typeof(HandleCell)]);

    private static object Borrowed(ConstructorInfo constructor, string id) =>
        constructor.Invoke([new HandleCell(id, false, constructor.DeclaringType!.Name)]);

    /// <summary>sdks/generator/describe/api.json, beside the filled members data the run names.</summary>
    private static readonly Lazy<JsonNode> Description = new(() => JsonNode.Parse(File.ReadAllText(Path.Combine(
        Path.GetDirectoryName(Path.GetFullPath(Environment.GetEnvironmentVariable("ISH_CONFORMANCE_FILLED_MEMBERS")!))!,
        "..", "generator", "describe", "api.json")), new() { })!);

    private static string RequestKind(string operation) =>
        Js.Str(((JsonArray)Description.Value["operation_methods"]!).FirstOrDefault(method => Js.Str(method!["op"]) == operation)?["request"]) ?? "";

    /// <summary>What comparing a payload with its typed request found.</summary>
    private sealed class Comparison(string operation, bool refused)
    {
        /// <summary>A member the SDK fills itself was added to what is sent.</summary>
        public bool Filled;

        /// <summary>A member of the payload that the request cannot hold, so the payload goes as written; null where there is none.</summary>
        public string? AsWritten;

        /// <summary>Checks that `sent` has every member of `given`, at any depth, where it was, and adds to it the members the SDK
        /// fills itself (handle ids, registered handler names, objects given as such), which is what the SDK's class writes. `kind` is
        /// the description's type of them.</summary>
        public void Whole(string kind, JsonNode? given, JsonNode? sent, string at)
        {
            if (given is JsonArray list && sent is JsonArray written)
            {
                if (list.Count != written.Count) throw Lost(operation, at);
                for (var index = 0; index < list.Count; index++) Whole(kind, list[index], written[index], $"{at}[{index}]");
            }
            if (given is not JsonObject members || sent is not JsonObject held) return;
            var fields = Fields(kind).ToList();
            // The rule for a required member the payload leaves out: sdks/conformance/README.md, "The typed send".
            foreach (var required in fields.Where(item => refused && item!["required"]?.GetValue<bool>() == true && Js.Str(item["render"]) != "filled"))
            {
                var name = Js.Str(required!["key"])!;
                if (held[name] is not null && members[name] is null) AsWritten = $"{at}.{name}";
            }
            foreach (var (key, value) in members)
            {
                var field = fields.FirstOrDefault(item => Js.Str(item!["key"]) == key);
                var of = Js.Str(field?["type"]?["name"]) ?? Js.Str(field?["type"]?["of"]?["name"]) ?? "";
                if (held.TryGetPropertyValue(key, out var found)) Whole(of, value, found, $"{at}.{key}");
                else if (Send.Filled(field)) (held[key], Filled) = (value?.DeepClone(), true);
                else if (Omitted(field, value))
                {
                    if (refused) AsWritten = $"{at}.{key}";
                }
                else if (field is null && Description.Value["types"]?[kind] is not null) AsWritten = $"{at}.{key}";
                else throw Lost(operation, $"{at}.{key}");
            }
        }
    }

    /// <summary>The members a type declares; those of a union are its variants'.</summary>
    private static IEnumerable<JsonNode?> Fields(string kind)
    {
        var type = Description.Value["types"]?[kind];
        return ((type?["fields"] as JsonArray) ?? []).Concat(((type?["variants"] as JsonArray) ?? []).SelectMany(variant => Fields(Js.Str(variant)!)));
    }

    private static bool Filled(JsonNode? field) =>
        Js.Str(field?["render"]) == "filled" || Js.Str(field?["type"]?["k"]) == "class" || Js.Str(field?["type"]?["of"]?["k"]) == "class";

    /// <summary>JSON null is no value, the SDK fills the member itself (handle ids, registered handler names, objects given as such), or
    /// the member is plain (its zero or empty value is not set and reads as none).</summary>
    private static bool Omitted(JsonNode? field, JsonNode? value) =>
        value is null || Js.Str(field?["render"]) == "filled" || Js.Str(field?["type"]?["k"]) == "class"
        || Js.Str(field?["type"]?["of"]?["k"]) == "class"
        || (Js.Str(field?["render"]) == "plain" && field?["empty_is_a_value"]?.GetValue<bool>() != true && value switch
        {
            JsonObject o => o.Count == 0,
            JsonArray a => a.Count == 0,
            JsonValue v => v.ToJsonString() is "false" or "0" or "0.0" or "\"\"",
            _ => false,
        });

    private static InvalidOperationException Lost(string operation, string member) =>
        new($"the typed request of {operation} loses the declared member `{member}`");
}

/// <summary>The typed request cannot hold the payload, found before anything is sent. Only this sends a payload as written.</summary>
internal sealed class Unholdable(string message) : IshException(message, "decode_failed", new Dictionary<string, JsonElement>(), null);

#nullable enable
// The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge. It follows the runtime
// description (sdks/generator/describe/runtime.json) exactly as the other SDKs do; nothing here knows an operation's shape.

using System.Collections.Concurrent;
using System.Numerics;
using System.Reflection;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Encodings.Web;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;
using System.Text.Json.Serialization.Metadata;
using Ish.Harness.Errors;
using Ish.Harness.Native;

namespace Ish.Harness;

/// <summary>Writes a float of any width; a non-finite value is written as the bare token NaN, Infinity or -Infinity, which Rust refuses itself.</summary>
internal sealed class FloatConverter<T> : JsonConverter<T> where T : struct, IBinaryFloatingPointIeee754<T>
{
    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => T.CreateChecked(reader.GetDouble());

    /// <summary>The shortest text that reads back as the same float; a whole float keeps its fraction part (150.0), so Rust reads a float.</summary>
    private static string WholeFloat(T value) =>
        Runtime.OpenEnvelope(Library.UnionVariant("JsonNumbers", "[" + value.ToString("R", System.Globalization.CultureInfo.InvariantCulture) + "]")).GetProperty("floats")[0].GetString()!;

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options)
    {
        writer.WriteRawValue(T.IsFinite(value) ? WholeFloat(value) : Runtime.OpenEnvelope(Library.UnionVariant("FloatMark", JsonSerializer.Serialize(value.ToString("R", System.Globalization.CultureInfo.InvariantCulture)))).GetProperty("token").GetString()!, true);
    }
}

/// <summary>
/// Writes a string with every character that is not an ASCII letter, digit or space as a \u escape: System.Text.Json would replace a lone
/// surrogate with U+FFFD, so the escape is what carries it to Rust, which refuses it with its own invalid_argument.
/// </summary>
internal sealed class TextConverter : JsonConverter<string>
{
    public override string? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => reader.GetString();

    private static string EscapedText(char c) => char.IsAsciiLetterOrDigit(c) || c == ' ' ? c.ToString() : $"\\u{(int)c:x4}";

    public override void Write(Utf8JsonWriter writer, string value, JsonSerializerOptions options)
    {
        writer.WriteRawValue("\"" + string.Concat(value.Select(EscapedText)) + "\"", true);
    }

    public override void WriteAsPropertyName(Utf8JsonWriter writer, string value, JsonSerializerOptions options)
    {
        if (string.Concat(value.EnumerateRunes()) != value) Runtime.OpenEnvelope(Library.UnionVariant("WireInvalidText", "null"));
        writer.WritePropertyName(value);
    }
}

/// <summary>A date in a request: only JSON values are sent (runtime.json json_codec), so writing one fails the call with encode_failed, as in every
/// SDK; a date goes as the text the caller chose. (No generated type has a date member, so none is read either.)</summary>
internal sealed class RefusedDate<T> : JsonConverter<T>
{
    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => Codec.Decode<T>(Runtime.OpenEnvelope(Library.UnionVariant("WireDateRead", "null")));
    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => Runtime.OpenEnvelope(Library.UnionVariant("WireDate", "null"));
}

/// <summary>A bytes member: base64 text on the wire. Only the base64 text of the bytes is read (standard alphabet, its padding, nothing else): any
/// other text is refused with decode_failed, as every SDK refuses it.</summary>
internal sealed class BytesConverter : JsonConverter<byte[]>
{
    public override byte[] Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        var text = reader.TokenType == JsonTokenType.String ? reader.GetString()! : HostErrors.Raise<string>("decode_failed", null);
        Runtime.UnionVariant("Base64", JsonSerializer.SerializeToElement(text));
        return Convert.FromBase64String(text);
    }

    public override void Write(Utf8JsonWriter writer, byte[] value, JsonSerializerOptions options) => writer.WriteBase64StringValue(value);
}

/// <summary>What the codec asks the converter of an open enum.</summary>
internal interface IOpenEnumConverter
{
    /// <summary>Whether the value holds null. `given ? new SessionMode(text) : null` is one that does: a text converts to the type, null too.</summary>
    bool HoldsNull(object value);
}

/// <summary>An open enum is a string: any string is carried to Rust, which validates it.</summary>
internal sealed class OpenEnumConverter<T> : JsonConverter<T>, IOpenEnumConverter where T : struct
{
    private static readonly ConstructorInfo Make = typeof(T).GetConstructor([typeof(string)])!;
    private static readonly PropertyInfo Text = typeof(T).GetProperty("Value")!;

    public bool HoldsNull(object value) => Text.GetValue(value) is null;

    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        if (reader.TokenType != JsonTokenType.String) HostErrors.Fail("decode_failed", null);
        return (T)Make.Invoke([reader.GetString()!]);
    }

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => JsonSerializer.Serialize(writer, (string?)Text.GetValue(value), options);
}

/// <summary>A union: Rust names the variant of the JSON value (ish_ffi_union_variant), the generated table of the union decodes it.</summary>
internal abstract class UnionConverter<T> : JsonConverter<T> where T : class
{
    protected abstract string Union { get; }

    protected abstract IReadOnlyDictionary<string, Func<JsonElement, JsonSerializerOptions, T?>> Variants { get; }

    public override T? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        using var document = JsonDocument.ParseValue(ref reader);
        var root = document.RootElement;
        return Variants.TryGetValue(Runtime.UnionVariant(Union, root), out var decode) ? decode(root, options) : HostErrors.Raise<T>("decode_failed", null);
    }

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => JsonSerializer.Serialize(writer, value, value.GetType(), options);
}

/// <summary>A handle member of a request is typed as the object that holds the handle; on the wire it is that object's handle id.</summary>
internal sealed class HandleConverter<T> : JsonConverter<T> where T : class
{
    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>
        HostErrors.Raise<T>("decode_failed", null);

    internal static string Id(T value) =>
        (string)typeof(T).GetMethod("Handle", BindingFlags.Instance | BindingFlags.NonPublic | BindingFlags.Public)!.Invoke(value, null)!;

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => writer.WriteStringValue(Id(value));
}

/// <summary>A list of handle members: the handle ids of the objects.</summary>
internal sealed class HandleListConverter<T> : JsonConverter<IReadOnlyList<T>> where T : class
{
    public override IReadOnlyList<T> Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>
        NotRead();

    private static IReadOnlyList<T> NotRead()
    {
        HostErrors.Fail("decode_failed", null);
        return default!;
    }

    public override void Write(Utf8JsonWriter writer, IReadOnlyList<T> value, JsonSerializerOptions options)
    {
        writer.WriteStartArray();
        foreach (var item in value)
        {
            writer.WriteStringValue(HandleConverter<T>.Id(item));
        }
        writer.WriteEndArray();
    }
}

/// <summary>Marks a plain text member (`empty_unset` in api.json): the empty string is not set, so the codec leaves the member out.</summary>
[AttributeUsage(AttributeTargets.Property)]
internal sealed class EmptyUnsetAttribute : Attribute;

/// <summary>A JSON member that was never set is a JSON null, as it is in every other SDK.</summary>
internal sealed class JsonValueConverter : JsonConverter<JsonElement>
{
    public override JsonElement Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => JsonElement.ParseValue(ref reader);

    public override void Write(Utf8JsonWriter writer, JsonElement value, JsonSerializerOptions options)
    {
        if (value.ValueKind == JsonValueKind.Undefined) writer.WriteNullValue();
        else value.WriteTo(writer);
    }
}

/// <summary>
/// A cancellation token backed by a Rust token it owns: `Cancel()` cancels it, `IsCancelled()` reads the state Rust holds, a call given the
/// Cancellation runs under that token, and the token is released when the Cancellation is collected. Rust then ends the call with `stream_cancelled`.
/// The Cancellation a handler receives owns its request's token and also reads the token of the call that made the request.
/// </summary>
public sealed class Cancellation
{
    private readonly object _gate = new();
    private readonly ulong _token;
    private int _released;
    private readonly ulong _listeners;
    private readonly Dictionary<ulong, Action> _callbacks = new();

    /// <summary>Whether the function this Cancellation was given to answered with a task.</summary>
    internal bool AnsweredLater { get; set; }

    /// <summary>A cancellation nobody has fired.</summary>
    public Cancellation()
    {
        _token = Library.CancellationTokenCreate();
        _listeners = Listener(new { action = "new", token = _token }).GetProperty("id").GetUInt64();
    }

    internal Cancellation(ulong parent)
    {
        _token = Runtime.OpenEnvelope(Library.UnionVariant("ChildToken", Codec.Encode(parent))).GetProperty("id").GetUInt64();
        _listeners = Listener(new { action = "new", token = _token }).GetProperty("id").GetUInt64();
    }

    private static JsonElement Listener(object command) => Runtime.OpenEnvelope(Library.UnionVariant("HostListeners", Codec.Encode(command)));
    ~Cancellation() => Release();

    /// <summary>The Rust token this Cancellation owns (a call given the Cancellation runs under it).</summary>
    internal ulong Token => _token;

    /// <summary>Releases the Rust token (the finalizer does it for a Cancellation nobody released).</summary>
    internal void Release()
    {
        GC.SuppressFinalize(this);
        if (Interlocked.Exchange(ref _released, 1) != 0) return;
        try
        {
            Listener(new { action = "dispose", id = _listeners });
            Library.CancellationTokenRelease(_token);
        }
        catch
        {
        }
    }

    /// <summary>Cancels: the Rust token is cancelled and every registered callback runs once; later calls do nothing.</summary>
    public void Cancel()
    {
        List<Action> callbacks = new();
        lock (_gate)
        {
            foreach (var id in Listener(new { action = "cancel", id = _listeners }).GetProperty("subscriptions").EnumerateArray())
            {
                var key = id.GetUInt64();
                callbacks.Add(_callbacks[key]);
                _callbacks.Remove(key);
            }
        }
        foreach (var callback in callbacks) callback();
    }

    /// <summary>Whether the token Rust holds is cancelled (the call's too, for the Cancellation a handler receives).</summary>
    public bool IsCancelled() => Library.CancellationTokenIsCancelledId(_token) != 0;

    /// <summary>
    /// Blocks until cancelled or the timeout, in seconds, passes (no timeout: the longest wait); whether it was cancelled. Rust decides how
    /// long the wait lasts (`ish_ffi_union_variant("WaitTimeout", ..)`): a negative or non-finite timeout is its invalid_argument and a timeout
    /// beyond the longest delay a host timer accepts waits that long.
    /// </summary>
    public bool Wait(double? timeout = null)
    {
        var limit = TimeSpan.FromMilliseconds(Runtime.WaitMilliseconds(timeout));
        return Listener(new { action = "wait", id = _listeners, milliseconds = (ulong)limit.TotalMilliseconds }).GetBoolean();
    }

    /// <summary>Runs `callback` when cancelled (at once when it already is); returns the action that unregisters it.</summary>
    public Action OnCancel(Action callback)
    {
        lock (_gate)
        {
            var key = JsonSerializer.Deserialize<ulong?>(Listener(new { action = "add", id = _listeners }).GetProperty("subscription").GetRawText());
            if (key.HasValue)
            {
                _callbacks.Add(key.Value, callback);
                return () =>
                {
                    lock (_gate)
                    {
                        Listener(new { action = "remove", id = _listeners, subscription = key.Value });
                        _callbacks.Remove(key.Value);
                    }
                };
            }
        }
        callback();
        return static () => { };
    }
}

/// <summary>
/// The Cancellation a call runs under when a host task's CancellationToken is given: a Cancellation of the call's own, cancelled by that token
/// and by the caller's Cancellation (when given). Cancelling the task cancels this call only, never the caller's Cancellation, which other
/// calls may share.
/// </summary>
internal sealed class TaskLink : IDisposable
{
    private Cancellation? _owned;
    private Action? _unlink;
    private CancellationTokenRegistration _registration;

    internal TaskLink(Cancellation? cancellation, CancellationToken token)
    {
        Cancellation = cancellation;
        if (token.CanBeCanceled) Own(cancellation, token);
    }

    internal Cancellation? Cancellation { get; private set; }

    private void Own(Cancellation? cancellation, CancellationToken token)
    {
        var owned = new Cancellation();
        _owned = owned;
        Cancellation = owned;
        _unlink = cancellation?.OnCancel(owned.Cancel);
        _registration = token.Register(owned.Cancel);
    }

    public void Dispose()
    {
        _registration.Dispose();
        _unlink?.Invoke();
        _owned?.Release();
    }
}

/// <summary>The one JSON codec: every request, response, handler argument and handler result goes through it.</summary>
internal static class Codec
{
    internal static readonly JsonSerializerOptions Options = Create();

    /// <summary>runtime.json json_codec.max_depth.</summary>
    private const int JsonCodecMaxDepth = %%max_depth%%;

    /// <summary>Writing is limited in depth, so a value that refers to itself is encode_failed; reading is not limited. The writer counts the
    /// containers; the serializer counts the value inside the last one too, so its own limit is one more.</summary>
    private static readonly JsonSerializerOptions Writing = new(Options) { MaxDepth = JsonCodecMaxDepth + 1 };

    private static readonly JsonWriterOptions WriterLimit = new() { Encoder = Writing.Encoder, MaxDepth = JsonCodecMaxDepth };

    private static JsonSerializerOptions Create()
    {
        var options = new JsonSerializerOptions
        {
            Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
            MaxDepth = int.MaxValue,
            TypeInfoResolver = new DefaultJsonTypeInfoResolver { Modifiers = { AddWireOnlyMembers, OmitUnsetOfOwnRecords, WriteRecordedNulls } },
        };
        options.Converters.Add(new FloatConverter<double>());
        options.Converters.Add(new FloatConverter<float>());
        options.Converters.Add(new FloatConverter<Half>());
        options.Converters.Add(new TextConverter());
        options.Converters.Add(new JsonValueConverter());
        options.Converters.Add(new BytesConverter());
        options.Converters.Add(new RefusedDate<DateTime>());
        options.Converters.Add(new RefusedDate<DateTimeOffset>());
        options.Converters.Add(new RefusedDate<DateOnly>());
        options.Converters.Add(new RefusedDate<TimeOnly>());
        return options;
    }

    internal static JsonElement Null { get; } = Parse("null");

    /// <summary>Whether a value is set: null is not, nor is an open enum that holds null.</summary>
    internal static bool IsSet(object? value) => value is not null && !(value is ValueType && HoldsNull(value));

    /// <summary>Only the SDK's own types are open enums: the converter of a caller's struct is not looked up here, where a broken one would throw past
    /// the error Encode gives it.</summary>
    private static bool HoldsNull(object value) =>
        value.GetType().Assembly == typeof(Codec).Assembly && Options.GetConverter(value.GetType()) is IOpenEnumConverter converter && converter.HoldsNull(value);

    /// <summary>The members of a decoded value that Rust sent as an explicit null: written back as null (any other unset member is omitted).</summary>
    private static readonly ConditionalWeakTable<object, HashSet<string>> Nulls = new();

    /// <summary>The members the SDK fills (a handle, the registered handlers) are internal: the codec reads and writes them for Rust, while no
    /// printed or serialised form a caller makes of the value has them.</summary>
    private static void AddWireOnlyMembers(JsonTypeInfo info)
    {
        if (WireOnly.Kept.TryGetValue(info.Type, out var kept))
        {
            var extra = info.CreateJsonPropertyInfo(typeof(Dictionary<string, JsonElement>), "Extra");
            extra.IsExtensionData = true;
            extra.Get = kept.Get;
            extra.Set = kept.Set;
            info.Properties.Add(extra);
        }
        if (!WireOnly.Members.TryGetValue(info.Type, out var members)) return;
        foreach (var (key, type, get, set) in members)
        {
            var property = info.CreateJsonPropertyInfo(type, key);
            property.Get = get;
            property.Set = set;
            info.Properties.Add(property);
        }
    }

    private static bool NullSent(JsonPropertyInfo property) =>
        property.AttributeProvider?.GetCustomAttributes(typeof(JsonIgnoreAttribute), false).OfType<JsonIgnoreAttribute>().Any(ignore => ignore.Condition == JsonIgnoreCondition.Never) == true;

    private static bool EmptyUnset(JsonPropertyInfo property) =>
        property.AttributeProvider?.IsDefined(typeof(EmptyUnsetAttribute), false) == true;

    /// <summary>The SDK's own records outside the data types leave their null members out; a caller's object is sent exactly as given, its nulls
    /// included.</summary>
    private static void OmitUnsetOfOwnRecords(JsonTypeInfo info)
    {
        if (!IsOwnRecord(info)) return;
        foreach (var property in info.Properties.Where(property => !NullSent(property))) // a required any-JSON member is always sent, null as JSON null
        {
            property.ShouldSerialize = (_, value) => IsSet(value);
        }
    }

    private static bool IsOwnRecord(JsonTypeInfo info) =>
        info.Kind == JsonTypeInfoKind.Object && info.Type.Assembly == typeof(Codec).Assembly && info.Type.Namespace != "Ish.Harness.Types";

    private static void WriteRecordedNulls(JsonTypeInfo info)
    {
        if (info.Kind != JsonTypeInfoKind.Object || info.Type.Namespace != "Ish.Harness.Types") return;
        foreach (var property in info.Properties.Where(property => !NullSent(property))) // a required any-JSON member is always sent, null as JSON null
        {
            var name = property.Name;
            var plain = EmptyUnset(property); // a plain text member is not set while it holds the empty string
            property.ShouldSerialize = (owner, value) => Presence(
                IsSet(plain ? Core.Plain(value as string) : value),
                Nulls.TryGetValue(owner, out var recorded) && recorded.Contains(name)) != "omit";
        }
    }

    /// <summary>Rust's wire disposition for a host member.</summary>
    private static string? Presence(bool set, bool sentNull)
    {
        var facts = JsonSerializer.Serialize(new[] { new { set, @null = sentNull } });
        return Runtime.OpenEnvelope(Library.UnionVariant("WirePresence", facts))[0].GetString();
    }

    /// <summary>Records, in a value decoded from `element`, the known members that arrived as an explicit null (and those of the values inside it).</summary>
    private static void DecodeNulls(object? value, JsonElement element)
    {
        if (element.ValueKind == JsonValueKind.Array && value is System.Collections.IList list)
        {
            DecodeNullsOfList(list, element);
            return;
        }
        if (value is not null && element.ValueKind == JsonValueKind.Object && WireOnly.Names.ContainsKey(value.GetType()))
            DecodeNullsOfMembers(Options.GetTypeInfo(value.GetType()), value, element);
    }

    private static void DecodeNullsOfList(System.Collections.IList list, JsonElement element)
    {
        var index = 0;
        foreach (var item in element.EnumerateArray())
        {
            if (index < list.Count) DecodeNulls(list[index], item);
            index++;
        }
    }

    private static void DecodeNullsOfMembers(JsonTypeInfo info, object value, JsonElement element)
    {
        foreach (var member in element.EnumerateObject())
        {
            DecodeNullsOfMember(info, value, member);
        }
    }

    private static void DecodeNullsOfMember(JsonTypeInfo info, object value, JsonProperty member)
    {
        var property = info.Properties.FirstOrDefault(p => p.Name == member.Name);
        if (property?.Get is null) return;
        if (member.Value.ValueKind != JsonValueKind.Null) DecodeNulls(property.Get(value), member.Value);
        else if (property.Get(value) is null) Nulls.GetOrCreateValue(value).Add(member.Name);
    }

    internal static JsonElement Parse(string? text)
    {
        if (text is null) return HostErrors.Raise<JsonElement>("native_null", null);
        try
        {
            using var document = JsonDocument.Parse(text, new JsonDocumentOptions { MaxDepth = int.MaxValue });
            return document.RootElement.Clone();
        }
        catch (JsonException error)
        {
            return HostErrors.Raise<JsonElement>("decode_failed", error);
        }
    }

    /// <summary>The compact JSON text of a value (a JSON value that was never set is null).</summary>
    internal static string Encode(object? value)
    {
        return value is null ? "null" : EncodeValue(value);
    }

    private static string EncodeValue(object value)
    {
        try
        {
            return Written(value);
        }
        catch (Exception error) when (error is JsonException or NotSupportedException or InvalidOperationException or ArgumentException)
        {
            return HostErrors.Raise<string>("encode_failed", error);
        }
    }

    private static string Written(object value)
    {
        var buffer = new System.Buffers.ArrayBufferWriter<byte>();
        using (var writer = new Utf8JsonWriter(buffer, WriterLimit)) JsonSerializer.Serialize(writer, value, value.GetType(), Writing);
        return Encoding.UTF8.GetString(buffer.WrittenSpan);
    }

    /// <summary>The open enum `T` of a text (null stays null).</summary>
    internal static T? Enum<T>(string? text) where T : struct => text is null ? null : (T?)Activator.CreateInstance(typeof(T), text);

    /// <summary>Reads the named text or unsigned callback identifier from a host message.</summary>
    internal static JsonElement Selected(string field, string text) =>
        Runtime.OpenEnvelope(Library.UnionVariant("WireSelected:" + field, text)).GetProperty("key");
    internal static JsonElement SelectedId(string field, string text) =>
        Runtime.OpenEnvelope(Library.UnionVariant("WireSelectedId:" + field, text)).GetProperty("key");

    internal static JsonElement ToElement(object? value) => Parse(Encode(value));

    /// <summary>The answer of a function whose type allows any value: a task is asynchronous work, never a value of its own. The request's
    /// Cancellation is marked, so that a blocking call refuses it whether or not the task has ended.</summary>
    internal static Task<JsonElement> Answer(object? value, Cancellation cancel)
    {
        if (TaskOf(value) is not { } later) return Task.FromResult(ToElement(value));
        cancel.AnsweredLater = true;
        return Awaited(later);
    }

    private static async Task<JsonElement> Awaited(Task later)
    {
        await later.ConfigureAwait(false);
        var value = later.GetType().GetProperty("Result")?.GetValue(later);
        // A task without a result has one of a type of the runtime's own.
        if (value?.GetType().Name == "VoidTaskResult") value = null;
        return TaskOf(value) is { } next ? await Awaited(next).ConfigureAwait(false) : ToElement(value);
    }

    /// <summary>The task `value` is or offers (a ValueTask, of any result: its AsTask); null for a value.</summary>
    private static Task? TaskOf(object? value) =>
        value as Task ?? value?.GetType().GetMethod("AsTask", Type.EmptyTypes)?.Invoke(value, null) as Task;

    /// <summary>The arguments of a tool call as the JSON object a host function reads (an absent or non-object value is an empty object).</summary>
    internal static JsonObject ParseArguments(JsonElement element) =>
        JsonNode.Parse(Runtime.OpenEnvelope(Library.UnionVariant("ToolArguments", element.ValueKind == JsonValueKind.Undefined ? "null" : element.GetRawText())).GetRawText())!.AsObject();

    private static readonly IReadOnlyDictionary<string, JsonElement> NoMembers = new Dictionary<string, JsonElement>();

    /// <summary>The members of a JSON object value (empty for null).</summary>
    internal static IReadOnlyDictionary<string, JsonElement> ToObject(object? value) =>
        JsonSerializer.Deserialize<Dictionary<string, JsonElement>>(Encode(value), Options) ?? NoMembers;

    internal static T? Shorthand<T>(ref Utf8JsonReader reader, JsonSerializerOptions options, string field) =>
        JsonSerializer.Deserialize<T>(Runtime.OpenEnvelope(Library.UnionVariant("WireShorthand:" + field, JsonSerializer.Deserialize<JsonElement>(ref reader).GetRawText())).GetRawText(), options);

    internal static T Decode<T>(JsonElement element)
    {
        if (typeof(T) == typeof(JsonElement)) return (T)(object)element;
        try
        {
            if (WireOnly.Names.TryGetValue(typeof(T), out var schema) && element.ValueKind is JsonValueKind.Object or JsonValueKind.Null)
                element = Runtime.OpenEnvelope(Library.UnionVariant("HostWireShape", JsonSerializer.Serialize(new { direction = "decode", type = schema, value = element })));
            var decoded = element.Deserialize<T>(Options) ?? HostErrors.Raise<T>("decode_failed", null);
            DecodeNulls(decoded, element);
            return decoded;
        }
        catch (Exception error) when (error is JsonException or InvalidOperationException or FormatException)
        {
            return HostErrors.Raise<T>("decode_failed", error);
        }
    }
}

/// <summary>A native answer: success with data, or failure with the error's message, code and details.</summary>
internal sealed record Envelope
{
    [JsonPropertyName("ok")]
    public bool? Ok { get; set; }

    [JsonPropertyName("data")]
    public JsonElement? Data { get; set; }

    [JsonPropertyName("error")]
    public string? Error { get; set; }

    [JsonPropertyName("code")]
    public string? Code { get; set; }

    [JsonPropertyName("details")]
    public Dictionary<string, JsonElement>? Details { get; set; }
}

/// <summary>The answer of `ish_ffi_error_details`.</summary>
internal sealed record ErrorDetailsReply<T>
{
    [JsonPropertyName("details")]
    public T? Details { get; set; }
    [JsonPropertyName("required")] public JsonElement Required { get; set; }
}

/// <summary>The answer of `ish_ffi_union_variant`.</summary>
internal sealed record UnionVariantReply
{
    [JsonPropertyName("variant")]
    public string? Variant { get; set; }
}

/// <summary>The answer of `ish_ffi_union_variant("DebugText", ..)`: what debug text shows.</summary>
internal sealed record DebugTextReply
{
    [JsonPropertyName("text")] public string Text { get; set; } = "";
}

/// <summary>The answer of `ish_ffi_union_variant("WaitTimeout", ..)`: the milliseconds a wait lasts.</summary>
internal sealed record WaitTimeoutReply
{
    [JsonPropertyName("milliseconds")]
    public long Milliseconds { get; set; }
}

/// <summary>An opened object's answer: the handle to release when the answer cannot be used.</summary>
internal sealed record HandleReply
{
    [JsonPropertyName("handle")]
    public string? Handle { get; set; }
}

/// <summary>Streams the chunks of a host model's answer to Rust.</summary>
public sealed class ModelChunks
{
    private readonly ulong _id;

    internal ModelChunks(ulong id) => _id = id;

    /// <summary>Sends one partial text of the answer; the handler's result is the final value. A chunk Rust refuses raises its `chunk_refused` error (Rust names the reason from the status).</summary>
    public void Send(string text)
    {
        var status = Library.CallbackChunk(_id, text);
        if (!Runtime.HostAccepted("chunk", status)) HostErrors.Fail("chunk_refused", null, ("status", status));
    }
}

/// <summary>The work one request asks of a handler: whether the handler was registered as asynchronous (known before it is invoked) and the start
/// that invokes it and answers the result as JSON text.</summary>
internal readonly record struct Pending(bool IsAsync, Func<Task<string>> Start);

/// <summary>What a route does with one request: it finds the handler without invoking it.</summary>
internal delegate Pending Route(string name, JsonElement arguments, Cancellation cancel, ulong id);

internal static class Runtime
{
    /// <summary>Disposes a stream an async loop stopped reading before its end (left early, or an error from a pull); a loop that reached the end leaves it as it is.</summary>
    internal static ValueTask DisposeLeft(bool open, Func<ValueTask> dispose) => open ? dispose() : ValueTask.CompletedTask;

    /// <summary>The answer of a native call: Rust normalises the raw answer (a failure has a code and details, anything malformed is its
    /// envelope_malformed); {"ok": true, "data"} is the data, anything else the typed error of its code.</summary>
    internal static JsonElement OpenEnvelope(string? text, Session? session = null)
    {
        var envelope = ReadEnvelope(Library.EnvelopeNormalize(text));
        return envelope.Ok == true ? envelope.Data ?? Codec.Null : ErrorTable.Raise<JsonElement>(ErrorTable.FromEnvelope(envelope, session));
    }

    internal static Envelope ReadEnvelope(string? text)
    {
        if (text is null) return HostErrors.Raise<Envelope>("native_null", null);
        try
        {
            return JsonSerializer.Deserialize<Envelope>(text, Codec.Options) ?? HostErrors.Raise<Envelope>("envelope_malformed", null);
        }
        catch (JsonException error)
        {
            return HostErrors.Raise<Envelope>("envelope_malformed", error);
        }
    }

    /// <summary>The handle a creating call answered: Rust's answer carries it; an answer without one is the catalogue's no_handle.</summary>
    internal static string HandleOf(string? handle) => handle ?? HostErrors.Raise<string>("no_handle", null);

    /// <summary>The typed details of an error: Rust's answer (`ish_ffi_error_details`), null when it gives none.</summary>
    internal static T? ErrorDetails<T>(string? code, IReadOnlyDictionary<string, JsonElement> details) where T : class =>
        Codec.Decode<T>(OpenEnvelope(Codec.Decode<ErrorDetailsReply<T>>(OpenEnvelope(Library.ErrorDetails(code, Codec.Encode(details)))).Required.GetRawText()));

    /// <summary>Asks the Rust core which variant of union `unionName` the JSON `value` is.</summary>
    internal static string UnionVariant(string unionName, JsonElement value) =>
        Codec.Decode<UnionVariantReply>(OpenEnvelope(Library.UnionVariant(unionName, Codec.Encode(value)))).Variant ?? HostErrors.Raise<string>("decode_failed", null);

    internal static string DebugText(object? value, string union) =>
        Codec.Decode<DebugTextReply>(OpenEnvelope(Library.UnionVariant(union, Codec.Encode(value)))).Text;

    /// <summary>The milliseconds a wait for `timeout` seconds lasts, as Rust decides (an invalid timeout is its invalid_argument error).</summary>
    internal static long WaitMilliseconds(double? timeout) =>
        Codec.Decode<WaitTimeoutReply>(OpenEnvelope(Library.UnionVariant("WaitTimeout", Codec.Encode(timeout)))).Milliseconds;

    /// <summary>One native call (ish_ffi_call); a call whose token can be cancelled runs as a completion entry so Rust sees the cancellation.</summary>
    internal static JsonElement NativeCall(string operation, string payload, Cancellation? cancel = null, Session? session = null)
    {
        if (cancel is null) return OpenEnvelope(Library.Call(operation, payload), session);
        var request = OpenEnvelope(Library.UnionVariant("CallEnvelope", Codec.Encode(new[] { operation, payload }))).GetProperty("text").GetString()!;
        return OpenEnvelope(RunEntry("ish_ffi_call", request, new Session(null, null), cancel, 0), session);
    }

    /// <summary>The Rust core's own error for a state the host found (client closed, handler not registered, ...).</summary>
    internal static T Require<T>(string subject, string state, string? name)
    {
        NativeCall("host.state.require", Codec.Encode(new { subject, state, name }));
        return HostErrors.StateUnexpected<T>(subject, state);
    }


    /// <summary>Starts a completion entry point under the token of `cancel` (none: no token); the response envelope arrives with the session's __ish_done notice.</summary>
    internal static Task<string> RunEntryAsync(string entry, string payload, Session session, Cancellation? cancel, uint mask)
    {
        session.CallToken = cancel is null ? 0 : cancel.Token;
        try
        {
            Session.Spawn(entry, payload, session, session.CallToken, mask);
        }
        catch
        {
            session.Release();
            throw;
        }
        return session.Done.Task;
    }

    internal static bool HostAccepted(string kind, int status) =>
        OpenEnvelope(Library.UnionVariant("HostStatus:" + kind, Codec.Encode(status))).GetProperty("accepted").GetBoolean();

    /// <summary>The handler mask of an agent stream: the blocking forms of the stream set the blocking bit, the async forms do not.</summary>
    internal static uint StreamMask(uint mask, bool allowAsync) =>
        OpenEnvelope(Library.UnionVariant("CallMask", Codec.Encode(new object[] { mask, allowAsync }))).GetProperty("mask").GetUInt32();

    /// <summary>A blocking call: Rust serves its handlers one at a time.</summary>
    internal static string RunEntry(string entry, string payload, Session session, Cancellation? cancel, uint mask) =>
        RunEntryAsync(entry, payload, session, cancel, StreamMask(mask, false)).GetAwaiter().GetResult();

    /// <summary>Opens a retained session: the entry point answers at once and the session lives until its closed notice.</summary>
    internal static JsonElement OpenRetained(string entry, string payload, Session session)
    {
        try
        {
            var data = OpenEnvelope(Session.Open(entry, payload, session), session);
            UnionVariant("OpenedHandle", data); // an answer without a handle retains nothing
            return data;
        }
        catch
        {
            session.Release();
            throw;
        }
    }

    /// <summary>The handle of an opened object; a response that cannot be decoded closes the returned handle and releases the session.</summary>
    internal static T Opened<T>(JsonElement data, Session session)
    {
        try
        {
            return Codec.Decode<T>(data);
        }
        catch
        {
            try
            {
                CloseHandle(Codec.Selected("handle", data.GetRawText()).GetString());
            }
            catch
            {
            }
            session.Release();
            throw;
        }
    }

    private static void CloseHandle(string? handle)
    {
        if (handle is not null) NativeCall("handle.close", $"{{\"handle\":{Codec.Encode(handle)}}}");
    }

    /// <summary>
    /// A handler's failure report: compact JSON {"type", "message"} plus "code" and "details" for a typed ISH error. An error whose own text
    /// cannot be read (its Message throws) is reported by its type name: the request is always answered.
    /// </summary>
    internal static string Report(Exception error)
    {
        string Build(object input) => OpenEnvelope(Library.UnionVariant("HostFailureReport", Codec.Encode(input))).GetProperty("report").GetRawText();
        try
        {
            var ish = error as IshException;
            return Build(new { message = error.Message, code = ish?.Code, details = ish?.Details });
        }
        catch (Exception)
        {
            return Build(new { fallback = error.GetType().Name });
        }
    }
}

/// <summary>The handlers of one call (or of a retained session) by callback name, and what ends it.</summary>
internal sealed unsafe class Session
{
    private static readonly IReadOnlyDictionary<string, Route> NoRoutes = new Dictionary<string, Route>();
    private readonly IReadOnlyDictionary<string, Route> _routes;
    private readonly Route? _fallback;
    private readonly Dictionary<string, Action<string?>> _notices;
    private readonly ConcurrentDictionary<ulong, Cancellation> _pending = new();
    private readonly ConcurrentDictionary<ulong, Exception> _failures = new();
    private readonly ulong _causeId;
    private GCHandle _self;
    private Action? _onClosed;

    /// <summary>The Rust token the call runs under (0: none); the handlers' Cancellations read it.</summary>
    internal ulong CallToken { get; set; }

    internal Session(IReadOnlyDictionary<string, Route>? routes, Route? fallback, params string[] closedNotices)
    {
        _causeId = Causes("new", 0, null).GetProperty("session").GetUInt64();
        _routes = routes ?? NoRoutes;
        _fallback = fallback;
        var notices = new Dictionary<string, Action<string?>> { ["__ish_cancel"] = Cancel, ["__ish_done"] = Finished };
        foreach (var notice in closedNotices) notices[notice] = Closed;
        _notices = notices;
        _self = GCHandle.Alloc(this);
    }

    internal TaskCompletionSource<string> Done { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);

    /// <summary>The pointer Rust keeps as user_data: a handle to this session, valid until `Release` after the last notification.</summary>
    internal void* UserData => (void*)GCHandle.ToIntPtr(_self);

    internal void Release()
    {
        Causes("retire", _causeId);
        if (_self.IsAllocated) _self.Free();
    }

    private static JsonElement Causes(string action, ulong session, ulong? id = null) =>
        Runtime.OpenEnvelope(Library.UnionVariant("HostCauses", Codec.Encode(new { action, session, id = id?.ToString() })));

    ~Session()
    {
        try { Causes("forget", _causeId); }
        catch { }
    }

    /// <summary>Runs the action once the session's closed notice arrived.</summary>
    internal void OnClosed(Action action) => Volatile.Write(ref _onClosed, action);

    /// <summary>The host error of a failed request, for the cause of the call's error.</summary>
    internal Exception? Failure(IReadOnlyDictionary<string, JsonElement>? details)
    {
        var id = JsonSerializer.Deserialize<ulong?>(Codec.SelectedId("callback_id", Codec.Encode(details)).GetRawText());
        if (id is null) return null;
        var state = Causes("take_local", _causeId, id);
        if (!state.GetProperty("found").GetBoolean()) return null;
        return state.GetProperty("remove").GetBoolean()
            ? (_failures.TryRemove(id.Value, out var error) ? error : null)
            : (_failures.TryGetValue(id.Value, out var kept) ? kept : null);
    }

    /// <summary>Starts a completion entry point (ish_ffi_spawn_completion) whose notifications reach this session.</summary>
    internal static void Spawn(string entry, string payload, Session session, ulong token, uint mask)
    {
        var status = Library.SpawnCompletion(entry, payload, null, &Notify, session.UserData, token, 0, mask);
        if (!Runtime.HostAccepted("spawn", status)) HostErrors.Fail("spawn_failed", null, ("status", status));
    }

    /// <summary>Runs a retained-session open entry point: it answers at once and the session lives until its closed notice.</summary>
    internal static string? Open(string entry, string payload, Session session) => Library.OpenCompletion(entry, payload, &Notify, session.UserData, 0);

    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]
    private static void Notify(ulong id, byte* name, byte* arguments, void* userData)
    {
        try
        {
            var session = (Session)GCHandle.FromIntPtr((nint)userData).Target!;
            session.Receive(id, Utf8(name)!, Utf8(arguments));
        }
        catch
        {
        }
    }

    private static string? Utf8(byte* text) => Marshal.PtrToStringUTF8((nint)text);

    /// <summary>A notice (id 0) is told to the session; a request runs on its own worker so the native thread is never blocked.</summary>
    internal void Receive(ulong id, string name, string? arguments)
    {
        if (id == 0) Notice(name, arguments);
        else Spawn(id, name, arguments);
    }

    private void Spawn(ulong id, string name, string? arguments)
    {
        // Registered here, on Rust's thread, so a __ish_cancel notice that follows always finds the request.
        var cancel = new Cancellation(CallToken);
        _pending[id] = cancel;
        try
        {
            Task.Factory.StartNew(() => Serve(id, name, arguments, cancel), CancellationToken.None, TaskCreationOptions.LongRunning, TaskScheduler.Default);
        }
        catch (Exception error)
        {
            _pending.TryRemove(id, out _);
            cancel.Release();
            Library.CallbackFail(id, Runtime.Report(error));
        }
    }

    private void Notice(string name, string? arguments)
    {
        if (_notices.TryGetValue(name, out var tell)) tell(arguments);
    }

    private void Cancel(string? arguments)
    {
        var id = JsonSerializer.Deserialize<ulong?>(Codec.SelectedId("id", string.Concat(arguments)).GetRawText());
        if (id is not null && _pending.TryGetValue(id.Value, out var cancel)) Task.Run(cancel.Cancel);
    }

    private void Finished(string? arguments)
    {
        Done.TrySetResult(arguments!);
        Release();
    }

    /// <summary>The session ends here, on Rust's thread; the close function (the user's) runs on a worker, so the notice returns at once.</summary>
    private void Closed(string? arguments)
    {
        var action = Interlocked.Exchange(ref _onClosed, null);
        if (action is not null) Task.Run(action);
        Release();
    }

    private void Serve(ulong id, string name, string? arguments, Cancellation cancel)
    {
        try
        {
            if (Runtime.HostAccepted("on_loop", Library.CallbackOnLoop(id, 0))) Answer(id, Begin(id, name, arguments, cancel), cancel);
        }
        catch (Exception error)
        {
            // The error object is kept (the cause of the call's error that names the request) only while Rust may name it: Rust's answer
            // says so (0), and any other answer (a failure its requester answers itself, a request that already ended) drops it.
            _failures[id] = error;
            Causes("keep", _causeId, id);
            if (!Runtime.HostAccepted("failure", Library.CallbackFail(id, Runtime.Report(error))) &&
                Causes("drop", _causeId, id).GetProperty("remove").GetBoolean()) _failures.TryRemove(id, out _);
        }
        finally
        {
            _pending.TryRemove(id, out _);
            cancel.Release();
        }
    }

    private Pending Begin(ulong id, string name, string? arguments, Cancellation cancel)
    {
        var value = Codec.Parse(arguments);
        return RouteOf(name)(name, value, cancel, id);
    }

    private Route RouteOf(string name) =>
        Runtime.OpenEnvelope(Library.UnionVariant("HostDispatch", Codec.Encode(new { name, names = _routes.Keys, fallback = _fallback is not null }))).GetProperty("route").GetString() switch { "named" => _routes[name], "fallback" => _fallback!, _ => Runtime.Require<Route>("handler", "not_registered", name) };

    /// <summary>Answers a request, once its work has ended. A handler registered as asynchronous is invoked only when Rust says that its call waits
    /// for it (0); any other answer means that Rust ended the request.</summary>
    private static void Answer(ulong id, Pending work, Cancellation cancel)
    {
        if (work.IsAsync && !Runtime.HostAccepted("await", Library.CallbackAnswersLater(id))) return;
        Complete(id, work.Start(), cancel);
    }

    /// <summary>Rust is told of a task a function answered with, and refuses it in a blocking call. It runs already, so it keeps its Cancellation
    /// until it ends, and Rust ignores its late answer.</summary>
    private static void Complete(ulong id, Task<string> task, Cancellation cancel)
    {
        if (cancel.AnsweredLater || !task.IsCompleted) Library.CallbackAnswersLater(id);
        Library.CallbackComplete(id, task.GetAwaiter().GetResult());
    }
}

/// <summary>The handle of a class: closed by Close (when owned) or, as the finalizer, told to Rust as no longer referred to when the class is garbage collected.</summary>
internal sealed class HandleCell
{
    private readonly ulong _key;
    private readonly string _label;

    internal HandleCell(string id, bool owned, string label, object? response = null)
    {
        _key = Call(new { action = "new", handle = id, owned, response }).GetProperty("id").GetUInt64();
        _label = label;
    }

    private static JsonElement Call(object command) =>
        Runtime.OpenEnvelope(Library.UnionVariant("HostHandle", Codec.Encode(command)));

    internal bool IsClosed => Call(new { action = "closed", id = _key }).GetBoolean();

    private string Read(string subject)
    {
        var handle = Call(new { action = "read", id = _key }).GetProperty("handle").GetString();
        return handle ?? Runtime.Require<string>(subject, "closed", subject == "handle" ? _label : null);
    }

    internal string Id() => Read("handle");
    internal string OpenStream() => Read("stream");

    internal void Close() => Runtime.OpenEnvelope(Call(new { action = "close_native", id = _key }).GetString());

    internal T Member<T>(string field, T fallback = default!)
    {
        Id();
        return ReadMember("member", field, fallback);
    }

    internal T CloseMember<T>(string field) => ReadMember("close_member", field, default(T)!);

    private T ReadMember<T>(string action, string field, T fallback) =>
        JsonSerializer.Deserialize<T>(Call(new { action, id = _key, field, fallback }).GetRawText(), Codec.Options)!;

    internal void Dispose() => Call(new { action = "dispose_close", id = _key });

    ~HandleCell()
    {
        try { Call(new { action = "dispose_native", id = _key }); }
        catch { }
    }
}

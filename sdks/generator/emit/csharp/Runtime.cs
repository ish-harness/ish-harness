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
    private static string WholeFloat(T value)
    {
        var text = value.ToString("R", System.Globalization.CultureInfo.InvariantCulture);
        return text.AsSpan().IndexOfAny('.', 'E') < 0 ? text + ".0" : text;
    }

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options)
    {
        writer.WriteRawValue(T.IsFinite(value) ? WholeFloat(value) : T.IsNaN(value) ? "NaN" : value > T.Zero ? "Infinity" : "-Infinity", true);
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

    /// <summary>A member name cannot be written raw, so a name that is not valid Unicode is written as the shared mark, which becomes a lone
    /// surrogate escape (Codec.NonFinite): Rust refuses it, as it refuses such a text.</summary>
    public override void WriteAsPropertyName(Utf8JsonWriter writer, string value, JsonSerializerOptions options) =>
        writer.WritePropertyName(string.Concat(value.EnumerateRunes()) == value ? value : "\0ish:invalid\0");
}

/// <summary>A date in a request: only JSON values are sent (runtime.json json_codec), so writing one fails the call with encode_failed, as in every
/// SDK; a date goes as the text the caller chose. (No generated type has a date member, so none is read either.)</summary>
internal sealed class RefusedDate<T> : JsonConverter<T>
{
    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => HostErrors.Raise<T>("decode_failed", null);

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => HostErrors.Fail("encode_failed", null);
}

/// <summary>A bytes member: base64 text on the wire. Only the base64 text of the bytes is read (standard alphabet, its padding, nothing else): any
/// other text is refused with decode_failed, as every SDK refuses it.</summary>
internal sealed class BytesConverter : JsonConverter<byte[]>
{
    public override byte[] Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>
        reader.TokenType == JsonTokenType.String && reader.TryGetBytesFromBase64(out var bytes) && Convert.ToBase64String(bytes) == reader.GetString()
            ? bytes
            : HostErrors.Raise<byte[]>("decode_failed", null);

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
    private readonly ManualResetEventSlim _signal = new(false);
    private readonly ulong _token;
    private readonly ulong _parent;
    private bool _cancelled;
    private int _released;
    private List<Action> _callbacks = new();

    /// <summary>Whether the function this Cancellation was given to answered with a task.</summary>
    internal bool AnsweredLater { get; set; }

    /// <summary>A cancellation nobody has fired.</summary>
    public Cancellation()
    {
        _token = Library.CancellationTokenCreate();
    }

    internal Cancellation(ulong parent) : this()
    {
        _parent = parent;
    }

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
            Library.CancellationTokenRelease(_token);
        }
        catch
        {
        }
    }

    /// <summary>Cancels: the Rust token is cancelled and every registered callback runs once; later calls do nothing.</summary>
    public void Cancel()
    {
        List<Action> callbacks;
        Library.CancellationTokenCancelId(_token);
        lock (_gate)
        {
            if (_cancelled) return;
            _cancelled = true;
            callbacks = _callbacks;
            _callbacks = new();
            _signal.Set();
        }
        foreach (var callback in callbacks) callback();
    }

    /// <summary>Whether the token Rust holds is cancelled (the call's too, for the Cancellation a handler receives).</summary>
    public bool IsCancelled() => Library.CancellationTokenIsCancelledId(_token) != 0 || (_parent != 0 && Library.CancellationTokenIsCancelledId(_parent) != 0);

    /// <summary>
    /// Blocks until cancelled or the timeout, in seconds, passes (no timeout: the longest wait); whether it was cancelled. Rust decides how
    /// long the wait lasts (`ish_ffi_union_variant("WaitTimeout", ..)`): a negative or non-finite timeout is its invalid_argument and a timeout
    /// beyond the longest delay a host timer accepts waits that long.
    /// </summary>
    public bool Wait(double? timeout = null)
    {
        var limit = TimeSpan.FromMilliseconds(Runtime.WaitMilliseconds(timeout));
        return IsCancelled() || _signal.Wait(limit) || IsCancelled(); // a cancel once read stays: the call may end meanwhile
    }

    /// <summary>Runs `callback` when cancelled (at once when it already is); returns the action that unregisters it.</summary>
    public Action OnCancel(Action callback)
    {
        lock (_gate)
        {
            if (!_cancelled && !IsCancelled())
            {
                _callbacks.Add(callback);
                return () =>
                {
                    lock (_gate) _callbacks.Remove(callback);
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
            property.ShouldSerialize = (owner, value) => IsSet(plain ? Core.Plain(value as string) : value) || (Nulls.TryGetValue(owner, out var recorded) && recorded.Contains(name));
        }
    }

    /// <summary>Records, in a value decoded from `element`, the known members that arrived as an explicit null (and those of the values inside it).</summary>
    private static void DecodeNulls(object? value, JsonElement element)
    {
        if (element.ValueKind == JsonValueKind.Array && value is System.Collections.IList list)
        {
            DecodeNullsOfList(list, element);
            return;
        }
        var info = DecodedInfo(value, element);
        if (info is not null) DecodeNullsOfMembers(info, value!, element);
    }

    private static JsonTypeInfo? DecodedInfo(object? value, JsonElement element) =>
        value is not null && element.ValueKind == JsonValueKind.Object && value.GetType().Namespace == "Ish.Harness.Types" ? Options.GetTypeInfo(value.GetType()) : null;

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
            return NonFinite.Aggregate(Written(value), (text, row) => text.Replace(row.Mark, row.Token, StringComparison.Ordinal));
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

    /// <summary>The marker texts every SDK shares, and what each is written as: a non-finite number held in an untyped value (a JsonElement cannot hold
    /// one) becomes the bare token NaN, Infinity or -Infinity, and a member name that is not valid Unicode a lone surrogate escape; Rust refuses both.</summary>
    private static readonly (string Mark, string Token)[] NonFinite =
    {
        ("\"\\u0000ish:NaN\\u0000\"", "NaN"),
        ("\"\\u0000ish:+Inf\\u0000\"", "Infinity"),
        ("\"\\u0000ish:-Inf\\u0000\"", "-Infinity"),
        ("\\u0000ish:invalid\\u0000", "\\ud800"),
    };

    /// <summary>The open enum `T` of a text (null stays null).</summary>
    internal static T? Enum<T>(string? text) where T : struct => text is null ? null : (T?)Activator.CreateInstance(typeof(T), text);

    /// <summary>The value read as a `T` that a JSON of another type does not hold: such a value is absent (default).</summary>
    internal static T? Lenient<T>(JsonElement element)
    {
        try
        {
            return element.Deserialize<T>(Options);
        }
        catch (Exception error) when (error is JsonException or InvalidOperationException or FormatException)
        {
            return default;
        }
    }

    /// <summary>The member `name` of an object read as a `T` (absent when there is no such member or it holds another type).</summary>
    internal static T? Member<T>(IReadOnlyDictionary<string, JsonElement>? members, string name) =>
        members is not null && members.TryGetValue(name, out var value) ? Lenient<T>(value) : default;

    /// <summary>The text read as a `T` (absent when it is no such JSON).</summary>
    internal static T? Lenient<T>(string? text)
    {
        try
        {
            return text is null ? default : JsonSerializer.Deserialize<T>(text, Options);
        }
        catch (JsonException)
        {
            return default;
        }
    }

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

    private static Task? TaskOf(object? value) => value switch
    {
        Task task => task,
        ValueTask task => task.AsTask(),
        _ when value?.GetType() is { IsGenericType: true } type && type.GetGenericTypeDefinition() == typeof(ValueTask<>) =>
            (Task)type.GetMethod("AsTask")!.Invoke(value, null)!,
        _ => null,
    };

    /// <summary>The arguments of a tool call as the JSON object a host function reads (an absent or non-object value is an empty object).</summary>
    internal static JsonObject ParseArguments(JsonElement element) =>
        element.ValueKind == JsonValueKind.Object ? JsonNode.Parse(element.GetRawText())!.AsObject() : new JsonObject();

    private static readonly IReadOnlyDictionary<string, JsonElement> NoMembers = new Dictionary<string, JsonElement>();

    /// <summary>The members of a JSON object value (empty for null).</summary>
    internal static IReadOnlyDictionary<string, JsonElement> ToObject(object? value) =>
        JsonSerializer.Deserialize<Dictionary<string, JsonElement>>(Encode(value), Options) ?? NoMembers;

    internal static T Decode<T>(JsonElement element)
    {
        if (typeof(T) == typeof(JsonElement)) return (T)(object)element;
        try
        {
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
}

/// <summary>The answer of `ish_ffi_union_variant`.</summary>
internal sealed record UnionVariantReply
{
    [JsonPropertyName("variant")]
    public string? Variant { get; set; }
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

/// <summary>The notice that cancels one host request.</summary>
internal sealed record CancelNotice
{
    [JsonPropertyName("id")]
    public ulong? Id { get; set; }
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
        if (status != 0) HostErrors.Fail("chunk_refused", null, ("status", status));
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
        Codec.Decode<ErrorDetailsReply<T>>(OpenEnvelope(Library.ErrorDetails(code, Codec.Encode(details)))).Details;

    /// <summary>Asks the Rust core which variant of union `unionName` the JSON `value` is.</summary>
    internal static string UnionVariant(string unionName, JsonElement value) =>
        Codec.Decode<UnionVariantReply>(OpenEnvelope(Library.UnionVariant(unionName, Codec.Encode(value)))).Variant ?? HostErrors.Raise<string>("decode_failed", null);

    /// <summary>The milliseconds a wait for `timeout` seconds lasts, as Rust decides (an invalid timeout is its invalid_argument error).</summary>
    internal static long WaitMilliseconds(double? timeout) =>
        Codec.Decode<WaitTimeoutReply>(OpenEnvelope(Library.UnionVariant("WaitTimeout", Codec.Encode(timeout)))).Milliseconds;

    /// <summary>One native call (ish_ffi_call); a call whose token can be cancelled runs as a completion entry so Rust sees the cancellation.</summary>
    internal static JsonElement NativeCall(string operation, string payload, Cancellation? cancel = null, Session? session = null)
    {
        if (cancel is null) return OpenEnvelope(Library.Call(operation, payload), session);
        var request = $"{{\"operation\":{Codec.Encode(operation)},\"payload\":{payload}}}";
        return OpenEnvelope(RunEntry("ish_ffi_call", request, new Session(null, null, false), cancel, 0), session);
    }

    /// <summary>The Rust core's own error for a state the host found (client closed, handler not registered, ...).</summary>
    internal static T Require<T>(string subject, string state, string? name)
    {
        var payload = name is null ? $"{{\"subject\":{Codec.Encode(subject)},\"state\":{Codec.Encode(state)}}}"
            : $"{{\"subject\":{Codec.Encode(subject)},\"state\":{Codec.Encode(state)},\"name\":{Codec.Encode(name)}}}";
        try
        {
            NativeCall("host.state.require", payload);
        }
        catch (IshException error)
        {
            return ErrorTable.Raise<T>(error);
        }
        return HostErrors.StateUnexpected<T>(subject, state);
    }

    /// <summary>The bit a blocking call or-s into the handler mask: Rust then serves its handlers one at a time (the blocking call mask of describe/runtime.json).</summary>
    internal const uint BlockingCallMask = %%blocking_mask%%u;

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

    /// <summary>The handler mask of an agent stream: the blocking forms of the stream set the blocking bit, the async forms do not.</summary>
    internal static uint StreamMask(uint mask, bool allowAsync) => allowAsync ? mask : mask | BlockingCallMask;

    /// <summary>A blocking call: Rust serves its handlers one at a time.</summary>
    internal static string RunEntry(string entry, string payload, Session session, Cancellation? cancel, uint mask) =>
        RunEntryAsync(entry, payload, session, cancel, mask | BlockingCallMask).GetAwaiter().GetResult();

    /// <summary>Opens a retained session: the entry point answers at once and the session lives until its closed notice.</summary>
    internal static JsonElement OpenRetained(string entry, string payload, Session session)
    {
        try
        {
            return OpenEnvelope(Session.Open(entry, payload, session), session);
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
            Discard(data, session);
            throw;
        }
    }

    private static void Discard(JsonElement data, Session session)
    {
        try
        {
            CloseHandle(Codec.Lenient<HandleReply>(data)?.Handle);
        }
        catch
        {
        }
        session.Release();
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
        try
        {
            var ish = error as IshException;
            return Codec.Encode(new FailureReport { Type = error.GetType().Name, Message = error.Message, Code = ish?.Code, Details = ish?.Details });
        }
        catch (Exception)
        {
            return Codec.Encode(new FailureReport { Type = "HostError", Message = error.GetType().Name });
        }
    }
}

/// <summary>What a failed host request tells Rust.</summary>
internal sealed record FailureReport
{
    [JsonPropertyName("type")]
    public string? Type { get; set; }

    [JsonPropertyName("message")]
    public string? Message { get; set; }

    [JsonPropertyName("code")]
    public string? Code { get; set; }

    [JsonPropertyName("details")]
    public IReadOnlyDictionary<string, JsonElement>? Details { get; set; }
}

/// <summary>The handlers of one call (or of a retained session) by callback name, and what ends it.</summary>
internal sealed unsafe class Session
{
    private static readonly IReadOnlyDictionary<string, Route> NoRoutes = new Dictionary<string, Route>();
    private readonly IReadOnlyDictionary<string, Route> _routes;
    private readonly Route? _fallback;
    private readonly bool _allowAsync;
    private readonly Dictionary<string, Action<string?>> _notices;
    private readonly ConcurrentDictionary<ulong, Cancellation> _pending = new();
    private readonly ConcurrentDictionary<ulong, Exception> _failures = new();
    private GCHandle _self;
    private Action? _onClosed;

    /// <summary>The Rust token the call runs under (0: none); the handlers' Cancellations read it.</summary>
    internal ulong CallToken { get; set; }

    /// <summary>The deadline Rust gives each request of the call, in milliseconds (0: none).</summary>
    internal uint CallbackTimeoutMs { get; init; }

    internal Session(IReadOnlyDictionary<string, Route>? routes, Route? fallback, bool allowAsync, params string[] closedNotices)
    {
        _routes = routes ?? NoRoutes;
        _fallback = fallback;
        _allowAsync = allowAsync;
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
        if (_self.IsAllocated) _self.Free();
    }

    /// <summary>Runs the action once the session's closed notice arrived.</summary>
    internal void OnClosed(Action action) => Volatile.Write(ref _onClosed, action);

    /// <summary>The host error of a failed request, for the cause of the call's error.</summary>
    internal Exception? Failure(IReadOnlyDictionary<string, JsonElement>? details) =>
        Codec.Member<ulong?>(details, "callback_id") is { } number && _failures.TryRemove(number, out var error) ? error : null;

    /// <summary>Starts a completion entry point (ish_ffi_spawn_completion) whose notifications reach this session.</summary>
    internal static void Spawn(string entry, string payload, Session session, ulong token, uint mask)
    {
        var status = Library.SpawnCompletion(entry, payload, null, &Notify, session.UserData, token, session.CallbackTimeoutMs, mask);
        if (status != 0) HostErrors.Fail("spawn_failed", null, ("status", status));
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
        var id = Codec.Lenient<CancelNotice>(arguments)?.Id;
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
            // 2: Rust gave it up while this worker started, so its function is not started.
            if (Library.CallbackOnLoop(id, 0) != 2) Answer(id, Begin(id, name, arguments, cancel), cancel);
        }
        catch (Exception error)
        {
            // The error object is kept (the cause of the call's error that names the request) only while Rust may name it: Rust's answer
            // says so (0), and any other answer (a failure its requester answers itself, a request that already ended) drops it.
            _failures[id] = error;
            if (Library.CallbackFail(id, Runtime.Report(error)) != 0) _failures.TryRemove(id, out _);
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
        _routes.TryGetValue(name, out var found) ? found : _fallback ?? Runtime.Require<Route>("handler", "not_registered", name);

    /// <summary>A blocking call refuses a handler registered as asynchronous before it is invoked, and one that answers with a task after;
    /// both through ish_ffi_callback_reject_async (Rust words the error).</summary>
    private void Answer(ulong id, Pending work, Cancellation cancel)
    {
        if (Refuses(work.IsAsync)) Library.CallbackRejectAsync(id);
        else Complete(id, work.Start(), cancel);
    }

    private void Complete(ulong id, Task<string> task, Cancellation cancel)
    {
        if (Refuses(cancel.AnsweredLater || !task.IsCompleted))
        {
            Library.CallbackRejectAsync(id);
            Task.WhenAny(task).Wait(); // it runs already: it keeps its Cancellation, for the request's __ish_cancel notice
        }
        else Library.CallbackComplete(id, task.GetAwaiter().GetResult());
    }

    private bool Refuses(bool pending) => pending && !_allowAsync;
}

/// <summary>The handle of a class: closed by Close (when owned) or, as the finalizer, told to Rust as no longer referred to when the class is garbage collected.</summary>
internal sealed class HandleCell
{
    private readonly string _id;
    private readonly bool _owned;
    private readonly string _label;
    private int _closed;

    internal HandleCell(string id, bool owned, string label)
    {
        _id = id;
        _owned = owned;
        _label = label;
    }

    /// <summary>Whether the handle was closed (a local read: no ABI call).</summary>
    internal bool IsClosed => Volatile.Read(ref _closed) != 0;

    internal string Id() => Volatile.Read(ref _closed) != 0 ? Runtime.Require<string>("handle", "closed", _label) : _id;

    /// <summary>The id of a stream; a closed stream is Rust's stream_closed state.</summary>
    internal string OpenStream() => Volatile.Read(ref _closed) != 0 ? Runtime.Require<string>("stream", "closed", null) : _id;

    internal void Close()
    {
        GC.SuppressFinalize(this);
        if (Interlocked.Exchange(ref _closed, 1) != 0 || !_owned) return;
        _answer = Runtime.NativeCall("handle.close", $"{{\"handle\":{Codec.Encode(_id)}}}");
    }

    private object? _answer;

    /// <summary>What Rust answered to the close; null before it.</summary>
    internal JsonElement? CloseAnswer => (JsonElement?)Volatile.Read(ref _answer);

    /// <summary>The finalizer: tells Rust the SDK no longer refers to the handle (`%%handle_release%%`), best effort, never raising.</summary>
    ~HandleCell()
    {
        if (!_owned || Volatile.Read(ref _closed) != 0) return;
        try
        {
            Runtime.NativeCall("%%handle_release%%", $"{{\"handle\":{Codec.Encode(_id)}}}");
        }
        catch
        {
        }
    }
}

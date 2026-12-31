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

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options)
    {
        // the bits of the value under a mark no number is written as; Rust writes the float's text (`WireFloats`)
        var bits = value is double wide ? $"{BitConverter.DoubleToUInt64Bits(wide)}e+9998" : $"{BitConverter.SingleToUInt32Bits(float.CreateChecked(value))}e+9994";
        writer.WriteRawValue(bits, true);
    }
}

/// <summary>
/// System.Text.Json would replace a lone surrogate with U+FFFD, so a text holding a surrogate is written as the escapes of its code units and Rust
/// judges it where it reads it; a member name cannot be written so, and Rust refuses one that is not Unicode here (`WireUtf16`).
/// </summary>
internal sealed class TextConverter : JsonConverter<string>
{
    public override string? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => reader.GetString();

    private static string Unicode(string value)
    {
        if (!value.Any(char.IsSurrogate) || string.Concat(value.EnumerateRunes()) == value) return value;
        // Debug text asks nothing of Rust before `DebugText`: a value holding such a name is one the serializer cannot write (this throws).
        if (Codec.Debugging) _ = new UTF8Encoding(false, true).GetByteCount(value);
        return Runtime.OpenEnvelope(Library.UnionVariant("WireUtf16", JsonSerializer.Serialize(value.Select(c => (int)c)))).GetProperty("text").GetString()!;
    }

    public override void Write(Utf8JsonWriter writer, string value, JsonSerializerOptions options) =>
        writer.WriteRawValue(value.Any(char.IsSurrogate) ? $"\"{string.Concat(value.Select(c => $"\\u{(int)c:x4}"))}\"" : $"\"{JsonEncodedText.Encode(value, options.Encoder)}\"", true);

    public override void WriteAsPropertyName(Utf8JsonWriter writer, string value, JsonSerializerOptions options) => writer.WritePropertyName(Unicode(value));
}

/// <summary>A date in a request: only JSON values are sent (runtime.json json_codec), so writing one fails the call with encode_failed, as in every
/// SDK; a date goes as the text the caller chose. (No generated type has a date member, so none is read either.)</summary>
internal sealed class RefusedDate<T> : JsonConverter<T>
{
    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => Codec.Decode<T>(Runtime.OpenEnvelope(Library.UnionVariant("WireDateRead", "null")));
    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) =>
        writer.WriteRawValue(Codec.Debugging ? "\"\\ud800\"" /* refused by DebugText */ : Runtime.OpenEnvelope(Library.UnionVariant("WireDate", "null")).GetRawText());
}

/// <summary>What a request holds beside its values: a member named `Key` whose list starts with `Number`, a number beyond every float,
/// so nothing a caller gives is taken for it. Rust folds it away and decides what is sent. `Omit` stands for a member that holds no
/// value.</summary>
[JsonConverter(typeof(MarkConverter))]
internal sealed record Mark(string Text)
{
    internal const string Key = "\u0000ish";
    internal static readonly Mark Number = new("1e+9990");
    internal static readonly Dictionary<string, object> Omit = new() { [Key] = new object[] { Number } };
}

internal sealed class MarkConverter : JsonConverter<Mark>
{
    public override Mark Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => HostErrors.Raise<Mark>("decode_failed", null);

    public override void Write(Utf8JsonWriter writer, Mark value, JsonSerializerOptions options) => writer.WriteRawValue(value.Text, true);
}

/// <summary>An open enum is a string: any string is carried to Rust, which validates it.</summary>
internal sealed class OpenEnumConverter<T> : JsonConverter<T> where T : struct
{
    private static readonly ConstructorInfo Make = typeof(T).GetConstructor([typeof(string)])!;
    private static readonly PropertyInfo Text = typeof(T).GetProperty("Value")!;

    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        if (reader.TokenType != JsonTokenType.String) HostErrors.Fail("decode_failed", null);
        return (T)Make.Invoke([reader.GetString()!]);
    }

    // `given ? new SessionMode(text) : null` holds null: a text converts to the type, null too.
    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options)
    {
        if (Text.GetValue(value) is string text) JsonSerializer.Serialize(writer, text, options);
        else JsonSerializer.Serialize(writer, Mark.Omit, options);
    }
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
        return Variants.TryGetValue(Codec.Variant(Union, root), out var decode) ? decode(root, options) : HostErrors.Raise<T>("decode_failed", null);
    }

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => JsonSerializer.Serialize(writer, value, value.GetType(), options);
}

/// <summary>A handle member of a request is typed as the object that holds the handle; on the wire it is that object's handle id.</summary>
internal sealed class HandleConverter<T> : JsonConverter<T> where T : class
{
    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>
        Unreadable<T>();

    internal static R Unreadable<R>() => HostErrors.Raise<R>("decode_failed", null);

    /// <summary>The class's own `Handle()`, as a delegate: Rust's error for a closed handle is raised as it is.</summary>
    internal static readonly Func<T, string> Id = typeof(T).GetMethod("Handle", BindingFlags.Instance | BindingFlags.NonPublic | BindingFlags.Public)!.CreateDelegate<Func<T, string>>();

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => writer.WriteStringValue(Id(value));
}

/// <summary>A list of handle members: the handle ids of the objects.</summary>
internal sealed class HandleListConverter<T> : JsonConverter<IReadOnlyList<T>> where T : class
{
    public override IReadOnlyList<T> Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>
        HandleConverter<T>.Unreadable<IReadOnlyList<T>>();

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
        // the text the value was read from: an escape of a surrogate is kept (WriteTo cannot write one without its partner) and Rust judges it
        writer.WriteRawValue(value.ValueKind == JsonValueKind.Undefined ? "null" : value.GetRawText(), true);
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
    private int _released;
    private readonly ulong _listeners;
    private readonly Dictionary<ulong, Action> _callbacks = new();

    internal readonly ulong Request; // the host request this was made for (0: none)

    /// <summary>A cancellation nobody has fired.</summary>
    public Cancellation()
    {
        Token = Library.CancellationTokenCreate();
        _listeners = Listener(new { action = "new", token = Token }).GetProperty("id").GetUInt64();
    }

    internal Cancellation(ulong? parent, ulong request = 0)
    {
        Request = request;
        Token = Runtime.OpenEnvelope(Library.UnionVariant("ChildToken", Codec.Encode(parent))).GetProperty("id").GetUInt64();
        _listeners = Listener(new { action = "new", token = Token }).GetProperty("id").GetUInt64();
    }

    private static JsonElement Listener(object command) => Runtime.OpenEnvelope(Library.UnionVariant("HostListeners", Codec.Encode(command)));
    ~Cancellation()
    {
        try
        {
            Listener(new { action = "dispose", id = _listeners });
            Library.CancellationTokenRelease(Token);
        }
        catch (Exception error) { Runtime.Unheard(error); } // a finalizer never raises
    }

    /// <summary>The Rust token this Cancellation owns (a call given the Cancellation runs under it).</summary>
    internal ulong Token { get; }

    /// <summary>Releases the id of the Rust token; whoever keeps the Cancellation still reads and cancels it, and the finalizer disposes the rest.</summary>
    internal void Release()
    {
        if (Interlocked.Exchange(ref _released, 1) != 0) return;
        Library.CancellationTokenRelease(Token);
        GC.KeepAlive(this);
    }

    /// <summary>Cancels: the Rust token is cancelled and every registered callback runs once; later calls do nothing.</summary>
    public void Cancel() => Fire(callback => callback());

    /// <summary>Cancels the token and gives each callback registered on it to `run`.</summary>
    internal void Fire(Action<Action> run)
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
        foreach (var callback in callbacks) run(callback);
    }

    /// <summary>Whether the token Rust holds is cancelled (the call's too, for the Cancellation a handler receives).</summary>
    public bool IsCancelled()
    {
        var cancelled = Library.CancellationTokenIsCancelledId(Token) != 0;
        GC.KeepAlive(this);
        return cancelled;
    }

    /// <summary>
    /// Blocks until cancelled or the timeout, in seconds, passes (no timeout: the longest wait); whether it was cancelled. Rust decides how
    /// long the wait lasts (`ish_ffi_union_variant("WaitTimeout", ..)`): a negative or non-finite timeout is its invalid_argument and a timeout
    /// beyond the longest delay a host timer accepts waits that long.
    /// </summary>
    public bool Wait(double? timeout = null)
    {
        var limit = TimeSpan.FromMilliseconds(Runtime.WaitMilliseconds(timeout));
        var cancelled = Listener(new { action = "wait", id = _listeners, milliseconds = (ulong)limit.TotalMilliseconds }).GetBoolean();
        GC.KeepAlive(this);
        return cancelled;
    }

    /// <summary>Runs `callback` when cancelled (at once when it already is); returns the action that unregisters it.</summary>
    public Action OnCancel(Action callback)
    {
        lock (_gate)
        {
            var key = JsonSerializer.Deserialize<ulong?>(Listener(new { action = "add", id = _listeners, async_void = Core.AsyncVoid(callback) }).GetProperty("subscription").GetRawText());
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
    private CancellationTokenRegistration _registration;

    internal TaskLink(Cancellation? cancellation, CancellationToken token)
    {
        Cancellation = cancellation;
        if (token.CanBeCanceled) Own(cancellation, token);
    }

    internal Cancellation? Cancellation { get; private set; }

    private void Own(Cancellation? cancellation, CancellationToken token)
    {
        var owned = new Cancellation(cancellation?.Token); // Rust's child token: cancelled with the caller's, not the other way
        _owned = owned;
        Cancellation = owned;
        _registration = token.Register(owned.Cancel);
    }

    public void Dispose()
    {
        _registration.Dispose();
        _owned?.Release();
    }
}

/// <summary>The one JSON codec: every request, response, handler argument and handler result goes through it.</summary>
internal static class Codec
{
    internal static readonly JsonSerializerOptions Options = Create();

    private static JsonSerializerOptions Create()
    {
        var options = new JsonSerializerOptions
        {
            Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
            MaxDepth = int.MaxValue,
            TypeInfoResolver = new DefaultJsonTypeInfoResolver { Modifiers = { AddWireOnlyMembers, WriteRecordedNulls } },
        };
        options.Converters.Add(new FloatConverter<double>());
        options.Converters.Add(new FloatConverter<float>());
        options.Converters.Add(new FloatConverter<Half>());
        options.Converters.Add(new TextConverter());
        options.Converters.Add(new JsonValueConverter());
        options.Converters.Add(new RefusedDate<DateTime>());
        options.Converters.Add(new RefusedDate<DateTimeOffset>());
        options.Converters.Add(new RefusedDate<DateOnly>());
        options.Converters.Add(new RefusedDate<TimeOnly>());
        return options;
    }

    internal static JsonElement Null { get; } = Parse("null");

    /// <summary>The members of a decoded value that Rust sent as an explicit null: written back as null (any other unset member is omitted).</summary>
    private static readonly ConditionalWeakTable<object, HashSet<string>> Nulls = new();

    /// <summary>The members the SDK fills (a handle, the registered handlers) are internal: the codec reads and writes them for Rust, while no
    /// printed or serialised form a caller makes of the value has them.</summary>
    private static void AddWireOnlyMembers(JsonTypeInfo info)
    {
        if (!WireOnly.Members.TryGetValue(info.Type, out var members)) return;
        foreach (var (key, type, get, set) in members)
        {
            var property = info.CreateJsonPropertyInfo(type, key);
            property.IsExtensionData = key == "Extra";
            property.Get = get;
            property.Set = set;
            info.Properties.Add(property);
        }
    }

    private static bool NullSent(JsonPropertyInfo property) =>
        property.AttributeProvider?.GetCustomAttributes(typeof(JsonIgnoreAttribute), false).OfType<JsonIgnoreAttribute>().Any(ignore => ignore.Condition == JsonIgnoreCondition.Never) == true;

    private static bool EmptyUnset(JsonPropertyInfo property) =>
        property.AttributeProvider?.IsDefined(typeof(EmptyUnsetAttribute), false) == true;

    /// <summary>Every object of a wire type says of itself which members are left out while null (all but a required any-JSON member,
    /// unless it arrived as null) and which while an empty text.</summary>
    private static void WriteRecordedNulls(JsonTypeInfo info)
    {
        if (info.Kind != JsonTypeInfoKind.Object || !WireOnly.Names.ContainsKey(info.Type)) return;
        var optional = info.Properties.Where(property => !NullSent(property)).Select(property => property.Name).ToArray();
        var plain = info.Properties.Where(EmptyUnset).Select(property => property.Name).ToArray();
        foreach (var property in info.Properties) property.ShouldSerialize = null;
        var record = info.CreateJsonPropertyInfo(typeof(object[]), Mark.Key);
        record.Get = owner => new object[] { Mark.Number, NoMembers, NoMembers, Nulls.GetOrCreateValue(owner), optional, plain };
        info.Properties.Add(record);
    }

    /// <summary>Records, in a value decoded from `element`, the known members that arrived as an explicit null (and those of the values inside it).</summary>
    private static void DecodeNulls(object? value, JsonElement element)
    {
        switch (element.ValueKind, value)
        {
            case (JsonValueKind.Array, System.Collections.IList list): DecodeNullsOfList(list, element); break;
            case (JsonValueKind.Object, object held): DecodeNullsOfObject(held, element); break;
        }
    }

    /// <summary>The values of a map and the members of a struct.</summary>
    private static void DecodeNullsOfObject(object held, JsonElement element)
    {
        if (held is System.Collections.IDictionary map) foreach (var entry in element.EnumerateObject()) DecodeNulls(map[entry.Name], entry.Value);
        else if (WireOnly.Names.ContainsKey(held.GetType())) DecodeNullsOfMembers(Options.GetTypeInfo(held.GetType()), held, element);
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
        foreach (var member in element.EnumerateObject()) DecodeNullsOfMember(info, value, member);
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
    internal static string Encode(object? value) => Ask("WireRequest", value).GetString()!;

    [ThreadStatic] internal static bool Debugging;

    /// <summary>What Rust's `union` answers for a value as the serializer writes it.</summary>
    internal static JsonElement Ask(string union, object? value)
    {
        Debugging = union.StartsWith("Debug", StringComparison.Ordinal);
        var buffer = new System.Buffers.ArrayBufferWriter<byte>();
        try
        {
            // the writer's own depth guard ends a value that refers to itself; the limit of a request is Rust's
            using var writer = new Utf8JsonWriter(buffer, new() { Encoder = Options.Encoder });
            JsonSerializer.Serialize<object?>(writer, value, Options);
        }
        catch (Exception error) when (error is JsonException or NotSupportedException or InvalidOperationException or ArgumentException)
        {
            // Debug text never fails: Rust words what stands for a value the serializer cannot write.
            if (!Debugging) return HostErrors.Raise<JsonElement>("encode_failed", error);
            return Runtime.OpenEnvelope(Library.UnionVariant(union, "{\"unwritable\":true}"));
        }
        return Runtime.OpenEnvelope(Library.UnionVariant(union, Encoding.UTF8.GetString(buffer.WrittenSpan)));
    }

    /// <summary>Reads the named text or unsigned callback identifier from a host message.</summary>
    internal static JsonElement Selected(string field, string text) =>
        Runtime.OpenEnvelope(Library.UnionVariant("WireSelected:" + field, text)).GetProperty("key");
    internal static JsonElement SelectedId(string field, string text) =>
        Runtime.OpenEnvelope(Library.UnionVariant("WireSelectedId:" + field, text)).GetProperty("key");

    internal static JsonElement ToElement(object? value) => Parse(Encode(value));

    /// <summary>The answer of a function whose type allows any value: a task is asynchronous work, never a value of its own. Rust is told once,
    /// whether or not the task has ended, and refuses it in a blocking call; the task runs already, so it is waited for and its value is not sent.</summary>
    internal static Task<JsonElement> Answer(object? value, Cancellation cancel)
    {
        if (TaskOf(value) is not { } later) return Task.FromResult(ToElement(value));
        return Runtime.HostAccepted("await", Library.CallbackAnswersLater(cancel.Request)) ? Awaited(later) : later.ContinueWith(done => { done.GetAwaiter().GetResult(); return Null; }, TaskScheduler.Default);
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

    /// <summary>The arguments of a tool call as the JSON object a host function reads, by Rust's rule (`ToolArguments`).</summary>
    internal static JsonObject ParseArguments(JsonElement element) =>
        JsonNode.Parse(Runtime.OpenEnvelope(Library.UnionVariant("ToolArguments", element.ValueKind == JsonValueKind.Undefined ? "null" : element.GetRawText())).GetRawText())!.AsObject();

    private static readonly IReadOnlyDictionary<string, JsonElement> NoMembers = new Dictionary<string, JsonElement>();

    /// <summary>The raw members of a record of details the caller made: Rust's reading of what is written for it, judged as a request is.</summary>
    internal static IReadOnlyDictionary<string, JsonElement> ToObject(object record) =>
        JsonSerializer.Deserialize<Dictionary<string, JsonElement>>(Runtime.OpenEnvelope(Library.UnionVariant("RecordDetails", Encode(record))).GetProperty("members").GetRawText(), Options) ?? NoMembers;

    internal static T? Shorthand<T>(ref Utf8JsonReader reader, JsonSerializerOptions options, string field) =>
        JsonSerializer.Deserialize<T>(Runtime.OpenEnvelope(Library.UnionVariant("WireShorthand:" + field, JsonSerializer.Deserialize<JsonElement>(ref reader).GetRawText())).GetRawText(), options);

    /// <summary>An answer of a wire type, judged by Rust in one call: its shape, its bytes and the variant of every union in it, which each
    /// union object then records.</summary>
    private static JsonElement DecodeShape<T>(JsonElement element)
    {
        if (!WireOnly.Names.TryGetValue(typeof(T), out var name) || element.ValueKind is not (JsonValueKind.Object or JsonValueKind.Null)) return element;
        var input = JsonSerializer.Serialize(new { type = new { k = "type", name }, tag = "unions", value = element }, Unlimited);
        return Runtime.OpenEnvelope(Library.UnionVariant("WireDecode", input)).GetProperty("value");
    }

    private static readonly JsonSerializerOptions Unlimited = new() { MaxDepth = int.MaxValue };

    /// <summary>The variant Rust recorded in a union object it judged; null in an object without its record.</summary>
    private static string? Recorded(JsonElement value) => value.EnumerateObject()
        .Where(member => member.NameEquals(Mark.Key) && member.Value.ValueKind == JsonValueKind.Array && member.Value[0].GetRawText() == Mark.Number.Text)
        .Select(member => member.Value[1].GetString())
        .FirstOrDefault();

    internal static string Variant(string union, JsonElement value) => Recorded(value) ?? Runtime.UnionVariant(union, value);

    internal static T Decode<T>(JsonElement element)
    {
        if (typeof(T) == typeof(JsonElement)) return (T)(object)element;
        try
        {
            element = DecodeShape<T>(element);
            var decoded = element.Deserialize<T>(Options) ?? HostErrors.Raise<T>("decode_failed", null);
            DecodeNulls(decoded, element);
            return decoded;
        }
        catch (Exception error) when (error is not IshException)
        {
            return HostErrors.Raise<T>("decode_failed", error);
        }
    }
}

/// <summary>A native answer: success with data, or failure with the error's message, code and details.</summary>
internal sealed record Envelope(
    [property: JsonPropertyName("ok")] bool? Ok, [property: JsonPropertyName("data")] JsonElement? Data,
    [property: JsonPropertyName("error")] string? Error, [property: JsonPropertyName("code")] string? Code,
    [property: JsonPropertyName("details")] Dictionary<string, JsonElement>? Details, [property: JsonPropertyName("cause")] string? Cause);

/// <summary>The answer of `ish_ffi_error_details`.</summary>
internal sealed record ErrorDetailsReply<T>([property: JsonPropertyName("details")] T? Details);

/// <summary>Streams the chunks of a host model's answer to Rust.</summary>
public sealed class ModelChunks
{
    private readonly ulong _id;

    internal ModelChunks(ulong id) => _id = id;

    /// <summary>Sends one partial text of the answer; the handler's result is the final value. A chunk Rust refuses raises its `chunk_refused` error (Rust names the reason from the status).</summary>
    public void Send(string text)
    {
        var status = Library.CallbackChunk(_id, text);
        Runtime.CheckStatus("chunk", status);
    }
}

/// <summary>The work one request asks of a handler: whether the handler was registered as asynchronous (known before it is invoked) and the start
/// that invokes it and answers the result as JSON text.</summary>
internal readonly record struct Pending(bool IsAsync, Func<Task<string>> Start);

/// <summary>What a route does with one request: it finds the handler without invoking it.</summary>
internal delegate Pending Route(string name, JsonElement arguments, Cancellation cancel, ulong id);

internal static class Runtime
{
    /// <summary>What runs while a scope or a loop is left. An exception of its body may be under way and C# keeps only one, so a failure here is
    /// told to Rust and never replaces it (`Close` raises it).</summary>
    internal static void Leave(Action leave)
    {
        try { leave(); }
        catch (Exception error) { Unheard(error); }
    }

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
            return JsonSerializer.Deserialize<Envelope>(text, Codec.Options)!; // Rust normalised it: it is an object
        }
        catch (JsonException error)
        {
            return HostErrors.Raise<Envelope>("envelope_malformed", error);
        }
    }

    /// <summary>The handle a creating call answered: Rust's answer carries it; an answer without one is the catalogue's no_handle.</summary>
    internal static string HandleOf(string? handle) =>
        OpenEnvelope(Library.UnionVariant("OpenedHandle", Codec.Encode(new { handle }))).GetProperty("handle").GetString()!;

    /// <summary>The typed details of an error: Rust's answer (`ish_ffi_error_details`), null when it gives none.</summary>
    internal static T? ErrorDetails<T>(string? code, IReadOnlyDictionary<string, JsonElement> details) where T : class =>
        Library._library == 0 ? JsonSerializer.Deserialize<T>(JsonSerializer.Serialize(details.Where(Reads<T>).ToDictionary())) : Codec.Decode<ErrorDetailsReply<T>>(OpenEnvelope(Library.ErrorDetails(code, Codec.Encode(details)))).Details;

    /// <summary>With no library (a failure of the loader) there is nothing to read the members with: a member of another type is left out.</summary>
    private static bool Reads<T>(KeyValuePair<string, JsonElement> member)
    {
        try { return JsonSerializer.Deserialize<T>(JsonSerializer.Serialize(new[] { member }.ToDictionary())) is not null; }
        catch (JsonException) { return false; }
    }

    /// <summary>Asks the Rust core which variant of union `unionName` the JSON `value` is.</summary>
    internal static string UnionVariant(string unionName, JsonElement value) =>
        OpenEnvelope(Library.UnionVariant(unionName, Codec.Encode(value))).GetProperty("variant").GetString()!;

    internal static string DebugText(object? value, string union) =>
        Codec.Ask(union, value).GetProperty("text").GetString()!;

    /// <summary>The milliseconds a wait for `timeout` seconds lasts, as Rust decides (an invalid timeout is its invalid_argument error).</summary>
    internal static long WaitMilliseconds(double? timeout) =>
        OpenEnvelope(Library.UnionVariant("WaitTimeout", Codec.Encode(timeout))).GetProperty("milliseconds").GetInt64();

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
        var answer = OpenEnvelope(Library.UnionVariant("HostRequire", Codec.Encode(new { subject, state, name })));
        return Refused<T>(answer.GetProperty("failure"));
    }

    /// <summary>Throws the error an answer of the Rust core carries.</summary>
    internal static T Refused<T>(JsonElement failure) => ErrorTable.Raise<T>(ErrorTable.FromEnvelope(Codec.Decode<Envelope>(failure), null));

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

    /// <summary>One pull of a stream on this thread (`ish_ffi_host_stream_wait`), as a call with nothing to cancel is made.</summary>
    internal static unsafe string PullHere(string request) => Library.HostStreamWait(request, null, null, null)!;

    internal static bool HostAccepted(string kind, int status) =>
        OpenEnvelope(Library.UnionVariant("HostStatus:" + kind, Codec.Encode(status))).GetProperty("accepted").GetBoolean();

    /// <summary>Raises Rust's error for a completion status that refuses the chunk or the start of a call.</summary>
    internal static void CheckStatus(string kind, int status)
    {
        if (OpenEnvelope(Library.UnionVariant("HostStatus:" + kind, Codec.Encode(status))).TryGetProperty("failure", out var failure))
            ErrorTable.Raise<object>(ErrorTable.FromEnvelope(Codec.Decode<Envelope>(failure), null));
    }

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

    /// <summary>An error nobody waits for (a release, a notice) is Rust's to report.</summary>
    internal static void Unheard(Exception error)
    {
        try { Library.Load(); }
        catch (Exception) { return; } // not loaded: every call that needs the library raises the load failure
        Library.UnionVariant("HostUnheard", Report(error));
    }

    /// <summary>
    /// A handler's failure report, of what this SDK holds: the error's text (`message`, left out when its Message throws), its type name
    /// (`fallback`), and for a typed ISH error its `code` and `details`. Details that cannot be written are left out, which Rust is told: the
    /// request is always answered. Rust names an error without a message and reads the details.
    /// </summary>
    internal static string Report(Exception error)
    {
        string Build(object input) => OpenEnvelope(Library.UnionVariant("HostFailureReport", Codec.Encode(input))).GetProperty("report").GetRawText();
        var (ish, message, fallback) = (error as IshException, default(string), error.GetType().Name);
        try { message = error.Message; } catch (Exception) { }
        try
        {
            return Build(new { message, fallback, code = ish?.Code, details = ish?.RawDetails });
        }
        catch (Exception)
        {
            return Build(new { message, fallback, code = ish?.Code, details_unwritable = true });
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
    private readonly string[] _closedNotices;
    private readonly ConcurrentDictionary<ulong, Cancellation> _pending = new();
    private readonly ConcurrentDictionary<ulong, Exception> _failures = new();
    private readonly ulong _causeId;
    private GCHandle _self;

    /// <summary>The Rust token the call runs under (0: none); the handlers' Cancellations read it.</summary>
    internal ulong CallToken { get; set; }

    internal Session(IReadOnlyDictionary<string, Route>? routes, Route? fallback, params string[] closedNotices)
    {
        _causeId = Causes("new", 0, null).GetProperty("session").GetUInt64();
        _routes = routes ?? NoRoutes;
        _fallback = fallback;
        _closedNotices = closedNotices;
        _notices = new() { ["cancel"] = Cancel, ["done"] = Finished, ["closed"] = Closed };
        _self = GCHandle.Alloc(this);
    }

    internal TaskCompletionSource<string> Done { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);

    /// <summary>The pointer Rust keeps as user_data: a handle to this session, valid until `Release` after the last notification.</summary>
    internal void* UserData => (void*)GCHandle.ToIntPtr(_self);

    internal void Release()
    {
        Causes("retire", _causeId);
        lock (_pending) { if (_self.IsAllocated) _self.Free(); } // once, whoever asks first
    }

    private static JsonElement Causes(string action, ulong session, ulong? id = null) =>
        Runtime.OpenEnvelope(Library.UnionVariant("HostCauses", Codec.Encode(new { action, session, id = id?.ToString() })));

    /// <summary>Does what Rust says follows an outcome of this session's stream (StreamDisposition); true when the stream is over.</summary>
    internal bool Follow(string outcome)
    {
        var cleanup = Runtime.OpenEnvelope(Library.UnionVariant("StreamDisposition", Codec.Encode(outcome)));
        if (cleanup.GetProperty("drop_causes").GetBoolean()) { Causes("forget", _causeId); _failures.Clear(); }
        return cleanup.GetProperty("end_session").GetBoolean();
    }

    ~Session() => Runtime.Leave(() => Causes("forget", _causeId));

    /// <summary>The host error of a failed request, for the cause of the call's error.</summary>
    internal Exception? Failure(IReadOnlyDictionary<string, JsonElement>? details)
    {
        var id = JsonSerializer.Deserialize<ulong?>(Codec.SelectedId("callback_id", Codec.Encode(details)).GetRawText());
        if (id is null) return null;
        var state = Causes("take_local", _causeId, id);
        if (!state.GetProperty("found").GetBoolean()) return null;
        if (state.GetProperty("remove").GetBoolean()) { _failures.TryRemove(id.Value, out var error); return error; }
        _failures.TryGetValue(id.Value, out var kept); return kept;
    }

    /// <summary>Starts a completion entry point (ish_ffi_spawn_completion) whose notifications reach this session.</summary>
    internal static void Spawn(string entry, string payload, Session session, ulong token, uint mask) =>
        Runtime.CheckStatus("spawn", Library.SpawnCompletion(entry, payload, null, &Notify, session.UserData, token, 0, mask));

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
        catch (Exception error)
        {
            Runtime.Unheard(error);
        }
    }

    private static string? Utf8(byte* text) => Marshal.PtrToStringUTF8((nint)text);

    /// <summary>A notice (id 0) is told to the session; a request runs on its own worker so the native thread is never blocked.</summary>
    internal void Receive(ulong id, string name, string? arguments)
    {
        var kind = Runtime.OpenEnvelope(Library.UnionVariant("HostNotify", Codec.Encode(new { id, name, closed = _closedNotices }))).GetProperty("kind").GetString()!;
        if (kind == "request") Spawn(id, name, arguments);
        else if (_notices.TryGetValue(kind, out var tell)) tell(arguments);
    }

    private void Spawn(ulong id, string name, string? arguments)
    {
        // Registered here, on Rust's thread, so a __ish_cancel notice that follows always finds the request.
        var cancel = new Cancellation(CallToken, id);
        _pending[id] = cancel;
        try
        {
            Task.Factory.StartNew(() => Serve(id, name, arguments, cancel), CancellationToken.None, TaskCreationOptions.LongRunning, TaskScheduler.Default);
        }
        catch (Exception error)
        {
            _pending.TryRemove(id, out _);
            cancel.Release();
            FailRequest(id, error);
        }
    }

    private void Cancel(string? arguments)
    {
        var id = JsonSerializer.Deserialize<ulong?>(Codec.SelectedId("id", string.Concat(arguments)).GetRawText());
        if (id is not null && _pending.TryGetValue(id.Value, out var cancel)) Task.Run(() => Runtime.Leave(() => cancel.Fire(Runtime.Leave))); // a failed cancel and each callback's are warnings
    }

    private void Finished(string? arguments)
    {
        Done.TrySetResult(arguments!);
        Release();
    }

    /// <summary>The session ends here: Rust sends nothing more.</summary>
    private void Closed(string? arguments) => Release();

    private void Serve(ulong id, string name, string? arguments, Cancellation cancel)
    {
        try
        {
            if (Runtime.HostAccepted("on_loop", Library.CallbackOnLoop(id, 0))) Answer(id, Begin(id, name, arguments, cancel));
        }
        catch (Exception error)
        {
            FailRequest(id, error);
        }
        finally
        {
            _pending.TryRemove(id, out _);
            cancel.Release();
        }
    }

    private void FailRequest(ulong id, Exception error)
    {
        // Retain the cause only while Rust may name this request.
        _failures[id] = error;
        Causes("keep", _causeId, id);
        if (!Runtime.HostAccepted("failure", Library.CallbackFail(id, Runtime.Report(error))) &&
            Causes("drop", _causeId, id).GetProperty("remove").GetBoolean()) _failures.TryRemove(id, out _);
    }

    private Pending Begin(ulong id, string name, string? arguments, Cancellation cancel)
    {
        var value = Codec.Parse(arguments);
        return RouteOf(name)(name, value, cancel, id);
    }

    private Route RouteOf(string name)
    {
        var choice = Runtime.OpenEnvelope(Library.UnionVariant("HostDispatch", Codec.Encode(new { name, names = _routes.Keys, fallback = _fallback is not null })));
        if (choice.TryGetProperty("failure", out var failure)) return Runtime.Refused<Route>(failure);
        return _routes.Values.Append(_fallback!).ElementAt(choice.GetProperty("index").GetInt32());
    }

    /// <summary>Answers a request, once its work has ended. A handler registered as asynchronous is invoked only when Rust says that its call waits
    /// for it (0); any other answer means that Rust ended the request.</summary>
    private static void Answer(ulong id, Pending work)
    {
        if (work.IsAsync && !Runtime.HostAccepted("await", Library.CallbackAnswersLater(id))) return;
        Library.CallbackComplete(id, work.Start().GetAwaiter().GetResult());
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

    /// <summary>A command about this cell's handle: the finalizer cannot release the handle before Rust answered.</summary>
    private JsonElement Send(object command)
    {
        try { return Call(command); }
        finally { GC.KeepAlive(this); }
    }

    private string Read(string subject)
    {
        return Send(new { action = "read", id = _key, subject, name = subject == "handle" ? _label : null }).GetProperty("handle").GetString()!;
    }

    /// <summary>A loop over this stream was left: Rust closes one that has not stopped (and reports a close that failed).</summary>
    internal void Leave(Action? closed = null) => Runtime.Leave(() => { if (Runtime.OpenEnvelope(Send(new { action = "leave", id = _key }).GetString()!).GetProperty("closed").GetBoolean()) closed?.Invoke(); });

    /// <summary>The token of an enumeration was cancelled: Rust stops the stream's subscription, refuses the loop's later pulls as cancelled and says whether that closes it.</summary>
    internal void OnEnumerationCancelled(Action close)
    {
        if (Send(new { action = "cancel_iteration", id = _key }).GetProperty("close").GetBoolean()) ThreadPool.QueueUserWorkItem(_ => Runtime.Leave(close));
    }

    /// <summary>The cell Rust holds the handle in (a loop's pull names it).</summary>
    internal ulong Key => _key;

    internal string Id() => Read("handle");
    internal string OpenStream() => Read("stream");

    internal void Close() => Runtime.OpenEnvelope(Send(new { action = "close_native", id = _key }).GetString());

    internal T Member<T>(string field) => ReadMember<T>("member", field);
    internal T CloseMember<T>(string field) => ReadMember<T>("close_member", field);

    private T ReadMember<T>(string action, string field)
    {
        var value = Send(new { action, id = _key, field, subject = "handle", name = _label }); // Rust refuses `member` of a closed handle
        return value.ValueKind == JsonValueKind.Null ? default! : Codec.Decode<T>(value);
    }

    ~HandleCell()
    {
        try { Call(new { action = "dispose_native", id = _key }); }
        catch (Exception error) { Runtime.Unheard(error); }
    }
}

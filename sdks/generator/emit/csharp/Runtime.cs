#nullable enable
// The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge. It follows the runtime
// description (sdks/generator/describe/runtime.json) exactly as the other SDKs do; nothing here knows an operation's shape.

using System.Collections.Concurrent;
using System.Reflection;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Encodings.Web;
using System.Text.Json;
using System.Text.Json.Serialization;
using Ish.Harness.Native;

namespace Ish.Harness;

/// <summary>Writes a 64-bit float; a non-finite value is written as the bare token NaN, Infinity or -Infinity so Rust refuses it itself.</summary>
internal sealed class FloatConverter : JsonConverter<double>
{
    public override double Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => reader.GetDouble();

    public override void Write(Utf8JsonWriter writer, double value, JsonSerializerOptions options)
    {
        if (double.IsNaN(value)) writer.WriteRawValue("NaN", true);
        else if (double.IsPositiveInfinity(value)) writer.WriteRawValue("Infinity", true);
        else if (double.IsNegativeInfinity(value)) writer.WriteRawValue("-Infinity", true);
        else writer.WriteNumberValue(value);
    }
}

/// <summary>An open enum is a string: any string is carried to Rust, which validates it.</summary>
internal sealed class OpenEnumConverter<T> : JsonConverter<T> where T : struct
{
    private static readonly ConstructorInfo Make = typeof(T).GetConstructor([typeof(string)])!;
    private static readonly PropertyInfo Text = typeof(T).GetProperty("Value")!;

    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        if (reader.TokenType != JsonTokenType.String) Errors.Fail("invalid_argument", $"invalid type: expected a string for {typeof(T).Name}");
        return (T)Make.Invoke([reader.GetString()!]);
    }

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => writer.WriteStringValue((string?)Text.GetValue(value) ?? "");
}

/// <summary>The variants of a union, in the order they are tried.</summary>
[AttributeUsage(AttributeTargets.Class)]
internal sealed class IshUnionAttribute(params Type[] variants) : Attribute
{
    public Type[] Variants { get; } = variants;
}

/// <summary>An optional JSON member: an absent member is left out, a JSON null is a value (a present null), as Rust reads it.</summary>
internal sealed class PresentJsonConverter : JsonConverter<JsonElement?>
{
    public override bool HandleNull => true;

    public override JsonElement? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => JsonElement.ParseValue(ref reader);

    public override void Write(Utf8JsonWriter writer, JsonElement? value, JsonSerializerOptions options)
    {
        if (value is { } element) element.WriteTo(writer);
        else writer.WriteNullValue();
    }
}

/// <summary>An untagged union: it holds exactly one variant, decoded by trying the variants in listed order.</summary>
internal sealed class UnionConverter<T> : JsonConverter<T> where T : class
{
    private static readonly Type[] Variants = typeof(T).GetCustomAttribute<IshUnionAttribute>()!.Variants;

    public override T? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        using var document = JsonDocument.ParseValue(ref reader);
        foreach (var variant in Variants)
        {
            try
            {
                if (document.RootElement.Deserialize(variant, options) is T value) return value;
            }
            catch (JsonException)
            {
            }
        }
        return Errors.Host<T>("invalid_argument", $"data did not match any variant of untagged enum {typeof(T).Name}");
    }

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => JsonSerializer.Serialize(writer, value, value.GetType(), options);
}

/// <summary>The one JSON codec: every request, response, handler argument and handler result goes through it.</summary>
internal static class Codec
{
    internal static readonly JsonSerializerOptions Options = Create();

    private static JsonSerializerOptions Create()
    {
        var options = new JsonSerializerOptions
        {
            DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
            Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
            MaxDepth = 1000,
        };
        options.Converters.Add(new FloatConverter());
        return options;
    }

    internal static JsonElement Null { get; } = Parse("null");

    internal static JsonElement Parse(string text)
    {
        try
        {
            using var document = JsonDocument.Parse(text, new JsonDocumentOptions { MaxDepth = 1000 });
            return document.RootElement.Clone();
        }
        catch (JsonException error)
        {
            return Errors.Host<JsonElement>("invalid_argument", error.Message);
        }
    }

    /// <summary>The compact JSON text of a value (a JSON value that was never set is null).</summary>
    internal static string Encode(object? value)
    {
        var text = value is null ? "null" : value is JsonElement element ? EncodeElement(element) : EncodeValue(value);
        return text.Contains("\\u0000ish:", StringComparison.Ordinal) ? NonFinite(text) : text;
    }

    /// <summary>A non-finite number marker (what the one JSON codec writes for NaN and the infinities) becomes the bare token Rust refuses itself.</summary>
    private static string NonFinite(string text) =>
        text.Replace("\"\\u0000ish:NaN\\u0000\"", "NaN", StringComparison.Ordinal)
            .Replace("\"\\u0000ish:+Inf\\u0000\"", "Infinity", StringComparison.Ordinal)
            .Replace("\"\\u0000ish:-Inf\\u0000\"", "-Infinity", StringComparison.Ordinal);

    private static string EncodeElement(JsonElement element) => element.ValueKind == JsonValueKind.Undefined ? "null" : element.GetRawText();

    private static string EncodeValue(object value)
    {
        try
        {
            return JsonSerializer.Serialize(value, value.GetType(), Options);
        }
        catch (Exception error) when (error is JsonException or NotSupportedException or InvalidOperationException or ArgumentException)
        {
            return Errors.Host<string>("invalid_argument", error.Message);
        }
    }

    /// <summary>The value the caller gave, else the facade's default.</summary>
    internal static T? Or<T>(T? given, T? fallback) where T : class => given ?? fallback;

    internal static T? Or<T>(T? given, T? fallback) where T : struct => given ?? fallback;

    /// <summary>The open enum `T` of a text (null stays null).</summary>
    internal static T? Enum<T>(string? text) where T : struct => text is null ? null : (T?)Activator.CreateInstance(typeof(T), text);

    /// <summary>The string member `field` of a JSON object ("" when it is absent or not a string).</summary>
    internal static string Text(JsonElement value, string field) => Member(value, field, JsonValueKind.String)?.GetString() ?? "";

    /// <summary>The member `name` of a JSON object (null when the value is no object or has no such member).</summary>
    internal static JsonElement? Member(JsonElement value, string name) =>
        value.ValueKind == JsonValueKind.Object && value.TryGetProperty(name, out var member) ? member : null;

    /// <summary>The member `name` of a JSON object when it is of the given kind (null otherwise).</summary>
    internal static JsonElement? Member(JsonElement value, string name, JsonValueKind kind) =>
        Member(value, name) is { } member && member.ValueKind == kind ? member : null;

    internal static JsonElement ToElement(object? value) => Parse(Encode(value));

    /// <summary>The members of a JSON object value (empty for null).</summary>
    internal static IReadOnlyDictionary<string, JsonElement> ToObject(object? value) =>
        JsonSerializer.Deserialize<Dictionary<string, JsonElement>>(Encode(value), Options) ?? new Dictionary<string, JsonElement>();

    internal static T Decode<T>(JsonElement element)
    {
        if (typeof(T) == typeof(JsonElement)) return (T)(object)element;
        try
        {
            return element.Deserialize<T>(Options) ?? Errors.Host<T>("invalid_argument", $"invalid type: null, expected {typeof(T).Name}");
        }
        catch (JsonException error)
        {
            return Errors.Host<T>("invalid_argument", error.Message);
        }
    }
}

/// <summary>Streams the chunks of a host model's answer to Rust.</summary>
public sealed class ModelChunks
{
    private readonly ulong _id;

    internal ModelChunks(ulong id) => _id = id;

    /// <summary>Sends one partial text of the answer; the handler's result is the final value.</summary>
    public void Send(string text) => Library.CallbackChunk(_id, text);
}

/// <summary>What a route does with one request: the handler's result as JSON text (a pending task is an asynchronous handler).</summary>
internal delegate Task<string> Route(string name, JsonElement arguments, CancellationToken cancel, ulong id);

internal static class Runtime
{
    /// <summary>The answer of a native call: {"ok": true, "data"} is the data, anything else the typed error of its code.</summary>
    internal static JsonElement OpenEnvelope(string? text, Session? session = null)
    {
        var envelope = ParseEnvelope(text);
        return Codec.Member(envelope, "ok", JsonValueKind.True) is null
            ? Errors.Raise<JsonElement>(Errors.FromEnvelope(envelope, session))
            : Codec.Member(envelope, "data") ?? Codec.Null;
    }

    private static JsonElement ParseEnvelope(string? text)
    {
        var source = text ?? Errors.Host<string>(null, "native call returned NULL");
        try
        {
            using var document = JsonDocument.Parse(source);
            return document.RootElement.Clone();
        }
        catch (JsonException error)
        {
            return Errors.Host<JsonElement>(null, error.Message);
        }
    }

    /// <summary>One native call (ish_ffi_call); a call whose token can be cancelled runs as a completion entry so Rust sees the cancellation.</summary>
    internal static JsonElement NativeCall(string operation, string payload, CancellationToken cancel = default)
    {
        if (!cancel.CanBeCanceled) return OpenEnvelope(Library.Call(operation, payload));
        var request = $"{{\"operation\":{Codec.Encode(operation)},\"payload\":{payload}}}";
        return OpenEnvelope(RunEntry("ish_ffi_call", request, new Session(null, null, false), cancel, 0));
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
            return Errors.Raise<T>(error);
        }
        return Errors.Host<T>(null, $"{subject} is {state}");
    }

    /// <summary>Starts a completion entry point; the response envelope arrives with the session's __ish_done notice.</summary>
    internal static Task<string> RunEntryAsync(string entry, string payload, Session session, CancellationToken cancel, uint mask)
    {
        var token = new NativeToken(cancel);
        session.CallCancel = cancel;
        try
        {
            Session.Spawn(entry, payload, session, token, mask);
        }
        catch
        {
            token.Dispose();
            session.Release();
            throw;
        }
        return Wait(session, token);
    }

    internal static string RunEntry(string entry, string payload, Session session, CancellationToken cancel, uint mask) =>
        RunEntryAsync(entry, payload, session, cancel, mask).GetAwaiter().GetResult();

    private static async Task<string> Wait(Session session, NativeToken token)
    {
        try
        {
            return await session.Done.Task.ConfigureAwait(false);
        }
        finally
        {
            token.Dispose();
        }
    }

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
            CloseHandle(Codec.Member(data, "handle", JsonValueKind.String));
        }
        catch
        {
        }
        session.Release();
    }

    private static void CloseHandle(JsonElement? handle)
    {
        if (handle is { } id) NativeCall("handle.close", $"{{\"handle\":{Codec.Encode(id.GetString())}}}");
    }

    /// <summary>A handler's failure report: compact JSON {"type", "message"} plus "code" and "details" for a typed ISH error.</summary>
    internal static string Report(Exception error)
    {
        if (error is IshException ish && ish.Code.Length > 0)
            return $"{{\"type\":{Codec.Encode(ish.GetType().Name)},\"message\":{Codec.Encode(ish.Message)},\"code\":{Codec.Encode(ish.Code)},\"details\":{Codec.Encode(ish.Details)}}}";
        return $"{{\"type\":{Codec.Encode(error.GetType().Name)},\"message\":{Codec.Encode(error.Message)}}}";
    }
}

/// <summary>The handlers of one call (or of a retained session) by callback name, and what ends it.</summary>
internal sealed unsafe class Session
{
    private readonly IReadOnlyDictionary<string, Route> _routes;
    private readonly Route? _fallback;
    private readonly bool _allowAsync;
    private readonly Dictionary<string, Action<string>> _notices;
    private readonly ConcurrentDictionary<ulong, CancellationTokenSource> _pending = new();
    private readonly ConcurrentDictionary<ulong, Exception> _failures = new();
    private GCHandle _self;
    private Action? _onClosed;

    internal Session(IReadOnlyDictionary<string, Route>? routes, Route? fallback, bool allowAsync, params string[] closedNotices)
    {
        _routes = routes ?? new Dictionary<string, Route>();
        _fallback = fallback;
        _allowAsync = allowAsync;
        var notices = new Dictionary<string, Action<string>> { ["__ish_cancel"] = Cancel, ["__ish_done"] = Finished };
        foreach (var notice in closedNotices) notices[notice] = Closed;
        _notices = notices;
        _self = GCHandle.Alloc(this);
    }

    internal CancellationToken CallCancel { get; set; }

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
    internal Exception? Failure(ulong id) => _failures.TryRemove(id, out var error) ? error : null;

    /// <summary>Starts a completion entry point (ish_ffi_spawn_completion) whose notifications reach this session.</summary>
    internal static void Spawn(string entry, string payload, Session session, NativeToken token, uint mask)
    {
        var status = Library.SpawnCompletion(entry, payload, null, &Notify, session.UserData, token.Id, 0, mask);
        if (status != 0) Errors.Fail(null, $"ish_ffi_spawn_completion failed with status {status}");
    }

    /// <summary>Runs a retained-session open entry point: it answers at once and the session lives until its closed notice.</summary>
    internal static string? Open(string entry, string payload, Session session) => Library.OpenCompletion(entry, payload, &Notify, session.UserData, 0);

    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]
    private static void Notify(ulong id, byte* name, byte* arguments, void* userData)
    {
        try
        {
            var session = (Session)GCHandle.FromIntPtr((nint)userData).Target!;
            session.Receive(id, Utf8(name), Utf8(arguments));
        }
        catch
        {
        }
    }

    private static string Utf8(byte* text) => Marshal.PtrToStringUTF8((nint)text) ?? "";

    /// <summary>A notice (id 0) is told to the session; a request runs on its own worker so the native thread is never blocked.</summary>
    private void Receive(ulong id, string name, string arguments)
    {
        if (id == 0) Notice(name, arguments);
        else Spawn(id, name, arguments);
    }

    private void Spawn(ulong id, string name, string arguments)
    {
        try
        {
            Task.Factory.StartNew(() => Serve(id, name, arguments), CancellationToken.None, TaskCreationOptions.LongRunning, TaskScheduler.Default);
        }
        catch (Exception error)
        {
            Library.CallbackFail(id, Runtime.Report(error));
        }
    }

    private void Notice(string name, string arguments)
    {
        if (_notices.TryGetValue(name, out var tell)) tell(arguments);
    }

    private void Cancel(string arguments)
    {
        try
        {
            using var document = JsonDocument.Parse(arguments);
            Interrupt(document.RootElement);
        }
        catch (JsonException)
        {
        }
    }

    private void Interrupt(JsonElement notice)
    {
        if (Codec.Member(notice, "id", JsonValueKind.Number) is { } id && id.TryGetUInt64(out var number) && _pending.TryGetValue(number, out var source))
            Task.Run(() => Stop(source));
    }

    private static void Stop(CancellationTokenSource source)
    {
        try
        {
            source.Cancel();
        }
        catch (ObjectDisposedException)
        {
        }
    }

    private void Finished(string arguments)
    {
        Done.TrySetResult(arguments);
        Release();
    }

    private void Closed(string arguments)
    {
        var action = Interlocked.Exchange(ref _onClosed, null);
        try
        {
            action?.Invoke();
        }
        catch
        {
        }
        Release();
    }

    private void Serve(ulong id, string name, string arguments)
    {
        using var source = CancellationTokenSource.CreateLinkedTokenSource(CallCancel);
        _pending[id] = source;
        try
        {
            Answer(id, Begin(id, name, arguments, source.Token));
        }
        catch (Exception error)
        {
            _failures[id] = error;
            Library.CallbackFail(id, Runtime.Report(error));
        }
        finally
        {
            _pending.TryRemove(id, out _);
        }
    }

    private Task<string> Begin(ulong id, string name, string arguments, CancellationToken cancel)
    {
        var value = Codec.Parse(arguments);
        return RouteOf(name)(name, value, cancel, id);
    }

    private Route RouteOf(string name) =>
        _routes.TryGetValue(name, out var found) ? found : _fallback ?? Runtime.Require<Route>("handler", "not_registered", name);

    private void Answer(ulong id, Task<string> work)
    {
        if (!work.IsCompleted && !_allowAsync) Library.CallbackRejectAsync(id);
        else Library.CallbackComplete(id, work.GetAwaiter().GetResult());
    }
}

/// <summary>The cancellation primitive bridged to a native token for the length of one call.</summary>
internal sealed class NativeToken : IDisposable
{
    private readonly CancellationTokenRegistration _registration;

    internal NativeToken(CancellationToken cancel)
    {
        Id = Library.CancellationTokenCreate();
        if (cancel.IsCancellationRequested) Library.CancellationTokenCancelId(Id);
        else if (cancel.CanBeCanceled) _registration = cancel.Register(static state => Library.CancellationTokenCancelId((ulong)state!), Id);
    }

    internal ulong Id { get; }

    public void Dispose()
    {
        _registration.Dispose();
        Library.CancellationTokenRelease(Id);
    }
}

/// <summary>The handle of a class: released by Close (when owned) or, as the finalizer, when the class is garbage collected.</summary>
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
        Runtime.NativeCall("handle.close", $"{{\"handle\":{Codec.Encode(_id)}}}");
    }

    ~HandleCell()
    {
        if (!_owned || Volatile.Read(ref _closed) != 0) return;
        try
        {
            Runtime.NativeCall("handle.close", $"{{\"handle\":{Codec.Encode(_id)}}}");
        }
        catch
        {
        }
    }
}

// The runner's glue over the generated SDK (port of sdks/conformance/rust/src/host.rs): one shared client, the typed call of an
// operation from a JSON payload (Dispatch.g.cs), the coded error shape every probe reads and the host handlers every probe builds
// from a plain delegate. `JsonNode?` plays serde_json::Value (null is JSON null).
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

/// <summary>JSON helpers standing in for serde_json (`json!`, indexing, `as_str` ...).</summary>
internal static class Js
{
    public static JsonNode? Parse(string text) => JsonNode.Parse(text, null, new JsonDocumentOptions { MaxDepth = 1000 });

    public static JsonNode? Clone(JsonNode? node) => node?.DeepClone();

    public static JsonObject Obj(params (string Key, object? Value)[] members)
    {
        var o = new JsonObject();
        foreach (var (k, v) in members) o[k] = Node(v);
        return o;
    }

    public static JsonArray Arr(params object?[] items)
    {
        var a = new JsonArray();
        foreach (var i in items) a.Add(Node(i));
        return a;
    }

    public static JsonArray ArrOf(IEnumerable<object?> items)
    {
        var a = new JsonArray();
        foreach (var i in items) a.Add(Node(i));
        return a;
    }

    /// <summary>Any CLR value as a JSON node (nodes are cloned when they already have a parent).</summary>
    public static JsonNode? Node(object? value) => value switch
    {
        null => null,
        JsonNode n => n.Parent is null ? n : n.DeepClone(),
        JsonElement e => JsonNode.Parse(e.GetRawText()),
        string s => JsonValue.Create(s),
        bool b => JsonValue.Create(b),
        int i => JsonValue.Create(i),
        long l => JsonValue.Create(l),
        ulong u => JsonValue.Create(u),
        uint u => JsonValue.Create(u),
        double d => JsonValue.Create(d),
        float f => JsonValue.Create((double)f),
        decimal m => JsonValue.Create(m),
        IEnumerable<KeyValuePair<string, JsonNode?>> kv => new JsonObject(kv.Select(p => KeyValuePair.Create(p.Key, p.Value?.Parent is null ? p.Value : p.Value.DeepClone()))),
        System.Collections.IEnumerable list => ArrOf(list.Cast<object?>()),
        _ => JsonSerializer.SerializeToNode(value, value.GetType(), Host.Options),
    };

    public static JsonElement El(JsonNode? node) => node is null ? JsonDocument.Parse("null").RootElement.Clone() : JsonDocument.Parse(node.ToJsonString(Host.Options)).RootElement.Clone();

    public static JsonNode? FromEl(JsonElement element) => element.ValueKind == JsonValueKind.Undefined ? null : JsonNode.Parse(element.GetRawText());

    /// <summary>`value[key]` of serde_json: null for a missing member or a non-object.</summary>
    public static JsonNode? At(JsonNode? node, string key) => node is JsonObject o && o.TryGetPropertyValue(key, out var v) ? v : null;

    public static JsonNode? At(JsonNode? node, int index) => node is JsonArray a && index >= 0 && index < a.Count ? a[index] : null;

    /// <summary>`value.get(key)` that treats an absent member as absent (null) and a JSON null as null as well.</summary>
    public static JsonNode? Get(JsonNode? node, params string[] path)
    {
        foreach (var key in path) node = At(node, key);
        return node;
    }

    public static string? Str(JsonNode? node) => node is JsonValue v && v.TryGetValue<string>(out var s) ? s : null;

    public static bool? Bool(JsonNode? node) => node is JsonValue v && v.TryGetValue<bool>(out var b) ? b : null;

    public static double? F64(JsonNode? node) => node is JsonValue v && !(v.TryGetValue<string>(out _) || v.TryGetValue<bool>(out _)) && v.TryGetValue<double>(out var d) ? d : null;

    public static long? I64(JsonNode? node)
    {
        if (node is not JsonValue v || v.TryGetValue<string>(out _) || v.TryGetValue<bool>(out _)) return null;
        if (v.TryGetValue<long>(out var l)) return l;
        return v.TryGetValue<double>(out var d) && d == Math.Floor(d) && Math.Abs(d) < 9e18 ? (long)d : null;
    }

    public static ulong? U64(JsonNode? node)
    {
        if (node is not JsonValue v || v.TryGetValue<string>(out _) || v.TryGetValue<bool>(out _)) return null;
        if (v.TryGetValue<ulong>(out var u)) return u;
        return v.TryGetValue<long>(out var l) && l >= 0 ? (ulong)l : null;
    }

    public static JsonObject? AsObject(JsonNode? node) => node as JsonObject;

    public static JsonArray? AsArray(JsonNode? node) => node as JsonArray;

    /// <summary>serde_json equality: structural, numbers compare by value.</summary>
    public static bool Eq(JsonNode? a, JsonNode? b) => JsonNode.DeepEquals(a, b);

    /// <summary>`serde_json::to_string`: members sorted by key (serde_json's map is a BTreeMap), at every depth.</summary>
    public static string Dump(JsonNode? node) => node is null ? "null" : Sorted(node)!.ToJsonString(Host.Options);

    private static JsonNode? Sorted(JsonNode? node)
    {
        switch (node)
        {
            case JsonObject o:
                var sortedObject = new JsonObject();
                foreach (var key in o.Select(p => p.Key).OrderBy(k => k, StringComparer.Ordinal))
                    sortedObject[key] = Sorted(o[key]);
                return sortedObject;
            case JsonArray a:
                var sortedArray = new JsonArray();
                foreach (var item in a) sortedArray.Add(Sorted(item));
                return sortedArray;
            default:
                return node?.DeepClone();
        }
    }
}

/// <summary>An SDK error as the probes read it: Rust's message, code and details, and the host error that caused it.</summary>
internal sealed class InvokeError : Exception
{
    public InvokeError(string message, string? code = null, JsonNode? details = null, string? cause = null) : base(message)
    {
        Code = code;
        Details = details;
        CauseMessage = cause;
    }

    public string? Code { get; }

    /// <summary>The details object, null when Rust sent none (null or {}).</summary>
    public JsonNode? Details { get; }

    public string? CauseMessage { get; }

    /// <summary>The typed request could not hold the payload, so nothing was sent.</summary>
    public bool Unholdable { get; init; }

    /// <summary>The raw details of an error; a reading Rust refuses shows as `{"refused": code}`, never as no details.</summary>
    public static JsonNode? RawMembers(IshException error)
    {
        try { return Js.FromEl(Codec.ToElement(error.RawDetails)); }
        catch (IshException refused) { return Js.Obj(("refused", refused.Code)); }
    }

    public static InvokeError From(IshException error)
    {
        var details = RawMembers(error);
        if (details is null || (details is JsonObject o && o.Count == 0)) details = null;
        return new InvokeError(error.Message, error.Code, details, error.InnerException?.Message) { Unholdable = error is Unholdable };
    }
}

internal static class Host
{
    public static readonly JsonSerializerOptions Options = new()
    {
        DefaultIgnoreCondition = System.Text.Json.Serialization.JsonIgnoreCondition.WhenWritingNull,
        Encoder = System.Text.Encodings.Web.JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
        NumberHandling = System.Text.Json.Serialization.JsonNumberHandling.AllowNamedFloatingPointLiterals,
        MaxDepth = 1000,
    };

    /// <summary>The SDK's typed request of a JSON value; a value the typed request cannot hold is the SDK's own decode_failed.</summary>
    public static T Typed<T>(JsonNode? value) => Codec.Decode<T>(Js.El(value));

    /// <summary>The JSON of a typed value (serde_json::to_value).</summary>
    public static JsonNode? ToJson(object? value) => Js.FromEl(Codec.ToElement(value));

    /// <summary>The typed call of one operation: the payload becomes the SDK's request type, the typed response comes back as JSON. An
    /// entry-only operation goes through the typed facade method that wraps it. Throws IshException.</summary>
    public static JsonNode? Call(string operation, JsonNode? payload, Cancellation? cancel = null, bool refused = false)
    {
        if (operation is "mcp.transport.close" or "events.durable_mailbox.close") operation = "handle.close";
        // An entry-only operation with no host handler given: the payload goes to Rust as written; its typed response is checked.
        if (operation is "a2a.message.send" or "mcp.server.handle" or "mcp.server.serve_stdio")
        {
            var answer = Bridge.Handlers(operation, Js.Clone(payload), null, null, cancel);
            _ = operation switch
            {
                "a2a.message.send" => Send.Answered<Ish.Harness.Types.A2aMessageSendResponse>(operation, Js.El(answer)) as object,
                "mcp.server.handle" => Send.Answered<Ish.Harness.Types.McpServerHandleResponse>(operation, Js.El(answer)),
                _ => Send.Answered<Ish.Harness.Types.McpServerServeStdioResponse>(operation, Js.El(answer)),
            };
            return answer;
        }
        if (operation == "agent.run")
        {
            var run = RunAgent(payload, new AgentHandlers(), cancel);
            _ = Send.Answered<Ish.Harness.AgentRunResponse>(operation, Js.El(run));
            return run;
        }
        return Dispatch.Call(operation, Js.El(payload ?? new JsonObject()), cancel, refused) is { } data ? Js.FromEl(data)
            : throw new InvalidOperationException($"the typed SDK has no method for the operation {operation}; change the case to use the public SDK path");
    }

    /// <summary>One operation as the wire has it: the payload goes to Rust as written, below the typed request (a step with `raw: true`).</summary>
    public static JsonNode? InvokeRaw(string operation, JsonNode? payload)
    {
        try
        {
            return Js.FromEl(Runtime.NativeCall(operation, payload is null ? "null" : Codec.Encode(payload), null));
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
    }

    /// <summary>`call`, with the error as the probes read it (throws InvokeError).</summary>
    public static JsonNode? Invoke(string operation, JsonNode? payload, bool refused = false)
    {
        try
        {
            return Call(operation, payload, null, refused);
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
    }

    /// <summary>`{"ok": true, "data"}` or the error envelope of a call.</summary>
    public static JsonNode Envelope(Func<JsonNode?> call)
    {
        try
        {
            return Js.Obj(("ok", true), ("data", call()));
        }
        catch (IshException error)
        {
            var o = Js.Obj(("ok", false), ("error", error.Message), ("code", error.Code));
            if (InvokeError.RawMembers(error) is JsonObject { Count: > 0 } details) o["details"] = details;
            return o;
        }
    }

    public static JsonNode CallEnvelope(string operation, JsonNode? payload) => Envelope(() => Call(operation, payload));

    /// <summary>An agent run request is the wire request: Rust validates it when it composes the run.</summary>
    /// <summary>The wire form of bytes is standard base64; a case that lists the byte values is converted.</summary>
    public static JsonNode? Base64Of(JsonNode? value) =>
        value is JsonArray list ? JsonValue.Create(Convert.ToBase64String(list.Select(item => (byte)(int)item!).ToArray())) : value?.DeepClone();

    public static JsonNode? AgentRequest(JsonNode? request) => request;

    /// <summary>One agent run with the handlers given; the response as JSON.</summary>
    public static JsonNode? RunAgent(JsonNode? request, AgentHandlers handlers, Cancellation? cancel) => Bridge.Run(request, handlers, cancel);

    /// <summary>One streamed agent run: `onEvent` sees every event as it is pulled; the run's response (null after an early stop).</summary>
    public static JsonNode? StreamAgent(JsonNode? request, AgentHandlers handlers, Cancellation? cancel, Action<JsonNode?> onEvent)
    {
        var typed = AgentRequest(request);
        using var stream = Bridge.Stream(typed, handlers, cancel);
        IshException? failure = null;
        while (true)
        {
            try
            {
                var item = stream.Next();
                if (item is null) break;
                onEvent(Js.FromEl(Codec.ToElement(item)));
            }
            catch (IshException error)
            {
                failure = error;
                break;
            }
        }
        AgentRunResponse? result = null;
        IshException? resultError = null;
        try
        {
            result = stream.Result();
        }
        catch (IshException error)
        {
            resultError = error;
        }
        IshException? closeError = null;
        try
        {
            stream.Close();
        }
        catch (IshException error)
        {
            closeError = error;
        }
        if (failure is not null) throw failure;
        if (resultError is not null) throw resultError;
        if (closeError is not null) throw closeError;
        return result is null ? null : ToJson(result);
    }

    // ---- handlers from plain delegates ----

    /// <summary>A blocking host handler (tool, workflow step, subagent, MCP handler ...): name and arguments in, a JSON value out. Throws IshException to fail.</summary>
    /// <summary>The delegate each handler of an agent run was built from (the public Agent takes functions).</summary>
    public static readonly System.Runtime.CompilerServices.ConditionalWeakTable<object, Delegate> Fns = new();

    private static T Registered<T>(T handler, Delegate function) where T : class
    {
        Fns.Add(handler, function);
        return handler;
    }

    public static ToolHandler ToolHandlerOf(Func<string, JsonNode?, JsonNode?> handler) =>
        ToolHandler.Blocking((name, args, _) => Js.El(handler(name, Js.FromEl(args))));

    /// <summary>A host model: the request as JSON in, the response as JSON out.</summary>
    public static ModelHandler ModelHandlerOf(Func<JsonNode?, JsonNode?> handler) =>
        ModelHandlerFor((request, _) => Typed<ModelResponse>(handler(ToJson(request))));

    /// <summary>A host model over typed requests and chunks.</summary>
    public static ModelHandler ModelHandlerFor(Func<HostModelRequest, ModelChunks, ModelResponse> handler) =>
        Registered(ModelHandler.Blocking((request, chunks, _) => handler(request, chunks)), handler);

    /// <summary>A host lifecycle hook: the request as JSON in, the replacement context (null: none) out.</summary>
    public static LifecycleHandler LifecycleHandlerOf(Func<JsonNode?, JsonNode?> handler) =>
        Registered(LifecycleHandler.Blocking((request, _) => Js.El(handler(ToJson(request)))), (Func<LifecycleRequest, object>)(request => handler(ToJson(request))!));

    /// <summary>A host policy decision: the request as JSON in, the decision out.</summary>
    public static PolicyDecisionHandler PolicyHandlerOf(Func<JsonNode?, JsonNode?> handler) =>
        Registered(PolicyDecisionHandler.Blocking((request, _) => Js.El(handler(Js.FromEl(request)))),
            (Func<object?, object>)(request => handler(request is JsonElement element ? Js.FromEl(element) : null)!));

    /// <summary>A host event sink that fails with `failure`.</summary>
    public static StreamHandler FailingStreamHandler(Func<IshException> failure) =>
        Registered(StreamHandler.Blocking((_, _) => throw failure()), (Action<StreamEvent>)(_ => throw failure()));

    /// <summary>Moves the host tools (descriptors without an `operation`) and the host subagents out of the request into the handlers;
    /// the SDK composes `registered_tools` and the callback order from them. Returns the handlers to use.</summary>
    public static AgentHandlers HostPrimitives(JsonNode? request, AgentHandlers handlers, ToolHandler tool, ToolHandler subagent)
    {
        if (request is not JsonObject obj) return handlers;
        var tools = handlers.Tools.ToList();
        var subagents = handlers.HostSubagents.ToList();
        if (obj["tools"] is JsonArray descriptors)
        {
            var kept = new JsonArray();
            foreach (var descriptor in descriptors.ToList())
            {
                if (Js.At(descriptor, "operation") is not null) kept.Add(descriptor!.DeepClone());
                else tools.Add(new HostTool { Descriptor = descriptor!.DeepClone(), Handler = tool });
            }
            obj["tools"] = kept;
        }
        var workflows = handlers.Workflows.ToList();
        if (obj.Remove("workflows", out var hostWorkflows) && hostWorkflows is JsonArray wlist)
        {
            foreach (var descriptor in wlist) workflows.Add(new HostTool { Descriptor = descriptor!.DeepClone(), Handler = tool });
        }
        if (obj.Remove("host_subagents", out var hostSubagents) && hostSubagents is JsonArray list)
        {
            foreach (var descriptor in list) subagents.Add(new HostTool { Descriptor = descriptor!.DeepClone(), Handler = subagent });
        }
        obj.Remove("registered_tools");
        return handlers with { Tools = tools, Workflows = workflows, HostSubagents = subagents };
    }
}

/// <summary>A host-owned record map served as a persistence storage connector (the connector bridge of every SDK).</summary>
internal sealed class MemoryConnector
{
    private readonly object _gate = new();
    private readonly Dictionary<(string, string), JsonNode?> _rows = new();

    public JsonNode? Get(string collection, string key)
    {
        lock (_gate) return _rows.TryGetValue((collection, key), out var row) ? row?.DeepClone() : null;
    }

    public void Put(string collection, string key, JsonNode? record)
    {
        lock (_gate) _rows[(collection, key)] = record?.DeepClone();
    }

    private List<JsonNode?> All(string collection)
    {
        lock (_gate) return _rows.Where(r => r.Key.Item1 == collection).Select(r => r.Value?.DeepClone()).ToList();
    }

    private static int Compare(JsonNode? left, JsonNode? right)
    {
        if (left is null && right is null) return 0;
        if (left is null) return -1;
        if (right is null) return 1;
        if (Js.F64(left) is { } a && Js.F64(right) is { } b) return a.CompareTo(b);
        if (Js.Str(left) is { } x && Js.Str(right) is { } y) return string.CompareOrdinal(x, y);
        return string.CompareOrdinal(Js.Dump(left), Js.Dump(right));
    }

    public StorageHandler Handler() => StorageHandler.Blocking((request, _) => Js.El(Serve(Host.ToJson(request))));

    private JsonNode? Serve(JsonNode? request)
    {
        var collection = Js.Str(Js.At(request, "collection")) ?? "";
        var key = Js.Str(Js.At(request, "key")) ?? "";
        switch (Js.Str(Js.At(request, "op")) ?? "")
        {
            case "get":
                return Get(collection, key);
            case "put":
                Put(collection, key, Js.At(request, "record"));
                return null;
            case "put_if":
                lock (_gate)
                {
                    var expected = Js.U64(Js.At(request, "expected_revision"));
                    var present = _rows.TryGetValue((collection, key), out var existing);
                    bool allowed;
                    if (present && expected is null || !present && expected is not null) allowed = false;
                    else if (!present) allowed = true;
                    else allowed = Js.U64(Js.At(existing, "revision")) == expected;
                    if (allowed) _rows[(collection, key)] = Js.At(request, "record")?.DeepClone();
                    return JsonValue.Create(allowed);
                }
            case "query" or "scan":
                var rows = All(collection).Where(row => Js.At(request, "filters") is not JsonObject filters
                    || filters.All(f => Js.Eq(Js.At(row, f.Key), f.Value))).ToList();
                if (Js.Str(Js.At(request, "order_by")) is { } orderBy)
                {
                    rows = rows.OrderBy(r => r, Comparer<JsonNode?>.Create((a, b) =>
                    {
                        var c = Compare(Js.At(a, orderBy), Js.At(b, orderBy));
                        return c != 0 ? c : Compare(Js.At(a, "key"), Js.At(b, "key"));
                    })).ToList();
                    if (Js.Bool(Js.At(request, "descending")) == true) rows.Reverse();
                }
                if (Js.U64(Js.At(request, "limit")) is { } limit) rows = rows.Take((int)limit).ToList();
                return Js.ArrOf(rows);
            case "delete":
                lock (_gate) return JsonValue.Create(_rows.Remove((collection, key)));
            case var other:
                throw new NotSupportedException($"unsupported storage operation {other}");
        }
    }
}

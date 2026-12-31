using System.Text.Json;
// Port of sdks/conformance/rust/src/main.rs lines 1400-2230 (slice S2): small helpers, the temp-dir guard, the agent
// callback state and the host callbacks of the agent cases, call_agent, the agent request builders and the
// operation_sequence runner.
using System.Text;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

/// <summary>Removes its directory (recursively, errors ignored) when disposed: Rust's `TempDirGuard(PathBuf)`.</summary>
internal sealed class TempDirGuard : IDisposable
{
    /// <summary>The guarded directory (Rust's tuple field `.0`).</summary>
    public readonly string Dir;

    public TempDirGuard(string dir)
    {
        Dir = dir;
    }

    public void Dispose()
    {
        try
        {
            Directory.Delete(Dir, true);
        }
        catch (Exception)
        {
        }
    }
}

/// <summary>The state the host callbacks of one agent run share (every mutable field is guarded by <see cref="Gate"/>).</summary>
internal sealed class AgentCallbackState
{
    public readonly object Gate = new();
    public string Kind;
    public JsonObject ToolFlags;
    public List<string> Events = new();
    public List<JsonNode?> ToolArguments = new();
    public ulong ToolMetadataActive = 0;
    public ulong ToolMetadataMaxActive = 0;
    public List<string> ToolMetadataArguments = new();
    public List<JsonNode?> HostModelRequests = new();
    public JsonObject? HostSubagentResults = null;
    public JsonNode? NestedModel = null;
    public List<JsonNode?> StreamSummary = new();
    public string? StreamedContent = null;
    public JsonNode? StreamMetrics = null;
    public string? CallbackFailure = null;
    public ulong? ToolFailureId = null;

    public AgentCallbackState(string kind, JsonObject toolFlags)
    {
        Kind = kind;
        ToolFlags = toolFlags;
    }
}

internal static partial class Runner
{
    /// <summary>The bytes every runner serves through the MCP stdio loop (cases.json mcp_acp_a2a_agui_portable_adapters):
    /// CRLF framing, a blank line, a malformed line, a notification and a final line without a newline.</summary>
    public const string ProtocolStdioInput = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n\n{bad\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"dup\",\"arguments\":{}}}";

    public static JsonNode? InvokeFailed(string op, JsonNode? payload)
    {
        try
        {
            Host.Invoke(op, payload);
            return null;
        }
        catch (InvokeError error)
        {
            return Js.Obj(("error", error.Message), ("code", error.Code));
        }
    }

    public static JsonNode? CanonicalJson(JsonNode? value)
    {
        switch (value)
        {
            case JsonArray items:
                {
                    var arr = new JsonArray();
                    foreach (var item in items) arr.Add(CanonicalJson(item));
                    return arr;
                }
            case JsonObject map:
                {
                    var keys = map.Select(p => p.Key).ToList();
                    keys.Sort(StringComparer.Ordinal);
                    var output = new JsonObject();
                    foreach (var key in keys)
                    {
                        output[key] = CanonicalJson(map[key]);
                    }
                    return output;
                }
            default:
                return Js.Clone(value);
        }
    }

    public static string EnvStr(string key) => Environment.GetEnvironmentVariable(key) ?? "";

    public static double NowSecs() => (DateTime.UtcNow - DateTime.UnixEpoch).TotalSeconds;

    public static ulong NowNs() => (ulong)(DateTime.UtcNow - DateTime.UnixEpoch).Ticks * 100UL;

    public static string UniqueTempDir(string prefix)
    {
        var dir = Path.Combine(Path.GetTempPath(), $"{prefix}{Guid.NewGuid():N}");
        Directory.CreateDirectory(dir);
        return dir;
    }

    /// <summary>The protocol probes every SDK runs through its McpServer and A2ARouter. The MCP probes of the facade surface.</summary>
    public static JsonObject ProtocolHostProbes()
    {
        try
        {
            var output = new JsonObject();
            var dupTools = Js.Arr(
                Js.Obj(("name", "dup"), ("description", "first"), ("inputSchema", Js.Obj(("type", "object")))),
                Js.Obj(("name", "dup"), ("description", "second"), ("inputSchema", Js.Obj(("type", "object")))));
            var server = Bridge.Create("mcp.server.create", Js.Obj(), "McpServer");
            var names = new SortedSet<string>(StringComparer.Ordinal);
            foreach (var descriptor in dupTools.ToList())
            {
                var registered = server.Op("mcp.server.register",
                    Js.Obj(("kind", "tool"), ("descriptor", Js.Clone(descriptor)), ("has_handler", true)));
                names.Add(Js.Str(Js.At(registered, "handler")) ?? "");
            }
            // first registration wins: the host table holds the first handler for tool:dup
            SortedDictionary<string, ToolHandler> Tool()
            {
                var map = new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal);
                foreach (var name in names)
                {
                    map[name] = Host.ToolHandlerOf((handlerName, _args) => handlerName switch
                    {
                        "tool:dup" => JsonValue.Create("first"),
                        var other => throw new IshException($"unexpected handler {other}", null, new Dictionary<string, JsonElement>(), null),
                    });
                }
                return map;
            }
            var listed = server.Handlers("mcp.server.handle", Js.Obj(("request", Js.Obj(("jsonrpc", "2.0"), ("id", 1), ("method", "tools/list")))), Tool());
            var called = server.Handlers("mcp.server.handle", Js.Obj(("request", Js.Obj(("jsonrpc", "2.0"), ("id", 2), ("method", "tools/call"), ("params", Js.Obj(("name", "dup"), ("arguments", Js.Obj())))))), Tool());
            var listedDescriptions = new JsonArray();
            foreach (var t in Js.AsArray(Js.Get(listed, "response", "result", "tools")) ?? new JsonArray())
            {
                listedDescriptions.Add(Js.Clone(Js.At(t, "description")));
            }
            output["mcp_duplicate_tools"] = Js.Obj(
                ("listed", listedDescriptions),
                ("called", Js.Clone(Js.At(Js.At(Js.Get(called, "response", "result", "content"), 0), "text"))));
            var inputGate = new object();
            string? input = Convert.ToBase64String(Encoding.UTF8.GetBytes(ProtocolStdioInput));
            var writtenGate = new object();
            var written = new StringBuilder();
            var stdioHandlers = Tool();
            {
                stdioHandlers["__ish_stdio_read"] = Host.ToolHandlerOf((_name, _args) =>
                {
                    lock (inputGate)
                    {
                        var taken = input;
                        input = null;
                        return JsonValue.Create(taken ?? "");
                    }
                });
                stdioHandlers["__ish_stdio_write"] = Host.ToolHandlerOf((_name, args) =>
                {
                    lock (writtenGate)
                    {
                        written.Append(Js.Str(Js.At(args, "data")) ?? "");
                    }
                    return null;
                });
            }
            var served = server.Handlers("mcp.server.serve_stdio", Js.Obj(), stdioHandlers);
            var responses = new JsonArray();
            string writtenText;
            lock (writtenGate) writtenText = written.ToString();
            foreach (var line in RustLines(writtenText))
            {
                JsonNode? parsed;
                try
                {
                    parsed = Js.Parse(line);
                }
                catch (Exception)
                {
                    parsed = null;
                }
                responses.Add(parsed);
            }
            var stdioResult = Js.Obj(("handled", Js.At(served, "messages")), ("responses", responses));
            output["mcp_stdio_async"] = stdioResult.DeepClone();
            output["mcp_stdio"] = stdioResult;
            server.Close();
            return output;
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
    }

    /// <summary>Rust's `str::lines`: split at `\n`, a trailing `\r` stripped from each line, no final empty line.</summary>
    /// <summary>Each number of a tool's arguments as the kind the SDK gave the host: "integer" or "float" (by the literal it was written as).</summary>
    private static JsonNode? NumberKinds(JsonNode? value) => value switch
    {
        JsonObject members => new JsonObject(members.Select(pair => KeyValuePair.Create(pair.Key, NumberKinds(pair.Value)))),
        JsonArray items => new JsonArray(items.Select(NumberKinds).ToArray()),
        JsonValue number when number.GetValueKind() == System.Text.Json.JsonValueKind.Number =>
            JsonValue.Create(number.ToJsonString().IndexOfAny(['.', 'e', 'E']) >= 0 ? "float" : "integer:" + number.ToJsonString()),
        _ => Js.Clone(value),
    };

    private static List<string> RustLines(string text)
    {
        var lines = new List<string>();
        if (text.Length == 0) return lines;
        var parts = text.Split('\n');
        var count = text.EndsWith('\n') ? parts.Length - 1 : parts.Length;
        for (var i = 0; i < count; i++)
        {
            var line = parts[i];
            if (line.EndsWith('\r')) line = line[..^1];
            lines.Add(line);
        }
        return lines;
    }

    /// <summary>Summarizes one stream event the way every runner reports it (the done event keeps its listed members only).</summary>
    public static void OnStreamEvent(AgentCallbackState state, JsonNode? @event)
    {
        var eventType = Js.Str(Js.At(@event, "event_type")) ?? "";
        var rawData = Js.Clone(Js.At(@event, "data"));
        JsonNode? data;
        if (eventType == "done")
        {
            if (rawData is JsonObject obj)
            {
                var filtered = new JsonObject();
                foreach (var key in new[]
                {
                    "content",
                    "prompt_tokens",
                    "completion_tokens",
                    "reasoning_tokens",
                    "total_tokens",
                    "total_cost_usd",
                    "cost_is_estimate",
                    "cost_estimate_complete",
                    "tool_calls_count",
                    "data",
                    "model_usages",
                    "verification",
                })
                {
                    filtered[key] = Js.Clone(Js.At(obj, key));
                }
                lock (state.Gate)
                {
                    state.StreamedContent = Js.Str(Js.At(obj, "content"));
                }
                lock (state.Gate)
                {
                    state.StreamMetrics = Js.Clone(rawData);
                }
                data = filtered;
            }
            else
            {
                data = rawData;
            }
        }
        else
        {
            data = rawData;
        }
        lock (state.Gate)
        {
            state.StreamSummary.Add(Js.Obj(("event_type", eventType), ("data", data)));
        }
    }

    /// <summary>The host policy decision of the policy cases: sanitize rewrites one ticket, everything else is allowed.</summary>
    public static JsonNode? OnPolicyDecision(JsonNode? req)
    {
        if (Js.Str(Js.At(req, "action")) == "sanitize")
        {
            var payload = Js.Str(Js.At(req, "payload")) ?? "";
            var sanitized = payload.Replace("ticket=ISH-7731", "ticket=[KEPT_ENGINE]", StringComparison.Ordinal);
            return Js.Obj(("allowed", true), ("sanitized_payload", sanitized));
        }
        else
        {
            return Js.Obj(("allowed", true));
        }
    }

    /// <summary>The host lifecycle hook: records the event and, per case kind, answers a changed context (null: no change).
    /// Throws IshException for Rust's `Err(Error)`.</summary>
    public static JsonNode? OnLifecycle(AgentCallbackState state, JsonNode? req)
    {
        var @event = Js.Str(Js.At(req, "event")) ?? "";
        lock (state.Gate)
        {
            state.Events.Add(@event);
        }
        var ctx = Js.Clone(Js.At(req, "context"));
        if (state.Kind == "model_lifecycle" && @event == "before_model" && Js.At(req, "chunk") is null)
        {
            if (Js.At(ctx, "input_payload") is JsonArray arr)
            {
                arr.Add(Js.Obj(("role", "system"), ("content", Js.Arr(Js.Obj(("type", "text"), ("text", "conformance-before-model"))))));
            }
            return ctx;
        }
        if (state.Kind == "model_lifecycle" && @event == "after_model")
        {
            if (Js.At(ctx, "output_payload") is JsonObject obj)
            {
                obj["content"] = JsonValue.Create("conformance-after-model");
            }
            return ctx;
        }
        if (state.Kind == "tool_lifecycle" && @event == "before_tool")
        {
            if (Js.At(ctx, "input_payload") is JsonObject obj)
            {
                obj["value"] = JsonValue.Create("conformance-mutated");
            }
            return ctx;
        }
        if (state.Kind == "tool_lifecycle" && @event == "after_tool")
        {
            if (ctx is JsonObject obj)
            {
                obj["output_payload"] = JsonValue.Create("conformance-after-tool");
            }
            return ctx;
        }
        if (state.Kind == "before_model_failure" && @event == "before_model")
        {
            lock (state.Gate)
            {
                state.CallbackFailure = "conformance lifecycle failure";
            }
            throw new IshException("conformance lifecycle failure", null, new Dictionary<string, JsonElement>(), null);
        }
        return null;
    }

    /// <summary>The host model of the host-model cases: the first call asks for a tool, the next one answers.</summary>
    public static JsonNode? OnModelCall(AgentCallbackState state, JsonNode? req)
    {
        int callIndex;
        lock (state.Gate)
        {
            state.HostModelRequests.Add(Js.Clone(req));
            callIndex = state.HostModelRequests.Count;
        }
        if (callIndex == 1)
        {
            return Js.Obj(
                ("content", null),
                ("tool_calls", Js.Arr(Js.Obj(("id", "host-call-1"), ("name", "lookup"), ("arguments", Js.Obj(("key", "parity")))))),
                ("prompt_tokens", 2),
                ("completion_tokens", 1));
        }
        else
        {
            return Js.Obj(
                ("content", "{\"answer\":\"host provider worked\"}"),
                ("tool_calls", Js.Arr()),
                ("prompt_tokens", 3),
                ("completion_tokens", 2));
        }
    }

    /// <summary>serde_json `map[key]` on a Map: panics (here: throws) when the key is absent.</summary>
    private static JsonNode? MapIndex(JsonObject map, string key) =>
        map.TryGetPropertyValue(key, out var value) ? value : throw new KeyNotFoundException($"key {key} not present in map");

    /// <summary>Rust-owned host-subagent dispatch: Rust has already normalised the arguments, routed by name,
    /// and guarded delegation; the host only runs the child it declared. Returns Rust's `Ok(String)`; throws
    /// IshException(null, text) for Rust's `Err(String)` (exactly what call_agent maps it to).</summary>
    public static string HostSubagentInvocation(AgentCallbackState state, JsonNode? args)
    {
        lock (state.Gate)
        {
            state.HostSubagentResults ??= new JsonObject();
            var results = state.HostSubagentResults;
            switch (state.Kind)
            {
                case "host_subagent_normalized_arguments":
                    {
                        var prompt = Js.Str(Js.At(args, "prompt")) ?? "";
                        state.ToolArguments.Add(JsonValue.Create(prompt));
                        results["subagent_name"] = Js.Clone(Js.At(args, "subagent_name"));
                        results["prompt"] = Js.Clone(Js.At(args, "prompt"));
                        results["context"] = Js.Clone(Js.At(args, "context"));
                        results["delegation_depth"] = Js.Clone(Js.Get(args, "delegation", "depth"));
                        results["delegation_chain"] = Js.Clone(Js.Get(args, "delegation", "chain"));
                        return "host-child-result";
                    }
                case "host_subagent_unknown_name":
                    {
                        var count = (Js.I64(MapIndex(results, "host_invocations")) ?? 0) + 1;
                        results["host_invocations"] = JsonValue.Create(count);
                        return "host-child-result";
                    }
                case "host_subagent_nested_depth":
                    {
                        var count = (Js.I64(MapIndex(results, "outer_invocations")) ?? 0) + 1;
                        results["outer_invocations"] = JsonValue.Create(count);
                        var nested = Js.Obj(
                            ("name", "reviewer"),
                            ("model", Js.Clone(state.NestedModel)),
                            ("instructions", "Follow the user instruction exactly."),
                            ("user_prompt", "nested"),
                            ("delegation", Js.Clone(Js.At(args, "delegation"))));
                        var nestedState = new AgentCallbackState("nested", new JsonObject());
                        try
                        {
                            CallAgent(nested, false, false, false, false, nestedState);
                        }
                        catch (InvokeError error)
                        {
                            results["nested_error"] = JsonValue.Create(error.Message);
                            results["nested_error_code"] = error.Code is null ? null : JsonValue.Create(error.Code);
                        }
                        return "nested run refused";
                    }
                case var other:
                    throw new IshException($"unexpected host subagent invocation for kind {other}", null, new Dictionary<string, JsonElement>(), null);
            }
        }
    }

    /// <summary>The host tools of the agent cases, answered by name. Returns Rust's `Ok(String)`; throws
    /// IshException(null, text) for Rust's `Err(String)` (exactly what call_agent maps it to).</summary>
    public static string ToolCall(AgentCallbackState state, string name, JsonNode? args)
    {
        switch (name)
        {
            case "__ish_host_subagent":
                return HostSubagentInvocation(state, args);
            case "review_document":
                {
                    var cid = Js.Str(Js.At(args, "case_id")) ?? "";
                    lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(cid));
                    return "bundle-tool-result";
                }
            case "lookup":
                {
                    var key = Js.Str(Js.At(args, "key")) ?? "";
                    lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(key));
                    return $"value:{key}";
                }
            case "read_metrics":
                lock (state.Gate) state.ToolArguments.Add(JsonValue.Create("read_metrics"));
                return "CPU: 42%";
            case "write_metrics":
                lock (state.Gate) state.ToolArguments.Add(JsonValue.Create("write_metrics"));
                return "written";
            case "metadata_a" or "metadata_b":
                {
                    var value = Js.Str(Js.At(args, "value")) ?? "";
                    lock (state.Gate)
                    {
                        state.ToolMetadataActive += 1;
                        if (state.ToolMetadataActive > state.ToolMetadataMaxActive)
                        {
                            state.ToolMetadataMaxActive = state.ToolMetadataActive;
                        }
                    }
                    lock (state.Gate) state.ToolMetadataArguments.Add(value);
                    Thread.Sleep(TimeSpan.FromMilliseconds(100));
                    lock (state.Gate)
                    {
                        state.ToolMetadataActive = state.ToolMetadataActive > 0 ? state.ToolMetadataActive - 1 : 0;
                    }
                    return $"metadata:{value}";
                }
            case "flaky_query":
                {
                    var q = Js.Str(Js.At(args, "query")) ?? "";
                    lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(q));
                    return "Not found";
                }
            case "zip_pairs" or "cartesian_pairs" or "invalid_pairs":
                {
                    var left = Js.Str(Js.At(args, "left")) ?? "";
                    var right = Js.Str(Js.At(args, "right")) ?? "";
                    var pair = $"{left}/{right}";
                    lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(pair));
                    return $"pair:{pair}";
                }
            case "failing_lookup":
                {
                    var value = Js.Str(Js.At(args, "value")) ?? "";
                    lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(value));
                    lock (state.Gate) state.ToolFailureId = 1;
                    throw new IshException("conformance tool failure", null, new Dictionary<string, JsonElement>(), null);
                }
            case "batch_lookup":
                {
                    var items = Js.Str(Js.At(args, "items")) ?? "";
                    lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(items));
                    return $"lookup:{items}";
                }
            case "task" when state.Kind == "host_subagent_callback":
                {
                    JsonNode? norm;
                    try
                    {
                        norm = Host.Invoke("subagent.task.normalize", Js.Obj(("arguments", Js.Clone(args))));
                    }
                    catch (InvokeError err)
                    {
                        throw new IshException(err.Message, null, new Dictionary<string, JsonElement>(), null);
                    }
                    var sname = Js.Str(Js.At(norm, "subagent_name")) ?? "";
                    var prompt = Js.Str(Js.At(norm, "prompt")) ?? "";
                    if (sname != "reviewer")
                    {
                        return $"Error: Unknown subagent '{sname}'. Available: reviewer";
                    }
                    else
                    {
                        lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(prompt));
                        return "host-child-result";
                    }
                }
            case "echo" when state.Kind == "tool_number_kinds":
                lock (state.Gate) state.ToolArguments.Add(NumberKinds(args));
                return "numbers observed";
            case "echo":
                {
                    var valueNode = Js.At(args, "value");
                    var rendered = valueNode switch
                    {
                        JsonArray => Js.Dump(valueNode),
                        JsonValue when Js.Str(valueNode) is { } s => s,
                        var other => Js.Dump(other),
                    };
                    lock (state.Gate) state.ToolArguments.Add(JsonValue.Create(rendered));
                    if (state.Kind == "sovereign_secret_masking")
                    {
                        return $"password=\"{rendered}\"";
                    }
                    else
                    {
                        return $"received:{rendered}";
                    }
                }
            case var other:
                {
                    _ = state.ToolFlags;
                    throw new IshException($"Unknown host tool '{other}'", null, new Dictionary<string, JsonElement>(), null);
                }
        }
    }

    /// <summary>Runs one agent request through the SDK: the host tools and host subagents the request lists become handlers
    /// (the SDK composes the registered tools), the hooks given become the lifecycle, model and policy handlers.</summary>
    public static JsonNode? CallAgent(
        JsonNode? request,
        bool stream,
        bool hasPolicy,
        bool hasLifecycle,
        bool hasHostModel,
        AgentCallbackState state)
    {
        var req = Js.Clone(request);
        var handlers = new AgentHandlers();
        var toolState = state;
        var tool = Host.ToolHandlerOf((name, args) => JsonValue.Create(ToolCall(toolState, name, args)));
        var subagentState = state;
        var subagent = Host.ToolHandlerOf((_name, args) => JsonValue.Create(HostSubagentInvocation(subagentState, args)));
        try
        {
            // A tool descriptor that stays in the request with no handler registered for it: Rust refuses it.
            if (state.Kind != "host_tool_unregistered") handlers = Host.HostPrimitives(req, handlers, tool, subagent);
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
        if (hasPolicy)
        {
            handlers = handlers with { PolicyDecision = Host.PolicyHandlerOf(r => OnPolicyDecision(r)) };
        }
        if (hasLifecycle)
        {
            var lifecycleState = state;
            handlers = handlers with { Lifecycle = Host.LifecycleHandlerOf(r => OnLifecycle(lifecycleState, r)) };
        }
        if (hasHostModel)
        {
            var modelState = state;
            handlers = handlers with { Model = Host.ModelHandlerOf(r => OnModelCall(modelState, r)) };
        }
        try
        {
            if (stream)
            {
                var streamState = state;
                return Host.StreamAgent(req, handlers, null, ev => OnStreamEvent(streamState, ev));
            }
            else
            {
                // Rust serves one handler at a time in a blocking call; the metadata batch observes parallel dispatch, which only the async form has.
                if (state.Kind == "tool_metadata_batch")
                    return Bridge.Run(Host.AgentRequest(req), handlers, null, allowAsync: true);
                return Host.RunAgent(req, handlers, null);
            }
        }
        catch (IshException error)
        {
            var failure = InvokeError.From(error);
            string? message;
            lock (state.Gate)
            {
                message = state.CallbackFailure;
                state.CallbackFailure = null;
            }
            if (message is not null)
            {
                failure = new InvokeError(message, failure.Code, failure.Details, failure.CauseMessage);
            }
            throw failure;
        }
    }

    public static string AssembleAgentPrompt(
        string baseInstructions,
        List<(string, string)> subagents,
        string? contextBlock)
    {
        var sa = new JsonArray();
        foreach (var (n, d) in subagents)
        {
            sa.Add(Js.Obj(("name", n), ("description", d)));
        }
        var request = Js.Obj(
            ("base_instructions", baseInstructions),
            ("subagents", sa),
            ("context_projections", Js.Arr()));
        if (contextBlock is not null)
        {
            request["context_block"] = contextBlock;
        }
        var res = Host.Invoke("prompt.assemble", request);
        return Js.Str(Js.At(res, "prompt")) ?? "";
    }

    public static void CopyAgentFields(JsonNode? testCase, JsonObject req)
    {
        foreach (var key in new[]
        {
            "max_turns",
            "timeout",
            "context_window_tokens",
            "max_unfolded_calls",
            "tool_errors",
            "max_depth",
            "pass_by_reference",
            "initial_source_data",
            "inherited_source_data",
            "max_total_tokens",
            "max_cost_usd",
            "guardrails",
            "on_budget_exceeded",
            "structured_output_schema",
            "structured_output_retries",
            "max_artifact_retries",
            "enable_circuit_breaker",
            "resolve_source_data_in_rust",
            "skip_rust_deref",
            "preset",
            "prompt_cost_per_million_tokens",
            "completion_cost_per_million_tokens",
            "cost_rate_provenance",
            "cached_prompt_cost_per_million_tokens",
            "cache_write_cost_per_million_tokens",
            "sanitize_literal_arguments",
            "known_secrets",
            "sovereign",
        })
        {
            // Rust's typed request omits these two members when they are false.
            if (Js.At(testCase, key) is { } val && !(key is "skip_rust_deref" && val is JsonValue flag && flag.TryGetValue<bool>(out var on) && !on))
            {
                req[key] = Js.Clone(val);
            }
        }
        if (Js.At(testCase, "agent_options") is JsonObject opts)
        {
            foreach (var (k, v) in opts)
            {
                if (v is not null)
                {
                    req[k] = Js.Clone(v);
                }
            }
        }
    }

    public static JsonObject NormalizeProviderEntry(JsonNode? provider, string mockUrl)
    {
        var obj = provider is JsonObject po ? (JsonObject)po.DeepClone() : new JsonObject();
        if (obj.TryGetPropertyValue("name", out var name))
        {
            obj.Remove("name");
            if (!obj.ContainsKey("model"))
            {
                obj["model"] = name;
            }
        }
        obj["base_url"] = JsonValue.Create(mockUrl);
        obj["api_key"] = JsonValue.Create("conformance-test-key");
        return obj;
    }

    private static SubagentDefinition SubagentDefinitionOf(JsonNode item)
    {
        var def = new SubagentDefinition { Name = Js.Str(Js.At(item, "name")) ?? "" };
        if (Js.Str(Js.At(item, "description")) is { } description) def.Description = description;
        if (Js.Str(Js.At(item, "instructions")) is { } instructions) def.Instructions = instructions;
        if (Js.At(item, "model") is { } model) def.Model = Codec.Decode<ModelConfig>(Js.El(model));
        if (Js.AsArray(Js.At(item, "tools")) is { } tools) def.Tools = tools.Select(t => Js.Str(t) ?? "").ToList();
        if (Js.At(item, "max_turns") is { } maxTurns) def.MaxTurns = maxTurns.GetValue<long>();
        if (Js.At(item, "max_depth") is { } maxDepth) def.MaxDepth = maxDepth.GetValue<long>();
        if (Js.Bool(Js.At(item, "pass_by_reference")) is { } passByRef) def.PassByReference = passByRef;
        if (Js.Bool(Js.At(item, "return_direct")) is { } returnDirect) def.ReturnDirect = returnDirect;
        if (Js.AsArray(Js.At(item, "subagents")) is { } children)
        {
            def.Subagents = children.Select(child => (object)SubagentDefinitionOf(child!)).ToList();
        }
        return def;
    }

    /// <summary>The case's `subagent_definitions` (the one source of the children Rust runs itself), with the mock model's address filled in.</summary>
    public static List<SubagentDefinition> BuildSubagents(JsonNode? testCase, string mockUrl)
    {
        if (Js.At(testCase, "subagent_definitions") is not JsonArray definitions) return new List<SubagentDefinition>();
        var filled = definitions.ToJsonString().Replace("$env:ISH_CONFORMANCE_MOCK_URL", mockUrl, StringComparison.Ordinal);
        return ((JsonArray)JsonNode.Parse(filled)!).Select(item => SubagentDefinitionOf(item!)).ToList();
    }

    /// <summary>Rust's `str::parse::&lt;usize&gt;()`: an optional `+`, then ASCII digits only, no overflow.</summary>
    private static int? ParseUsize(string part)
    {
        var digits = part.StartsWith('+') ? part[1..] : part;
        if (digits.Length == 0 || !digits.All(ch => ch is >= '0' and <= '9')) return null;
        if (!ulong.TryParse(digits, System.Globalization.NumberStyles.None, System.Globalization.CultureInfo.InvariantCulture, out var index)) return null;
        // An index past int.MaxValue can never be inside a JsonArray (Rust: items.get(index) is None).
        return index > int.MaxValue ? int.MaxValue : (int)index;
    }

    private static JsonNode? IndexArray(JsonArray items, string part) =>
        ParseUsize(part) is { } index && index < items.Count ? Js.Clone(items[index]) : null;

    /// <summary>Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's answer,
    /// "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable.</summary>
    public static JsonNode? SequenceRef(JsonNode? value, JsonObject results, JsonNode? testCase)
    {
        if (value is JsonValue && Js.Str(value) is { } text)
        {
            if (text.StartsWith("$ref:", StringComparison.Ordinal))
            {
                var parts = text[5..].Split('.');
                var found = Js.Clone(Js.At(results, parts[0]));
                foreach (var part in parts.Skip(1))
                {
                    found = found switch
                    {
                        JsonArray items => IndexArray(items, part),
                        var other => Js.Clone(Js.At(other, part)),
                    };
                }
                return found;
            }
            if (text.StartsWith("$case:", StringComparison.Ordinal) || text.StartsWith("$env:", StringComparison.Ordinal))
            {
                var colon = text.IndexOf(':');
                var rest = text[((colon < 0 ? 0 : colon) + 1)..];
                var slash = rest.IndexOf('/');
                var split = slash < 0 ? rest.Length : slash;
                var name = rest[..split];
                var suffix = rest[split..];
                var @base = text.StartsWith("$case:", StringComparison.Ordinal)
                    ? Js.Str(Js.At(testCase, name)) ?? ""
                    : EnvStr(name);
                return JsonValue.Create($"{@base}{suffix}");
            }
            return Js.Clone(value);
        }
        switch (value)
        {
            case JsonArray items:
                {
                    var arr = new JsonArray();
                    foreach (var item in items) arr.Add(SequenceRef(item, results, testCase));
                    return arr;
                }
            case JsonObject map:
                {
                    var obj = new JsonObject();
                    foreach (var (name, item) in map) obj[name] = SequenceRef(item, results, testCase);
                    return obj;
                }
            default:
                return Js.Clone(value);
        }
    }

    public static JsonNode? SequenceField(JsonNode? value, string path)
    {
        var found = Js.Clone(value);
        foreach (var part in path.Split('.'))
        {
            switch (found)
            {
                case JsonArray items:
                    found = IndexArray(items, part);
                    break;
                case JsonObject map:
                    found = Js.Clone(Js.At(map, part));
                    break;
                default:
                    return null;
            }
        }
        return found;
    }

    /// <summary>An `open_async_fleet` step: opens an async delegation fleet whose host subagents answer `echo`
    /// ("done: &lt;prompt&gt;") or fail (`fail`); the later steps address it by its handle.</summary>
    static (Owned Fleet, JsonNode Answer) OpenSequenceFleet(JsonNode? spec)
    {
        var handlers = new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal);
        if (Js.At(spec, "handlers") is JsonObject named)
        {
            foreach (var (name, behaviour) in named)
            {
                handlers[name] = Js.Str(behaviour) == "echo"
                    ? Host.ToolHandlerOf((_name, args) => JsonValue.Create($"done: {Js.Str(Js.At(args, "prompt")) ?? ""}"))
                    : Host.ToolHandlerOf((_name, _args) => throw new InvalidOperationException("subagent failed"));
            }
        }
        var fleet = Bridge.OpenSession("ish_ffi_async_jobs_open_fleet_completion", "__ish_fleet_closed", Js.Obj(("subagents", Js.ArrOf(handlers.Keys.Select(name => (object?)name)))), handlers, "Fleet");
        return (fleet, Js.Obj(("handle", fleet.HandleId())));
    }

    /// <summary>A note in Rust's ABI trace around the tries of a `poll_seconds` step: how many there are depends on the machine's speed
    /// (operation_exercise.py counts them as one call).</summary>
    private static void MarkPoll(string mark, JsonObject note)
    {
        if (Environment.GetEnvironmentVariable("ISH_ABI_TRACE_FILE") is { Length: > 0 } path) File.AppendAllText(path, $"{mark}\t{note.ToJsonString()}\n");
    }

    /// <summary>Sends a payload the typed request cannot hold as Python's runner sends it: a run is layered by Rust
    /// (`agent.request.layer`), composed with the descriptors it holds (`agent.request.compose`) and run through the completion
    /// entry point.</summary>
    private static JsonNode? AsWritten(string operation, JsonNode? payload)
    {
        if (operation != "agent.run") return Host.InvokeRaw(operation, payload);
        try { return Bridge.RunAsWritten(payload); }
        catch (IshException error) { throw InvokeError.From(error); }
    }

    /// <summary>Calls each operation_sequence step through the ABI and records its answer. `expect_error`
    /// true records the error message; a string records `error_contains` when the message contains
    /// it. `fields` records only those dotted paths; `record: false` keeps a step for later `$ref`s. An
    /// `open_async_fleet` step opens a fleet over host subagents (see OpenSequenceFleet) and answers its handle.</summary>
    public static JsonNode? RunOperationSequence(JsonNode? testCase)
    {
        if (Js.At(testCase, "operation_sequence") is not JsonArray steps)
        {
            return null;
        }
        var results = new JsonObject();
        var recorded = new JsonObject();
        var opened = new List<Owned>();
        try
        {
        foreach (var step in steps)
        {
            var key = Js.Str(Js.At(step, "key")) ?? "";
            if (Js.At(step, "open_async_fleet") is { } fleetSpec)
            {
                var (fleet, answer) = OpenSequenceFleet(fleetSpec);
                opened.Add(fleet);
                results[key] = Js.Clone(answer);
                if (Js.Bool(Js.At(step, "record")) != false)
                {
                    recorded[key] = Js.Clone(answer);
                }
                continue;
            }
            if (Js.At(step, "mock_signal") is { } signal)
            {
                // `mock_signal`: tells the mock that this point was reached (a scripted answer with `wait_for_signal` waits for it); nothing is recorded.
                UsageProbes.MockSignal(Js.Str(signal) ?? signal.ToString());
                results[key] = new JsonObject();
                continue;
            }
            if (Js.At(step, "socket_exchange") is { } exchangeSpec)
            {
                // `socket_exchange`: {port, request, held}: `held` idle connections are opened first, then the raw request is sent on a new one and the answer read until the server closes it.
                // A `request` that is a list is its parts joined (so a part can be a `$ref`); a `body`, a list of parts too, follows it after its Content-Length and the empty line. With `contains`, the answer is which of those texts the response holds.
                var spec = SequenceRef(exchangeSpec, results, testCase);
                var port = Js.U64(Js.At(spec, "port")) ?? 0UL;
                var held = HeldConnections(port, Js.At(spec, "held"));
                JsonNode answer;
                try
                {
                    var request = Js.AsArray(Js.At(spec, "request")) is { } parts
                        ? string.Concat(parts.Select(part => Js.Str(part) ?? ""))
                        : Js.Str(Js.At(spec, "request")) ?? "";
                    // `fill`: what an earlier step answered (a session id), put where the request names it.
                    if (Js.At(spec, "fill") is JsonObject fills)
                    {
                        foreach (var fill in fills)
                        {
                            request = request.Replace(fill.Key, Js.Str(fill.Value) ?? "");
                        }
                    }
                    if (Js.AsArray(Js.At(spec, "body")) is { } bodyParts)
                    {
                        var body = string.Concat(bodyParts.Select(part => Js.Str(part) ?? ""));
                        request += $"Content-Length: {Latin1(body).Length}\r\n\r\n{body}";
                    }
                    var response = SocketExchange(port, Latin1(request));
                    answer = Js.AsArray(Js.At(spec, "contains")) is { } wanted
                        ? Js.Obj(("contains", new JsonArray(wanted.Where(text => response.Contains(Js.Str(text) ?? "", StringComparison.Ordinal)).Select(text => Js.Clone(text)).ToArray())))
                        : Js.Obj(("response", response));
                }
                finally
                {
                    foreach (var connection in held) connection.Dispose();
                }
                results[key] = Js.Clone(answer);
                if (Js.Bool(Js.At(step, "record")) != false) recorded[key] = Js.Clone(answer);
                continue;
            }
            if (HandlerSteps.Run(step) is { } custom)
            {
                if (Js.Bool(Js.At(step, "record")) != false)
                {
                    var picked = new JsonObject();
                    foreach (var f in Js.AsArray(Js.At(step, "fields")) ?? new JsonArray())
                    {
                        if (Js.Str(f) is { } fieldName && SequenceField(custom, fieldName) is { } found) picked[fieldName] = found;
                    }
                    recorded[key] = picked;
                }
                results[key] = custom;
                continue;
            }
            var operation = Js.Str(Js.At(step, "operation")) ?? "";
            var payloadSource = step is JsonObject so && so.TryGetPropertyValue("payload", out var p) ? p : Js.Obj();
            var payload = SequenceRef(payloadSource, results, testCase);
            var expectRaw = Js.At(step, "expect_error");
            var expect = expectRaw is not null && Js.Bool(expectRaw) != false ? expectRaw : null;
            // A run whose payload is no object, or whose prompt is no text, has no typed request: it goes as written, as in Python's runner.
            var untyped = operation == "agent.run" && Js.At(step, "raw") is null && payload is not null
                && (payload is not JsonObject given || given.TryGetPropertyValue("user_prompt", out var prompt) && Js.Str(prompt) is null);
            JsonNode? value;
            JsonNode? invoked = null;
            InvokeError? invokeError = null;
            // `poll_seconds`: an outcome that does not match the step's expectation yet is tried again every 20 ms until that many seconds have passed.
            var pollSeconds = Js.At(step, "poll_seconds") is JsonValue pollNode && pollNode.TryGetValue<double>(out var pollValue) ? pollValue : 0.0;
            var deadline = System.Diagnostics.Stopwatch.StartNew();
            if (pollSeconds > 0) MarkPoll("~poll", Js.Obj(("step", key)));
            while (true)
            {
                invoked = null;
                invokeError = null;
                try
                {
                    invoked = untyped ? AsWritten(operation, payload)
                        : Js.At(step, "raw") is { } rawFlag && Js.Bool(rawFlag) == true
                        ? Host.InvokeRaw(operation, payload)
                        : Host.Invoke(operation, payload, expect is not null);
                }
                catch (InvokeError error)
                {
                    invokeError = error;
                }
                // The typed request cannot hold a value a case is about: Rust is asked with the payload as written.
                if ((expect is not null || Js.At(step, "as_written_if_unholdable") is not null) && invokeError is { Unholdable: true })
                {
                    invokeError = null;
                    try { invoked = AsWritten(operation, payload); }
                    catch (InvokeError error) { invokeError = error; }
                }
                if ((invokeError is null) == (expect is null) || deadline.Elapsed.TotalSeconds >= pollSeconds) break;
                Thread.Sleep(20);
            }
            if (pollSeconds > 0) MarkPoll("~polled", Js.Obj(("answered", (invokeError is null) == (expect is null)), ("step", key)));
            if (invokeError is null && expect is null)
            {
                value = invoked;
            }
            else if (invokeError is null)
            {
                throw new InvokeError($"{key}: {operation} succeeded but an error was expected");
            }
            else if (expect is null)
            {
                throw invokeError;
            }
            else
            {
                var error = invokeError;
                JsonObject shown;
                if (Js.Str(expect) is { } expectedText && error.Message.Contains(expectedText, StringComparison.Ordinal))
                {
                    shown = Js.Obj(("error_contains", expectedText));
                }
                else
                {
                    shown = Js.Obj(("error", error.Message));
                }
                shown["code"] = error.Code is null ? null : JsonValue.Create(error.Code);
                shown["error_type"] = JsonValue.Create(UErrors.ErrorType(error.Code));
                // `fields` of a failed step names members of the error's details, as `details.<path>`.
                foreach (var field in Js.AsArray(Js.At(step, "fields")) ?? new JsonArray())
                {
                    if (Js.Str(field) is { } name && SequenceField(Js.Obj(("details", Js.Clone(error.Details))), name) is { } found) shown[name] = found;
                }
                value = shown;
            }
            if (Js.Bool(Js.At(step, "record")) != false)
            {
                var fields = expect is null ? Js.AsArray(Js.At(step, "fields")) : null;
                JsonNode? shownValue;
                if (fields is not null)
                {
                    var obj = new JsonObject();
                    foreach (var f in fields)
                    {
                        if (Js.Str(f) is { } fieldName)
                        {
                            if (SequenceField(value, fieldName) is { } found) obj[fieldName] = found;
                        }
                    }
                    shownValue = obj;
                }
                else
                {
                    shownValue = Js.Clone(value);
                }
                recorded[key] = shownValue;
            }
            results[key] = value;
        }
        }
        finally
        {
            foreach (var fleet in opened)
            {
                fleet.Close();
            }
        }
        return recorded;
    }
}

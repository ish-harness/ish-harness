// The runner's way into the SDK's internal layer. The conformance cases speak the wire (operations, handles, request objects); the 0.2.0
// public surface has no client and no request objects, so the runner reaches Rust through the same internal calls the generated classes use
// (`Core.Call`, `Core.RunEntryCall`, `Core.ComposeAgent`, the handler types) and keeps the handles it opens in `Owned`.
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

/// <summary>A host primitive the agent serves (a tool, a workflow or a host subagent): the descriptor Rust sees and the handler that runs it.</summary>
internal sealed record HostTool
{
    public JsonNode? Descriptor { get; init; }

    public ToolHandler? Handler { get; init; }
}

/// <summary>The host members of one agent run, as the runner builds them (the internal form of the agent's function members).</summary>
internal sealed record AgentHandlers
{
    public IReadOnlyList<HostTool> Tools { get; init; } = [];

    public IReadOnlyList<HostTool> Workflows { get; init; } = [];

    public IReadOnlyList<HostTool> HostSubagents { get; init; } = [];

    public ModelHandler? Model { get; init; }

    public LifecycleHandler? Lifecycle { get; init; }

    public PolicyDecisionHandler? PolicyDecision { get; init; }

    public StreamHandler? Stream { get; init; }
}

/// <summary>An object the runner opened and owns: its handle (closed on dispose).</summary>
internal sealed class Owned : IDisposable
{
    private readonly HandleCell _cell;

    public Owned(string handle, string label = "object", bool owned = true)
    {
        _cell = new HandleCell(handle, owned, label);
    }

    /// <summary>What the operation that opened the object answered.</summary>
    public JsonNode? Opened { get; init; }

    public string HandleId() => _cell.Id();

    public void Close() => _cell.Close();

    public void Dispose()
    {
        try
        {
            _cell.Close();
        }
        catch (IshException)
        {
        }
    }

    /// <summary>The operation of this object: its handle joins the request.</summary>
    public JsonNode? Op(string operation, JsonNode? request = null, Cancellation? cancel = null) =>
        Bridge.Call(operation, Bridge.WithHandle(request, HandleId()), cancel);

    /// <summary>An operation served through handlers: `table` serves the names it lists.</summary>
    public JsonNode? Handlers(string operation, JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback = null, Cancellation? cancel = null) =>
        Bridge.Handlers(operation, Bridge.WithHandle(request, HandleId()), table, fallback, cancel);
}

internal static class Bridge
{
    /// <summary>The value without its null members (an absent member and a null one are the same on the wire).</summary>
    public static JsonNode? WithoutNulls(JsonNode? node) => node switch
    {
        JsonObject obj => new JsonObject(obj.Where(p => p.Value is not null).Select(p => KeyValuePair.Create(p.Key, WithoutNulls(p.Value)))),
        JsonArray list => new JsonArray(list.Select(WithoutNulls).ToArray()),
        _ => node?.DeepClone(),
    };

    /// <summary>The request with its `handle` member set.</summary>
    public static JsonNode WithHandle(JsonNode? request, string handle)
    {
        var copy = request?.DeepClone() as JsonObject ?? new JsonObject();
        copy["handle"] = handle;
        return copy;
    }

    /// <summary>One plain operation (the SDK's own call, the answer's `data`).</summary>
    public static JsonNode? Call(string operation, JsonNode? request, Cancellation? cancel = null) =>
        Js.FromEl(Runtime.NativeCall(operation, Codec.Encode(request ?? new JsonObject()), cancel));

    /// <summary>An object created by `operation`: its handle (a member `handle` of the answer) is owned by the result.</summary>
    public static Owned Create(string operation, JsonNode? request, string label = "object", string field = "handle")
    {
        var answer = Call(operation, request ?? new JsonObject());
        return new Owned(Js.Str(Js.At(answer, field)) ?? throw new IshException($"{operation} answered no {field}", null, new Dictionary<string, JsonElement>(), null), label);
    }

    private static Dictionary<string, Route> Routes(IReadOnlyDictionary<string, ToolHandler>? table) =>
        table?.ToDictionary(item => item.Key, item => item.Value.AsRoute()) ?? new Dictionary<string, Route>();

    /// <summary>An operation through `ish_ffi_call_with_completion_handlers`: the request names the handlers of `table`, which serve them.</summary>
    public static JsonNode? Handlers(string operation, JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback = null, Cancellation? cancel = null)
    {
        var routes = Routes(table);
        var payload = Core.HandlersPayload(operation, request ?? new JsonObject(), routes.Keys.ToList());
        return Js.FromEl(Core.RunEntryCall(new Prepared("ish_ffi_call_with_completion_handlers", payload, routes, fallback?.AsRoute(), 0), cancel, false));
    }

    /// <summary>A completion entry point with the handlers given (the request carries its own `registered_handlers`).</summary>
    public static JsonNode? Entry(string entry, JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback, Cancellation? cancel = null)
    {
        var routes = Routes(table);
        return Js.FromEl(Core.RunEntryCall(new Prepared(entry, Codec.Encode(request ?? new JsonObject()), routes, fallback?.AsRoute(), 0), cancel, false));
    }

    /// <summary>The route table of a retained session: one handler per name.</summary>
    public static Route Table(IReadOnlyDictionary<string, ToolHandler> table) => ToolHandler.Table(table);

    /// <summary>Opens a retained entry (a fleet, an HTTP server) over `table`: `request` names the handlers; the opened object is owned by the result.</summary>
    public static Owned OpenSession(string entry, string closeNotice, JsonNode? request, IReadOnlyDictionary<string, ToolHandler> table, string label)
    {
        var session = new Session(null, Table(table), true, closeNotice);
        var data = Runtime.OpenRetained(entry, Codec.Encode(request ?? new JsonObject()), session);
        var opened = Js.FromEl(data);
        return new Owned(Js.Str(Js.At(opened, "handle")) ?? "", label) { Opened = opened };
    }

    /// <summary>Opens a persistence store served by a host connector (`Persistence.connect`'s entry).</summary>
    public static Owned OpenConnector(JsonNode? request, StorageHandler storage, StorageCloseHandler? storageClose)
    {
        var routes = new Dictionary<string, Route> { ["__ish_storage"] = storage.AsRoute() };
        var session = new Session(routes, null, true, "__ish_storage_closed");
        if (storageClose is not null)
        {
            session.OnClosed(() => Task.Run(() =>
            {
                try
                {
                    storageClose.Work(new Cancellation()).GetAwaiter().GetResult();
                }
                catch
                {
                }
            }));
        }
        var data = Runtime.OpenRetained("ish_ffi_persistence_open_connector_completion", Codec.Encode(request ?? new JsonObject()), session);
        return new Owned(Js.Str(Js.At(Js.FromEl(data), "handle")) ?? "", "PersistenceStore");
    }

    /// <summary>The primitives and callbacks of `handlers` as the agent's hosts (what Rust is told and what serves it).</summary>
    public static AgentHosts Hosts(AgentHandlers handlers)
    {
        var hosts = new AgentHosts();
        foreach (var tool in handlers.Tools) hosts.Primitives.Add(new Primitive("tool", Js.Str(Js.At(tool.Descriptor, "name")), tool.Descriptor, tool.Handler));
        foreach (var tool in handlers.HostSubagents) hosts.Primitives.Add(new Primitive("host_subagent", Js.Str(Js.At(tool.Descriptor, "name")), tool.Descriptor, tool.Handler));
        foreach (var tool in handlers.Workflows) hosts.Primitives.Add(new Primitive("workflow", Js.Str(Js.At(tool.Descriptor, "name")), tool.Descriptor, tool.Handler));
        hosts.Callbacks.Add((32u, "__ish_event", handlers.Stream?.AsRoute()));
        hosts.Callbacks.Add((2u, "__ish_lifecycle", handlers.Lifecycle?.AsRoute()));
        hosts.Callbacks.Add((4u, "__ish_model", handlers.Model?.AsRoute()));
        if (handlers.Model is not null) hosts.ModelFields.Add("model_provider");
        hosts.Callbacks.Add((1u, "__ish_policy_decision", handlers.PolicyDecision?.AsRoute()));
        return hosts;
    }

    /// <summary>One composed agent request: Rust composes it from the request and the host facts.</summary>
    public static (string Request, Dictionary<string, Route> Routes, uint Mask) Compose(JsonNode? request, AgentHandlers handlers, Cancellation? cancel) =>
        Core.ComposeAgent(Js.El(WireModel(request)), Hosts(handlers), cancel);

    /// <summary>The cases describe a model as a configuration object; on the 0.2.0 wire `model` is a string and the object is `model_config`.</summary>
    private static JsonNode? WireModel(JsonNode? request)
    {
        if (request is not JsonObject body || body["model"] is not JsonObject) return request;
        var copy = (JsonObject)body.DeepClone();
        copy["model_config"] = copy["model"]!.DeepClone();
        copy.Remove("model");
        return copy;
    }

    public static JsonNode? Run(JsonNode? request, AgentHandlers handlers, Cancellation? cancel, bool allowAsync = false)
    {
        var (composed, routes, mask) = Compose(request, handlers, cancel);
        return Js.FromEl(allowAsync
            ? Core.RunEntryCallAsync(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancel).GetAwaiter().GetResult()
            : Core.RunEntryCall(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancel, false));
    }

    public static AgentStream Stream(JsonNode? request, AgentHandlers handlers, Cancellation? cancel)
    {
        var (composed, routes, mask) = Compose(request, handlers, cancel);
        return Agent.OpenComposed(composed, routes, mask, cancel, false, default);
    }

    /// <summary>The graph of a wire request (`entry`, `nodes`, `edges`, `parallel_edges`, `conditional_edges`, `reducers`) built as a Rust graph object by its operations.</summary>
    public static Owned BuildGraph(JsonNode? graph)
    {
        var made = Create("workflow.graph.create", Js.Obj(("entry", Js.Clone(Js.At(graph, "entry"))), ("max_steps", Js.Clone(Js.At(graph, "max_steps"))),
            ("compensate_on_failure", Js.Clone(Js.At(graph, "compensate_on_failure")))), "Graph");
        try
        {
            foreach (var node in Js.AsArray(Js.At(graph, "nodes")) ?? new JsonArray())
            {
                var request = (Js.Clone(node) as JsonObject) ?? new JsonObject();
                if (request.Remove("id", out var id)) request["name"] = id;
                made.Op("workflow.graph.add_node", request);
            }
            foreach (var (source, targets) in Js.AsObject(Js.At(graph, "edges")) ?? new JsonObject())
            {
                foreach (var target in Js.AsArray(targets) ?? new JsonArray()) made.Op("workflow.graph.add_edge", Js.Obj(("source", source), ("target", Js.Clone(target))));
            }
            foreach (var (source, targets) in Js.AsObject(Js.At(graph, "parallel_edges")) ?? new JsonObject())
            {
                made.Op("workflow.graph.add_parallel", Js.Obj(("source", source), ("targets", Js.Clone(targets))));
            }
            foreach (var (source, conditional) in Js.AsObject(Js.At(graph, "conditional_edges")) ?? new JsonObject())
            {
                made.Op("workflow.graph.add_conditional", Js.Obj(("source", source), ("branches", Js.Clone(Js.At(conditional, "branches"))), ("default", Js.Clone(Js.At(conditional, "default")))));
            }
            foreach (var (field, reducer) in Js.AsObject(Js.At(graph, "reducers")) ?? new JsonObject())
            {
                made.Op("workflow.graph.set_reducer", Js.Obj(("field", field), ("reducer", Js.Clone(reducer))));
            }
        }
        catch
        {
            made.Dispose();
            throw;
        }
        return made;
    }

    /// <summary>The host steps of a run: the given table, and every node handler it does not name served by `fallback` (Rust refuses a step no callback is registered for).</summary>
    private static IReadOnlyDictionary<string, ToolHandler> Steps(JsonNode? definition, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback)
    {
        var steps = new Dictionary<string, ToolHandler>(table ?? new Dictionary<string, ToolHandler>());
        if (fallback is null) return steps;
        foreach (var node in Js.AsArray(Js.At(definition, "nodes")) ?? new JsonArray())
        {
            var name = Js.Str(Js.At(node, "handler")) ?? Js.Str(Js.At(node, "id")) ?? Js.Str(Js.At(node, "name"));
            if (name is not null) steps.TryAdd(name, fallback);
        }
        return steps;
    }

    /// <summary>`RunGraph` as a task: cancelling `token` cancels the Rust operation.</summary>
    public static Task<JsonNode?> RunGraphTask(JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback, CancellationToken token)
    {
        var body = Js.Clone(request) as JsonObject ?? new JsonObject();
        var graph = BuildGraph(body.Remove("graph", out var definition) ? definition : null);
        var steps = Steps(definition, table, fallback);
        body["graph_handle"] = graph.HandleId();
        body["registered_handlers"] = Js.ArrOf(steps.Keys.Select(name => (object?)name));
        var prepared = new Prepared("ish_ffi_workflow_graph_run_completion", Codec.Encode(body), Routes(steps), fallback?.AsRoute(), 0);
        return Core.RunEntryCallAsync(prepared, null, token).ContinueWith(task =>
        {
            graph.Dispose();
            return Js.FromEl(task.GetAwaiter().GetResult());
        }, TaskScheduler.Default);
    }

    /// <summary>One run of a graph of the wire form (`handle` names the store): the graph is built, then run by `ish_ffi_workflow_graph_run` with the host steps given.</summary>
    public static JsonNode? RunGraph(JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback, Cancellation? cancel = null, bool allowAsync = false)
    {
        var body = Js.Clone(request) as JsonObject ?? new JsonObject();
        using var graph = BuildGraph(body.Remove("graph", out var definition) ? definition : null);
        var steps = Steps(definition, table, fallback);
        body["graph_handle"] = graph.HandleId();
        body["registered_handlers"] = Js.ArrOf(steps.Keys.Select(name => (object?)name));
        var routes = Routes(steps);
        var prepared = new Prepared("ish_ffi_workflow_graph_run_completion", Codec.Encode(body), routes, fallback?.AsRoute(), 0);
        return Js.FromEl(allowAsync
            ? Core.RunEntryCallAsync(prepared, cancel).GetAwaiter().GetResult()
            : Core.RunEntryCall(prepared, cancel, false));
    }
}

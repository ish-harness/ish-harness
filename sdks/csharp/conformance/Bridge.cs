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
        Host.Call(operation, Bridge.WithHandle(request, HandleId()), cancel);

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
        var answer = Host.Call(operation, request ?? new JsonObject());
        return new Owned(Js.Str(Js.At(answer, field)) ?? throw new IshException($"{operation} answered no {field}", null, new Dictionary<string, JsonElement>(), null), label);
    }

    private static Dictionary<string, Route> Routes(IReadOnlyDictionary<string, ToolHandler>? table) =>
        table?.ToDictionary(item => item.Key, item => item.Value.AsRoute()) ?? new Dictionary<string, Route>();

    /// <summary>An operation through `ish_ffi_call_with_completion_handlers`: the request names the handlers of `table`, which serve them.</summary>
    public static JsonNode? Handlers(string operation, JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback = null, Cancellation? cancel = null)
    {
        var routes = Routes(table);
        var payload = Core.HandlersPayload(operation, request ?? new JsonObject(), routes.Keys.ToList());
        return Js.FromEl(Core.RunEntryCall(new Prepared("ish_ffi_call_with_completion_handlers", payload, routes, fallback?.AsRoute(), 0), cancel));
    }

    /// <summary>A completion entry point with the handlers given (the request carries its own `registered_handlers`).</summary>
    public static JsonNode? Entry(string entry, JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback, Cancellation? cancel = null)
    {
        var routes = Routes(table);
        return Js.FromEl(Core.RunEntryCall(new Prepared(entry, Codec.Encode(request ?? new JsonObject()), routes, fallback?.AsRoute(), 0), cancel));
    }

    /// <summary>The route table of a retained session: one handler per name.</summary>
    public static Route Table(IReadOnlyDictionary<string, ToolHandler> table) => ToolHandler.Table(table);

    /// <summary>Opens a retained entry (a fleet, an HTTP server) over `table`: `request` names the handlers; the opened object is owned by the result.</summary>
    public static Owned OpenSession(string entry, string closeNotice, JsonNode? request, IReadOnlyDictionary<string, ToolHandler> table, string label)
    {
        var session = new Session(null, Table(table), closeNotice);
        var data = Runtime.OpenRetained(entry, Codec.Encode(request ?? new JsonObject()), session);
        var opened = Js.FromEl(data);
        return new Owned(Js.Str(Js.At(opened, "handle")) ?? "", label) { Opened = opened };
    }

    /// <summary>Opens a persistence store served by a host connector (`Persistence.connect`'s entry).</summary>
    public static Owned OpenConnector(JsonNode? request, StorageHandler storage, StorageCloseHandler? storageClose)
    {
        var routes = new Dictionary<string, Route> { ["__ish_storage"] = storage.AsRoute() };
        routes["__ish_storage_close"] = (storageClose ?? StorageCloseHandler.Blocking(_ => { })).AsRoute();
        var session = new Session(routes, null, "__ish_storage_closed");
        var data = Runtime.OpenRetained("ish_ffi_persistence_open_connector_completion", Codec.Encode(request ?? new JsonObject()), session);
        return new Owned(Js.Str(Js.At(Js.FromEl(data), "handle")) ?? "", "PersistenceStore");
    }

    /// <summary>The callbacks of `handlers` as the agent's own layer of host members, in the order of the description.</summary>
    public static AgentHosts AgentHosts(AgentHandlers handlers)
    {
        var hosts = new AgentHosts();
        if (handlers.Stream is not null) Carry(hosts, "on_event", "__ish_event", handlers.Stream.AsRoute(), false);
        if (handlers.Lifecycle is not null) Carry(hosts, "on_lifecycle", "__ish_lifecycle", handlers.Lifecycle.AsRoute(), false);
        if (handlers.Model is not null) Carry(hosts, "model_handler", "__ish_model", handlers.Model.AsRoute(), true);
        if (handlers.PolicyDecision is not null) Carry(hosts, "policy_handler", "__ish_policy_decision", handlers.PolicyDecision.AsRoute(), false);
        return hosts;
    }

    private static void Carry(AgentHosts hosts, string member, string callback, Route route, bool model) => hosts.AddFunction(member, callback, route, route, model);

    /// <summary>The tools, workflows and subagents of `handlers` that carry something, as the run's own layer of host members.</summary>
    public static AgentHosts RunHosts(AgentHandlers handlers)
    {
        var hosts = new AgentHosts();
        if (handlers.Tools.Count > 0) hosts.AddPrimitives("tools", null, handlers.Tools.Select(tool => new Primitive("tool", Js.Str(Js.At(tool.Descriptor, "name")), tool.Descriptor, tool.Handler)));
        if (handlers.Workflows.Count > 0) hosts.AddPrimitives("workflows", null, handlers.Workflows.Select(tool => new Primitive("workflow", Js.Str(Js.At(tool.Descriptor, "name")), tool.Descriptor, tool.Handler)));
        if (handlers.HostSubagents.Count > 0) hosts.AddPrimitives("subagents", "__ish_host_subagent", handlers.HostSubagents.Select(tool => new Primitive("host_subagent", Js.Str(Js.At(tool.Descriptor, "name")), tool.Descriptor, tool.Handler)));
        return hosts;
    }

    /// <summary>One composed agent request: Rust composes it from the request and the host facts of both layers.</summary>
    public static (string Request, Dictionary<string, Route> Routes, uint Mask) Compose(JsonNode? request, AgentHandlers handlers, Cancellation? cancel) =>
        Core.ComposeAgent(Js.El(WireModel(request)), new[] { AgentHosts(handlers), RunHosts(handlers) }, cancel);

    /// <summary>The cases describe a model as a configuration object; on the 0.2.0 wire `model` is a string and the object is `model_config`.</summary>
    public static JsonNode? WireModelOf(JsonNode? request) => WireModel(request);

    private static JsonNode? WireModel(JsonNode? request)
    {
        if (request is not JsonObject body || body["model"] is not JsonObject) return request;
        var copy = (JsonObject)body.DeepClone();
        copy["model_config"] = copy["model"]!.DeepClone();
        copy.Remove("model");
        return copy;
    }

    /// <summary>The tool and workflow descriptors a request holds, as primitives without a function ahead of the handlers' own (Rust runs
    /// them or refuses them).</summary>
    private static (JsonNode?, AgentHandlers) Described(JsonNode? request, AgentHandlers handlers)
    {
        if (request is not JsonObject body) return (request, handlers);
        var rest = (JsonObject)body.DeepClone();
        List<HostTool> Take(string member, IReadOnlyList<HostTool> own)
        {
            var items = AsRun.Descriptors(rest[member]).Select(descriptor => new HostTool { Descriptor = Js.Clone(descriptor) }).Concat(own).ToList();
            rest.Remove(member);
            return items;
        }
        var tools = Take("tools", handlers.Tools);
        var workflows = Take("workflows", handlers.Workflows);
        return (rest, handlers with { Tools = tools, Workflows = workflows });
    }

    /// <summary>The layering Rust does of every agent run (`agent.request.layer`): the raw entries below make it themselves, as the class does.</summary>
    private static JsonNode? Layered(JsonNode? request)
    {
        var wire = WireModel(request);
        var rest = (Js.Clone(wire) as JsonObject) ?? new JsonObject();
        return LayeredWithPrompt(rest);
    }

    /// <summary>The members layered by Rust, then the prompt as the request states it (the empty text when it states none).</summary>
    private static JsonNode? LayeredWithPrompt(JsonObject rest)
    {
        var prompt = rest.TryGetPropertyValue("user_prompt", out var stated) ? stated?.DeepClone() : "";
        rest.Remove("user_prompt");
        return Js.FromEl(Core.Layer(null, Js.El(rest), Js.El(new JsonObject { ["user_prompt"] = prompt })));
    }

    /// <summary>A run of a payload the typed request cannot hold, with no host function, as Python's runner runs it: its members
    /// as given (none renamed), layered, composed with the descriptors it holds and run through the completion entry point. A
    /// payload that is no object is refused by Rust's reading of it as the request's members.</summary>
    public static JsonNode? RunAsWritten(JsonNode? payload)
    {
        if (payload is not JsonObject body)
        {
            var input = new JsonObject { ["type"] = new JsonObject { ["k"] = "map", ["of"] = new JsonObject { ["k"] = "json" } }, ["value"] = payload?.DeepClone() };
            return Js.FromEl(Runtime.OpenEnvelope(global::Ish.Harness.Native.Library.UnionVariant("WireDecode", Codec.Encode(input))));
        }
        var (rest, handlers) = Described(AsRun.Expressible(body) ? AsRun.Members(body) : body, new AgentHandlers());
        var (composed, routes, mask) = Core.ComposeAgent(Js.El(LayeredWithPrompt((JsonObject)rest!)), new[] { AgentHosts(handlers), RunHosts(handlers) }, null);
        routes["__ish_host_subagent"] = global::Ish.Harness.ToolHandler.Selected(new Dictionary<string, global::Ish.Harness.ToolHandler>(), "subagent_name", "subagent");
        routes["__ish_host_persistence"] = global::Ish.Harness.ToolHandler.Selected(new Dictionary<string, global::Ish.Harness.ToolHandler>(), "hook", "host_persistence");
        var answer = Core.RunEntryCall(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), null);
        return Js.FromEl(answer);
    }

    public static JsonNode? Run(JsonNode? request, AgentHandlers handlers, Cancellation? cancel, bool allowAsync = false)
    {
        if (AgentRun.Supported(request, handlers)) return AgentRun.Run(request, handlers, cancel, allowAsync);
        (request, handlers) = Described(request, handlers);
        var (composed, routes, mask) = Compose(Layered(request), handlers, cancel);
        return Js.FromEl(allowAsync
            ? Core.RunEntryCallAsync(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancel).GetAwaiter().GetResult()
            : Core.RunEntryCall(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancel));
    }

    public static AgentStream Stream(JsonNode? request, AgentHandlers handlers, Cancellation? cancel)
    {
        if (AgentRun.Supported(request, handlers)) return AgentRun.Stream(request, handlers, cancel);
        (request, handlers) = Described(request, handlers);
        var (composed, routes, mask) = Compose(Layered(request), handlers, cancel);
        return Agent.OpenComposed(composed, routes, mask, cancel, false, default);
    }

    /// <summary>The graph of a wire request (`entry`, `nodes`, `edges`, `parallel_edges`, `conditional_edges`, `reducers`) built as a Rust graph object by its operations.</summary>
    public static Owned BuildGraph(JsonNode? graph)
    {
        var created = new JsonObject();
        foreach (var member in new[] { "entry", "max_steps", "compensate_on_failure" })
        {
            // An unset option is absent, never null.
            if (Js.At(graph, member) is { } value) created[member] = Js.Clone(value);
        }
        var made = Create("workflow.graph.create", created, "Graph");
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
    public static Task<JsonNode?> RunGraphTask(JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback, CancellationToken token) =>
        Wf.RunGraphTask(request, table, fallback, token);

    /// <summary>One run of a graph of the wire form (`handle` names the store), through the Workflow and Graph classes; `fallback` serves every node the table does not name.</summary>
    public static JsonNode? RunGraph(JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? fallback, Cancellation? cancel = null, bool allowAsync = false) =>
        Wf.RunGraph(request, table, fallback, cancel, allowAsync);
}

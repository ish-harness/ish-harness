// Workflow and graph probes through the public `Workflow` and `Graph` classes (port of sdks/conformance/rust/src/wf.rs): the graph spec of
// a case is built with the class's own builder methods, the run goes through `Workflow.RunGraph` and the callback step through
// `Workflow.RunStep`. The store of a case is the one its `handle` names.
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class Wf
{
    private static readonly Dictionary<string, Workflow> Kept = new();

    /// <summary>The Workflow over the store of `handle`; the same object for every call (the runner owns the handle).</summary>
    private static Workflow KeptWorkflow(string handle)
    {
        lock (Kept)
        {
            if (Kept.TryGetValue(handle, out var workflow)) return workflow;
            workflow = Workflow.Adopt(handle);
            GC.SuppressFinalize(workflow.Cell());
            return Kept[handle] = workflow;
        }
    }

    /// <summary>A host step as the function a class method takes: the handler's work, run to completion on the calling worker.</summary>
    private static Func<JsonObject, Cancellation, object> Function(ToolHandler handler, string name) =>
        (arguments, cancel) => (object?)Js.Parse(handler.Work(name, Js.El(arguments), cancel).GetAwaiter().GetResult()) ?? new JsonObject();

    private static T? Member<T>(JsonNode? flat, string key) where T : struct
    {
        var value = Js.At(flat, key);
        return value is null ? null : Host.Typed<T>(value);
    }

    private static string? Text(JsonNode? flat, string key) => Js.Str(Js.At(flat, key));

    private static long? Number(JsonNode? flat, string key) => Js.At(flat, key) is { } v ? Host.Typed<long>(v) : null;

    private static bool? Flag(JsonNode? flat, string key) => Js.At(flat, key) is { } v ? v.GetValue<bool>() : null;

    /// <summary>The graph of a spec (entry, nodes, edges, conditional and parallel edges, reducers), built through the class. The steps
    /// are served by `table` by handler name, then by `fallback`; with `raw` the nodes are added without a function of their own (the
    /// run's fallback serves them).</summary>
    public static Graph GraphOf(JsonNode? spec, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? step, bool raw)
    {
        var graph = new Graph(
            entry: Text(spec, "entry"),
            maxSteps: Number(spec, "max_steps"),
            compensateOnFailure: Js.At(spec, "compensate_on_failure")?.GetValue<bool>() == true ? true : null);
        foreach (var node in Js.AsArray(Js.At(spec, "nodes")) ?? new JsonArray())
        {
            var flat = Js.Clone(node) as JsonObject ?? new JsonObject();
            var name = (flat.Remove("id", out var id) ? Js.Str(id) : null) ?? (flat.Remove("name", out var named) ? Js.Str(named) : null) ?? "";
            var key = Text(flat, "handler") ?? name;
            var kind = Member<NodeKind>(flat, "kind");
            var outputKey = Text(flat, "output_key");
            var itemsPath = Text(flat, "items_path");
            var maxConcurrency = Number(flat, "max_concurrency");
            var maxVisits = Number(flat, "max_visits");
            var requiresApproval = Flag(flat, "requires_approval");
            var compensate = Text(flat, "compensate");
            var join = Flag(flat, "join");
            var handler = Text(flat, "handler");
            if (raw)
            {
                // The fallback serves every node: the node is added without a function of its own.
                var payload = Js.Obj(("handle", graph.Handle()), ("name", name));
                foreach (var (member, value) in flat) payload[member] = Js.Clone(value);
                payload["name"] = name;
                Host.Invoke("workflow.graph.add_node", payload);
                continue;
            }
            var served = (table is not null && table.TryGetValue(key, out var found) ? found : step) ?? throw new IshException($"no step for {key}", "not_registered", new Dictionary<string, JsonElement>(), null);
            graph.AddNode(name, Function(served, key), kind: kind, handler: handler, outputKey: outputKey, itemsPath: itemsPath,
                maxConcurrency: maxConcurrency, maxVisits: maxVisits, requiresApproval: requiresApproval, compensate: compensate, join: join);
            // An asynchronous step is served as one (the public function form is blocking).
            if (served._isAsync) graph.Nodes()[handler ?? name] = served.AsRoute();
        }
        foreach (var (source, targets) in Js.AsObject(Js.At(spec, "edges")) ?? new JsonObject())
        {
            foreach (var target in Js.AsArray(targets) ?? new JsonArray()) graph.AddEdge(source, Js.Str(target) ?? "");
        }
        foreach (var (source, edge) in Js.AsObject(Js.At(spec, "conditional_edges")) ?? new JsonObject())
        {
            graph.AddBranch(source, Host.Typed<List<ConditionalBranch>>(Js.At(edge, "branches")), Text(edge, "default") ?? "");
        }
        foreach (var (source, targets) in Js.AsObject(Js.At(spec, "parallel_edges")) ?? new JsonObject())
        {
            graph.AddParallel(source, Host.Typed<List<string>>(targets));
        }
        foreach (var (field, reducer) in Js.AsObject(Js.At(spec, "reducers")) ?? new JsonObject())
        {
            graph.SetReducer(field, Host.Typed<StateReducer>(reducer));
        }
        return graph;
    }

    private static (Workflow Workflow, Graph Graph, JsonNode? State, JsonNode? Overrides, bool? Raise) Prepared(JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? step, bool raw)
    {
        var graph = GraphOf(Js.At(request, "graph"), table, step, raw);
        var workflow = KeptWorkflow(Js.Str(Js.At(request, "handle")) ?? "");
        workflow.WorkflowId = Js.Str(Js.At(request, "workflow_id")) ?? "";
        return (workflow, graph, Js.At(request, "initial_state"), Js.At(request, "state_overrides"), Flag(request, "raise_on_pending_approval"));
    }

    /// <summary>`Workflow.RunGraph` of `request` over its store; the response as JSON. `step` serves every node the table does not name.</summary>
    public static JsonNode? RunGraph(JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? step, Cancellation? cancel, bool allowAsync)
    {
        var (workflow, graph, state, overrides, raise) = Prepared(request, table, step, false);
        using (graph)
        {
            var initial = Js.Clone(state) ?? new JsonObject();
            var response = allowAsync
                ? workflow.RunGraphAsync(graph, initial, cancel, stateOverrides: Js.Clone(overrides), raiseOnPendingApproval: raise).GetAwaiter().GetResult()
                : workflow.RunGraph(graph, initial, cancel, stateOverrides: Js.Clone(overrides), raiseOnPendingApproval: raise);
            return Host.ToJson(response);
        }
    }

    /// <summary>`RunGraph` as a task: cancelling `token` cancels the Rust operation.</summary>
    public static Task<JsonNode?> RunGraphTask(JsonNode? request, IReadOnlyDictionary<string, ToolHandler>? table, ToolHandler? step, CancellationToken token)
    {
        var (workflow, graph, state, overrides, raise) = Prepared(request, table, step, false);
        var initial = Js.Clone(state) ?? new JsonObject();
        return workflow.RunGraphAsync(graph, initial, null, stateOverrides: Js.Clone(overrides), raiseOnPendingApproval: raise, cancellationToken: token)
            .ContinueWith(task =>
            {
                graph.Dispose();
                return Host.ToJson(task.GetAwaiter().GetResult());
            }, TaskScheduler.Default);
    }

    /// <summary>`Workflow.RunStep` of `request` (step_name, step_key and the request members) over its store.</summary>
    public static JsonNode? RunStep(JsonNode? request, ToolHandler step)
    {
        var name = Text(request, "step_name") ?? "";
        var key = Text(request, "step_key") ?? "";
        var workflow = KeptWorkflow(Js.Str(Js.At(request, "handle")) ?? "");
        workflow.WorkflowId = Js.Str(Js.At(request, "workflow_id")) ?? "";
        var response = workflow.RunStep(name, key, Function(step, name), null,
            position: Number(request, "position"), input: Js.Clone(Js.At(request, "input")), requiresApproval: Flag(request, "requires_approval"),
            retries: Number(request, "retries"),
            backoffSeconds: Js.At(request, "backoff_seconds") is { } bs ? Host.Typed<double>(bs) : null,
            backoffFactor: Js.At(request, "backoff_factor") is { } bf ? Host.Typed<double>(bf) : null);
        return Host.ToJson(response);
    }

    /// <summary>A run whose steps are all served by one asynchronous fallback handler: the nodes are added without a function and the run
    /// is the class's own request (`Workflow.RunGraph`), carrying the handler as an asynchronous fallback route (the class's `fallback`
    /// member takes blocking functions only, so the route is set here).</summary>
    public static JsonNode? RunGraphFallback(JsonNode? request, ToolHandler fallback, Cancellation? cancel)
    {
        var (workflow, graph, state, overrides, raise) = Prepared(request, null, null, true);
        using (graph)
        {
            var body = new Dictionary<string, object?>
            {
                ["graph_handle"] = graph.Handle(),
                ["initial_state"] = Js.Clone(state) ?? new JsonObject(),
            };
            Core.Put(body, "state_overrides", Js.Clone(overrides));
            Core.Put(body, "raise_on_pending_approval", raise);
            var pinned = new Dictionary<string, object?> { ["handle"] = workflow.Handle() };
            Core.Put(pinned, "workflow_id", workflow.WorkflowId);
            body = Core.Layered(body, pinned);
            var prepared = new Prepared("ish_ffi_workflow_graph_run_completion", Codec.Encode(body), graph.Nodes(), fallback.AsRoute(), 0);
            return Host.ToJson(Codec.Decode<WorkflowGraphRunResponse>(Core.RunEntryCall(prepared, cancel, false)));
        }
    }
}

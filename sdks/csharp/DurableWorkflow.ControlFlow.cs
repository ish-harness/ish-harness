using System.Text.Json;

namespace Ish.Harness;

public sealed partial class DurableWorkflow
{
    private string? _entry;
    private readonly List<Dictionary<string, object?>> _workflowNodes = [];
    private readonly Dictionary<string, List<string>> _workflowEdges = new(StringComparer.Ordinal);
    private readonly Dictionary<string, List<string>> _workflowParallel = new(StringComparer.Ordinal);
    private readonly Dictionary<string, object?> _workflowConditional = new(StringComparer.Ordinal);
    private readonly Dictionary<string, string> _workflowReducers = new(StringComparer.Ordinal);
    private readonly Dictionary<string, Func<JsonElement, object?>> _workflowHandlers = new(StringComparer.Ordinal);
    private int? _workflowMaxSteps;
    private bool? _workflowCompensate;

    public DurableWorkflow Entry(string stepId) { _entry = stepId; return this; }

    public DurableWorkflow AddStep(string id, string handler, JsonElement? options = null) =>
        AddWorkflowStep(id, handler, options, null);
    public DurableWorkflow AddNode(string id, string handler) => AddStep(id, handler);
    public DurableWorkflow AddNode(string id, string handler, JsonElement options) => AddStep(id, handler, options);

    public DurableWorkflow AddStep(string id, Func<JsonElement, object?> handler, JsonElement? options = null) =>
        AddWorkflowStep(id, id, options, handler);

    private DurableWorkflow AddWorkflowStep(string id, string handler, JsonElement? options, Func<JsonElement, object?>? callback)
    {
        var node = new Dictionary<string, object?> { ["id"] = id, ["kind"] = "step", ["handler"] = handler };
        if (options is { ValueKind: JsonValueKind.Object } value)
            foreach (var property in value.EnumerateObject()) node[property.Name] = property.Value.Clone();
        _workflowNodes.Add(node);
        if (callback is not null) _workflowHandlers[handler] = callback;
        return this;
    }
    public DurableWorkflow AddNodeWithOptions(string id, string handler, JsonElement options) => AddStep(id, handler, options);

    public DurableWorkflow AddJoinStep(string id, string handler) =>
        AddStep(id, handler, JsonSerializer.SerializeToElement(new { join = true }, IshClient.JsonDefaults.Options));
    public DurableWorkflow AddJoinStep(string id, Func<JsonElement, object?> handler, JsonElement? options = null)
    {
        var merged = new Dictionary<string, object?> { ["join"] = true };
        if (options is { ValueKind: JsonValueKind.Object } value)
            foreach (var property in value.EnumerateObject()) merged[property.Name] = property.Value.Clone();
        return AddWorkflowStep(id, id, JsonSerializer.SerializeToElement(merged, IshClient.JsonDefaults.Options), handler);
    }
    public DurableWorkflow AddJoinNode(string id, string handler) => AddJoinStep(id, handler);

    public DurableWorkflow AddMapStep(string id, string handler, string itemsPath, string outputKey, int? maxConcurrency = null) =>
        AddMapStep(id, handler, itemsPath, outputKey, maxConcurrency, null);

    public DurableWorkflow AddMapStep(string id, string handler, string itemsPath, string outputKey, int? maxConcurrency, JsonElement? options)
    {
        var node = new Dictionary<string, object?> { ["id"] = id, ["kind"] = "map_fan_out", ["handler"] = handler,
            ["items_path"] = itemsPath, ["output_key"] = outputKey };
        if (maxConcurrency.HasValue) node["max_concurrency"] = maxConcurrency.Value;
        if (options is { ValueKind: JsonValueKind.Object } value)
            foreach (var property in value.EnumerateObject()) node[property.Name] = property.Value.Clone();
        _workflowNodes.Add(node);
        return this;
    }
    public DurableWorkflow AddMapStep(string id, Func<JsonElement, object?> handler, string itemsPath, string outputKey, int? maxConcurrency = null) =>
        AddMapStep(id, handler, itemsPath, outputKey, maxConcurrency, null);

    public DurableWorkflow AddMapStep(string id, Func<JsonElement, object?> handler, string itemsPath, string outputKey, int? maxConcurrency, JsonElement? options)
    {
        var node = new Dictionary<string, object?> { ["id"] = id, ["kind"] = "map_fan_out", ["handler"] = id,
            ["items_path"] = itemsPath, ["output_key"] = outputKey };
        if (maxConcurrency.HasValue) node["max_concurrency"] = maxConcurrency.Value;
        if (options is { ValueKind: JsonValueKind.Object } value)
            foreach (var property in value.EnumerateObject()) node[property.Name] = property.Value.Clone();
        _workflowNodes.Add(node);
        _workflowHandlers[id] = handler;
        return this;
    }
    public DurableWorkflow AddMapNode(string id, string handler, string itemsPath, string outputKey, int? maxConcurrency = null) =>
        AddMapStep(id, handler, itemsPath, outputKey, maxConcurrency);

    public DurableWorkflow AddEdge(string from, string to)
    {
        if (!_workflowEdges.TryGetValue(from, out var targets)) _workflowEdges[from] = targets = [];
        targets.Add(to); return this;
    }
    public DurableWorkflow AddParallel(string from, params string[] targets) { _workflowParallel[from] = [.. targets]; return this; }
    public DurableWorkflow AddParallelEdges(string from, params string[] targets) => AddParallel(from, targets);
    public DurableWorkflow AddConditional(string from, JsonElement branches, string defaultTo)
    { _workflowConditional[from] = new { branches, @default = defaultTo }; return this; }
    public DurableWorkflow AddConditionalEdges(string from, JsonElement branches, string defaultTo) => AddConditional(from, branches, defaultTo);
    public DurableWorkflow SetReducer(string field, string reducer) { _workflowReducers[field] = reducer; return this; }
    public DurableWorkflow MaxSteps(int value) { _workflowMaxSteps = value; return this; }
    public DurableWorkflow WithMaxSteps(int value) => MaxSteps(value);
    public DurableWorkflow CompensateOnFailure(bool? enabled = null) { _workflowCompensate = enabled; return this; }

    private Dictionary<string, object?> WorkflowSpec()
    {
        var spec = new Dictionary<string, object?> { ["entry"] = _entry, ["nodes"] = _workflowNodes,
            ["edges"] = _workflowEdges, ["parallel_edges"] = _workflowParallel,
            ["conditional_edges"] = _workflowConditional, ["reducers"] = _workflowReducers };
        if (_workflowMaxSteps is not null) spec["max_steps"] = _workflowMaxSteps;
        if (_workflowCompensate.HasValue) spec["compensate_on_failure"] = _workflowCompensate.Value;
        return spec;
    }

    public JsonElement Validate() { return _client.Call("workflow.graph.validate", new { graph = WorkflowSpec() }); }

    public JsonElement Run(JsonElement initialState, Func<string, JsonElement, object?>? handler = null)
    {
        var graphJson = JsonSerializer.Serialize(WorkflowSpec(), IshClient.JsonDefaults.Options);
        return _client.RunWorkflowGraph(graphJson, _workflowId, initialState.GetRawText(), _persistenceHandle, (name, input) =>
        {
            if (_workflowHandlers.TryGetValue(name, out var registered)) return JsonSerializer.Serialize(registered(input), IshClient.JsonDefaults.Options);
            if (handler is not null) return JsonSerializer.Serialize(handler(name, input), IshClient.JsonDefaults.Options);
            throw new InvalidOperationException($"No callback registered for workflow step '{name}'");
        });
    }
}

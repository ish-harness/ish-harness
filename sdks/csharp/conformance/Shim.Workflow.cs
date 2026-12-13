// TEST-HARNESS GLUE, not SDK code (see Shim.cs). DurableWorkflow gives the runner the one object it was written against
// over three generated pieces: the WorkflowGraphBuilder, the typed graph / callback-step entry points
// (WorkflowGraphRunHandlers, WorkflowCallbackStepRunHandlerAsync) and the typed workflow.approve / workflow.reject /
// persistence.workflow_steps operations. Rust runs the graph and the durable step, claims, retries and approvals;
// this class only builds the typed requests and hands the host step functions to the generated callback entry points.

using System.Text.Json;
using Ish.Harness;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

public sealed record HostDurableStepOptions(int? Position = null, string? StepKey = null, bool? RequiresApproval = null,
    int? Retries = null, double? BackoffSeconds = null, double? BackoffFactor = null);

public sealed class DurableWorkflow : IDisposable
{
    private readonly Gen.IshClient _g;
    private readonly string _id;
    private readonly string _handle;
    private readonly Gen.PersistenceStore? _owned;
    private readonly WorkflowGraphBuilder _graph = new();

    /// <summary>A workflow on its own persistence (Rust picks the mode for an omitted path).</summary>
    public DurableWorkflow(IshClient client, string workflowId)
    {
        _g = client.G;
        _id = workflowId;
        _handle = (_owned = new Gen.PersistenceStore(client.G)).Handle;
    }

    public DurableWorkflow(IshClient client, string workflowId, PersistenceStore store)
    {
        _g = client.G;
        _id = workflowId;
        _handle = store.Handle;
    }

    public DurableWorkflow Entry(string id) { _graph.Entry(id); return this; }
    public DurableWorkflow MaxSteps(int value) { _graph.MaxSteps(value); return this; }
    public DurableWorkflow AddEdge(string from, string to) { _graph.AddEdge(from, to); return this; }
    public DurableWorkflow AddParallelEdges(string from, params string[] to) { _graph.AddParallelEdge(from, to); return this; }
    public DurableWorkflow SetReducer(string field, string reducer) { _graph.SetReducer(field, J.En<StateReducer>(reducer)!.Value); return this; }

    public DurableWorkflow AddNode(string id, string handler, JsonElement? options = null)
    {
        var node = options is { ValueKind: JsonValueKind.Object } extra ? J.Dict(extra) : new Dictionary<string, object?>();
        node["id"] = id;
        node["handler"] = handler;
        _graph.AddNode(J.Req<GraphNode>(node));
        return this;
    }

    public DurableWorkflow AddJoinNode(string id, string handler) =>
        AddNode(id, handler, J.Value(new { join = true }));

    public DurableWorkflow AddMapNode(string id, string handler, string itemsPath, string outputKey, int? maxConcurrency = null)
    {
        _graph.AddNode(new GraphNode { Id = id, Kind = GraphNodeKind.MapFanOut, Handler = handler, ItemsPath = itemsPath, OutputKey = outputKey, MaxConcurrency = maxConcurrency });
        return this;
    }

    public DurableWorkflow AddConditionalEdges(string from, JsonElement branches, string defaultTo)
    {
        _graph.SetConditionalEdge(from, J.Req<ConditionalEdges>(new { branches, @default = defaultTo }));
        return this;
    }

    public JsonElement Run(JsonElement initialState, Func<string, JsonElement, object?> step) =>
        J.El(_g.WorkflowGraphRunHandlers(new WorkflowGraphRunRequest
        {
            Handle = _handle, WorkflowId = _id, Graph = _graph.Build(), InitialState = J.Dict(initialState),
        }, null, (name, input) => step(name, input)));

    public async Task<JsonElement> RunHostStepAsync(string stepName, JsonElement input,
        Func<JsonElement, CancellationToken, Task<JsonElement>> execute, HostDurableStepOptions? options = null,
        CancellationToken cancellationToken = default)
    {
        var request = J.Req<WorkflowCallbackStepRunRequest>(new
        {
            handle = _handle, workflow_id = _id, step_name = stepName, input,
            step_key = options?.StepKey, position = options?.Position, requires_approval = options?.RequiresApproval,
            retries = options?.Retries, backoff_seconds = options?.BackoffSeconds, backoff_factor = options?.BackoffFactor,
        });
        return J.El(await _g.WorkflowCallbackStepRunHandlerAsync(request,
            async (callbackInput, token) => (object?)await execute(callbackInput, token).ConfigureAwait(false), cancellationToken).ConfigureAwait(false));
    }

    public void Approve(string snapshotId) => _g.WorkflowApprove(new WorkflowApproveRequest { Handle = _handle, SnapshotId = snapshotId });
    public void Reject(string snapshotId, string? feedback = null) =>
        _g.WorkflowReject(new WorkflowRejectRequest { Handle = _handle, SnapshotId = snapshotId, Feedback = feedback });

    public IReadOnlyList<JsonElement> Steps() =>
        J.El(_g.PersistenceWorkflowSteps(new PersistenceWorkflowStepsRequest { Handle = _handle, WorkflowId = _id })).GetProperty("steps")
            .EnumerateArray().Select(item => item.Clone()).ToArray();

    public void Dispose() => _owned?.Dispose();
}

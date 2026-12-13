using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>The 0.1.2 classes restored as generated facades (sdks/c/abi/facades.json): DurableWorkflow, RunnerCheckpointStore,
/// ProgressiveContext, BoundedMailbox, ContextOffloader, PromptCache and RemoteAgent, and graph-run cancellation.</summary>
public static class RestoredFacadeTests
{
    private const string Cancelled = "workflow graph cancelled";

    private static Dictionary<string, object?> State() => new() { ["count"] = 0 };

    [Test]
    public static void DurableWorkflowRunsBlockingAndAsyncSteps()
    {
        using var client = new IshClient();
        var seen = new List<string>();
        using var workflow = new DurableWorkflow(client, "cs-durable-graph")
            .Entry("a")
            .AddStep("a", input => new Dictionary<string, object?> { ["a"] = input.GetProperty("count").GetInt32() + 1 })
            .AddStep("b", (input, token) => { seen.Add("b"); return ValueTask.FromResult<object?>(new Dictionary<string, object?> { ["b"] = true }); })
            .AddEdge("a", "b").AddEdge("b", "END")
            .SetReducer("a", StateReducer.Replace)
            .MaxSteps(10);
        Check.That(workflow.Validate().Valid, "Validate goes through workflow.graph.validate");
        Check.Equal(2, workflow.Graph.Nodes!.Count, "Graph exposes the built graph");
        var result = workflow.Run(State());
        Check.Equal(WorkflowGraphRunResponseStatus.Completed, result.Status, "status");
        var state = (JsonElement)result.State!;
        Check.Equal(1, state.GetProperty("a").GetInt32(), "inline callback output merged");
        Check.That(state.GetProperty("b").GetBoolean(), "asynchronous callback output merged");
        Check.Equal("b", string.Join(",", seen), "the asynchronous callback ran once");
        Check.Equal("cs-durable-graph", workflow.WorkflowId, "WorkflowId");
    }

    [Test]
    public static async Task DurableWorkflowBuilderVariants()
    {
        using var client = new IshClient();
        using var workflow = new DurableWorkflow(client, "cs-durable-builder")
            .Entry("start")
            .AddStep("start", async (input, token) => { await Task.Yield(); return new Dictionary<string, object?> { ["items"] = new[] { 1, 2, 3 } }; })
            .AddMapStep("each", input => input.GetProperty("item").GetInt32() * 2, "items", "doubled", 2)
            .AddJoinStep("join", input => new Dictionary<string, object?> { ["joined"] = true })
            .AddParallel("start", "each")
            .AddEdge("each", "join").AddEdge("join", "END")
            .CompensateOnFailure(false)
            .MaxSteps(20);
        var graph = workflow.Graph;
        Check.That(graph.Nodes!.Single(n => n.Id == "join").Join == true, "AddJoinStep marks the node as a join");
        var map = graph.Nodes!.Single(n => n.Id == "each");
        Check.Equal(GraphNodeKind.MapFanOut, map.Kind, "AddMapStep kind");
        Check.Equal("items", map.ItemsPath, "items path");
        Check.Equal(2L, map.MaxConcurrency, "max concurrency");
        Check.Equal(20L, graph.MaxSteps, "MaxSteps");
        var result = await workflow.RunAsync(State());
        var state = (JsonElement)result.State!;
        Check.Equal("[2,4,6]", state.GetProperty("doubled").GetRawText(), "map step results");
        Check.That(state.GetProperty("joined").GetBoolean(), "join step ran");

        var conditional = new DurableWorkflow(client, "cs-durable-cond")
            .Entry("a").AddStep("a", _ => null, new WorkflowStepOptions { OutputKey = "out" }).AddJoinStep("j", _ => null).AddMapStep("m", _ => null, "xs", "ys")
            .AddConditional("a", [new ConditionalBranch { When = Condition.Eq("out", 1), To = "j" }], "END").AddParallel("j", "m");
        using (conditional)
        {
            Check.Equal("j", conditional.Graph.ConditionalEdges!["a"].Branches[0].To, "AddConditionalEdges");
            Check.Equal("out", conditional.Graph.Nodes![0].OutputKey, "AddNodeWithOptions configure");
            Check.Equal("m", conditional.Graph.ParallelEdges!["j"][0], "AddParallel");
        }
    }

    [Test]
    public static void DurableWorkflowStepOperations()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        using var workflow = new DurableWorkflow(client, "cs-durable-ops", store);
        Check.Equal(store.Handle, workflow.Handle, "the borrowed handle");
        var key = workflow.StepKey(new WorkflowStepKeyRequest { StepName = "charge", Position = 0, Input = new { amount = 3 } });
        Check.That(key.Length > 0, "StepKey");
        var decision = workflow.DecideStep(new WorkflowStepDecisionRequest { Input = new { amount = 3 } });
        Check.That(decision.Decision != default, "DecideStep");
        Check.Equal(3L, workflow.RetryPolicy(new WorkflowRetryPolicyRequest { Retries = 2 }).MaxAttempts, "RetryPolicy");

        var step = workflow.RunHostStep(new WorkflowCallbackStepRunRequest { StepName = "charge", StepKey = key, Input = new { amount = 3 } },
            input => new { charged = input.GetProperty("amount").GetInt32() });
        Check.Equal("completed", step.Status, "RunHostStep status");
        var steps = workflow.Steps();
        Check.That(steps.Count == 1, $"Steps lists the workflow's step ({steps.Count})");
        Check.That(workflow.ExecutionClaims() is not null, "ExecutionClaims");

        var asyncStep = workflow.RunHostStepAsync(new WorkflowCallbackStepRunRequest { StepName = "ship", StepKey = "ship-1" },
            async (_, token) => { await Task.Yield(); return new { shipped = true }; }).GetAwaiter().GetResult();
        Check.Equal("completed", asyncStep.Status, "RunHostStepAsync status");

        var run = workflow.RunStep(new WorkflowRunStepRequest
        {
            StepName = "cache", StepKey = "cache-1", Operation = "model.cacheable_text", Input = new { content = "hello" },
        });
        Check.Equal("completed", run.Status, $"RunStep runs an operation durably ({run.Error})");

        var gated = workflow.RunHostStep(new WorkflowCallbackStepRunRequest { StepName = "gated", StepKey = "gated-1", RequiresApproval = true },
            _ => throw new InvalidOperationException("must not run before approval"));
        Check.That(gated.SnapshotId is not null, $"a gated step pauses with a snapshot ({gated.Status})");
        workflow.Approve(new WorkflowApproveRequest { SnapshotId = gated.SnapshotId! });
        var other = workflow.RunHostStep(new WorkflowCallbackStepRunRequest { StepName = "gated2", StepKey = "gated-2", RequiresApproval = true }, _ => 1);
        workflow.Reject(new WorkflowRejectRequest { SnapshotId = other.SnapshotId!, Feedback = "no" });

        Check.Throws<IshException>(() => workflow.RunHostStep(new WorkflowCallbackStepRunRequest { StepName = "flaky", StepKey = "flaky-1" },
            (Func<JsonElement, object?>)(_ => throw new InvalidOperationException("boom"))), "a failing host step");
        Check.That(workflow.ExecutionClaims().Any(claim => claim.StepKey == "flaky-1"), "the failed step leaves an execution claim");
        var claim = workflow.ReconcileClaim(new WorkflowReconcileClaimRequest
        {
            StepName = "flaky", StepKey = "flaky-1", Resolution = WorkflowReconcileClaimRequestResolution.Retry, ProcessStopped = true, SafeToRetry = true,
        });
        Check.That(claim.Resolved, "ReconcileClaim fills the workflow id and resolves the claim");
    }

    [Test]
    public static void DurableWorkflowDisposesOnlyAnOwnedHandle()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        new DurableWorkflow(client, "borrowed", store).Dispose();
        Check.That(store.ListWorkflows() is not null, "a borrowed handle stays open");
        var owned = new DurableWorkflow(client, "owned", new PersistenceCreateRequest());
        var handle = owned.Handle;
        owned.Dispose();
        owned.Dispose();
        Check.Throws<IshException>(() => PersistenceStore.FromHandle(client, handle).Flush(), "an owned handle is released");
        var wrapped = DurableWorkflow.FromHandle(client, client.PersistenceCreate(new PersistenceCreateRequest()).Handle!, "wrapped");
        wrapped.Dispose();
        Check.Throws<IshException>(() => PersistenceStore.FromHandle(client, wrapped.Handle).Flush(), "FromHandle owns the handle");
    }

    [Test]
    public static void DurableWorkflowPendingApprovalReturnsOrThrows()
    {
        using var client = new IshClient();
        using var workflow = new DurableWorkflow(client, "cs-durable-approval")
            .Entry("gate").AddStep("gate", _ => 1, new WorkflowStepOptions { RequiresApproval = true }).AddEdge("gate", "END");
        var paused = workflow.Run(State());
        Check.Equal(WorkflowGraphRunResponseStatus.PendingApproval, paused.Status, "Run returns pending_approval by default");
        Check.That(paused.Approval is not null, "the response carries Rust's approval request");

        using var raising = new DurableWorkflow(client, "cs-durable-approval-2").RaiseOnPendingApproval(true)
            .Entry("gate").AddStep("gate", _ => 1, new WorkflowStepOptions { RequiresApproval = true }).AddEdge("gate", "END");
        var error = Check.Throws<ApprovalRequiredException>(() => raising.Run(State()), "RaiseOnPendingApproval");
        Check.Equal("Workflow step 'gate' requires manual approval.", error.Reason, "reason is Rust's");
        Check.Equal("Approval required: " + error.Reason, error.Message, "message is Rust's approval text");
        Check.That(error.SnapshotId is { Length: > 0 }, "snapshot id");
        Check.That(error.Action is { ValueKind: JsonValueKind.Object } action && action.TryGetProperty("name", out _), $"action ({error.Action})");
        Check.Equal("gate", error.StepName, "the workflow step is in the details");
    }

    [Test]
    public static async Task GraphRunHandlersCancelledDuringStepOneNeverRunsStepTwo()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var graph = new WorkflowGraphBuilder().Entry("a").AddStep("a", "a").AddStep("b", "b").AddEdge("a", "b").AddEdge("b", "END").Build();
        var request = new WorkflowGraphRunRequest { Handle = store.Handle, WorkflowId = "cs-cancel-graph", Graph = graph, InitialState = State() };
        var ran = new List<string>();
        using var source = new CancellationTokenSource();
        var error = await Check.ThrowsAsync<Exception>(() => client.WorkflowGraphRunHandlersAsync(request, new Dictionary<string, AsyncStepHandler>
        {
            ["a"] = (_, _, _) => { ran.Add("a"); source.Cancel(); return ValueTask.FromResult<object?>(new { a = 1 }); },
            ["b"] = (_, _, _) => { ran.Add("b"); return ValueTask.FromResult<object?>(new { b = 1 }); },
        }, null, source.Token), "async handlers");
        Check.Equal("a", string.Join(",", ran), "step b never runs");
        Check.That(error.Message.Contains(Cancelled), $"Rust's cancellation error: {error.GetType().Name}: {error.Message}");

        ran.Clear();
        using var sync = new CancellationTokenSource();
        var syncError = await Check.ThrowsAsync<Exception>(() => client.WorkflowGraphRunHandlersAsync(request with { WorkflowId = "cs-cancel-graph-2" },
            new Dictionary<string, StepHandler>
            {
                ["a"] = (_, _) => { ran.Add("a"); sync.Cancel(); return new { a = 1 }; },
                ["b"] = (_, _) => { ran.Add("b"); return new { b = 1 }; },
            }, null, sync.Token), "sync handlers");
        Check.Equal("a", string.Join(",", ran), "step b never runs (sync handlers)");
        Check.That(syncError.Message.Contains(Cancelled), $"Rust's cancellation error: {syncError.GetType().Name}: {syncError.Message}");
    }

    [Test]
    public static async Task DurableWorkflowRunAsyncCancelledDuringStepOneNeverRunsStepTwo()
    {
        using var client = new IshClient();
        var ran = new List<string>();
        using var source = new CancellationTokenSource();
        using var workflow = new DurableWorkflow(client, "cs-durable-cancel")
            .Entry("a")
            .AddStep("a", _ => { ran.Add("a"); source.Cancel(); return new { a = 1 }; })
            .AddStep("b", _ => { ran.Add("b"); return new { b = 1 }; })
            .AddEdge("a", "b").AddEdge("b", "END");
        var error = await Check.ThrowsAsync<Exception>(() => workflow.RunAsync(State(), source.Token), "RunAsync");
        Check.Equal("a", string.Join(",", ran), "step b never runs");
        Check.That(error.Message.Contains(Cancelled), $"Rust's cancellation error: {error.GetType().Name}: {error.Message}");
    }

    [Test]
    public static void RunnerCheckpointStoreReadsAndFlushes()
    {
        using var client = new IshClient();
        using var checkpoints = new RunnerCheckpointStore(client);
        Check.That(checkpoints.Get(new RunnerCheckpointGetRequest { RunId = "missing" }) is null, "no checkpoint");
        checkpoints.Flush();
        // A failed model call leaves the checkpoint in flight; Rust reconciles it to ready.
        Check.Throws<Exception>(() => PortSupport.RunMockModel(client, new AgentRequest { PersistenceHandle = checkpoints.Handle, CheckpointRunId = "cs-run" },
            _ => throw new InvalidOperationException("outage")), "the model fails");
        var uncertain = checkpoints.Get(new RunnerCheckpointGetRequest { RunId = "cs-run" })!;
        Check.Equal("model_in_flight", uncertain["status"]?.ToString(), "in-flight checkpoint");
        var state = JsonSerializer.Deserialize<Dictionary<string, object?>>(uncertain["state_json"]!.ToString()!)!;
        var sequence = Convert.ToInt64(uncertain["sequence"]!.ToString()) + 1;
        state["sequence"] = sequence;
        var ready = checkpoints.Reconcile(new RunnerCheckpointReconcileRequest
        {
            RunId = "cs-run", ExpectedRevision = Convert.ToInt64(uncertain["revision"]!.ToString()), Sequence = sequence, State = state,
        });
        Check.Equal("ready", ready!["status"]?.ToString(), "reconciled checkpoint");
        using var store = new PersistenceStore(client);
        using var borrowed = new RunnerCheckpointStore(client, store);
        Check.Equal(store.Handle, borrowed.Handle, "borrowed handle");
    }

    [Test]
    public static void ProgressiveContextReturnsOnlyTheBlackboardTool()
    {
        using var client = new IshClient();
        using var context = new ContextStore(client);
        var progressive = new ProgressiveContext(context, "notes");
        var tools = progressive.GetTools();
        Check.That(tools.Count >= 1, "at least the Blackboard tool");
        Check.That(tools.Count < context.AgentTools().Count, "fewer tools than the full set");
        Check.Equal(tools.Count, progressive.AgentTools(new ContextAgentToolsRequest { AgentName = "agent" }).Count, "AgentTools is GetTools");
        Check.Equal("notes", progressive.DefaultKey, "DefaultKey");
        progressive.Dispose();
        Check.That(context.Has(new ContextHasRequest { Key = "x" }) is false, "a borrowed context stays open");
    }

    [Test]
    public static void BoundedMailboxSendsPopsAndReports()
    {
        using var client = new IshClient();
        using var mailbox = new BoundedMailbox(client, new EventsMailboxCreateRequest { MaxQueueMessages = 4 });
        var sequence = mailbox.Send(new EventsMailboxSendRequest { Topic = "t", Payload = new { n = 1 } });
        Check.That(sequence >= 0, "Send returns the sequence");
        Check.Equal(1L, mailbox.Stats().Len, "Stats");
        Check.That(mailbox.Pop() is not null, "Pop returns the message");
        Check.That(mailbox.Pop() is null, "an empty mailbox pops null");
        Check.That(mailbox.DrainDeliveryGaps().Count == 0, "no delivery gaps");
        var tags = mailbox.StaticTelemetryTags(new EventsMailboxTelemetryTagsRequest { MessageClass = "OrdinaryNotifications", Status = "sent" });
        Check.That(tags.Status.Length > 0 && tags.EventClass.Length > 0, "telemetry tags");
    }

    [Test]
    public static void ContextOffloaderPromptCacheAndRemoteAgent()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        var offloader = new ContextOffloader(client);
        Check.That(offloader.Offload(new ContextOffloadOutputRequest { Output = "short" }) is null, "short output stays inline");
        var big = offloader.Offload(new ContextOffloadOutputRequest { Output = new string('x', 4096), MaxBytes = 16, Directory = dir.Path });
        Check.That(big is { Length: > 0 }, "large output is offloaded");

        var cache = new PromptCache(client);
        Check.Equal("hello", cache.MarkCacheableText(new ModelCacheableTextRequest { Content = "hello" }).Text, "MarkCacheableText");
        Check.Equal("ephemeral", cache.MarkPromptCacheable(new ModelCacheableTextRequest { Content = "x" }).CacheControl.Type, "MarkPromptCacheable");

        var agent = new RemoteAgent(client, "http://127.0.0.1:9", timeout: 0.5);
        Check.Equal("http://127.0.0.1:9", agent.Url, "Url");
        Check.That(agent.ApiKey is null && agent.Timeout == 0.5, "ApiKey and Timeout");
        Check.Throws<IshException>(() => agent.Run(new RemoteAgentRunRequest { Prompt = "hi" }), "Rust reports the unreachable endpoint");
    }
}

using System.Collections.Concurrent;
using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the workflow, durable step, storage connector and persistence assertions of sdks/csharp/tests
/// (Program.cs, OpsCoverageChecks.cs, OpsMutationChecks.cs). The old DurableWorkflow class is replaced by the typed
/// workflow operations and the generated WorkflowGraphBuilder; see sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortWorkflowTests
{
    /// <summary>A host connector in the old MemoryStorageConnector's shape: it stores rows; Rust (scan mode, the only mode)
    /// applies the filters, ordering and limits to what Scan returns.</summary>
    private sealed class QueryConnector : IStorageConnector
    {
        private readonly ConcurrentDictionary<string, JsonElement> _rows = new();
        private int _scans;
        public int Scans => _scans;

        private static string Key(string collection, string key) => collection + "/" + key;

        public JsonElement? Get(string collection, string key) => _rows.TryGetValue(Key(collection, key), out var value) ? value.Clone() : null;

        public void Put(string collection, string key, JsonElement record) => _rows[Key(collection, key)] = record.Clone();

        public bool PutIf(string collection, string key, JsonElement record, ulong? expectedRevision)
        {
            var id = Key(collection, key);
            if (expectedRevision is null) return _rows.TryAdd(id, record.Clone());
            while (_rows.TryGetValue(id, out var current))
            {
                if (!current.TryGetProperty("revision", out var revision) || revision.GetUInt64() != expectedRevision.Value) return false;
                if (_rows.TryUpdate(id, record.Clone(), current)) return true;
            }
            return false;
        }

        public IReadOnlyList<JsonElement> Scan(string collection)
        {
            Interlocked.Increment(ref _scans);
            return _rows.Where(pair => pair.Key.StartsWith(collection + "/", StringComparison.Ordinal)).OrderBy(pair => pair.Key, StringComparer.Ordinal).Select(pair => pair.Value.Clone()).ToArray();
        }

        public bool Delete(string collection, string key) => _rows.TryRemove(Key(collection, key), out _);
    }

    /// <summary>Opens the connector in the old FromConnector("Memory", 32, "Reject") shape. Rust applies the filters,
    /// ordering and limits to the rows the connector scans.</summary>
    private static PersistenceStore OpenConnectorStore(IshClient client, IStorageConnector connector) =>
        client.OpenStorageConnector(new PersistenceOpenConnectorRequest
        {
            Mode = PersistenceOpenConnectorRequestMode.Memory, Capacity = 32, OverflowPolicy = PersistenceOpenConnectorRequestOverflowPolicy.Reject,
        }, connector);

    private static Dictionary<string, object?> Intent(string id, string key, string tool = "charge", string tier = "StableIdempotency", string status = "PendingIntent") => new()
    {
        ["intent_id"] = id, ["step_id"] = "step-1", ["idempotency_key"] = key, ["tool_name"] = tool, ["arguments_json"] = """{"amount":3}""",
        ["capability_tier"] = tier, ["status"] = status, ["created_at"] = 1, ["updated_at"] = 1,
    };

    // Program.cs:33
    [Test]
    public static void PortWorkflowConditionBuildersEmitTheRustShape()
    {
        var json = JsonSerializer.Serialize(Condition.All(Condition.Gte("score", 1), Condition.Not(Condition.Exists("error"))), IshJson.Options);
        Check.Equal("""{"all":[{"op":"gte","path":"score","value":1},{"not":{"op":"exists","path":"error"}}]}""", json, "condition JSON");
    }

    // Program.cs:82
    [Test]
    public static void PortBlankPersistenceHandleIsRejectedByRustForSideEffects()
    {
        using var client = new IshClient();
        ExpectIshError(() => client.Internal<PersistenceSideEffectPrepareResponse>(Ops.PersistenceSideEffectPrepare, new PersistenceSideEffectPrepareRequest { Handle = " ", Intent = Intent("intent", "key", "tool", "Neither") }),
            "Invalid persistence handle", "blank persistence handle");
    }

    // Program.cs:302
    [Test]
    public static void PortHostCallbackStepReplaysAndRustRequiresAStepKey()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var executions = 0;
        Func<JsonElement, object?> execute = value =>
        {
            executions++;
            return executions + value.GetProperty("value").GetInt32();
        };
        var request = new WorkflowCallbackStepRunRequest { Handle = store.Handle, WorkflowId = "csharp-callback-step", StepName = "callback", StepKey = "fixed-callback-step", Input = new { value = 1 } };
        var first = client.WorkflowCallbackStepRunHandler(request, execute);
        var replay = client.WorkflowCallbackStepRunHandler(request, execute);
        Check.That(executions == 1 && El(first.Output).GetInt32() == 2 && El(replay.Output).GetInt32() == 2, "Rust did not replay the persisted callback output");

        // Rust requires a non-empty step_key (0.1.2 behaviour): the typed request without one fails with invalid_argument
        // before any callback runs, and so does the prepare operation for an absent key and a position-only request.
        var calls = 0;
        var keyless = new WorkflowCallbackStepRunRequest { Handle = store.Handle, WorkflowId = "csharp-callback-step", StepName = "no-key", Input = new { value = 1 } };
        var error = Check.Throws<IshException>(() => client.WorkflowCallbackStepRunHandler(keyless, (Func<JsonElement, object?>)(_ => ++calls)), "typed request without a step key");
        Check.That(error.Message.Contains("step_key is required", StringComparison.Ordinal), $"keyless step: unexpected Rust error '{error.Message}'");
        Check.Equal("invalid_argument", error.Code, "missing step key code");
        Check.Equal(0, calls, "a keyless step must not run its callback");
        var untyped = new Dictionary<string, object?> { ["handle"] = store.Handle, ["workflow_id"] = "csharp-callback-step", ["step_name"] = "missing-key", ["input"] = new { value = 1 } };
        ExpectIshError(() => client.Invoke(Ops.WorkflowCallbackStepPrepare, untyped), "step_key is required", "absent step key");
        ExpectIshError(() => client.Invoke(Ops.WorkflowCallbackStepPrepare, new Dictionary<string, object?>(untyped) { ["step_name"] = "position-only", ["position"] = 0 }), "step_key is required", "position without key");
    }

    // Program.cs:401
    [Test]
    public static void PortConnectorPersistenceRoundTripsTracesThroughRustScans()
    {
        using var client = new IshClient();
        var connector = new QueryConnector();
        using var store = OpenConnectorStore(client, connector);
        store.StartTrace(new PersistenceTraceStartRequest { TraceId = "csharp-connector-trace", AgentName = "agent", InputPrompt = "hello", StartTime = 1 });
        Check.Equal(1, store.ListTraces().Count, "traces through the connector");
        _ = store.ListTraces(new PersistenceTraceListRequest { Limit = long.MaxValue });
        Check.That(connector.Scans > 0, "Rust never scanned: the connector was not opened in scan mode");
    }

    // Program.cs:407
    [Test]
    public static void PortSideEffectReplaysCompletedResultThroughRustIntentLog()
    {
        using var client = new IshClient();
        using var store = OpenConnectorStore(client, new QueryConnector());
        var intent = Intent("csharp-transactional-replay", "csharp-key-1");
        var first = client.Internal<PersistenceSideEffectPrepareResponse>(Ops.PersistenceSideEffectPrepare, new PersistenceSideEffectPrepareRequest { Handle = store.Handle, Intent = intent });
        Check.Equal(PersistenceSideEffectPrepareResponseAction.Execute, first.Action, "first prepare");
        client.Internal<PersistenceSideEffectFinishResponse>(Ops.PersistenceSideEffectFinish, new PersistenceSideEffectFinishRequest { Handle = store.Handle, IntentId = "csharp-transactional-replay", ResultJson = """{"receipt":"settled"}""" });
        var replay = client.Internal<PersistenceSideEffectPrepareResponse>(Ops.PersistenceSideEffectPrepare, new PersistenceSideEffectPrepareRequest { Handle = store.Handle, Intent = intent });
        Check.Equal(PersistenceSideEffectPrepareResponseAction.Completed, replay.Action, "replay prepare");
        Check.Equal("settled", JsonDocument.Parse(replay.ResultJson!).RootElement.GetProperty("receipt").GetString(), "replayed result");
    }

    private static (PersistenceStore Store, WorkflowGraphRunRequest Request) GraphRun(IshClient client, string id, WorkflowGraph graph, object state)
    {
        var store = OpenConnectorStore(client, new QueryConnector());
        return (store, new WorkflowGraphRunRequest { Handle = store.Handle, WorkflowId = id, Graph = graph, InitialState = state });
    }

    // Program.cs:431
    [Test]
    public static void PortGraphValidatesAndRunsEchoThroughRust()
    {
        using var client = new IshClient();
        var graph = new WorkflowGraphBuilder().Entry("start").AddStep("start", "echo").AddEdge("start", "END").Build();
        Check.That(client.WorkflowGraphValidate(new WorkflowGraphValidateRequest { Graph = graph }).Valid, "Rust did not validate a well-formed graph");
        var (store, request) = GraphRun(client, "csharp-graph-test", graph, new { value = 42 });
        using (store)
        {
            var result = client.WorkflowGraphRunHandlers(request, new Dictionary<string, StepHandler>
            {
                ["echo"] = (name, input) =>
                {
                    Check.Equal("echo", name, "handler dispatched");
                    return new { value = input.GetProperty("value").GetInt32() };
                },
            });
            Check.Equal(42, El(result.State).GetProperty("value").GetInt32(), "graph state");
        }
    }

    // Program.cs:445
    [Test]
    public static void PortMapNodeOptionsReachRustValidation()
    {
        using var client = new IshClient();
        var graph = new WorkflowGraphBuilder().Entry("map")
            .AddNode(new GraphNode { Id = "map", Kind = GraphNodeKind.MapFanOut, Handler = "map_item", ItemsPath = "items", OutputKey = "mapped", MaxConcurrency = 1, MaxVisits = 0 }).Build();
        ExpectIshError(() => client.WorkflowGraphValidate(new WorkflowGraphValidateRequest { Graph = graph }), "max_visits", "map options");
    }

    // Program.cs:459
    [Test]
    public static void PortPerStepHandlersServeStepAndMapNodes()
    {
        using var client = new IshClient();
        var graph = new WorkflowGraphBuilder().Entry("start")
            .AddStep("start", "start")
            .AddNode(new GraphNode { Id = "map", Kind = GraphNodeKind.MapFanOut, Handler = "map", ItemsPath = "items", OutputKey = "mapped", MaxConcurrency = 2 })
            .AddEdge("start", "map").AddEdge("map", "END").Build();
        var (store, request) = GraphRun(client, "csharp-per-step-callbacks", graph, new { });
        using (store)
        {
            var result = client.WorkflowGraphRunHandlers(request, new Dictionary<string, StepHandler>
            {
                ["start"] = (_, _) => new { items = new[] { "a", "b" } },
                ["map"] = (_, input) => input.GetProperty("item").GetString(),
            });
            Check.Equal(2, El(result.State).GetProperty("mapped").GetArrayLength(), "mapped items");
        }
    }

    // Program.cs:467
    [Test]
    public static void PortJoinNodeRunsAfterParallelBranches()
    {
        using var client = new IshClient();
        var graph = new WorkflowGraphBuilder().Entry("start")
            .AddStep("start", "start").AddStep("left", "left").AddStep("right", "right")
            .AddNode(new GraphNode { Id = "join", Kind = GraphNodeKind.Step, Handler = "join", Join = true })
            .AddParallelEdge("start", "left", "right")
            .AddEdge("left", "join").AddEdge("right", "join").AddEdge("join", "END").Build();
        var (store, request) = GraphRun(client, "csharp-per-step-join", graph, new { });
        using (store)
        {
            var result = client.WorkflowGraphRunHandlers(request, new Dictionary<string, StepHandler>
            {
                ["start"] = (_, _) => new { value = 1 },
                ["left"] = (_, _) => new { left = true },
                ["right"] = (_, _) => new { right = true },
                ["join"] = (_, _) => new { joined = true },
            });
            Check.That(El(result.State).GetProperty("joined").GetBoolean(), "the join step callback did not run");
        }
    }

    // Program.cs:478
    [Test]
    public static void PortFanOutParallelReducersAndConditionalLoop()
    {
        using var client = new IshClient();
        var graph = new WorkflowGraphBuilder().Entry("start")
            .AddStep("start", "noop")
            .AddNode(new GraphNode { Id = "map", Kind = GraphNodeKind.MapFanOut, Handler = "map_item", ItemsPath = "items", OutputKey = "mapped", MaxConcurrency = 2 })
            .AddStep("fork", "noop").AddStep("branch_a", "branch_a").AddStep("branch_b", "branch_b")
            .AddNode(new GraphNode { Id = "join", Kind = GraphNodeKind.Step, Handler = "noop", Join = true })
            .AddNode(new GraphNode { Id = "draft", Kind = GraphNodeKind.Step, Handler = "draft", MaxVisits = 3 })
            .AddStep("verify", "noop")
            .AddEdge("start", "map").AddEdge("map", "fork")
            .AddParallelEdge("fork", "branch_a", "branch_b")
            .AddEdge("branch_a", "join").AddEdge("branch_b", "join").AddEdge("join", "draft").AddEdge("draft", "verify")
            .SetConditionalEdge("verify", new ConditionalEdges
            {
                Branches = [new ConditionalBranch { When = Condition.All(Condition.Lt("score", 0.8), Condition.Gte("score", 0.0)), To = "draft" }],
                Default = "END",
            })
            .SetReducer("ordered", StateReducer.Append).SetReducer("sum", StateReducer.Sum).MaxSteps(24).Build();
        var calls = new ConcurrentBag<string>();
        var active = 0;
        var maxActive = 0;
        StepHandler handler = (name, input) =>
        {
            calls.Add(name);
            switch (name)
            {
                case "map_item":
                    var now = Interlocked.Increment(ref active);
                    int observed;
                    while (now > (observed = Volatile.Read(ref maxActive)) && Interlocked.CompareExchange(ref maxActive, now, observed) != observed) { }
                    try
                    {
                        Thread.Sleep(input.GetProperty("index").GetInt32() == 0 ? 4 : 2);
                        return input.GetProperty("item").Clone();
                    }
                    finally { Interlocked.Decrement(ref active); }
                case "branch_a":
                    Thread.Sleep(2);
                    return new { ordered = new[] { "a" }, sum = 1 };
                case "branch_b":
                    return new { ordered = new[] { "b" }, sum = 2 };
                case "draft":
                    return new { score = input.GetProperty("score").GetDouble() + 0.4 };
                default:
                    return new { };
            }
        };
        var (store, request) = GraphRun(client, "csharp-graph-fanout-loop", graph, new { items = new[] { "first", "second", "third" }, score = 0 });
        using (store)
        {
            var state = El(client.WorkflowGraphRunHandlers(request, null, handler).State);
            var mapped = state.GetProperty("mapped");
            Check.That(mapped[0].GetString() == "first" && mapped[1].GetString() == "second" && mapped[2].GetString() == "third", "map fan-out did not preserve item order");
            var ordered = state.GetProperty("ordered");
            Check.That(ordered[0].GetString() == "a" && ordered[1].GetString() == "b", "parallel branch reducer did not preserve declaration order");
            Check.That(state.GetProperty("sum").GetDouble() == 3 && Math.Abs(state.GetProperty("score").GetDouble() - 0.8) < 1e-9, $"reducers or conditional loop returned incorrect state: {state}");
            Check.That(calls.Count(name => name == "map_item") == 3 && maxActive is >= 1 and <= 2 && calls.Count(name => name == "branch_a") == 1
                && calls.Count(name => name == "branch_b") == 1 && calls.Count(name => name == "draft") == 2, "the graph dispatched an unexpected callback count");
        }
    }

    // OpsCoverageChecks.cs:99
    [Test]
    public static void PortOpsPersistenceIntentsApprovalResumeAndWorkflowSteps()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using var store = new PersistenceStore(client, new PersistenceCreateRequest { Path = Path.Combine(dir.Path, "persist.db"), Mode = PersistenceCreateRequestMode.DiskSync });
        var sequence = store.SaveIntent(new PersistenceIntentSaveRequest { Intent = JsonSerializer.Deserialize<SideEffectIntent>(Raw(Intent("intent-1", "key-1", "send_email", "Neither")), IshJson.Options)! });
        store.AwaitDurableAck(new PersistenceAwaitDurableAckRequest { Seq = sequence, TimeoutMs = 5000 });
        Check.That(store.GetRingBufferStats().DurableSeq >= sequence, "Rust did not report the intent as durable");
        var byId = store.GetIntent(new PersistenceIntentGetRequest { IntentId = "intent-1" });
        Check.That(byId?.IdempotencyKey == "key-1" && byId.Status == PersistenceIntentGetResponseIntentStatus.PendingIntent, "Rust did not return the saved intent");
        Check.Equal("intent-1", store.GetIntentByIdempotencyKey(new PersistenceIntentGetByKeyRequest { IdempotencyKey = "key-1" })?.IntentId, "intent by idempotency key");
        Check.That(store.GetIntent(new PersistenceIntentGetRequest { IntentId = "missing" }) is null
            && store.GetIntentByIdempotencyKey(new PersistenceIntentGetByKeyRequest { IdempotencyKey = "missing" }) is null, "Rust returned an intent for an unknown id or key");
        Check.That(!store.ReconcileResume(new PersistenceSnapshotReconcileResumeRequest { SnapshotId = "no-such-snapshot", Resolution = PersistenceSnapshotReconcileResumeRequestResolution.Retry, ProcessStopped = true }),
            "Rust reconciled a snapshot that does not exist");

        store.SaveSnapshot(new PersistenceSnapshotSaveRequest
        {
            SnapshotId = "approval-1",
            Payload = J("""{"snapshot_id":"approval-1","status":"pending_approval","history":[],"pending_actions":[{"id":"call-1","name":"tool","arguments":{}}]}"""),
        });
        var inspected = client.ApprovalResumeInspect(new ApprovalResumeInspectRequest { Handle = store.Handle, SnapshotId = "approval-1" });
        Check.That(El(inspected.Snapshot).GetProperty("status").GetString() == "pending_approval" && !inspected.Blocked, "Rust did not inspect the approval snapshot");
        ExpectIshError(() => client.ApprovalResumeInspect(new ApprovalResumeInspectRequest { Handle = store.Handle, SnapshotId = "absent" }), "not found", "inspect of a missing snapshot");
        var begun = client.ApprovalResumeBegin(new ApprovalResumeBeginRequest { Handle = store.Handle, SnapshotId = "approval-1", ExpectedRevision = 1, Approved = true });
        Check.Equal(1, El(begun.Plan).GetProperty("actions").GetArrayLength(), "planned actions");
        Check.That(!client.ApprovalResumeFinish(new ApprovalResumeFinishRequest { Handle = store.Handle, SnapshotId = "approval-1", ClaimToken = "wrong-token" }).Finished, "Rust finished a resume with the wrong claim token");
        Check.That(client.ApprovalResumeFinish(new ApprovalResumeFinishRequest { Handle = store.Handle, SnapshotId = "approval-1", ClaimToken = begun.ClaimToken }).Finished, "Rust did not finish the resume with the matching claim token");

        var step = client.WorkflowRunStep(new WorkflowRunStepRequest { Handle = store.Handle, WorkflowId = "wf-coverage", StepName = "digest", Operation = "crypto.sha256", Input = new { text = "abc" } });
        Check.Equal("completed", step.Status, "durable step status");
        Check.Equal("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", El(step.Output).GetProperty("sha256").GetString(), "durable step output");
        ExpectIshError(() => client.WorkflowReconcileClaim(new WorkflowReconcileClaimRequest
        {
            Handle = store.Handle, WorkflowId = "wf-coverage", StepName = "digest", StepKey = "no-key", Resolution = WorkflowReconcileClaimRequestResolution.Completed, Output = new { }, ProcessStopped = true,
        }), "claim does not exist", "reconcile of an absent claim");
        ExpectIshError(() => client.WorkflowRunStep(new WorkflowRunStepRequest { Handle = store.Handle, WorkflowId = "wf-coverage", StepName = "loop", Operation = "agent.run", Input = new { } }), "recursively", "recursive workflow step");
    }

    // OpsMutationChecks.cs:131
    [Test]
    public static void PortOpsPersistenceExactValuesForIntentsSnapshotsTracesAndSteps()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var saved = store.SaveIntent(new PersistenceIntentSaveRequest { Intent = JsonSerializer.Deserialize<SideEffectIntent>(Raw(Intent("i1", "k1", "tool", "Neither")), IshJson.Options)! });
        var updated = store.UpdateIntentStatus(new PersistenceIntentUpdateRequest { IntentId = "i1", Status = PersistenceIntentUpdateRequestStatus.Completed, ResultJson = """{"ok":true}""" });
        Check.Equal(saved + 1, updated, "intent update sequence follows the save sequence");

        store.SaveSessionMessage(new PersistenceSessionSaveMessageRequest { SessionId = "sess", Role = "user", Content = "hi" });
        Check.Equal(1, store.GetSessionMessages(new PersistenceSessionGetMessagesRequest { SessionId = "sess" }).Count, "saved session messages");

        store.SaveSnapshot(new PersistenceSnapshotSaveRequest { SnapshotId = "snap", Payload = J("""{"v":1}""") });
        Check.Equal(1L, store.GetSnapshot(new PersistenceSnapshotGetRequest { SnapshotId = "snap" })?.Revision, "saved snapshot revision");
        Check.That(store.ClaimResume(new PersistenceSnapshotClaimResumeRequest { SnapshotId = "snap", ExpectedRevision = 1, ClaimToken = "tok" }), "Rust did not grant the resume claim");
        Check.That(!store.ClaimResume(new PersistenceSnapshotClaimResumeRequest { SnapshotId = "snap", ExpectedRevision = 1, ClaimToken = "other" }), "Rust granted a second resume claim");
        var claimed = store.SaveSnapshotClaimed(new PersistenceSnapshotSaveClaimedRequest { SnapshotId = "snap", ExpectedRevision = 1, ClaimToken = "tok", Payload = J("""{"v":2}""") });
        Check.That(claimed.Saved, "Rust did not save the claimed snapshot");
        Check.Equal(2L, claimed.Revision, "claimed snapshot revision");
        Check.That(!store.FinishResume(new PersistenceSnapshotFinishResumeRequest { SnapshotId = "snap", ClaimToken = "wrong", Status = PersistenceSnapshotFinishResumeRequestStatus.Completed }), "Rust finished a resume with the wrong token");
        Check.That(store.FinishResume(new PersistenceSnapshotFinishResumeRequest { SnapshotId = "snap", ClaimToken = "tok", Status = PersistenceSnapshotFinishResumeRequestStatus.Completed }), "Rust did not finish the resume");

        store.StartTrace(new PersistenceTraceStartRequest { TraceId = "tr1", AgentName = "agent", InputPrompt = "prompt" });
        store.LogSpan(new PersistenceSpanLogRequest { SpanId = "sp1", TraceId = "tr1", Name = "span", EntityType = "tool" });
        store.FinishTrace(new PersistenceTraceFinishRequest { TraceId = "tr1", Status = "completed" });
        Check.Equal(1, store.ListTraces().Count, "trace count");
        Check.Equal(1, store.ListSpans(new PersistenceSpanListRequest { TraceId = "tr1" }).Count, "span count");

        Check.Equal("wf1-step-a", store.SaveStep(new PersistenceStepSaveRequest { WorkflowId = "wf1", StepName = "stepA", SnapshotId = "wf1-step-a", StepKey = "key-a", Status = "completed" }), "saved step snapshot id");
        var workflows = store.ListWorkflows();
        Check.Equal(1, workflows.Count, "workflow count");
        Check.Equal("wf1", workflows[0].WorkflowId, "workflow id");

        Check.Equal("s#3:015abd7f5cc57a2d", client.WorkflowStepKey(new WorkflowStepKeyRequest { StepName = "s", Position = 3, Input = new { a = 1 } }).StepKey, "workflow step key");
        store.SaveStep(new PersistenceStepSaveRequest { WorkflowId = "wf-approve", StepName = "gate", SnapshotId = "gate-1", StepKey = "gk1", Status = "pending_approval" });
        store.SaveStep(new PersistenceStepSaveRequest { WorkflowId = "wf-approve", StepName = "gate2", SnapshotId = "gate-2", StepKey = "gk2", Status = "pending_approval" });
        client.WorkflowApprove(new WorkflowApproveRequest { Handle = store.Handle, SnapshotId = "gate-1" });
        client.WorkflowReject(new WorkflowRejectRequest { Handle = store.Handle, SnapshotId = "gate-2", Feedback = "no" });
        Check.Equal("approved", store.GetStep(new PersistenceStepGetRequest { SnapshotId = "gate-1" })?.Status, "approved step status");
        Check.Equal("rejected", store.GetStep(new PersistenceStepGetRequest { SnapshotId = "gate-2" })?.Status, "rejected step status");
    }
}

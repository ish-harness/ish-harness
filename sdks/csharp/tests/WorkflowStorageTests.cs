using System.Collections.Concurrent;
using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>The generated workflow graph builder, Condition constructors, step dispatch and storage connector.</summary>
public static class WorkflowStorageTests
{
    private sealed class MemoryConnector : IStorageConnector, IWorkflowStepStore
    {
        public readonly ConcurrentDictionary<string, JsonElement> Rows = new();
        public int Scans;

        public JsonElement? Get(string collection, string key) => Rows.TryGetValue($"{collection}/{key}", out var row) ? row : null;

        public void Put(string collection, string key, JsonElement record) => Rows[$"{collection}/{key}"] = record;

        public bool PutIf(string collection, string key, JsonElement record, ulong? expectedRevision)
        {
            lock (Rows)
            {
                var current = Rows.TryGetValue($"{collection}/{key}", out var row) && row.TryGetProperty("revision", out var revision) ? revision.GetUInt64() : (ulong?)null;
                if (current != expectedRevision) return false;
                Rows[$"{collection}/{key}"] = record;
                return true;
            }
        }

        public IReadOnlyList<JsonElement> Scan(string collection)
        {
            Interlocked.Increment(ref Scans);
            return Rows.Where(pair => pair.Key.StartsWith(collection + "/", StringComparison.Ordinal)).Select(pair => pair.Value).ToArray();
        }

        public bool Delete(string collection, string key) => Rows.TryRemove($"{collection}/{key}", out _);

        public JsonElement? GetStepResult(JsonElement arguments) => Rows.TryGetValue(StepKey(arguments), out var row) ? row : null;

        public bool ClaimWorkflowStep(JsonElement arguments) => Rows.TryAdd(StepKey(arguments), Row(arguments, "running"));

        public void SaveStepResult(JsonElement arguments) => Rows[StepKey(arguments)] = Row(arguments, arguments.GetProperty("status").GetString()!);

        private static JsonElement Row(JsonElement arguments, string status) => JsonSerializer.SerializeToElement(new Dictionary<string, object?>
        {
            ["snapshot_id"] = arguments.GetProperty("snapshot_id"), ["status"] = status,
            ["input"] = arguments.TryGetProperty("input_payload", out var input) ? input : null,
            ["output"] = arguments.TryGetProperty("output_payload", out var output) ? output : null,
        });

        private static string StepKey(JsonElement arguments) =>
            $"{arguments.GetProperty("workflow_id").GetString()}/{arguments.GetProperty("step_name").GetString()}/{arguments.GetProperty("step_key").GetString()}";
    }

    [Test]
    public static void GraphBuilderAndConditionsRunThroughRust()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var graph = new WorkflowGraphBuilder().Entry("start")
            .AddStep("start", "noop")
            .AddNode(new GraphNode { Id = "map", Kind = GraphNodeKind.MapFanOut, Handler = "map_item", ItemsPath = "items", OutputKey = "mapped", MaxConcurrency = 2 })
            .AddNode(new GraphNode { Id = "draft", Kind = GraphNodeKind.Step, Handler = "draft", MaxVisits = 3 })
            .AddStep("verify", "noop")
            .AddEdge("start", "map").AddEdge("map", "draft").AddEdge("draft", "verify")
            .SetConditionalEdge("verify", new ConditionalEdges
            {
                Branches = [new ConditionalBranch { When = Condition.All(Condition.Lt("score", 0.8), Condition.Gte("score", 0.0)), To = "draft" }],
                Default = "END",
            })
            .MaxSteps(24).Build();
        var calls = new ConcurrentBag<string>();
        StepHandler handler = (name, input) =>
        {
            calls.Add(name);
            return name switch
            {
                "map_item" => input.GetProperty("item"),
                "draft" => new Dictionary<string, object?> { ["score"] = input.GetProperty("score").GetDouble() + 0.4 },
                _ => new Dictionary<string, object?>(),
            };
        };
        var request = new WorkflowGraphRunRequest
        {
            Handle = store.Handle, WorkflowId = "cs-graph", Graph = graph,
            InitialState = new Dictionary<string, object?> { ["items"] = new[] { "a", "b", "c" }, ["score"] = 0.0 },
        };
        var first = client.WorkflowGraphRunHandlers(request, null, handler);
        var state = (JsonElement)first.State!;
        Check.That(state.GetProperty("score").GetDouble() >= 0.8, $"conditional loop did not converge: {state.GetRawText()}");
        Check.Equal(3, state.GetProperty("mapped").GetArrayLength(), "mapped items");
        Check.Equal(3, calls.Count(name => name == "map_item"), "map_item calls");
        Check.Equal(2, calls.Count(name => name == "draft"), "draft calls");
        var before = calls.Count;
        client.WorkflowGraphRunHandlersAsync(request, null, handler).GetAwaiter().GetResult();
        Check.Equal(before, calls.Count, "a replay must not call the handlers again");
    }

    [Test]
    public static void RustRejectsAStepNobodyRegistered()
    {
        using var client = new IshClient();
        using var store = new PersistenceStore(client);
        var graph = new WorkflowGraphBuilder().Entry("a").AddStep("a", "missing").AddEdge("a", "END").Build();
        var request = new WorkflowGraphRunRequest { Handle = store.Handle, WorkflowId = "cs-missing", Graph = graph, InitialState = new Dictionary<string, object?>() };
        var ran = 0;
        var error = Check.Throws<IshException>(() => client.WorkflowGraphRunHandlers(request, new Dictionary<string, StepHandler>
        {
            ["other"] = (_, _) =>
            {
                ran++;
                return null;
            },
        }), "unregistered handler");
        Check.That(error.Message.Contains("no callback registered for workflow step 'missing'"), error.Message);
        Check.Equal(0, ran, "handlers run");
    }

    [Test]
    public static void StorageConnectorServesARustPersistenceHandle()
    {
        using var client = new IshClient();
        var connector = new MemoryConnector();
        using (var store = client.OpenStorageConnector(new PersistenceOpenConnectorRequest(), connector))
        {
            store.StartTrace(new PersistenceTraceStartRequest { TraceId = "t1", AgentName = "a", InputPrompt = "p" });
            store.Flush();
            var traces = JsonSerializer.Serialize(store.ListTraces(), IshJson.Options);
            Check.That(traces.Contains("t1"), $"trace not listed through the connector: {traces}");
            Check.That(!connector.Rows.IsEmpty && connector.Scans > 0, "Rust did not use the host connector");
        }
    }

    // A connector that applies Rust's query itself (the Query contract) and records every request it gets.
    private sealed class PushdownConnector : IStorageConnector, IStorageQuerier
    {
        public readonly ConcurrentDictionary<string, JsonElement> Rows = new();
        public readonly ConcurrentQueue<string> Ops = new();
        public readonly ConcurrentQueue<(string Collection, string Filters, string? OrderBy, bool Descending, ulong? Limit)> Queries = new();

        public JsonElement? Get(string collection, string key) => Rows.TryGetValue($"{collection}/{key}", out var row) ? row : null;

        public void Put(string collection, string key, JsonElement record)
        {
            Ops.Enqueue("put");
            Rows[$"{collection}/{key}"] = record.Clone();
        }

        public bool PutIf(string collection, string key, JsonElement record, ulong? expectedRevision)
        {
            Ops.Enqueue("put_if");
            lock (Rows)
            {
                var current = Rows.TryGetValue($"{collection}/{key}", out var row) && row.TryGetProperty("revision", out var revision) ? revision.GetUInt64() : (ulong?)null;
                if (current != expectedRevision) return false;
                Rows[$"{collection}/{key}"] = record.Clone();
                return true;
            }
        }

        public IReadOnlyList<JsonElement> Scan(string collection)
        {
            Ops.Enqueue("scan");
            return Rows.Where(pair => pair.Key.StartsWith(collection + "/", StringComparison.Ordinal)).OrderBy(pair => pair.Key, StringComparer.Ordinal).Select(pair => pair.Value).ToArray();
        }

        public bool Delete(string collection, string key) => Rows.TryRemove($"{collection}/{key}", out _);

        public IReadOnlyList<JsonElement> Query(string collection, JsonElement filters, string? orderBy, bool descending, ulong? limit)
        {
            Ops.Enqueue("query");
            Queries.Enqueue((collection, filters.GetRawText(), orderBy, descending, limit));
            IEnumerable<JsonElement> rows = Rows.Where(pair => pair.Key.StartsWith(collection + "/", StringComparison.Ordinal)).OrderBy(pair => pair.Key, StringComparer.Ordinal).Select(pair => pair.Value);
            foreach (var filter in filters.EnumerateObject())
                rows = rows.Where(row => Path(row, filter.Name) is { } value && value.GetRawText() == filter.Value.GetRawText());
            if (orderBy is not null)
            {
                Func<JsonElement, double> key = row => Path(row, orderBy) is { ValueKind: JsonValueKind.Number } number ? number.GetDouble() : double.MinValue;
                rows = descending ? rows.OrderByDescending(key) : rows.OrderBy(key);
            }
            return (limit is { } max ? rows.Take((int)max) : rows).ToArray();
        }

        private static JsonElement? Path(JsonElement row, string path)
        {
            foreach (var part in path.Split('.'))
                if (row.ValueKind != JsonValueKind.Object || !row.TryGetProperty(part, out row)) return null;
            return row;
        }
    }

    [Test]
    public static void StorageQuerierGetsFiltersOrderAndLimitPushedDown()
    {
        using var client = new IshClient();
        string Run(IStorageConnector connector)
        {
            using var store = client.OpenStorageConnector(new PersistenceOpenConnectorRequest { Mode = PersistenceOpenConnectorRequestMode.Memory }, connector);
            for (var i = 1; i <= 3; i++)
                store.StartTrace(new PersistenceTraceStartRequest { TraceId = $"t{i}", AgentName = "agent", InputPrompt = "hi", StartTime = i });
            store.FinishTrace(new PersistenceTraceFinishRequest { TraceId = "t1", Status = "ok", EndTime = 4 });
            store.SaveSessionMessage(new PersistenceSessionSaveMessageRequest { SessionId = "s1", Role = "user", Content = "hello" });
            store.SaveSessionMessage(new PersistenceSessionSaveMessageRequest { SessionId = "s2", Role = "user", Content = "other" });
            return JsonSerializer.Serialize(new object?[] { store.ListTraces(new PersistenceTraceListRequest { Limit = 2 }), store.GetSessionMessages(new PersistenceSessionGetMessagesRequest { SessionId = "s1" }) }, IshJson.Options);
        }
        var scanOnly = new MemoryConnector();
        var scanned = Run(scanOnly);
        var pushdown = new PushdownConnector();
        var pushed = Run(pushdown);
        Check.That(scanOnly.Scans > 0, "a connector without IStorageQuerier must be scanned");
        Check.That(!pushdown.Ops.Contains("scan"), $"a querier must not be scanned: {string.Join(",", pushdown.Ops)}");
        Check.That(pushdown.Queries.Any(q => q.Limit == 2 && q.OrderBy is not null), $"ListTraces did not push its order and limit: {string.Join(" ", pushdown.Queries)}");
        Check.That(pushdown.Queries.Any(q => q.Filters.Contains("\"s1\"", StringComparison.Ordinal)), $"GetSessionMessages did not push its filter: {string.Join(" ", pushdown.Queries)}");
        Check.Equal(scanned, pushed, "pushdown and scan mode must return the same records");
        Check.That(JsonDocument.Parse(pushed).RootElement[0].GetArrayLength() == 2 && pushed.Contains("hello") && !pushed.Contains("other"), pushed);

        // ScanMode = true on the request keeps scan mode even for a querier.
        var forced = new PushdownConnector();
        using (var store = client.OpenStorageConnector(new PersistenceOpenConnectorRequest { ScanMode = true }, forced))
            store.ListTraces();
        Check.That(forced.Ops.Contains("scan") && !forced.Ops.Contains("query"), $"ScanMode=true: {string.Join(",", forced.Ops)}");
    }

    [Test]
    public static void PushdownConnectorServesQueriesThroughTheCompletionEntryPoint()
    {
        using var client = new IshClient();
        var connector = new PushdownConnector();
        using var store = client.OpenStorageConnector(new PersistenceOpenConnectorRequest { ScanMode = false }, connector);
        store.StartTrace(new PersistenceTraceStartRequest { TraceId = "raw", AgentName = "agent", InputPrompt = "hi", StartTime = 1 });
        var traces = JsonSerializer.Serialize(store.ListTraces(), IshJson.Options);
        Check.That(traces.Contains("raw") && connector.Ops.Contains("query") && !connector.Ops.Contains("scan"), $"{traces} ops={string.Join(",", connector.Ops)}");
    }

    [Test]
    public static void WorkflowStepStoreRunsADurableCallbackStepOnce()
    {
        using var client = new IshClient();
        var steps = new MemoryConnector();
        using var store = client.OpenWorkflowStepStore(steps);
        var executions = 0;
        var request = new WorkflowCallbackStepRunRequest
        {
            Handle = store.Handle, WorkflowId = "cs-adapter", StepName = "work", StepKey = "fixed", Input = new Dictionary<string, object?> { ["value"] = 1 },
        };
        Func<JsonElement, object?> execute = input =>
        {
            executions++;
            return new Dictionary<string, object?> { ["answer"] = input.GetProperty("value").GetInt32() + 41 };
        };
        var first = client.WorkflowCallbackStepRunHandler(request, execute);
        var replay = client.WorkflowCallbackStepRunHandlerAsync(request, execute).GetAwaiter().GetResult();
        Check.Equal(42, ((JsonElement)first.Output!).GetProperty("answer").GetInt32(), "first output");
        Check.Equal(42, ((JsonElement)replay.Output!).GetProperty("answer").GetInt32(), "replayed output");
        Check.Equal(1, executions, "host executions");
        Check.That(!steps.Rows.IsEmpty, "Rust did not persist through the step store");
    }
}

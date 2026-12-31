using System.Text.Json;
// The operation_sequence steps of the handler and cancellation cases: handler_overlap, handler_cancel_poll, async_handler_refusal, host_task_cancel and
// token_release. Each drives the typed public SDK and answers a JSON object; the step's `fields` pick what is recorded.
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;
using Ish.Harness.Native;

namespace Ish.Harness.Conformance;

internal static class HandlerSteps
{
    private static readonly string[] Steps = ["handler_overlap", "handler_cancel_poll", "async_handler_refusal", "host_task_cancel", "token_release", "lazy_close", "storage_directory", "close_warnings", "failing_model_stream", "typed_history", "after_the_end"];

    /// <summary>The answer of a handler step, or null when `step` is not one.</summary>
    public static JsonNode? Run(JsonNode? step)
    {
        foreach (var name in Steps)
        {
            if (Js.At(step, name) is not { } spec) continue;
            return name switch
            {
                "handler_overlap" => HandlerOverlap(spec),
                "handler_cancel_poll" => HandlerCancelPoll(spec),
                "async_handler_refusal" => AsyncHandlerRefusal(spec),
                "host_task_cancel" => HostTaskCancel(),
                "lazy_close" => LazyClose(),
                "after_the_end" => AfterTheEnd(),
                "storage_directory" => StorageDirectory(),
                "close_warnings" => CloseWarnings(),
                "failing_model_stream" => FailingModelStream(),
                "typed_history" => TypedHistory(),
                _ => TokenRelease(spec),
            };
        }
        return null;
    }

    /// <summary>The store the runs of a case keep their records in.</summary>
    private static Owned Workflow()
    {
        var created = Host.Invoke("persistence.create", Js.Obj(("mode", "memory")));
        return new Owned(Js.Str(Js.At(created, "handle")) ?? "", "Persistence", owned: false);
    }

    private static void Close(Owned workflow) => Host.Invoke("handle.close", Js.Obj(("handle", workflow.HandleId())));

    /// <summary>One run of `request` on the store of `workflow`, served by `handlers`.</summary>
    private static JsonNode? RunOn(Owned workflow, JsonNode? request, IReadOnlyDictionary<string, ToolHandler> handlers, bool allowAsync = false, Cancellation? cancel = null)
    {
        var body = Js.Clone(request) as JsonObject ?? new JsonObject();
        body["handle"] = workflow.HandleId();
        return Bridge.RunGraph(body, handlers, null, cancel, allowAsync);
    }

    /// <summary>A graph of one map_fan_out node (or one plain step when `items` is 0) served by the handler `handler`.</summary>
    private static JsonNode Graph(string workflowId, string handler, int items)
    {
        var node = items == 0
            ? Js.Obj(("id", "node"), ("kind", "step"), ("handler", handler))
            : Js.Obj(("id", "node"), ("kind", "map_fan_out"), ("handler", handler), ("items_path", "items"), ("output_key", "mapped"), ("max_concurrency", items));
        return (Js.Obj(
            ("workflow_id", workflowId), ("initial_state", Js.Obj(("items", Js.ArrOf(Enumerable.Range(0, items).Select(i => (object?)i))))),
            ("graph", Js.Obj(("entry", "node"), ("max_steps", 5), ("edges", Js.Obj(("node", Js.Arr("END")))), ("nodes", Js.Arr(node))))));
    }

    /// <summary>The step `first` followed by the step `after`: Rust checks the call's token between them, so a cancel during the first ends the run.</summary>
    private static JsonNode TwoSteps(string workflowId, string first, string after) =>
        (Js.Obj(
            ("workflow_id", workflowId), ("initial_state", Js.Obj()),
            ("graph", Js.Obj(("entry", "first"), ("max_steps", 5), ("edges", Js.Obj(("first", Js.Arr("second")), ("second", Js.Arr("END")))),
                ("nodes", Js.Arr(Js.Obj(("id", "first"), ("kind", "step"), ("handler", first)), Js.Obj(("id", "second"), ("kind", "step"), ("handler", after))))))));

    private sealed class Overlap
    {
        public int Running;
        public int Peak;
        public int Served;

        public void Enter()
        {
            var now = Interlocked.Increment(ref Running);
            int seen;
            while (now > (seen = Volatile.Read(ref Peak)) && Interlocked.CompareExchange(ref Peak, now, seen) != seen) { }
        }

        public void Leave()
        {
            Interlocked.Decrement(ref Running);
            Interlocked.Increment(ref Served);
        }
    }

    private static JsonNode HandlerOverlap(JsonNode spec)
    {
        var call = Js.Str(Js.At(spec, "call"));
        var items = (int)(Js.I64(Js.At(spec, "items")) ?? 4);
        var state = new Overlap();
        long? reported = null;
        if (call == "fleet")
        {
            var bound = Js.I64(Js.At(spec, "max_concurrency"));
            var handlers = new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal)
            {
                ["worker"] = ToolHandler.Blocking((_n, _a, _c) =>
                {
                    state.Enter();
                    Thread.Sleep(100);
                    state.Leave();
                    return Js.El(JsonValue.Create("done"));
                }),
            };
            var worker = AgentRun.SubagentOf(new HostTool { Descriptor = Js.Obj(("name", "worker")), Handler = handlers["worker"] });
            var fleet = new Ish.Harness.Fleet([worker], maxConcurrency: bound);
            reported = fleet.MaxConcurrency;
            for (var i = 0; i < items; i++)
            {
                fleet.Launch("worker", $"p{i}");
            }
            fleet.Drain(timeoutSeconds: 30);
            fleet.Close();
        }
        else
        {
            var workflow = Workflow();
            var request = Graph($"overlap_{call}", "probe", items);
            var handler = call == "async"
                ? ToolHandler.Asynchronous(async (_n, _a, _c) =>
                {
                    state.Enter();
                    await Task.Delay(100).ConfigureAwait(false);
                    state.Leave();
                    return Js.El(JsonValue.Create("done"));
                })
                : ToolHandler.Blocking((_n, _a, _c) =>
                {
                    state.Enter();
                    Thread.Sleep(100);
                    state.Leave();
                    return Js.El(JsonValue.Create("done"));
                });
            var handlers = new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal) { ["probe"] = handler };
            RunOn(workflow, request, handlers, allowAsync: call == "async");
            Close(workflow);
        }
        return Js.Obj(("served", Volatile.Read(ref state.Served)), ("peak", Volatile.Read(ref state.Peak)),
            ("overlapped", Volatile.Read(ref state.Peak) > 1), ("reported_bound", reported));
    }

    private static string? CodeOf(Action run)
    {
        try
        {
            run();
            return null;
        }
        catch (IshException error)
        {
            return error.Code;
        }
    }

    private static JsonNode HandlerCancelPoll(JsonNode spec)
    {
        var outer = new Cancellation();
        var observed = 0;
        using var finished = new ManualResetEventSlim();
        var handler = ToolHandler.Blocking((_n, _a, cancel) =>
        {
            outer.Cancel();
            // The call ends at Rust's cancel, which may be before this function returns: poll late, so the read below has to wait for it.
            Thread.Sleep(200);
            var deadline = DateTime.UtcNow.AddSeconds(5);
            while (DateTime.UtcNow < deadline)
            {
                if (cancel.IsCancelled())
                {
                    Volatile.Write(ref observed, 1);
                    break;
                }
                Thread.Sleep(5);
            }
            finished.Set();
            return Js.El(JsonValue.Create("done"));
        });
        var workflow = Workflow();
        var request = TwoSteps("cancel_poll", "poll", "after");
        var handlers = new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal) { ["poll"] = handler, ["after"] = ToolHandler.Blocking((_n, _a, _c) => Js.El(JsonValue.Create("after"))) };
        var code = Js.Str(Js.At(spec, "call")) == "async"
            ? CodeOf(() => RunOn(workflow, request, handlers, true, outer))
            : CodeOf(() => RunOn(workflow, request, handlers, false, outer));
        finished.Wait(TimeSpan.FromSeconds(10));
        Close(workflow);
        return Js.Obj(("code", code), ("observed", Volatile.Read(ref observed) != 0));
    }

    private static JsonNode AsyncHandlerRefusal(JsonNode spec)
    {
        var invoked = 0;
        // C# has no blocking handler that returns an awaitable (the type of ToolHandler.Blocking is a plain value), so both forms register
        // the handler as asynchronous; Rust refuses it when it is told (ish_ffi_callback_answers_later).
        var handler = ToolHandler.Asynchronous(async (_n, _a, _c) =>
        {
            Interlocked.Exchange(ref invoked, 1);
            await Task.Yield();
            return Js.El(JsonValue.Create("done"));
        });
        var workflow = Workflow();
        var request = Graph("async_refusal", "later", 0);
        var body = Js.Clone(request) as JsonObject ?? new JsonObject();
        body["handle"] = workflow.HandleId();
        var code = CodeOf(() => Wf.RunGraphFallback(body, handler, null));
        Close(workflow);
        // `returns_awaitable` has no C# form (a blocking handler cannot return an awaitable), so it runs the async-registered handler and records only the code.
        return Js.Str(Js.At(spec, "handler")) == "returns_awaitable"
            ? Js.Obj(("code", code))
            : Js.Obj(("code", code), ("invoked", Volatile.Read(ref invoked) != 0));
    }

    private static JsonNode HostTaskCancel()
    {
        var started = 0;
        var saw = 0;
        var handler = ToolHandler.Blocking((_n, _a, cancel) =>
        {
            Volatile.Write(ref started, 1);
            var deadline = DateTime.UtcNow.AddSeconds(5);
            while (DateTime.UtcNow < deadline)
            {
                if (cancel.IsCancelled())
                {
                    Volatile.Write(ref saw, 1);
                    break;
                }
                Thread.Sleep(5);
            }
            return Js.El(JsonValue.Create("done"));
        });
        var workflow = Workflow();
        var request = Graph("host_task", "wait", 0);
        using var source = new CancellationTokenSource();
        var runBody = Js.Clone(request) as JsonObject ?? new JsonObject();
        runBody["handle"] = workflow.HandleId();
        var task = Bridge.RunGraphTask(runBody, new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal) { ["wait"] = handler }, null, source.Token);
        for (var i = 0; i < 1000 && Volatile.Read(ref started) == 0; i++) Thread.Sleep(5);
        source.Cancel();
        string? code = null;
        try
        {
            task.GetAwaiter().GetResult();
        }
        catch (IshException error)
        {
            code = error.Code;
        }
        for (var i = 0; i < 1000 && Volatile.Read(ref saw) == 0; i++) Thread.Sleep(5);
        Close(workflow);
        return Js.Obj(("handler_saw_cancel", Volatile.Read(ref saw) != 0), ("code", code));
    }

    private static ulong Live() => Library.CancellationTokenLiveCount();

    /// <summary>Waits (the handlers of a finished run release their request tokens on their own workers) until the live count is at most `baseline`.</summary>
    private static bool Settled(ulong baseline)
    {
        for (var i = 0; i < 400; i++)
        {
            GC.Collect();
            GC.WaitForPendingFinalizers();
            if (Live() <= baseline) return true;
            Thread.Sleep(10);
        }
        return false;
    }

    /// <summary>A stream of one model answer (or of a failing model) </summary>
    private static AgentStream OpenStream(bool failing) =>
        Bridge.Stream(Host.AgentRequest(Js.Obj(("user_prompt", "go"))), new AgentHandlers
        {
            Model = Host.ModelHandlerOf(_ => failing ? throw new IshException("model failed", "ambiguity", new Dictionary<string, JsonElement>(), null) : Js.Obj(("content", "done"))),
        }, null);

    /// <summary>A class closed before its first use is closed (its handle is never made), whatever calls it next.</summary>
    /// <summary>What an object kept past its call, or past its close, answers.</summary>
    private static JsonNode AfterTheEnd()
    {
        Cancellation? kept = null;
        var outer = new Cancellation();
        using (var persistence = new Persistence(mode: WalMode.Memory))
        {
            new SideEffect(persistence).Execute("intent", "step", "keep", "stable_idempotency", (_, cancellation) => { kept = cancellation; return true; }, cancellation: outer);
        }
        var before = kept!.IsCancelled();
        outer.Cancel();
        var sandbox = new Sandbox(rootDir: Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR"));
        sandbox.Dispose();
        var code = CodeOf(() => _ = sandbox.RootDir);
        return Js.Obj(("cancelled_before", before), ("cancelled_after", kept.IsCancelled()), ("accessor_code", code));
    }

    private static JsonNode LazyClose()
    {
        var metrics = new Metrics();
        var first = CodeOf(metrics.Close) is null;
        var use = CodeOf(() => metrics.Snapshot());
        var second = CodeOf(metrics.Close) is null;
        return Js.Obj(("first_close_ok", first), ("use_code", use), ("second_close_ok", second));
    }

    /// <summary>A run whose history, built from the SDK's own message type, holds a user message with its content never set.</summary>
    private static JsonNode TypedHistory()
    {
        var asked = false;
        var code = "none";
        var agent = new Agent(modelHandler: (_, _) =>
        {
            asked = true;
            return new ModelResponse { Content = "answered" };
        });
        try { agent.Run("next", history: [new ChatMessage { Role = "user" }]); }
        catch (IshException error) { code = error.Code; }
        return Js.Obj(("code", code), ("model_asked", asked));
    }

    /// <summary>A streamed run whose model handler fails ends the event loop normally, and Result() reports the failure.</summary>
    private static JsonNode FailingModelStream()
    {
        var agent = new Agent(modelHandler: (_, _) => throw new InvalidOperationException("the model is down"));
        using var stream = agent.Stream("go");
        string? loopCode = null;
        string? resultCode = null;
        try
        {
            foreach (var _ in stream) { }
        }
        catch (IshException error) { loopCode = error.Code; }
        try { stream.Result(); }
        catch (IshException error) { resultCode = error.Code; }
        return Js.Obj(("loop_ended", loopCode is null), ("loop_code", loopCode ?? "none"), ("result_code", resultCode));
    }

    /// <summary>A sandbox that left nothing running holds no close warnings, before it is closed, after it, and after a second close.</summary>
    private static JsonNode CloseWarnings()
    {
        var sandbox = new Sandbox(rootDir: Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR"));
        var before = sandbox.CloseWarnings() is null;
        sandbox.Close();
        var after = sandbox.CloseWarnings() is null;
        sandbox.Close();
        return Js.Obj(("before", before), ("after", after), ("closed_twice", sandbox.CloseWarnings() is null));
    }

    /// <summary>A Context built over a storage directory answers it from StorageDirectory() right after construction, and one built without answers none.</summary>
    private static JsonNode StorageDirectory()
    {
        var directory = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR");
        var withStorage = new Context(storageDir: directory);
        var withoutStorage = new Context();
        try
        {
            var found = withStorage.StorageDirectory(); // Rust answers the canonical path: absolute, and the directory it made carries the name asked for
            return Js.Obj(("directory", found is not null && Path.IsPathRooted(found) && Path.GetFileName(found.TrimEnd('/', '\\')) == Path.GetFileName(directory!.TrimEnd('/', '\\'))),
                ("no_directory", withoutStorage.StorageDirectory() is null));
        }
        finally
        {
            withStorage.Close();
            withoutStorage.Close();
        }
    }

    private static JsonNode TokenRelease(JsonNode spec)
    {
        var scenario = Js.Str(Js.At(spec, "scenario"));
        GC.Collect();
        GC.WaitForPendingFinalizers();
        var baseline = Live();
        if (scenario == "close_error")
        {
            // Closing the stream's native handle in Rust makes Rust's own close of the stream fail with stream_closed.
            var stream = OpenStream(false);
            var cell = typeof(AgentStream).GetField("_stream", System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Instance)!.GetValue(stream)!;
            var id = (string)cell.GetType().GetMethod("Id", System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Instance)!.Invoke(cell, null)!;
            Host.Invoke("handle.close", Js.Obj(("handle", id)));
            string? code = null;
            try
            {
                stream.Close();
            }
            catch (IshException error)
            {
                code = error.Code;
            }
            var secondOk = true;
            try
            {
                stream.Close();
            }
            catch (IshException)
            {
                secondOk = false;
            }
            return Js.Obj(("released", Settled(baseline)), ("close_code", code), ("second_close_ok", secondOk));
        }
        var failing = scenario == "error";
        var open = OpenStream(failing);
        if (scenario == "result")
        {
            // The end of the stream (its result) releases the token: the count is read right after Result(), before any close.
            try
            {
                try
                {
                    open.Result();
                }
                catch (IshException)
                {
                }
                return Js.Obj(("released", Settled(baseline)));
            }
            finally
            {
                open.Dispose();
            }
        }
        try
        {
            try
            {
                while (open.Next() is not null) { }
            }
            catch (IshException) when (failing)
            {
            }
            return Js.Obj(("released", Settled(baseline)));
        }
        finally
        {
            open.Dispose();
        }
    }
}

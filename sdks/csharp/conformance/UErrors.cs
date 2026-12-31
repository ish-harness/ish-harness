using System.Text.Json;
// The runner's probes of the error, streaming and cancellation contract (u-errors), port of sdks/conformance/rust/src/uerrors.rs:
// each returns the `<kind>_results` value of its case kind. They drive the SDK's agent calls with a scripted host model and host
// tool, so they need no mock server.
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class UErrors
{
    private const string CataloguePath = "crates/ish-core/schemas/error-codes.json";

    private static string? _catalogue;

    /// <summary>The text of crates/ish-core/schemas/error-codes.json (Rust's include_str!): found by walking up from the
    /// runner's base directory, then from the current directory.</summary>
    private static string Catalogue()
    {
        if (_catalogue is not null) return _catalogue;
        foreach (var start in new[] { AppContext.BaseDirectory, Directory.GetCurrentDirectory() })
        {
            for (var dir = new DirectoryInfo(start); dir is not null; dir = dir.Parent)
            {
                var path = Path.Combine(dir.FullName, CataloguePath);
                if (File.Exists(path)) return _catalogue = File.ReadAllText(path);
            }
        }
        throw new FileNotFoundException($"error-codes.json: no {CataloguePath} above {AppContext.BaseDirectory} or {Directory.GetCurrentDirectory()}");
    }

    /// <summary>The catalogue type of an error code (the SDK error class without its suffix); `IshError` (the
    /// base error) for no code or an uncatalogued one.</summary>
    public static string ErrorType(string? code)
    {
        var catalogue = Js.Parse(Catalogue()) ?? throw new InvalidOperationException("error-codes.json");
        return (code is null ? null : Js.Str(Js.Get(catalogue, "codes", code, "type"))) ?? "IshError";
    }

    private static string? EnvelopeCode(JsonNode? envelope) => Js.Str(Js.At(envelope, "code"));

    /// <summary>A scripted host model and one host tool. The tool: its arguments and its own cancellation token in, the
    /// answer out (throws IshException for the host error).</summary>
    private sealed class Probe
    {
        public readonly object Gate = new();
        public readonly Queue<JsonNode?> Script;
        public long ModelCalls;
        public readonly Func<JsonNode?, Cancellation, string> Tool;

        public Probe(List<JsonNode?> script, Func<JsonNode?, Cancellation, string> tool)
        {
            Script = new Queue<JsonNode?>(script);
            ModelCalls = 0;
            Tool = tool;
        }
    }

    private static List<JsonNode?> ToolCallScript(string tool) =>
    [
        Js.Obj(("tool_calls", Js.Arr(Js.Obj(("id", "call_1"), ("name", tool), ("arguments", Js.Obj(("value", "x"))))))),
        Js.Obj(("content", "done")),
    ];

    private static JsonNode ToolRequest(string tool) =>
        Js.Obj(
            ("user_prompt", "go"),
            ("tools", Js.Arr(Js.Obj(("name", tool), ("description", "probe tool"),
                ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("value", Js.Obj(("type", "string")))))))))));

    /// <summary>The host tool and host model of a probe, on the handlers of `request` (its host tools moved out of it).</summary>
    private static AgentHandlers ProbeHandlers(Probe probe, JsonNode? request)
    {
        var handlers = new AgentHandlers();
        var toolProbe = probe;
        var tool = ToolHandler.Blocking((_name, arguments, cancel) =>
            Js.El(JsonValue.Create(toolProbe.Tool(Js.FromEl(arguments), cancel))));
        handlers = Host.HostPrimitives(request, handlers, tool, tool);
        var modelProbe = probe;
        handlers = handlers with
        {
            Model = Host.ModelHandlerOf(_request =>
            {
                Interlocked.Increment(ref modelProbe.ModelCalls);
                lock (modelProbe.Gate)
                {
                    return modelProbe.Script.Count > 0 ? modelProbe.Script.Dequeue() : Js.Obj(("content", "done"));
                }
            }),
        };
        return handlers;
    }

    /// <summary>Run `request` with the probe's model and tool; throws the SDK error of a failed run.</summary>
    private static JsonNode? RunRaw(Probe probe, JsonNode? request, Cancellation? cancel)
    {
        request = Js.Clone(request);
        var handlers = ProbeHandlers(probe, request);
        return Host.RunAgent(request, handlers, cancel);
    }

    /// <summary>The error envelope or `{"ok": true, ...}` of a run.</summary>
    private static JsonNode Run(Probe probe, JsonNode? request, Cancellation? cancel) =>
        Host.Envelope(() => RunRaw(probe, request, cancel));

    private static JsonNode Call(string op, JsonNode? payload) => Host.CallEnvelope(op, payload);

    private static JsonNode CallWith(string op, JsonNode? payload, Cancellation cancel) => Host.Envelope(() => Host.Call(op, payload, cancel));

    /// <summary>The typed details of a raised ApprovalRequired error as the probes compare them across SDKs.</summary>
    private static JsonNode? ApprovalDetails(IshException? error)
    {
        var details = (error as ApprovalRequiredError)?.Details;
        if (details is null)
        {
            return null;
        }
        var action = details.Action;
        return Js.Obj(
            ("reason", details.Reason),
            ("snapshot_id_present", !string.IsNullOrEmpty(details.SnapshotId)),
            ("action", action is null ? null : Js.Obj(("name", action.Name), ("id", action.Id), ("arguments", Js.FromEl(Codec.ToElement(action.Arguments))))),
            ("spent", details.Spent is null ? null : Js.Obj(("turns", details.Spent.Turns), ("tool_calls", details.Spent.ToolCalls))));
    }

    /// <summary>`host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details
    /// `{reason: "needs sign-off"}`; the typed details of that error and of the error of a run paused by Rust's own
    /// approval gate decode alike.</summary>
    public static JsonNode? HostToolApproval()
    {
        Func<JsonNode?, Cancellation, string> ship = (_, _) => throw new ApprovalRequiredError(
            "Approval required: needs sign-off",
            new ApprovalRequiredDetails { Reason = "needs sign-off" });
        var probe = new Probe(ToolCallScript("ship"), ship);
        JsonNode? data = null;
        IshException? failure = null;
        try
        {
            data = RunRaw(probe, ToolRequest("ship"), null);
        }
        catch (IshException error)
        {
            failure = error;
        }
        var caused = failure is not null && failure.InnerException is not null;
        var envelope = Host.Envelope(() => failure is null ? data : throw failure);
        var pausedRequest = ToolRequest("ship");
        pausedRequest["tools"]![0]!["requires_approval"] = true;
        IshException? paused = null;
        try
        {
            RunRaw(new Probe(ToolCallScript("ship"), ship), pausedRequest, null);
        }
        catch (IshException error)
        {
            paused = error;
        }
        Func<JsonNode?, Cancellation, string> unreadable = (_, _) => throw new ApprovalRequiredError(
            "Approval required: needs sign-off",
            new ApprovalRequiredDetails
            {
                Reason = "needs sign-off",
                Spent = new RunSpent { Turns = 1, ToolCalls = 1, CostUsd = -1, CostEstimateComplete = true },
            });
        // a resume claim settled as `failed` ends `uncertain`. The claim is of an earlier pause, held while this
        // run is made: Rust does not tie the two, so this shows the outcome a host may give, not one Rust chose
        var store = Js.At(Js.At(Call("persistence.create", Js.Obj(("mode", "memory"))), "data"), "handle");
        Call("persistence.snapshot.save", Js.Obj(("handle", store?.DeepClone()), ("snapshot_id", "snap_unreadable"),
            ("payload", Js.Obj(("snapshot_id", "snap_unreadable"), ("trace_id", "tr_unreadable"), ("status", "pending_approval"),
                ("step_index", 0), ("history_json", "[]"),
                ("pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"ship\",\"arguments\":{}}]")))));
        var session = Js.At(Js.At(Call("approval.resume.session.begin",
            Js.Obj(("persistence_handle", store?.DeepClone()), ("snapshot_id", "snap_unreadable"), ("approved", true))), "data"), "handle");
        var refusing = new Probe(ToolCallScript("ship"), unreadable);
        var refused = Host.Envelope(() => RunRaw(refusing, ToolRequest("ship"), null));
        var settled = Call("approval.resume.session.settle", Js.Obj(("handle", session?.DeepClone()), ("outcome", "failed")));
        var claim = Call("persistence.snapshot.get_resume_claim", Js.Obj(("handle", store?.DeepClone()), ("snapshot_id", "snap_unreadable")));
        Call("handle.close", Js.Obj(("handle", session?.DeepClone())));
        Call("handle.close", Js.Obj(("handle", store?.DeepClone())));
        return Js.Obj(
            ("unreadable_spent", Js.Obj(("code", Js.At(refused, "code")),
                ("names_member", Js.At(refused, "error")?.ToString().Contains("`spent`") == true), ("model_calls", refusing.ModelCalls),
                ("settled_status", Js.At(Js.At(settled, "data"), "status")?.DeepClone()),
                ("claim_status", Js.At(Js.At(Js.At(claim, "data"), "claim"), "status")?.DeepClone()))),
            ("error_type", ErrorType(EnvelopeCode(envelope))),
            ("code", Js.At(envelope, "code")),
            ("message", Js.At(envelope, "error")),
            ("cause_is_original", caused),
            ("typed_details", Js.Obj(("host_raised", ApprovalDetails(failure)), ("runner_paused", ApprovalDetails(paused)))));
    }

    /// <summary>`tool_errors` raise mode: `{raised, original: false, cause_is_original, error_type}` from the
    /// run's error (`original` is false in every SDK: the caller gets the typed error, whose cause
    /// is the host error).</summary>
    public static JsonNode? ToolErrorResults(bool raised, ulong? named, ulong? raisedCallbackId, string? code)
    {
        if (!raised)
        {
            return Js.Obj(("raised", false), ("original", false), ("cause_is_original", false), ("error_type", null));
        }
        return Js.Obj(
            ("raised", true),
            ("original", false),
            ("cause_is_original", named.HasValue && raisedCallbackId == named),
            ("error_type", ErrorType(code)));
    }

    /// <summary>An unstarted agent stream of `client` whose model calls the tool "lookup" once; `tool` serves it.</summary>
    public static AgentStream OpenProbeStream(Func<JsonNode?, Cancellation, string> tool)
    {
        var probe = new Probe(ToolCallScript("lookup"), tool);
        JsonNode? request = ToolRequest("lookup");
        var handlers = ProbeHandlers(probe, request);
        return Bridge.Stream(Host.AgentRequest(request), handlers, null);
    }

    /// <summary>`stream_pull`: a streamed run with one tool call starts at the first pull; an early stop closes
    /// the stream and the run ends without an error raised.</summary>
    public static JsonNode? StreamPull()
    {
        Func<Probe, AgentStream> streamRequest = probe =>
        {
            JsonNode? request = ToolRequest("lookup");
            var handlers = ProbeHandlers(probe, request);
            return Bridge.Stream(Host.AgentRequest(request), handlers, null);
        };
        var probe = new Probe(ToolCallScript("lookup"), (_, _) => "found");
        var stream = streamRequest(probe);
        Thread.Sleep(TimeSpan.FromMilliseconds(100));
        var modelCallsBeforeFirstPull = Interlocked.Read(ref probe.ModelCalls);
        var eventTypes = new JsonArray();
        while (true)
        {
            StreamEvent? item;
            try
            {
                item = stream.Next();
            }
            catch (IshException)
            {
                break;
            }
            if (item is null) break;
            eventTypes.Add(item.EventType);
        }
        var eventsAfterEnd = 0; // a loop over an ended stream has nothing left
        foreach (var _ in stream)
        {
            eventsAfterEnd++;
        }
        try
        {
            stream.Result();
        }
        catch (IshException)
        {
        }
        try
        {
            stream.Close();
        }
        catch (IshException)
        {
        }

        // Early stop after the first event.
        var probe2 = new Probe(ToolCallScript("lookup"), (_, _) =>
        {
            Thread.Sleep(TimeSpan.FromMilliseconds(200));
            return "slow";
        });
        var stream2 = streamRequest(probe2);
        bool firstIsEvent;
        try
        {
            firstIsEvent = stream2.Next() is not null;
        }
        catch (IshException)
        {
            firstIsEvent = false;
        }
        var eventsSeen = firstIsEvent ? 1L : 0L;
        var closed = true;
        try
        {
            stream2.Close();
        }
        catch (IshException)
        {
            closed = false;
        }
        JsonNode? nextAfterClose = null;
        try
        {
            stream2.Next();
        }
        catch (IshException failure)
        {
            nextAfterClose = failure.Code;
        }
        JsonNode? resultAfterClose = null;
        try
        {
            stream2.Result();
        }
        catch (IshException failure)
        {
            resultAfterClose = failure.Code;
        }
        JsonNode? loopAfterClose = null;
        try
        {
            foreach (var _ in stream2)
            {
            }
        }
        catch (IshException failure)
        {
            loopAfterClose = failure.Code;
        }
        // Opening does not start the run: a close before any pull never does; a Result() before any pull never does; the first pull does.
        var lazyProbe = new Probe(ToolCallScript("lookup"), (_, _) => "found");
        var lazy = streamRequest(lazyProbe);
        lazy.Close();
        Thread.Sleep(TimeSpan.FromMilliseconds(200));
        var modelCallsAfterCloseBeforePull = Interlocked.Read(ref lazyProbe.ModelCalls);
        lazy.Dispose();
        lazyProbe = new Probe(ToolCallScript("lookup"), (_, _) => "found");
        lazy = streamRequest(lazyProbe);
        Thread.Sleep(TimeSpan.FromMilliseconds(100));
        var modelCallsBeforeResult = Interlocked.Read(ref lazyProbe.ModelCalls);
        string? resultBeforePull = null;
        try
        {
            lazy.Result();
        }
        catch (IshException failure)
        {
            resultBeforePull = failure.Code;
        }
        Thread.Sleep(TimeSpan.FromMilliseconds(200));
        var modelCallsAfterResultBeforePull = Interlocked.Read(ref lazyProbe.ModelCalls);
        lazy.Next();
        var runStartedByPull = Interlocked.Read(ref lazyProbe.ModelCalls) > 0;
        lazy.Close();
        lazy.Dispose();
        var result = Js.Obj(
            ("model_calls_before_first_pull", modelCallsBeforeFirstPull),
            ("lazy_start", Js.Obj(("model_calls_after_close_before_pull", modelCallsAfterCloseBeforePull), ("model_calls_before_result", modelCallsBeforeResult),
                ("result_before_pull", resultBeforePull),
                ("model_calls_after_result_before_pull", modelCallsAfterResultBeforePull), ("run_started_by_pull", runStartedByPull))),
            ("event_types", eventTypes),
            ("events_after_end", eventsAfterEnd),
            ("early_stop", Js.Obj(("events_seen", eventsSeen), ("closed", closed), ("next_after_close", nextAfterClose), ("result_after_close", resultAfterClose), ("loop_after_close", loopAfterClose))));
        // Rust drops the streams at the end of the scope, the later one first.
        stream2.Dispose();
        stream.Dispose();
        return result;
    }

    /// <summary>`queued_tool_after_cancel`: a blocking run is cancelled while the first of two calls that change something runs; the second never starts.</summary>
    public static JsonNode QueuedToolAfterCancel()
    {
        var started = new JsonArray();
        var token = new Cancellation();
        static JsonNode Write(string path) => Js.Obj(("id", "call_" + path), ("name", "write"), ("arguments", Js.Obj(("path", path))));
        // Declared parallel, so Rust asks for both calls at once.
        var request = Js.Obj(("user_prompt", "go"), ("tools", Js.Arr(Js.Obj(("name", "write"), ("description", "Write a file."), ("parallel_safe", true),
            ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("path", Js.Obj(("type", "string")))))))))));
        var envelope = Run(new Probe([Js.Obj(("tool_calls", Js.Arr(Write("a"), Write("b")))), Js.Obj(("content", "done"))], (arguments, _) =>
        {
            lock (started) started.Add(Js.Str(Js.At(arguments, "path")));
            Thread.Sleep(300); // the second call is asked for meanwhile
            token.Cancel();
            return "written";
        }), request, token);
        return Js.Obj(("started", started.Count), ("stop_reason", Js.Get(envelope, "data", "stop_reason")), ("tool_calls_count", Js.Get(envelope, "data", "tool_calls_count")));
    }

    /// <summary>`tool_timeout_code`: a tool misses the deadline of its request (the case has the core give it one): the run that raises tool errors
    /// ends with `handler_timeout`, the model of the other one reads the error and goes on.</summary>
    public static JsonNode ToolTimeoutCode()
    {
        static JsonNode Outcome(string toolErrors)
        {
            var request = ToolRequest("slow");
            request["tool_errors"] = toolErrors;
            var envelope = Run(new Probe(ToolCallScript("slow"), (_, _) =>
            {
                Thread.Sleep(3000);
                return "late";
            }), request, null);
            var code = EnvelopeCode(envelope);
            return Js.Obj(("code", code), ("error_type", code is null ? null : ErrorType(code)), ("content", Js.Get(envelope, "data", "content")));
        }
        return Js.Obj(("raise", Outcome("raise")), ("report", Outcome("report")));
    }

    /// <summary>`cancel_code`: a host tool blocks until its own cancellation fires; the caller cancels mid-run.</summary>
    public static JsonNode? CancelCode()
    {
        var sawCancel = 0;
        var started = 0;
        var probe = new Probe(
            ToolCallScript("wait_for_cancel"),
            (_, cancel) =>
            {
                Volatile.Write(ref started, 1);
                for (var i = 0; i < 1000; i++)
                {
                    if (cancel.IsCancelled())
                    {
                        Volatile.Write(ref sawCancel, 1);
                        throw new IshException("operation cancelled", "stream_cancelled", new Dictionary<string, JsonElement>(), null);
                    }
                    Thread.Sleep(TimeSpan.FromMilliseconds(10));
                }
                return "never cancelled";
            });
        var token = new Cancellation();
        var canceller = new Thread(() =>
        {
            for (var i = 0; i < 1000; i++)
            {
                if (Volatile.Read(ref started) != 0) break;
                Thread.Sleep(TimeSpan.FromMilliseconds(5));
            }
            token.Cancel();
        });
        canceller.Start();
        var envelope = Run(probe, ToolRequest("wait_for_cancel"), token);
        canceller.Join();
        // The tool's thread may still be finishing after the run returned.
        for (var i = 0; i < 200; i++)
        {
            if (Volatile.Read(ref sawCancel) != 0) break;
            Thread.Sleep(TimeSpan.FromMilliseconds(10));
        }
        // A token already cancelled when the call starts.
        var precancelled = Run(
            new Probe(ToolCallScript("x"), (_, _) => "x"),
            Js.Obj(("user_prompt", "go")),
            token);
        return Js.Obj(
            ("stop_reason", Js.At(Js.At(envelope, "data"), "stop_reason")),
            ("tool_saw_cancel", Volatile.Read(ref sawCancel) != 0),
            ("precancelled_stop_reason", Js.At(Js.At(precancelled, "data"), "stop_reason")));
    }

    /// <summary>`host_failure_codes`: one host callback fails and the run ends with the catalogue code Rust decides
    /// from the failure: a coded error of a fatal tool code, a code the host reports from its model, a failing
    /// lifecycle hook or stream handler, and the failure texts Rust itself classifies (`HandlerTimeout:`, a missing
    /// status lookup).</summary>
    public static JsonNode? HostFailureCodes()
    {
        // (result key, failing callback, code the host reports, failure message)
        (string Name, string Via, string Code, string Message)[] scenarios =
        [
            ("ambiguity", "tool", "ambiguity", "host refused"),
            ("source_register_policy_error", "tool", "source_register_policy_error", "host refused"),
            ("trace_error", "model", "trace_error", "host refused"),
            ("lifecycle_hook_failed", "lifecycle", "", "host refused"),
            ("stream_handler_failed", "stream", "", "host refused"),
            ("handler_timeout", "lifecycle", "", "HandlerTimeout: host callback 'hook' did not complete within 5 ms"),
            ("status_lookup_not_provided", "lifecycle", "", "Status lookup required but not provided"),
            ("policy_callback", "policy", "ambiguity", "host refused"),
        ];
        var results = new JsonObject();
        foreach (var (name, via, code, message) in scenarios)
        {
            var probe = new Probe(ToolCallScript("lookup"), (_, _) => throw new IshException(message, code, new Dictionary<string, JsonElement>(), null));
            var request = Js.Clone(ToolRequest("lookup"));
            var handlers = ProbeHandlers(probe, request);
            handlers = via switch
            {
                "model" => handlers with { Model = Host.ModelHandlerOf(_ => throw new IshException(message, code, new Dictionary<string, JsonElement>(), null)) },
                "lifecycle" => handlers with { Lifecycle = Host.LifecycleHandlerOf(_ => throw new IshException(message, code, new Dictionary<string, JsonElement>(), null)) },
                "stream" => handlers with { Stream = Host.FailingStreamHandler(() => new IshException(message, code, new Dictionary<string, JsonElement>(), null)) },
                // the policy is asked about the tool call's literal argument before the tool runs
                "policy" => handlers with { PolicyDecision = Host.PolicyHandlerOf(_ => throw new IshException(message, code, new Dictionary<string, JsonElement>(), null)) },
                _ => handlers,
            };
            if (via == "policy") request!["sanitize_literal_arguments"] = true;
            var envelope = Host.Envelope(() => Host.RunAgent(request, handlers, null));
            results[name] = Js.Obj(("code", Js.At(envelope, "code")), ("error_type", ErrorType(EnvelopeCode(envelope))));
        }
        // the host's model reports a code with details: the run's error is the SDK's class of that code, with typed details
        (string Code, object Details)[] typed =
        [
            ("auth_required", new { variables = new[] { "OPENAI_API_KEY", "AZURE_AI_KEY" } }),
            ("interrupted", new { stop_reason = "interrupted" }),
            ("job_not_ended", new { job_id = "job-7" }),
        ];
        foreach (var (code, members) in typed)
        {
            var details = JsonSerializer.SerializeToElement(members).EnumerateObject().ToDictionary(member => member.Name, member => member.Value);
            var request = Js.Clone(ToolRequest("lookup"));
            var handlers = ProbeHandlers(new Probe(ToolCallScript("lookup"), (_, _) => throw new IshException("host refused", code, details, null)), request);
            handlers = handlers with { Model = Host.ModelHandlerOf(_ => throw new IshException("host refused", code, details, null)) };
            IshException? raised = null;
            try
            {
                Host.RunAgent(request, handlers, null);
            }
            catch (IshException error)
            {
                raised = error;
            }
            JsonNode? read = raised switch
            {
                AuthRequiredError error => Js.Obj(("variables", Js.FromEl(JsonSerializer.SerializeToElement(error.Details?.Variables)))),
                InterruptedError error => Js.Obj(("stop_reason", error.Details?.StopReason)),
                JobNotEndedError error => Js.Obj(("job_id", error.Details?.JobId)),
                _ => null,
            };
            results[code] = Js.Obj(("code", raised?.Code), ("error_type", ErrorType(raised?.Code)), ("typed_details", read));
        }
        return results;
    }

    /// <summary>`workflow_pending_raise`: a durable step needing approval, by default and with
    /// `raise_on_pending_approval`.</summary>
    public static JsonNode? WorkflowPendingRaise()
    {
        var created = Call("persistence.create", Js.Obj(("mode", "memory")));
        var handle = Js.Str(Js.Get(created, "data", "handle")) ?? "";
        Func<string, bool, JsonNode?> runSequence = (workflowId, raise) =>
        {
            var request = Js.Obj(
                ("workflow_id", workflowId), ("initial_state", Js.Obj(("n", 0))),
                ("graph", Js.Obj(
                    ("entry", "gate"),
                    ("nodes", Js.Arr(Js.Obj(("id", "gate"), ("kind", "step"), ("handler", "gate"), ("requires_approval", true)))),
                    ("edges", Js.Obj(("gate", Js.Arr("END")))))),
                ("raise_on_pending_approval", raise));
            return Host.Envelope(() =>
            {
                if (request is JsonObject body) body["handle"] = handle;
                return Bridge.RunGraph(request, new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal), Host.ToolHandlerOf((_name, input) => Js.Clone(input)));
            });
        };
        var @default = runSequence("u_errors_pending_default", false);
        var raised = runSequence("u_errors_pending_raise", true);
        Call("handle.close", Js.Obj(("handle", handle)));
        return Js.Obj(
            ("default_status", Js.Get(@default, "data", "status")),
            ("raise", Js.Obj(
                ("code", Js.At(raised, "code")),
                ("error_type", ErrorType(EnvelopeCode(raised))),
                ("message", Js.At(raised, "error")))));
    }

    /// <summary>`event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait through the SDK's Cancellation.</summary>
    public static JsonNode? EventBusWait()
    {
        var bus = Js.Clone(Js.Get(Call("events.create", Js.Obj()), "data", "handle"));
        var subscription = Js.Clone(Js.Get(Call("events.subscribe", Js.Obj(("handle", bus), ("pattern", "n"))), "data", "subscription"));
        var cancellation = new Cancellation();
        var canceller = Task.Run(() =>
        {
            Thread.Sleep(TimeSpan.FromMilliseconds(50));
            cancellation.Cancel();
        });
        string? code = null;
        // The class over the bus handle: released when it goes out of scope, as the Rust runner's attached object is.
        using (var attached = EventBus.Adopt(Js.Str(bus) ?? ""))
        {
            try
            {
                attached.Poll(Js.Str(subscription) ?? "", cancellation, waitMs: 10_000);
            }
            catch (IshException error)
            {
                code = error.Code;
            }
        }
        canceller.Wait();
        Call("handle.close", Js.Obj(("handle", bus)));
        return Js.Obj(("code", code));
    }

    /// <summary>`cancellation_wait`: `Cancellation.Wait(timeout)` for each timeout of the case. Rust decides how long a wait lasts (a negative
    /// or non-finite timeout is its invalid_argument error, a huge one waits the longest wait); a timeout with `cancel_after` is cancelled that
    /// many seconds in, so a wait that would last days ends at once.</summary>
    public static JsonNode? CancellationWait(JsonNode? testCase)
    {
        var results = new JsonObject();
        foreach (var item in ((JsonArray)Js.At(testCase, "timeouts")!).Select(entry => entry!.AsObject()))
        {
            var seconds = item["seconds"];
            double? timeout = seconds is null ? null : seconds.GetValueKind() == System.Text.Json.JsonValueKind.String ? double.NaN : seconds.GetValue<double>();
            var cancellation = new Cancellation();
            var cancelAfter = item["cancel_after"]?.GetValue<double>();
            using var timer = cancelAfter is null ? null : new Timer(_ => cancellation.Cancel(), null, TimeSpan.FromSeconds(cancelAfter.Value), Timeout.InfiniteTimeSpan);
            var label = item["label"]!.GetValue<string>();
            try
            {
                var waited = Runtime.WaitMilliseconds(timeout) > 0;
                var cancelled = cancellation.Wait(timeout);
                results[label] = Js.Obj(("cancelled", cancelled), ("waited", waited), ("code", null), ("message", null));
            }
            catch (IshException error)
            {
                results[label] = Js.Obj(("cancelled", null), ("waited", null), ("code", error.Code), ("message", error.Message));
            }
        }
        return results;
    }

    /// <summary>`json_numbers`: the case's numbers (integers of any size, a fraction) through untyped members, to Rust and back: as an
    /// event payload, and merged by Rust (`agent.request.layer`) into the request the typed response hands back; and a typed
    /// request with a NaN number, which the SDK sends as a bare NaN and Rust refuses.</summary>
    public static JsonNode? JsonNumbers(JsonNode? testCase)
    {
        var numbers = Js.At(testCase, "numbers");
        var integers = (JsonObject)Js.At(numbers, "integers")!;
        JsonObject Members()
        {
            var members = new JsonObject();
            foreach (var (name, text) in integers) members[name] = Js.Parse(Js.Str(text)!);
            members["fraction"] = Js.Clone(Js.At(numbers, "fraction"));
            return members;
        }
        var bus = Js.Clone(Js.Get(Call("events.create", Js.Obj()), "data", "handle"));
        var subscription = Js.Clone(Js.Get(Call("events.subscribe", Js.Obj(("handle", bus), ("pattern", "n"))), "data", "subscription"));
        Call("events.publish", Js.Obj(("handle", bus), ("topic", "n"), ("payload", Members())));
        var polled = Call("events.poll", Js.Obj(("subscription", subscription)));
        var message = Js.Str(Js.At(Js.Get(polled, "data", "messages"), 0)) ?? "";
        var exact = integers.All(pair => message.Contains(Js.Str(pair.Value)!, StringComparison.Ordinal));
        var layered = Call(
            "agent.request.layer",
            Js.Obj(("layers", Js.Arr(Js.Obj(("numbers", Members())), Js.Obj(("other", true))))));
        var roundTrip = new JsonObject();
        if (Js.Get(layered, "data", "request", "numbers") is JsonObject seen)
        {
            foreach (var (name, value) in seen)
            {
                var text = value?.ToJsonString() ?? "";
                roundTrip[name] = value is JsonValue && text.IndexOfAny(['.', 'e', 'E', '"']) < 0 ? JsonValue.Create(text) : Js.Clone(value);
            }
        }
        var typedRoundTrip = new JsonObject();
        foreach (var (name, text) in (JsonObject)Js.At(numbers, "typed_integers")!)
        {
            var resp = Host.Invoke("runner.options.validate", Js.Obj(("worker_id", long.Parse(Js.Str(text)!))));
            typedRoundTrip[name] = Js.I64(Js.At(resp, "worker_id"))?.ToString();
        }
        JsonNode? nanCode = null;
        JsonNode? nanMessage = null;
        // The typed request holds a NaN, which JSON cannot: it is handed to the call, not written as a payload first.
        var published = new Ish.Harness.Types.EventsPublishRequest { Handle = Js.Str(bus)!, Topic = "n", Payload = new Dictionary<string, object?> { ["n"] = double.NaN } };
        var nan = Host.Envelope(() => { Core.Call<Ish.Harness.Types.EventsPublishResponse>("events.publish", published); return null; });
        nanCode = Js.Clone(Js.At(nan, "code"));
        nanMessage = Js.Clone(Js.At(nan, "error"));
        Call("handle.close", Js.Obj(("handle", bus)));
        return Js.Obj(
            ("big_integer_exact", exact),
            ("round_trip", roundTrip),
            ("typed_round_trip", typedRoundTrip),
            ("nan", Js.Obj(("code", nanCode), ("message", nanMessage))));
    }

    /// <summary>`wire_contract`: an A2A message the history could not decode is refused by Rust (every SDK then
    /// decodes the history the same), and an error prints as Rust's message, the same text in every SDK.</summary>
    public static JsonNode? WireContract()
    {
        (JsonNode? Data, JsonNode? Refusal) Attempt(string operation, JsonNode? payload)
        {
            try
            {
                return (Host.Call(operation, payload), null);
            }
            catch (IshException error)
            {
                return (null, Js.Obj(
                    ("refused", true),
                    ("code", error.Code),
                    ("message", error.Message),
                    ("printed", error.ToString())));
            }
        }

        JsonNode OrNotRefused(JsonNode? refusal) =>
            refusal ?? Js.Obj(("refused", false), ("code", null), ("message", null), ("printed", null));

        var handle = Js.Clone(Js.Get(Attempt("a2a.create", Js.Obj()).Data, "handle"));
        var message = Js.Clone(Js.Get(
            Attempt("a2a.message.create", Js.Obj(("handle", handle), ("sender", "a"), ("recipient", "b"), ("action", "query"), ("payload", Js.Obj(("x", 1))))).Data,
            "message"));
        JsonNode Without(string member)
        {
            var copy = Js.Clone(message)!.AsObject();
            copy.Remove(member);
            return copy;
        }

        var appended = Attempt("a2a.message.append", Js.Obj(("handle", handle), ("message", Js.Clone(message))));
        var noId = Attempt("a2a.message.append", Js.Obj(("handle", handle), ("message", Without("message_id"))));
        var noTimestamp = Attempt("a2a.message.append", Js.Obj(("handle", handle), ("message", Without("timestamp"))));
        var noSender = Attempt("a2a.message.append", Js.Obj(("handle", handle), ("message", Without("sender"))));
        var noRecipient = Attempt("a2a.message.append", Js.Obj(("handle", handle), ("message", Without("recipient"))));
        var history = Attempt("a2a.history", Js.Obj(("handle", handle)));
        var unknown = Attempt("a2a.history", Js.Obj(("handle", "no-such-handle")));
        Attempt("handle.close", Js.Obj(("handle", handle)));
        var entries = Js.Get(history.Data, "messages")?.AsArray() ?? new JsonArray();
        var idsAreText = entries.All(entry => !string.IsNullOrEmpty(Js.Str(Js.At(entry, "message_id"))));
        var run = Host.RunAgent(
            Host.AgentRequest(Js.Obj(("user_prompt", "go"))),
            new AgentHandlers { Model = Host.ModelHandlerOf(_ => Js.Obj(("content", "done"), ("prompt_tokens", 5), ("completion_tokens", 2), ("reasoning_tokens", 3))) }, null);
        var paused = new ApprovalRequiredError(
            "Approval required: sign-off",
            new ApprovalRequiredDetails
            {
                Reason = "sign-off",
                Action = new ToolInvocation
                {
                    Name = "ship",
                    Arguments = JsonNode.Parse("{\"x\":1}")!.AsObject(),
                    Id = "c1",
                },
            });
        var action = paused.Details!.Action!;
        var approves = Js.Bool(Js.At(Host.Invoke("approval.actions.validate", Js.Obj(("approved_actions", Js.Arr(Host.ToJson(action))))), "valid"));
        return Js.Obj(
            ("typed_run", Js.Obj(("reasoning_tokens", Js.At(run, "reasoning_tokens")), ("cost_estimate_complete", Js.At(run, "cost_estimate_complete")), ("verification_status", Js.At(Js.At(run, "verification"), "status")))),
            ("approval_action", Js.Obj(("name", action.Name), ("id", action.Id), ("arguments", Js.FromEl(Codec.ToElement(action.Arguments))), ("approves", approves))),
            ("appended", Js.Clone(Js.Get(appended.Data, "appended"))),
            ("filled", Js.Obj(("without_message_id", noId.Refusal is null), ("without_timestamp", noTimestamp.Refusal is null))),
            ("refused", Js.Obj(("without_sender", OrNotRefused(noSender.Refusal)), ("without_recipient", OrNotRefused(noRecipient.Refusal)))),
            ("history_count", entries.Count),
            ("history_ids_are_text", idsAreText),
            ("unknown_handle", OrNotRefused(unknown.Refusal)));
    }
}

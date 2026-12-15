// The runner's probes of the error, streaming and cancellation contract (u-errors), port of sdks/conformance/rust/src/uerrors.rs:
// each returns the `<kind>_results` value of its case kind. They drive the SDK's agent calls with a scripted host model and host
// tool, so they need no mock server.
using System.Text.Json.Nodes;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public static class UErrors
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
        public readonly Func<JsonNode?, CancellationToken, string> Tool;

        public Probe(List<JsonNode?> script, Func<JsonNode?, CancellationToken, string> tool)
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
    private static JsonNode? RunRaw(Probe probe, JsonNode? request, CancellationToken? cancel)
    {
        request = Js.Clone(request);
        var handlers = ProbeHandlers(probe, request);
        return Host.RunAgent(request, handlers, cancel);
    }

    /// <summary>The error envelope or `{"ok": true, ...}` of a run.</summary>
    private static JsonNode Run(Probe probe, JsonNode? request, CancellationToken? cancel) =>
        Host.Envelope(() => RunRaw(probe, request, cancel));

    private static JsonNode Call(string op, JsonNode? payload) => Host.CallEnvelope(op, payload);

    /// <summary>`host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details
    /// `{reason: "needs sign-off"}`.</summary>
    public static JsonNode? HostToolApproval()
    {
        var probe = new Probe(
            ToolCallScript("ship"),
            (_, _) => throw new IshException(
                "Approval required: needs sign-off",
                "approval_required",
                new Dictionary<string, System.Text.Json.JsonElement> { ["reason"] = Js.El("needs sign-off") }));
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
        return Js.Obj(
            ("error_type", ErrorType(EnvelopeCode(envelope))),
            ("code", Js.At(envelope, "code")),
            ("message", Js.At(envelope, "error")),
            ("cause_is_original", caused));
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

    /// <summary>`stream_pull`: a streamed run with one tool call starts at the first pull; an early stop closes
    /// the stream and the run ends without an error raised.</summary>
    public static JsonNode? StreamPull()
    {
        Func<Probe, AgentStream> streamRequest = probe =>
        {
            JsonNode? request = ToolRequest("lookup");
            var handlers = ProbeHandlers(probe, request);
            return Host.SharedClient().AgentStream(Host.AgentRequest(request), handlers);
        };
        var probe = new Probe(ToolCallScript("lookup"), (_, _) => "found");
        var stream = streamRequest(probe);
        Thread.Sleep(TimeSpan.FromMilliseconds(100));
        var modelCallsBeforeFirstPull = Interlocked.Read(ref probe.ModelCalls);
        var eventTypes = new JsonArray();
        while (true)
        {
            IReadOnlyDictionary<string, System.Text.Json.JsonElement>? item;
            try
            {
                item = stream.Next();
            }
            catch (IshException)
            {
                break;
            }
            if (item is null) break;
            eventTypes.Add(item.TryGetValue("event_type", out var eventType) ? Js.FromEl(eventType) : null);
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
        var result = Js.Obj(
            ("model_calls_before_first_pull", modelCallsBeforeFirstPull),
            ("event_types", eventTypes),
            ("early_stop", Js.Obj(("events_seen", eventsSeen), ("closed", closed), ("next_after_close", nextAfterClose), ("result_after_close", resultAfterClose))));
        // Rust drops the streams at the end of the scope, the later one first.
        stream2.Dispose();
        stream.Dispose();
        return result;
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
                    if (cancel.IsCancellationRequested)
                    {
                        Volatile.Write(ref sawCancel, 1);
                        throw new IshException("operation cancelled", "stream_cancelled");
                    }
                    Thread.Sleep(TimeSpan.FromMilliseconds(10));
                }
                return "never cancelled";
            });
        var token = new CancellationTokenSource();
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
        var envelope = Run(probe, ToolRequest("wait_for_cancel"), token.Token);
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
            token.Token);
        return Js.Obj(
            ("code", Js.At(envelope, "code")),
            ("error_type", ErrorType(EnvelopeCode(envelope))),
            ("tool_saw_cancel", Volatile.Read(ref sawCancel) != 0),
            ("precancelled_code", Js.At(precancelled, "code")));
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
        ];
        var results = new JsonObject();
        foreach (var (name, via, code, message) in scenarios)
        {
            var probe = new Probe(ToolCallScript("lookup"), (_, _) => throw new IshException(message, code));
            var request = Js.Clone(ToolRequest("lookup"));
            var handlers = ProbeHandlers(probe, request);
            handlers = via switch
            {
                "model" => handlers with { Model = Host.ModelHandlerOf(_ => throw new IshException(message, code)) },
                "lifecycle" => handlers with { Lifecycle = Host.LifecycleHandlerOf(_ => throw new IshException(message, code)) },
                "stream" => handlers with { Stream = StreamHandler.Blocking((_, _) => throw new IshException(message, code)) },
                _ => handlers,
            };
            var envelope = Host.Envelope(() => Host.RunAgent(request, handlers, null));
            results[name] = Js.Obj(("code", Js.At(envelope, "code")), ("error_type", ErrorType(EnvelopeCode(envelope))));
        }
        return results;
    }

    /// <summary>`workflow_pending_raise`: a durable step needing approval, by default and with
    /// `raise_on_pending_approval`.</summary>
    public static JsonNode? WorkflowPendingRaise()
    {
        var created = Call("persistence.create", Js.Obj(("mode", "Memory")));
        var handle = Js.Str(Js.Get(created, "data", "handle")) ?? "";
        var workflow = DurableWorkflow.Borrow(Host.SharedClient(), handle, new DurableWorkflowOptions());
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
                var typed = Host.Typed<WorkflowGraphRunRequest>(request);
                return Host.ToJson(workflow.RunGraph(
                    typed,
                    new SortedDictionary<string, ToolHandler>(StringComparer.Ordinal),
                    Host.ToolHandlerOf((_name, input) => Js.Clone(input))));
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

    /// <summary>`event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait through the native
    /// cancellation token its `cancellation_token` member names (the typed request carries the raw token id).</summary>
    public static JsonNode? EventBusWait()
    {
        var bus = Js.Clone(Js.Get(Call("events.create", Js.Obj()), "data", "handle"));
        var subscription = Js.Clone(Js.Get(Call("events.subscribe", Js.Obj(("handle", bus))), "data", "subscription"));
        var token = Ish.Harness.Native.Library.CancellationTokenCreate();
        var canceller = Task.Run(() =>
        {
            Thread.Sleep(TimeSpan.FromMilliseconds(100));
            Ish.Harness.Native.Library.CancellationTokenCancelId(token);
        });
        var polled = Call(
            "events.poll",
            Js.Obj(("subscription", subscription), ("wait_ms", 10_000), ("cancellation_token", token)));
        canceller.Wait();
        Ish.Harness.Native.Library.CancellationTokenRelease(token);
        Call("handle.close", Js.Obj(("handle", bus)));
        return Js.Obj(("code", Js.At(polled, "code")));
    }

    /// <summary>`json_numbers`: an integer beyond 2^53 through an untyped field (an event payload), and a
    /// payload with a NaN (the SDK's non-finite marker, which it sends as a bare NaN).</summary>
    public static JsonNode? JsonNumbers()
    {
        var bus = Js.Clone(Js.Get(Call("events.create", Js.Obj()), "data", "handle"));
        var subscription = Js.Clone(Js.Get(Call("events.subscribe", Js.Obj(("handle", bus))), "data", "subscription"));
        Call(
            "events.publish",
            Js.Obj(("handle", bus), ("topic", "n"), ("payload", Js.Obj(("n", 9007199254740993UL)))));
        var polled = Call("events.poll", Js.Obj(("subscription", subscription)));
        var message = Js.Str(Js.At(Js.Get(polled, "data", "messages"), 0)) ?? "";
        var exact = message.Contains("9007199254740993", StringComparison.Ordinal);
        var nanMarker = "\u0000ish:NaN\u0000";
        var nan = Call(
            "events.publish",
            Js.Obj(("handle", bus), ("topic", "n"), ("payload", Js.Obj(("n", nanMarker)))));
        Call("handle.close", Js.Obj(("handle", bus)));
        return Js.Obj(
            ("big_integer_exact", exact),
            ("nan", Js.Obj(("code", Js.At(nan, "code")), ("message", Js.At(nan, "error")))));
    }
}

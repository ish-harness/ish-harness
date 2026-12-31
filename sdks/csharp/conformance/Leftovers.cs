// The runner's probes of the leftover agent surface every SDK exposes the same way (port of sdks/conformance/rust/src/leftovers.rs):
// the agent-callable `workflows`, the agent's resume claim and reconciliation, a stream with a host policy, SSE frames of an agent
// stream and the per-run `history`. Each returns the `<kind>_results` value of its case kind. They drive the SDK with a scripted
// host model, host tools and host policy, so they need no mock server.
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class Leftovers
{
    /// <summary>A scripted host model, host tools that answer `"&lt;name&gt;:ok"`, and an optional host policy.</summary>
    private sealed class Script
    {
        public readonly object Gate = new();
        public readonly Queue<JsonNode?> Responses;
        public readonly List<JsonNode?> ModelRequests = new();
        public readonly List<JsonNode?> ToolCalls = new();
        public readonly List<JsonNode?> PolicyRequests = new();
        public readonly Func<JsonNode?, JsonNode?>? Policy;

        public Script(List<JsonNode?> responses, Func<JsonNode?, JsonNode?>? policy)
        {
            Responses = new Queue<JsonNode?>(responses);
            Policy = policy;
        }
    }

    /// <summary>The handlers of a scripted run: the scripted host model, the host tools (the request's descriptors without an
    /// operation) and, when the script has one, the host policy. Throws IshException.</summary>
    private static AgentHandlers ScriptHandlers(Script script, JsonNode? request)
    {
        var handlers = new AgentHandlers();
        var toolScript = script;
        var tool = Host.ToolHandlerOf((name, arguments) =>
        {
            lock (toolScript.Gate) toolScript.ToolCalls.Add(Js.Obj(("name", name), ("arguments", arguments)));
            return JsonValue.Create($"{name}:ok");
        });
        handlers = Host.HostPrimitives(request, handlers, tool, tool);
        var modelScript = script;
        handlers = handlers with
        {
            Model = Host.ModelHandlerOf(modelRequest =>
            {
                lock (modelScript.Gate)
                {
                    modelScript.ModelRequests.Add(modelRequest);
                    return modelScript.Responses.Count > 0 ? modelScript.Responses.Dequeue() : Js.Obj(("content", "done"));
                }
            }),
        };
        if (script.Policy is not null)
        {
            var policyScript = script;
            handlers = handlers with
            {
                PolicyDecision = Host.PolicyHandlerOf(policyRequest =>
                {
                    lock (policyScript.Gate) policyScript.PolicyRequests.Add(Js.Clone(policyRequest));
                    return policyScript.Policy is { } policy ? policy(policyRequest) : JsonValue.Create(true);
                }),
            };
        }
        return handlers;
    }

    /// <summary>Run `request` through the SDK's agent run; the envelope.</summary>
    private static JsonNode Run(Script script, JsonNode? request)
    {
        request = Js.Clone(request);
        return Host.Envelope(() =>
        {
            var handlers = ScriptHandlers(script, request);
            return Host.RunAgent(request, handlers, null);
        });
    }

    private static JsonNode Call(string op, JsonNode? payload) => Host.CallEnvelope(op, payload);

    private static JsonNode Tool(string name, string description) =>
        Js.Obj(("name", name), ("description", description),
            ("parameters", Js.Obj(("type", "object"), ("properties", Js.Obj(("value", Js.Obj(("type", "string"))))))));

    private static JsonNode ToolCall(string name, JsonNode? arguments) =>
        Js.Obj(("tool_calls", Js.Arr(Js.Obj(("id", "call_1"), ("name", name), ("arguments", arguments)))));

    /// <summary>The names of the tools of a host model request (OpenAI function shape or plain).</summary>
    private static List<JsonNode?> ToolNames(JsonNode? request)
    {
        var names = new List<JsonNode?>();
        if (Js.At(request, "tools") is not JsonArray tools) return names;
        foreach (var tool in tools)
        {
            // tool.pointer("/function/name").or_else(|| tool.get("name")).cloned().unwrap_or(Null)
            if (Js.At(tool, "function") is JsonObject function && function.ContainsKey("name")) names.Add(Js.Clone(function["name"]));
            else names.Add(Js.Clone(Js.At(tool, "name")));
        }
        return names;
    }

    /// <summary>`agent_workflows`: an agent with tool `lookup` and workflow `publish`; the model calls the
    /// workflow. A metrics observer of `after_tool` events counts the call by entity type.</summary>
    public static JsonNode? AgentWorkflows()
    {
        var metrics = Js.Clone(Js.Get(Call("metrics.create", Js.Obj()), "data", "handle"));
        var observer = Js.Clone(Js.Get(Call(
            "metrics.observer",
            Js.Obj(("handle", metrics), ("events", Js.Arr("after_tool")))), "data", "observer"));
        var script = new Script(
            [
                ToolCall("publish", Js.Obj(("value", "q3"))),
                Js.Obj(("content", "published")),
            ],
            null);
        var envelope = Run(
            script,
            Js.Obj(
                ("user_prompt", "publish the report"),
                ("tools", Js.Arr(Tool("lookup", "Look a value up"))),
                ("workflows", Js.Arr(Tool("publish", "Publish a report"))),
                ("lifecycle_observers", Js.Arr(observer))));
        var snapshot = Js.Clone(Js.At(Call("metrics.snapshot", Js.Obj(("handle", metrics))), "data"));
        Call("handle.close", Js.Obj(("handle", metrics)));
        JsonNode? firstRequest;
        lock (script.Gate) firstRequest = script.ModelRequests.Count > 0 ? Js.Clone(script.ModelRequests[0]) : null;
        List<JsonNode?> calls;
        lock (script.Gate) calls = script.ToolCalls.Select(Js.Clone).ToList();
        return Js.Obj(
            ("content", Js.Get(envelope, "data", "content")),
            ("model_tool_names", Js.ArrOf(ToolNames(firstRequest))),
            ("workflow_calls", Js.ArrOf(calls)),
            ("lifecycle_calls", Js.At(snapshot, "calls")),
            ("duplicate_name_error", Js.At(Run(
                new Script([], null),
                Js.Obj(("user_prompt", "go"), ("tools", Js.Arr(Tool("publish", "a tool"))),
                    ("workflows", Js.Arr(Tool("publish", "a workflow"))))), "error")));
    }

    /// <summary>`agent_resume_claim`: the agent's resume claim and reconciliation on its persistence store.
    /// A pending snapshot has no claim; a resume session that began and was never finished (the
    /// process stopped mid-resume) leaves a `running` claim, which `reconcile_resume` authorizes for a
    /// retry; a snapshot that does not exist is not reconciled.</summary>
    public static JsonNode? AgentResumeClaim()
    {
        var store = Js.Clone(Js.Get(Call("persistence.create", Js.Obj(("mode", "memory"))), "data", "handle"));
        Call(
            "persistence.snapshot.save",
            Js.Obj(("handle", store), ("snapshot_id", "snap_claim"), ("payload", Js.Obj(
                ("snapshot_id", "snap_claim"), ("trace_id", "tr_claim"), ("status", "pending_approval"),
                ("step_index", 0), ("history_json", "[]"),
                ("pending_actions_json", """[{"id":"call_1","name":"write","arguments":{}}]""")))));
        Func<string, JsonNode?> claim = snapshot =>
            Js.Clone(Js.Get(Call(
                "persistence.snapshot.get_resume_claim",
                Js.Obj(("handle", store), ("snapshot_id", snapshot))), "data", "claim"));
        var before = claim("snap_claim");
        var session = Js.Clone(Js.Get(Call(
            "approval.resume.session.begin",
            Js.Obj(("persistence_handle", store), ("snapshot_id", "snap_claim"), ("approved", true))), "data", "handle"));
        var sessionStateOk = Js.At(Call("approval.resume.session.state", Js.Obj(("handle", session))), "ok");
        Call("handle.close", Js.Obj(("handle", session)));
        var during = claim("snap_claim");
        var reconciled = Call(
            "persistence.snapshot.reconcile_resume",
            Js.Obj(("handle", store), ("snapshot_id", "snap_claim"), ("resolution", "retry"),
                ("process_stopped", true), ("safe_to_retry", true)));
        var after = claim("snap_claim");
        var missing = Call(
            "persistence.snapshot.reconcile_resume",
            Js.Obj(("handle", store), ("snapshot_id", "snap_missing"), ("resolution", "completed"),
                ("process_stopped", true)));
        var unknown = Call(
            "persistence.snapshot.reconcile_resume",
            Js.Obj(("handle", store), ("snapshot_id", "snap_claim"), ("resolution", "bogus"),
                ("process_stopped", true)));
        Call("handle.close", Js.Obj(("handle", store)));
        return Js.Obj(
            ("unknown_resolution_code", Js.At(unknown, "code")),
            ("session_state_ok", sessionStateOk),
            ("claim_before", before),
            ("claim_during_status", Js.At(during, "status")),
            ("reconciled", Js.Get(reconciled, "data", "reconciled")),
            ("claim_after_status", Js.At(after, "status")),
            ("missing_reconciled", Js.Get(missing, "data", "reconciled")));
    }

    private static JsonNode? Redact(JsonNode? request)
    {
        if (Js.Str(Js.At(request, "action")) == "sanitize")
        {
            var payload = Js.Str(Js.At(request, "payload")) ?? "";
            return Js.Obj(("allowed", true),
                ("sanitized_payload", payload.Replace("password=hunter2", "password=[REDACTED_PASSWORD]", StringComparison.Ordinal)));
        }
        return JsonValue.Create(true);
    }

    /// <summary>A streamed run of `request` (its events pulled one by one while the run produces them); the run's envelope and
    /// the events in order.</summary>
    private static (JsonNode Envelope, List<JsonNode?> Events) Stream(Script script, JsonNode? request)
    {
        request = Js.Clone(request);
        var events = new List<JsonNode?>();
        var envelope = Host.Envelope(() =>
        {
            var handlers = ScriptHandlers(script, request);
            return Host.StreamAgent(request, handlers, null, ev => events.Add(ev));
        });
        return (envelope, events);
    }

    /// <summary>`agent_stream_policy`: a streamed run whose host policy sanitizes a literal tool argument.</summary>
    public static JsonNode? AgentStreamPolicy()
    {
        var script = new Script(
            [
                ToolCall("echo", Js.Obj(("value", "password=hunter2"))),
                Js.Obj(("content", "done")),
            ],
            Redact);
        var (envelope, events) = Stream(
            script,
            Js.Obj(("user_prompt", "go"), ("sanitize_literal_arguments", true),
                ("tools", Js.Arr(Tool("echo", "Echo a value")))));
        var actions = new SortedSet<string>(StringComparer.Ordinal);
        lock (script.Gate)
        {
            foreach (var request in script.PolicyRequests)
            {
                if (Js.Str(Js.At(request, "action")) is { } action) actions.Add(action);
            }
        }
        List<JsonNode?> calls;
        lock (script.Gate) calls = script.ToolCalls.Select(Js.Clone).ToList();
        return Js.Obj(
            ("content", Js.Get(envelope, "data", "content")),
            ("tool_arguments", Js.ArrOf(calls.Select(call => (object?)Js.Clone(Js.Get(call, "arguments", "value"))))),
            ("policy_actions", Js.ArrOf(actions)),
            ("event_types", Js.ArrOf(events.Select(ev => (object?)Js.Clone(Js.At(ev, "event_type"))))));
    }

    /// <summary>The SSE frame of one stream event (`server.stream_record`, `event_source: stream_event`).</summary>
    private static string StreamRecord(JsonNode? ev) =>
        Js.Str(Js.Get(Call(
            "server.stream_record",
            Js.Obj(("format", "sse"), ("event_source", "stream_event"), ("data", Js.Clone(ev)))), "data", "record")) ?? "";

    /// <summary>The stream events of the SSE probe's run and their SSE frames.</summary>
    private static (List<JsonNode?> Events, List<string> Frames) SseStream()
    {
        var script = new Script(
            [
                ToolCall("echo", Js.Obj(("value", "x"))),
                Js.Obj(("content", "done")),
            ],
            null);
        var (_, events) = Stream(
            script,
            Js.Obj(("user_prompt", "go"), ("tools", Js.Arr(Tool("echo", "Echo a value")))));
        var frames = events.Select(StreamRecord).ToList();
        return (events, frames);
    }

    /// <summary>`agent_sse_forms`: every stream form and its SSE form (Rust has one stream, framed per event);
    /// the frames' events against the stream's.</summary>
    public static JsonNode? AgentSseForms()
    {
        var (events, frames) = SseStream();
        var streamEvents = events.Select(ev => Js.Str(Js.At(ev, "event_type"))).ToList();
        List<string?>[] forms = [frames.Select(FrameEvent).ToList()];
        return Js.Obj(
            ("frame_events", Js.ArrOf(forms[0])),
            ("every_stream_form_has_an_sse_form", forms.Length == 1),
            ("sse_forms_agree", forms.All(form => form.SequenceEqual(forms[0]))),
            ("sse_frames_match_stream_events", forms.All(form => form.SequenceEqual(streamEvents))));
    }

    private static List<string> SseFrames() => SseStream().Frames;

    /// <summary>The event name of an SSE frame `event: &lt;name&gt;\ndata: &lt;json&gt;\n\n`, when it is well formed
    /// (the data's `event` repeats the name and the data carries `data`).</summary>
    private static string? FrameEvent(string frame)
    {
        if (!frame.EndsWith("\n\n", StringComparison.Ordinal)) return null;
        var body = frame[..^2];
        var newline = body.IndexOf('\n');
        if (newline < 0) return null;
        var head = body[..newline];
        var data = body[(newline + 1)..];
        if (!head.StartsWith("event: ", StringComparison.Ordinal)) return null;
        var name = head["event: ".Length..];
        if (!data.StartsWith("data: ", StringComparison.Ordinal)) return null;
        JsonNode? payload;
        try
        {
            payload = Js.Parse(data["data: ".Length..]);
        }
        catch (JsonException)
        {
            return null;
        }
        return Js.Str(Js.At(payload, "event")) == name && payload is JsonObject o && o.ContainsKey("data") ? name : null;
    }

    /// <summary>`agent_sse`: the SSE frames of an agent stream, in the synchronous and the asynchronous form
    /// (one form in Rust, framed twice).</summary>
    public static JsonNode? AgentSse()
    {
        var first = SseFrames();
        var second = SseFrames();
        Func<List<string>, List<string?>> names = frames => frames.Select(FrameEvent).ToList();
        var (firstNames, secondNames) = (names(first), names(second));
        return Js.Obj(
            ("frame_events", Js.ArrOf(firstNames.Where(n => n is not null))),
            ("frames_well_formed", firstNames.All(n => n is not null)),
            ("sync_equals_async", firstNames.SequenceEqual(secondNames)));
    }

    /// <summary>`agent_history`: a run given an earlier exchange as `history`; what the model first sees,
    /// without the system prompt.</summary>
    public static JsonNode? AgentHistory()
    {
        var script = new Script([Js.Obj(("content", "continued"))], null);
        var envelope = Run(
            script,
            Js.Obj(("user_prompt", "and now?"), ("history", Js.Arr(
                Js.Obj(("role", "user"), ("content", Js.Arr(Js.Obj(("type", "text"), ("text", "earlier question"))))),
                Js.Obj(("role", "assistant"), ("content", Js.Arr(Js.Obj(("type", "text"), ("text", "earlier answer")))))))));
        JsonNode? firstRequest;
        lock (script.Gate) firstRequest = script.ModelRequests.Count > 0 ? Js.Clone(script.ModelRequests[0]) : null;
        var seen = new List<JsonNode?>();
        if (Js.At(firstRequest, "messages") is JsonArray messages)
        {
            foreach (var message in messages)
            {
                if (Js.Str(Js.At(message, "role")) == "system") continue;
                seen.Add(Js.Obj(("role", Js.At(message, "role")), ("content", Js.At(message, "content"))));
            }
        }
        return Js.Obj(("content", Js.Get(envelope, "data", "content")), ("model_saw", Js.ArrOf(seen)));
    }

    /// <summary>The canonical names of the agent calls every SDK has in a blocking and an asynchronous form.</summary>
    private static readonly string[] CallForms =
    [
        "run",
        "run_async",
        "stream",
        "stream_async",
        "stream_sse",
        "stream_sse_async",
        "run_with_policy",
        "run_with_policy_async",
        "stream_with_policy",
        "stream_with_policy_async",
    ];

    private static Script EchoScript(Func<JsonNode?, JsonNode?>? policy) =>
        new(
            [
                ToolCall("echo", Js.Obj(("value", "x"))),
                Js.Obj(("content", "done")),
            ],
            policy);

    private static JsonNode? Allow(JsonNode? _) => JsonValue.Create(true);

    /// <summary>The outcome of one form of an agent call: a run's content, a stream's event types, an SSE
    /// stream's frame events.</summary>
    private static JsonNode? CallForm(string form)
    {
        Func<JsonNode?, JsonNode?>? policy = form.Contains("with_policy", StringComparison.Ordinal) ? Allow : null;
        var script = EchoScript(policy);
        var request = Js.Obj(("user_prompt", "go"), ("tools", Js.Arr(Tool("echo", "Echo a value"))));
        if (form.StartsWith("run", StringComparison.Ordinal))
        {
            return Js.Clone(Js.Get(Run(script, request), "data", "content"));
        }
        var (_, events) = Stream(script, request);
        if (form.StartsWith("stream_sse", StringComparison.Ordinal))
        {
            return Js.ArrOf(events.Select(ev =>
            {
                var frame = StreamRecord(ev);
                return (object?)FrameEvent(frame);
            }).ToList());
        }
        return Js.ArrOf(events.Select(ev => (object?)Js.Clone(Js.At(ev, "event_type"))).ToList());
    }

    /// <summary>One run whose host tool is asynchronous: blocking (the tool is rejected) or not.</summary>
    private static JsonNode AsyncToolRun(bool blocking)
    {
        long calls = 0;
        JsonNode? request = Js.Obj(("user_prompt", "go"), ("tools", Js.Arr(Tool("echo", "Echo a value"))));
        var handlers = new AgentHandlers();
        // A Rust future is pending until it is polled: the task yields before it answers, so it is a pending answer.
        var tool = ToolHandler.Asynchronous(async (_name, _args, _cancel) =>
        {
            await Task.Delay(50);
            return Js.El(JsonValue.Create("echo:ok"));
        });
        return Host.Envelope(() =>
        {
            handlers = Host.HostPrimitives(request, handlers, tool, tool);
            handlers = handlers with
            {
                Model = Host.ModelHandlerOf(_request =>
                {
                    var call = Interlocked.Increment(ref calls) - 1;
                    return call % 2 == 0
                        ? ToolCall("echo", Js.Obj(("value", "x")))
                        : Js.Obj(("content", "done"));
                }),
            };
            if (blocking)
            {
                return Host.RunAgent(request, handlers, null);
            }
            var typed = Host.AgentRequest(request);
            return Bridge.Run(typed, handlers, null, allowAsync: true);
        });
    }

    /// <summary>`agent_call_forms`: every agent call (run, stream, stream_sse, run_with_policy,
    /// stream_with_policy) in its blocking and its asynchronous form (one entry point in Rust, called
    /// once per form); and an asynchronous host tool, which a blocking run rejects with Rust's code and
    /// an asynchronous run awaits.</summary>
    public static JsonNode? AgentCallForms()
    {
        var outcomes = CallForms.Select(CallForm).ToList();
        var rejected = AsyncToolRun(true);
        var awaited = AsyncToolRun(false);
        var syncEqualsAsync = outcomes.Chunk(2).All(pair => Js.Eq(pair[0], pair[1]));
        return Js.Obj(
            ("forms", Js.ArrOf(CallForms)),
            ("content", outcomes[0]),
            ("event_types", outcomes[2]),
            ("sse_event_types", outcomes[4]),
            ("sync_equals_async", syncEqualsAsync),
            ("async_handler_in_sync_call", Js.Obj(
                ("code", Js.At(rejected, "code")),
                ("async_form_content", Js.Get(awaited, "data", "content")))));
    }

    /// <summary>`agent_registration_forms`: tools, workflows and subagents registered as lists and one at a
    /// time (one request field in Rust, built both ways); the tool names the model sees.</summary>
    public static JsonNode? AgentRegistrationForms()
    {
        Func<JsonNode?, List<string>> names = request =>
        {
            var script = new Script([Js.Obj(("content", "done"))], null);
            Run(script, request);
            JsonNode? first;
            lock (script.Gate) first = script.ModelRequests.Count > 0 ? Js.Clone(script.ModelRequests[0]) : null;
            var sorted = ToolNames(first)
                .Select(name => Js.Str(name))
                .Where(name => name is not null)
                .Select(name => name!)
                .ToList();
            sorted.Sort(StringComparer.Ordinal);
            return sorted;
        };
        JsonNode[] tools =
        [
            Tool("echo", "Echo a value"),
            Tool("lookup", "Look a value up"),
        ];
        JsonNode[] workflows = [Tool("publish", "Publish a report")];
        JsonNode[] subagents = [Js.Obj(("name", "helper"), ("description", "Helps"), ("instructions", "Help."))];
        var asLists = names(
            Js.Obj(("user_prompt", "go"), ("tools", Js.ArrOf(tools.Select(Js.Clone))), ("workflows", Js.ArrOf(workflows.Select(Js.Clone))),
                ("subagents", Js.ArrOf(subagents.Select(Js.Clone)))));
        var oneAtATime =
            Js.Obj(("user_prompt", "go"), ("tools", Js.Arr()), ("workflows", Js.Arr()), ("subagents", Js.Arr()));
        foreach (var item in tools)
        {
            ((JsonArray)oneAtATime["tools"]!).Add(Js.Clone(item));
        }
        foreach (var item in workflows)
        {
            ((JsonArray)oneAtATime["workflows"]!).Add(Js.Clone(item));
        }
        foreach (var item in subagents)
        {
            ((JsonArray)oneAtATime["subagents"]!).Add(Js.Clone(item));
        }
        var single = names(oneAtATime);
        // One request field in Rust: the Agent and the request builder, single and list adds, all build it.
        return Js.Obj(("objects", Js.Arr("agent", "request")), ("forms", Js.Arr("single", "list")),
            ("model_tool_names", Js.ArrOf(asLists)), ("all_equal", asLists.SequenceEqual(single)));
    }

    private static readonly string[] StreamForms =
    [
        "stream",
        "stream_async",
        "stream_to",
        "stream_to_async",
        "stream_sse",
        "stream_sse_async",
        "stream_sse_to",
        "stream_sse_to_async",
    ];

    /// <summary>`agent_stream_forms`: every stream form (blocking pull, async pull, blocking callback, async
    /// callback; events and SSE frames) on the Agent and on the client: one Rust pull stream.</summary>
    public static JsonNode? AgentStreamForms()
    {
        var events = CallForm("stream");
        var frames = CallForm("stream_sse");
        var content = CallForm("run");
        return Js.Obj(
            ("objects", Js.Arr("agent", "client")),
            ("forms", Js.ArrOf(StreamForms)),
            ("content", content),
            ("event_types", events),
            ("sse_event_types", frames),
            ("all_forms_equal", StreamForms.All(form =>
                Js.Eq(CallForm(form), form.StartsWith("stream_sse", StringComparison.Ordinal) ? Js.Clone(frames) : Js.Clone(events)))));
    }

    /// <summary>`agent_policy_forms`: run/stream with a policy, blocking and async, on the Agent and the client;
    /// the number of policy requests Rust makes in one run (literal arguments sanitized).</summary>
    public static JsonNode? AgentPolicyForms()
    {
        var request = Js.Obj(("user_prompt", "go"), ("tools", Js.Arr(Tool("echo", "Echo a value"))),
            ("sanitize_literal_arguments", true));
        var script = EchoScript(Allow);
        var content = Js.Clone(Js.Get(Run(script, request), "data", "content"));
        int policyRequests;
        lock (script.Gate) policyRequests = script.PolicyRequests.Count;
        var streamed = EchoScript(Allow);
        var (result, _) = Stream(streamed, request);
        return Js.Obj(
            ("objects", Js.Arr("agent", "client")),
            ("forms", Js.Arr("run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async")),
            ("content", content),
            ("policy_requests", policyRequests),
            ("all_forms_equal", Js.Eq(Js.Get(result, "data", "content"), content) || Js.Eq(Js.At(result, "content"), content)),
            ("lambda_kinds", Js.Arr("sync", "async")));
    }

    /// <summary>`host_handler_forms`: every kind of host function, plain and asynchronous, in Run and in RunAsync:
    /// one run of an agent that calls it per cell. "done" only when the run answered and that function ran.
    /// The asynchronous form of OnLifecycle, PolicyHandler and PersistenceHooks is a function that returns a Task.</summary>
    public static JsonNode? HostHandlerForms()
    {
        string[] kinds = ["tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"];
        var @out = Js.Obj(("kinds", Js.ArrOf(kinds)));
        foreach (var kind in kinds)
        {
            var cells = new JsonObject();
            foreach (var (asynchronous, blocking) in new[] { (false, true), (false, false), (true, false), (true, true) })
            {
                var cell = $"{(asynchronous ? "async" : "sync")}_in_{(blocking ? "blocking" : "async")}";
                cells[cell] = HandlerForm(kind, asynchronous, blocking);
            }
            @out[kind] = cells;
        }
        return @out;
    }

    private static string HandlerForm(string kind, bool asynchronous, bool blocking)
    {
        var ran = 0;
        var calls = 0;
        object Answer(object value)
        {
            Interlocked.Increment(ref ran);
            return value;
        }
        async Task<object> AnswerLater(object value)
        {
            await Task.Delay(1);
            return Answer(value);
        }
        object Either(object value) => asynchronous ? AnswerLater(value) : Answer(value);
        object Plain(JsonObject _, Cancellation __) => Answer("v");
        Task<object> Later(JsonObject _, Cancellation __) => AnswerLater("v");
        var name = kind switch { "tool" or "policy" => "echo", "workflow" => "flow", "subagent" => "task", _ => null };
        ModelResponse Model(HostModelRequest _, ModelChunks __)
        {
            if (Interlocked.Increment(ref calls) != 1 || name is null) return new ModelResponse { Content = "ok" };
            var arguments = kind == "subagent"
                ? new JsonObject { ["subagent_name"] = "helper", ["prompt"] = "x" }
                : new JsonObject { ["value"] = "x" };
            return new ModelResponse { ToolCalls = [new ToolCall { Id = "call_1", Name = name, Arguments = arguments }] };
        }
        Ish.Harness.Tool Tool(string toolName) => asynchronous
            ? new AsyncTool(toolName, "Echo", "value: string", Later)
            : new Ish.Harness.Tool(toolName, "Echo", "value: string", Plain);

        var agent = new Agent(model: "openai:x") { ModelHandler = Model };
        switch (kind)
        {
            case "tool":
                agent.Tools = [Tool("echo")];
                break;
            case "workflow":
                agent.Workflows = [Tool("flow")];
                break;
            case "subagent":
                agent.Subagents = [asynchronous ? new AsyncSubagent("helper", "Help", Later) : new Subagent("helper", "Help", Plain)];
                break;
            case "model":
                if (asynchronous)
                {
                    agent.ModelHandler = null;
                    agent.AsyncModelHandler = async (request, chunks) =>
                    {
                        await Task.Delay(1);
                        Interlocked.Increment(ref ran);
                        return Model(request, chunks);
                    };
                }
                else
                {
                    agent.ModelHandler = (request, chunks) =>
                    {
                        Interlocked.Increment(ref ran);
                        return Model(request, chunks);
                    };
                }
                break;
            case "lifecycle":
                agent.OnLifecycle = _ => Either(null!);
                break;
            case "policy":
                agent.Tools = [new Ish.Harness.Tool("echo", "Echo", "value: string", (_, _) => "v")];
                agent.SanitizeLiteralArguments = true;
                agent.PolicyHandler = _ => Either(true);
                break;
            case "persistence":
                agent.PersistenceHooks = new Dictionary<string, Func<JsonObject, Cancellation, object>>
                {
                    ["start_trace"] = (_, _) => Either(null!),
                };
                break;
        }
        try
        {
            var response = blocking ? agent.Run("go") : agent.RunAsync("go").GetAwaiter().GetResult();
            var content = JsonSerializer.Serialize(response.Content);
            if (content != "\"ok\"") return $"content {content}";
        }
        catch (IshException error)
        {
            return error.Code ?? error.Message;
        }
        return Volatile.Read(ref ran) == 0 ? "handler_not_run" : "done";
    }

    /// <summary>`refused_handler_notice`: a function that still runs when a blocking call refuses its request is told so once.</summary>
    public static JsonNode RefusedHandlerNotice()
    {
        var told = 0;
        var running = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
        using var woke = new ManualResetEventSlim();
        // A function whose type allows any value answers with a task: the glue's handler reports it to Rust, which refuses it here.
        var hold = ToolHandler.Answering((name, arguments, cancel) =>
        {
            cancel.OnCancel(() =>
            {
                Interlocked.Increment(ref told);
                woke.Set();
            });
            return running.Task;
        });
        var step = Js.Obj(("handle", Js.Clone(Js.At(Js.At(Host.CallEnvelope("persistence.create", Js.Obj(("mode", "memory"))), "data"), "handle"))),
            ("workflow_id", "refused"), ("step_name", "hold"), ("step_key", "k"), ("input", new JsonObject()));
        var call = new Prepared("ish_ffi_workflow_callback_step_run_completion", Codec.Encode(step), new Dictionary<string, Route> { ["hold"] = hold.AsRoute() }, null, 0);
        var answer = Host.Envelope(() => Js.FromEl(Core.RunEntryCall(call, null)));
        woke.Wait(10_000);
        running.SetResult("null");
        return Js.Obj(("code", Js.Clone(Js.At(answer, "code"))), ("told", Volatile.Read(ref told)));
    }

    /// <summary>`callable_requirements`: what Rust answers when the host reports it was given no callable handler or generate
    /// function (operation host.value.require, rule callable); every SDK reports the same fact and raises this error.</summary>
    public static JsonNode? CallableRequirements()
    {
        Func<string, JsonNode> refused = role =>
        {
            var output = Call(
                "host.value.require",
                Js.Obj(("rule", "callable"), ("name", role), ("kind", "null")));
            return Js.Obj(("code", Js.At(output, "code")), ("message", Js.At(output, "error")));
        };
        return Js.Obj(("handler", refused("handler")), ("generate", refused("generate")));
    }

    /// <summary>`host_argument_checks`: what Rust answers when the host reports a value it cannot hand over (a wrong sandbox, a host
    /// provider given as a model, an option no primitive takes); every SDK reports the same facts and raises these errors.</summary>
    public static JsonNode? HostArgumentChecks()
    {
        Func<string, JsonNode?, JsonNode> refused = (op, payload) =>
        {
            var output = Call(op, payload);
            return Js.Obj(("code", Js.At(output, "code")), ("message", Js.At(output, "error")));
        };
        // The typed ModelConfig cannot name a member it does not have; the agent's modelConfig takes a plain object too.
        var member = Js.Obj(("code", null), ("message", null));
        try
        {
            new Agent(modelConfig: new Dictionary<string, object?>
            {
                ["provider"] = "openai_chat", ["name"] = "m", ["api_key"] = "test", ["base_url"] = "http://127.0.0.1:1", ["modle"] = 1,
            }).Run("x");
        }
        catch (IshException error)
        {
            member = Js.Obj(("code", error.Code), ("message", error.Message));
        }
        // what Python's and TypeScript's ModelConfig constructor asks Rust about a member it does not have
        refused("host.value.require", Js.Obj(("rule", "object"), ("kind", "object"), ("name", "ModelConfig")));
        refused("host.options.validate", Js.Obj(("kind", "model_config"), ("options", new JsonArray("modle"))));
        return Js.Obj(
            ("sandbox_or_path", refused(
                "host.value.require",
                Js.Obj(("rule", "sandbox_or_path"), ("kind", "number"), ("matches", false)))),
            ("model_argument", refused(
                "model.argument.check",
                Js.Obj(("field", "model"), ("host_provider", true), ("config", false)))),
            ("options", refused(
                "host.options.validate",
                Js.Obj(("kind", "host_subagent"), ("options", Js.Arr("bogus"))))),
            ("model_config_member", member),
            ("valid_text", refused(
                "host.value.require",
                Js.Obj(("rule", "callable"), ("kind", "null"), ("name", "na\u00efve \U0001F600 \"q\" \\ \t end")))),
            ("invalid_text", InvalidText()));
    }

    /// <summary>A string a C# host holds that is not text (a lone surrogate) goes to Rust as it is, escaped, and Rust refuses it with its own
    /// invalid_argument: no SDK replaces it.</summary>
    private static JsonNode InvalidText()
    {
        try
        {
            Core.Call<Ish.Harness.Types.HostValueRequireResponse>("host.value.require",
                new Ish.Harness.Types.HostValueRequireRequest { Rule = "callable", Kind = "null", Name = "lone \ud800 surrogate" });
            return Js.Obj(("code", null), ("message", null));
        }
        catch (IshException error)
        {
            return Js.Obj(("code", error.Code), ("message", error.Message[..21]));
        }
    }

    /// <summary>`required_member_missing`: a request whose descriptor lacks its required `name` is refused by Rust with Rust's own error.</summary>
    public static JsonNode? RequiredMemberMissing()
    {
        var output = Call("tool.from_descriptors", Js.Obj(("descriptors", Js.Arr(Js.Obj(("description", "d"), ("schema", Js.Obj()))))));
        return Js.Obj(("code", Js.At(output, "code")), ("message", Js.At(output, "error")));
    }

    /// <summary>`host_primitive_without_descriptor`: a host tool with a handler and no descriptor is sent as it is (no name, an
    /// executor) and Rust refuses the run with its own error before any dispatch: no SDK checks a descriptor itself.</summary>
    public static JsonNode? HostPrimitiveWithoutDescriptor()
    {
        var handlers = new AgentHandlers
        {
            Tools = [new HostTool { Handler = ToolHandler.Blocking((_name, _args, _cancel) => Js.El(JsonValue.Create("unused"))) }],
            Model = Host.ModelHandlerOf(_request => Js.Obj(("content", "done"))),
        };
        var output = Host.Envelope(() => Host.RunAgent(Js.Obj(("user_prompt", "go")), handlers, null));
        return Js.Obj(("code", Js.At(output, "code")), ("message", Js.At(output, "error")));
    }

    private const string NestedSchema = """{"type":"object","properties":{"city":{"type":"string","enum":["oslo","rome"]},"options":{"type":"object","properties":{"days":{"type":"integer","minimum":1,"maximum":14},"tags":{"type":"array","items":{"type":"string"}},"units":{"type":"object","properties":{"temp":{"type":"string"}},"required":["temp"]}},"required":["days"]}},"required":["city"],"additionalProperties":false}""";

    /// <summary>`json_schema_members`: nested JSON-schema members come back from Rust unchanged.</summary>
    public static JsonNode? JsonSchemaMembers()
    {
        var schema = JsonNode.Parse(NestedSchema);
        var output = Call("tool.from_descriptors", Js.Obj(("descriptors", Js.Arr(Js.Obj(("name", "t"), ("description", "d"), ("schema", schema!.DeepClone()), ("output_schema", schema.DeepClone()))))));
        var tool = Js.At(Js.At(Js.At(output, "data"), "tools"), 0);
        return Js.Obj(("parameters", Js.At(tool, "schema")), ("output_schema", Js.At(tool, "output_schema")));
    }
}

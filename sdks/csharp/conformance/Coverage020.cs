using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class Coverage020
{
    private static string Prompt(JsonNode? tc) => tc!["user_prompt"]!.GetValue<string>();

    public static JsonNode RunOptions(JsonNode? tc)
    {
        var options = tc!["run_options"]!.Deserialize<AgentRunRequest>()!;
        var dir = Directory.CreateTempSubdirectory("ish-run-options-").FullName;
        var seen = new List<string>();
        var calls = new List<string>();
        try
        {
            using var first = new Persistence(path: Path.Combine(dir, "first.db"));
            using var second = new Persistence(path: Path.Combine(dir, "second.db"));
            Agent Make(Persistence persistence, bool record) => new(name: "assistant", persistence: persistence,
                tools: [new Tool("echo", "Execute an approved action.", "value: string", (args, _) =>
                {
                    var value = args["value"]!.GetValue<string>();
                    if (record) calls.Add(value);
                    return value;
                }, requiresApproval: true)],
                modelHandler: (request, _) =>
                {
                    if (record && seen.Count == 0)
                        seen.AddRange(request.Messages.Where(m => m.Role != "system").Select(m => $"{m.Role}:{string.Concat((m.Content ?? []).OfType<TextPart>().Select(part => part.Text))}"));
                    if (request.Messages.Any(m => m.Role == "tool")) return new ModelResponse { Content = "done" };
                    return new ModelResponse { ToolCalls = [new ToolCall { Id = "call-1", Name = "echo", Arguments = new JsonObject { ["value"] = "approved" } }] };
                });
            AgentRunResponse Run(Agent agent, bool resume) => agent.Run(Prompt(tc), traceId: options.TraceId,
                history: options.History, approvedActions: options.ApprovedActions, checkpointRunId: options.CheckpointRunId,
                traceContext: options.TraceContext, resumeCheckpoint: resume ? true : null);
            var result = Run(Make(first, true), false);
            var rejected = false;
            try { Run(Make(second, false), true); }
            catch (Ish.Harness.Errors.IshException e) { rejected = e.Message.Contains("has no checkpoint to resume"); }
            return JsonSerializer.SerializeToNode(new { content = result.Content, tool_calls = calls.Count,
                tool_arguments = calls, provider_messages = seen, trace_id = result.TraceId,
                resume_without_checkpoint_rejected = rejected })!;
        }
        finally { Directory.Delete(dir, true); }
    }

    /// <summary>A run that gives only some host members is served exactly the members Rust chose, member by member: the run's own where it gave one, the agent's for every other member.</summary>
    public static JsonNode AgentRunHostMembersMerge(JsonNode? tc)
    {
        var offered = new List<List<string>>();
        var called = new List<string>();
        var events = new[] { 0, 0 };
        Tool ToolNamed(string name) => new(name, $"The {name} tool.", "value: string", (_, _) => { called.Add(name); return name; });
        var agent = new Agent(name: "assistant", tools: [ToolNamed("agent_tool")], onEvent: _ => events[0]++, modelHandler: (request, _) =>
        {
            var names = (request.Tools ?? []).Select(item =>
            {
                var json = Host.ToJson(item);
                return Js.Str(Js.At(Js.At(json, "function"), "name")) ?? Js.Str(Js.At(json, "name")) ?? "";
            }).ToList();
            offered.Add(names);
            if (request.Messages.Any(m => m.Role == "tool") || names.Count == 0) return new ModelResponse { Content = "done" };
            return new ModelResponse { ToolCalls = [new ToolCall { Id = "call-1", Name = names[0], Arguments = new JsonObject { ["value"] = "x" } }] };
        });
        object Observed(AgentRunResponse response)
        {
            var seen = new { content = response.Content, tools_offered = offered.ToList(), tools_called = called.ToList(), agent_events_seen = events[0] > 0, run_events_seen = events[1] > 0 };
            offered.Clear();
            called.Clear();
            events[0] = 0;
            events[1] = 0;
            return seen;
        }
        var toolsOnly = Observed(agent.Run(Prompt(tc), tools: [ToolNamed("run_tool")]));
        var eventsOnly = Observed(agent.Run(Prompt(tc), onEvent: _ => events[1]++));
        return JsonSerializer.SerializeToNode(new { tools_only = toolsOnly, events_only = eventsOnly })!;
    }

    /// <summary>A host member (`tools`) given to one run replaces the agent's for that run only; the next run is the agent's again.</summary>
    public static JsonNode AgentRunHostOverrides(JsonNode? tc)
    {
        if (Js.Str(Js.At(tc, "scenario")) == "members_merge") return AgentRunHostMembersMerge(tc);
        var offered = new List<List<string>>();
        var called = new List<string>();
        Tool ToolNamed(string name) => new(name, $"The {name} tool.", "value: string", (_, _) => { called.Add(name); return name; });
        var agent = new Agent(name: "assistant", tools: [ToolNamed("agent_tool")], modelHandler: (request, _) =>
        {
            var names = (request.Tools ?? []).Select(item =>
            {
                var json = Host.ToJson(item);
                return Js.Str(Js.At(Js.At(json, "function"), "name")) ?? Js.Str(Js.At(json, "name")) ?? "";
            }).ToList();
            offered.Add(names);
            if (request.Messages.Any(m => m.Role == "tool") || names.Count == 0) return new ModelResponse { Content = "done" };
            return new ModelResponse { ToolCalls = [new ToolCall { Id = "call-1", Name = names[0], Arguments = new JsonObject { ["value"] = "x" } }] };
        });
        var over = agent.Run(Prompt(tc), tools: [ToolNamed("run_tool")]);
        var overOffered = offered.ToList();
        var overCalled = called.ToList();
        offered.Clear();
        called.Clear();
        var plain = agent.Run(Prompt(tc));
        return JsonSerializer.SerializeToNode(new { content = over.Content, tools_offered = overOffered, tools_called = overCalled,
            next_run = new { content = plain.Content, tools_offered = offered, tools_called = called } })!;
    }

    /// <summary>A Fleet registers its subagents in the caller's order: the names Rust keeps, read after one more is registered.</summary>
    public static JsonNode FleetRegisteredOrder(JsonNode? tc)
    {
        using var fleet = new Fleet(new[] { "zeta", "alpha", "mid" }.Select(name => new Subagent(name, $"The {name} subagent.", (_, _) => "done")).ToList(), dbPath: "", sqliteSynchronous: "");
        var registered = Host.Invoke("async_fleet.register_subagent", Js.Obj(("handle", fleet.Handle()), ("name", "extra")));
        return Js.Obj(("subagents", Js.Clone(Js.At(registered, "subagents"))), ("registered", Js.Clone(Js.At(registered, "registered"))));
    }

    public static JsonNode FleetDrain(JsonNode? tc)
    {
        object Form(AsyncFleetDrainResponse drained, IReadOnlyList<AsyncJob> jobs) => new {
            idle = drained.Idle, running = drained.Running, statuses = jobs.Select(j => j.Status), results = jobs.Select(j => j.Result) };
        Fleet Make() => new([new Subagent("researcher", "Researches a topic.", (args, _) => "Notes on " + args["prompt"]!.GetValue<string>())]);
        using var blocking = Make();
        blocking.Launch("researcher", Prompt(tc));
        var b = Form(blocking.Drain(), blocking.List());
        using var asynchronous = Make();
        asynchronous.LaunchAsync("researcher", Prompt(tc)).GetAwaiter().GetResult();
        var drained = asynchronous.DrainAsync().GetAwaiter().GetResult();
        var a = Form(drained, asynchronous.ListAsync().GetAwaiter().GetResult());
        return JsonSerializer.SerializeToNode(new { blocking = b, asynchronous = a })!;
    }

    public static JsonNode Wasi(JsonNode? tc)
    {
        using var sandbox = new Sandbox();
        var profile = new { required_isolation = "runtime", limits = new { wall_time_ms = 1000, memory_bytes = 131072, output_bytes = 64 } };
        var r = sandbox.RunWasiModule(Convert.FromHexString(tc!["module_hex"]!.GetValue<string>()), profile: profile, fuelLimit: 100000);
        return JsonSerializer.SerializeToNode(new { exit_code = r.ExitCode, timed_out = r.TimedOut,
            output_truncated = r.OutputTruncated, stdout_hex = Convert.ToHexString(r.Stdout).ToLowerInvariant(),
            stderr_hex = Convert.ToHexString(r.Stderr).ToLowerInvariant() })!;
    }
}

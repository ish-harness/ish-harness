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
                        seen.AddRange(request.Messages.Where(m => m.Role != "system").Select(m => $"{m.Role}:{m.Content}"));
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

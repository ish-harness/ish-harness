// The case kind `public_runs`: each entry of the case's `runs` through the SDK's public classes, in a workspace of its own.
using System.Collections.Concurrent;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class PublicRuns
{
    public static JsonNode Run(JsonNode? testCase)
    {
        var storage = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR") ?? throw new InvalidOperationException("ISH_CONFORMANCE_STORAGE_DIR is not set");
        var results = new JsonObject();
        foreach (var entry in Js.At(testCase, "runs")!.AsArray())
        {
            var key = Js.Str(Js.At(entry, "key"))!;
            var root = Path.Combine(storage, key);
            results[key] = RunOne(entry!, root);
        }
        return results;
    }

    /// <summary>`$workspace`, `$mock` and `$mcp_server` (the command line of the fixture server) in every string of the value.</summary>
    private static JsonNode? Substitute(JsonNode? value, string root) => value switch
    {
        JsonObject members => new JsonObject(members.Select(m => KeyValuePair.Create(m.Key, Substitute(m.Value, root)))),
        JsonArray items => new JsonArray(items.Select(item => Substitute(item, root)).ToArray()),
        _ when Js.Str(value) is { } text => text.Replace("$workspace", root).Replace("$mock", Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"))
            .Replace("$mcp_server", Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MCP_SERVER_LINE")),
        _ => Js.Clone(value),
    };

    /// <summary>`path` is dotted; a step into a list is an index, `*` is the whole answer. A missing member is null.</summary>
    private static JsonNode? Member(JsonNode? value, string path)
    {
        if (path == "*") return Js.Clone(value);
        foreach (var step in path.Split('.'))
            value = value is JsonArray ? Js.At(value, int.Parse(step)) : Js.At(value, step);
        return Js.Clone(value);
    }

    private static Tool ToolOf(JsonNode? entry)
    {
        var result = Js.Str(Js.At(entry, "result"));
        var answering = Js.Str(Js.At(entry, "answers")) is { } argument ? Answering(argument, Js.At(entry, "after") as JsonObject ?? new JsonObject()) : null;
        return new Tool(
            Js.Str(Js.At(entry, "name"))!, Js.Str(Js.At(entry, "description"))!, Js.Str(Js.At(entry, "parameters"))!, (arguments, _) => answering is null ? result! : answering(Host.ToJson(arguments)),
            readOnly: Js.Bool(Js.At(entry, "read_only")), mutates: Js.Bool(Js.At(entry, "mutates")), maxResultChars: Of<long?>(entry!, "max_result_chars"));
    }

    /// <summary>The answers of a tool with `answers`: the argument of that name. `after` maps such an argument to the one whose call has to end first, so
    /// the calls end only when they run together, in the order it gives.</summary>
    private static Func<JsonNode?, string> Answering(string argument, JsonObject after)
    {
        var ended = new ConcurrentDictionary<string, ManualResetEventSlim>();
        ManualResetEventSlim Ended(string name) => ended.GetOrAdd(name, _ => new ManualResetEventSlim());
        return arguments =>
        {
            var name = Js.Str(Js.At(arguments, argument))!;
            var together = Js.Str(Js.At(after, name)) is not { } other || Ended(other).Wait(TimeSpan.FromSeconds(30));
            Ended(name).Set();
            return together ? name : $"{name} ran alone";
        };
    }

    /// <summary>The MCP clients of the agent's `mcp_clients`, each started from its command line.</summary>
    private static List<McpClient> ClientsOf(JsonNode members) => (Js.At(members, "mcp_clients") as JsonArray ?? []).Select(client =>
    {
        Known(client!, "command");
        return new McpClient(command: Js.Str(Js.At(client, "command")));
    }).ToList();

    private static Sandbox? SandboxOf(JsonNode? members)
    {
        if (members is null) return null;
        Known(members, "root_dir", "read_only", "isolated");
        return new Sandbox(rootDir: Js.Str(Js.At(members, "root_dir")), readOnly: Js.Bool(Js.At(members, "read_only")), isolated: Js.Bool(Js.At(members, "isolated")));
    }

    private static Agent AgentOf(JsonNode members, Sandbox? sandbox, List<McpClient> clients)
    {
        Known(
            members, "model_config", "instructions", "preset", "reasoning_effort", "max_turns", "max_total_tokens", "max_tool_result_chars", "max_cost_usd", "on_budget_exceeded",
            "cost_rate_provenance", "prompt_cost_per_million_tokens", "completion_cost_per_million_tokens", "context_window_tokens", "tool_toggles", "tools",
            "compaction_ceiling", "finish_gate", "enable_circuit_breaker", "mcp_clients", "skill_paths", "subagent_definitions");
        return new Agent(
            modelConfig: Js.Clone(Js.At(members, "model_config")), instructions: Of<string>(members, "instructions"), preset: Of<string>(members, "preset"),
            reasoningEffort: Of<string>(members, "reasoning_effort"), maxTurns: Of<long?>(members, "max_turns"), maxTotalTokens: Of<long?>(members, "max_total_tokens"),
            maxToolResultChars: Of<long?>(members, "max_tool_result_chars"), maxCostUsd: Of<double?>(members, "max_cost_usd"), onBudgetExceeded: Of<BudgetExitPolicy?>(members, "on_budget_exceeded"),
            costRateProvenance: Of<CostRateProvenance>(members, "cost_rate_provenance"), promptCostPerMillionTokens: Of<double?>(members, "prompt_cost_per_million_tokens"),
            completionCostPerMillionTokens: Of<double?>(members, "completion_cost_per_million_tokens"), contextWindowTokens: Of<long?>(members, "context_window_tokens"),
            toolToggles: Of<ToolToggles>(members, "tool_toggles"), tools: (Js.At(members, "tools") as JsonArray)?.Select(ToolOf).ToList(), sandbox: sandbox,
            compactionCeiling: Of<long?>(members, "compaction_ceiling"), finishGate: Of<bool?>(members, "finish_gate"),
            enableCircuitBreaker: Of<bool?>(members, "enable_circuit_breaker"), mcpClients: clients.Count > 0 ? clients : null,
            subagentDefinitions: Of<List<SubagentDefinition>>(members, "subagent_definitions"),
            skillPaths: (Js.At(members, "skill_paths") as JsonArray)?.Select(path => Js.Str(path)!).ToList());
    }

    private static T? Of<T>(JsonNode members, string key) => Js.At(members, key) is { } value ? Host.Typed<T>(value) : default;

    /// <summary>A case may not set a member this probe would leave out.</summary>
    private static void Known(JsonNode members, params string[] known)
    {
        if (members.AsObject().Select(m => m.Key).Except(known).FirstOrDefault() is { } unknown)
            throw new InvalidOperationException($"the runner does not build the member '{unknown}'");
    }

    private static JsonObject RunOne(JsonNode entry, string root)
    {
        Directory.CreateDirectory(root);
        foreach (var (name, text) in Js.At(entry, "files") as JsonObject ?? new JsonObject())
            File.WriteAllText(Path.Combine(root, name), Js.Str(text));
        foreach (var (name, data) in Js.At(entry, "binary_files") as JsonObject ?? new JsonObject())
            File.WriteAllBytes(Path.Combine(root, name), Convert.FromBase64String(Js.Str(data)!));
        JsonObject found;
        using (var sandbox = SandboxOf(Substitute(Js.At(entry, "sandbox"), root)))
        {
            var members = Substitute(Js.At(entry, "agent"), root)!;
            var clients = ClientsOf(members);
            try
            {
                var answer = Answer(entry, AgentOf(members, sandbox, clients), members, root);
                found = new JsonObject(Paths(entry, "fields").Select(path => KeyValuePair.Create(path, Member(answer, path))));
            }
            catch (IshException error)
            {
                var details = Host.ToJson(error.RawDetails);
                found = new JsonObject { ["code"] = error.Code };
                foreach (var path in Paths(entry, "error_fields")) found[path] = Member(details, path);
            }
            finally
            {
                foreach (var client in clients) client.Close();
            }
        }
        if (Js.Str(Js.At(entry, "file")) is { } file)
        {
            var path = Path.Combine(root, file);
            found["file"] = File.Exists(path) ? File.ReadAllText(path) : null;
        }
        return found;
    }

    private static IEnumerable<string> Paths(JsonNode entry, string key) => (Js.At(entry, key) as JsonArray ?? []).Select(path => Js.Str(path)!);

    /// <summary>A session of the agent with these prompts, and its trajectory, written to the path too. The steps are compared without their times;
    /// `timed` tells that every step had one.</summary>
    private static JsonNode SessionTrajectory(Agent agent, IEnumerable<string> prompts, string path)
    {
        using var session = agent.StartSession();
        var contents = new JsonArray();
        var kinds = new JsonArray();
        var typed = new JsonArray();
        foreach (var prompt in prompts)
        {
            using var stream = session.Prompt(prompt);
            foreach (var ev in stream)
            {
                var kind = ev.EventType;
                var payload = Host.ToJson(ev.Data)!;
                if (kind == "subagent") typed.Add(Host.ToJson(Host.Typed<SubagentEnded>(payload)));
                if (kind == "compaction") typed.Add(new JsonObject { ["archive_id"] = Host.Typed<CompactionEnded>(payload).ArchiveId });
                if (kinds.Count == 0 || Js.Str(kinds[^1]) != kind) kinds.Add(kind);
            }
            contents.Add(stream.Result().Content);
        }
        var trajectory = Host.ToJson(session.Trajectory(path: path))!;
        var written = JsonNode.DeepEquals(JsonNode.Parse(File.ReadAllText(path)), trajectory);
        var timed = true;
        foreach (var step in trajectory["steps"]!.AsArray())
        {
            timed &= Js.Str(Js.At(step, "timestamp")) is not null;
            step!.AsObject().Remove("timestamp");
        }
        var sameSession = Js.Str(Js.At(trajectory, "session_id")) == session.Id();
        // the session's id is its own in every run
        var named = JsonNode.Parse(trajectory.ToJsonString().Replace(Js.Str(Js.At(trajectory, "session_id"))!, "$session"));
        return new JsonObject { ["contents"] = contents, ["trajectory"] = named, ["written"] = written, ["same_session"] = sameSession, ["timed"] = timed, ["kinds"] = kinds, ["typed"] = typed };
    }

    private static JsonNode? Answer(JsonNode entry, Agent agent, JsonNode members, string root)
    {
        var prompt = Js.Str(Js.At(entry, "prompt")) ?? "";
        var history = Js.At(Js.At(entry, "options"), "history") is { } messages ? Host.Typed<List<ChatMessage>>(messages) : null;
        switch (Js.Str(Js.At(entry, "call")) ?? "run")
        {
            case "run":
                return Host.ToJson(agent.Run(prompt, history: history));
            case "configuration":
                return Host.ToJson(agent.Configuration());
            case "stream":
                var types = Paths(entry, "events").ToHashSet();
                var kept = new JsonArray();
                using (var stream = agent.Stream(prompt, history: history))
                {
                    foreach (var item in stream)
                    {
                        if (!types.Contains(item.EventType!)) continue;
                        var keys = Host.ToJson(item.Data)!.AsObject().Select(m => m.Key).Order(StringComparer.Ordinal);
                        kept.Add(new JsonObject { ["event_type"] = item.EventType, ["data_keys"] = new JsonArray(keys.Select(k => (JsonNode?)k).ToArray()) });
                    }
                    return new JsonObject { ["events"] = kept, ["result"] = Host.ToJson(stream.Result()) };
                }
            case "trajectory":
                var path = Path.Combine(root, "trajectory.json");
                var trajectory = Host.ToJson(Trace.Trajectory(agent.Run(prompt), model: Js.Str(Js.At(Js.At(members, "model_config"), "name")), path: path));
                return new JsonObject { ["trajectory"] = trajectory, ["written"] = JsonNode.DeepEquals(JsonNode.Parse(File.ReadAllText(path)), trajectory) };
            case "run_async":
                // The functions of a blocking run are called one at a time, those of this one together.
                return Host.ToJson(agent.RunAsync(prompt, history: history).GetAwaiter().GetResult());
            case "session_trajectory":
                return SessionTrajectory(agent, Paths(entry, "prompts"), Path.Combine(root, "out", "trajectory.json"));
            case var call:
                throw new InvalidOperationException($"unknown call '{call}'");
        }
    }
}

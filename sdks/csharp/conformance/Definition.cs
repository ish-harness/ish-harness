// The case kinds that start from the case's `agent_definition`: the base run builds the public `Agent` from it (as the Python and
// TypeScript runners do) and each kind observes one more behaviour of that definition through the public surface.
using System.Reflection;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class Definition
{
    public sealed class Counter { public int Count; }

    /// <summary>A host model function: the first call answers a call of `tool` (when given), every later one the text `ok`; it records
    /// each request's messages and offered tool names.</summary>
    public sealed class Scripted
    {
        private readonly string? _tool;
        public readonly List<JsonNode?> Messages = [];
        public readonly List<List<string?>> Tools = [];

        public Scripted(string? tool = null) => _tool = tool;

        public ModelResponse Call(HostModelRequest request, ModelChunks chunks)
        {
            Messages.Add(Host.ToJson(request.Messages));
            Tools.Add((request.Tools ?? []).Select(ToolName).ToList());
            if (_tool is not null && Messages.Count == 1)
            {
                return new ModelResponse { ToolCalls = [new ToolCall { Id = "call_1", Name = _tool, Arguments = new JsonObject { ["city"] = "x" } }] };
            }
            return new ModelResponse { Content = "ok" };
        }

        private static string? ToolName(object item)
        {
            var json = Host.ToJson(item);
            return Js.Str(Js.At(Js.At(json, "function"), "name")) ?? Js.Str(Js.At(json, "name"));
        }
    }

    /// <summary>The base run's response (the stream probe compares its own result with it).</summary>
    public static AgentRunResponse? BaseResponse;

    private static string StorageDir() => Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR") ?? "";

    private static string PromptOf(JsonNode? testCase) => Js.Str(Js.At(testCase, "user_prompt")) ?? "Return the expected response.";

    private static JsonObject DefinitionOf(JsonNode? testCase)
    {
        var raw = (Js.At(testCase, "agent_definition") as JsonObject)?.ToJsonString() ?? "{}";
        var directory = JsonSerializer.Serialize(StorageDir())[1..^1];
        return (JsonObject)JsonNode.Parse(raw.Replace("$case:storage_path", directory))!;
    }

    private static object ResultOf(JsonNode? result) =>
        result is JsonValue value && value.TryGetValue<string>(out var text) ? text : (object?)Js.Clone(result) ?? "";

    private static Tool ToolOf(JsonNode entry, Counter calls)
    {
        var name = Js.Str(Js.At(entry, "name")) ?? "";
        var description = Js.Str(Js.At(entry, "description")) ?? "";
        var parameters = Js.Str(Js.At(entry, "parameters")) ?? "";
        var result = Js.At(entry, "result");
        if (Js.Bool(Js.At(entry, "is_async")) == true)
        {
            return new AsyncTool(name, description, parameters, async (arguments, cancellation) =>
            {
                Interlocked.Increment(ref calls.Count);
                await Task.Yield();
                return ResultOf(result);
            });
        }
        return new Tool(name, description, parameters, (arguments, cancellation) =>
        {
            Interlocked.Increment(ref calls.Count);
            return ResultOf(result);
        });
    }

    /// <summary>The members an agent and a run share that a case writes in both (`agent_definition`, `run_options`); null is one it does not name.</summary>
    private sealed record Shared
    {
        public string? Instructions;
        public long? MaxTurns;
        public bool? Sovereign, PassByReference, SanitizeLiteralArguments, ArtifactBarrier, FinishGate, Web;
        public long? MaxArtifactRetries;
        public List<string>? KnownSecrets;
        public Dictionary<string, string>? InitialSourceData;
        public Ish.Harness.Types.ToolToggles? ToolToggles;

        /// <summary>Takes the member `key` when it is one of these.</summary>
        public bool Take(string key, JsonNode? value)
        {
            switch (key)
            {
                case "instructions": Instructions = Js.Str(value); return true;
                case "max_turns": MaxTurns = value!.GetValue<long>(); return true;
                case "sovereign": Sovereign = Js.Bool(value); return true;
                case "pass_by_reference": PassByReference = Js.Bool(value); return true;
                case "sanitize_literal_arguments": SanitizeLiteralArguments = Js.Bool(value); return true;
                case "artifact_barrier": ArtifactBarrier = Js.Bool(value); return true;
                case "finish_gate": FinishGate = Js.Bool(value); return true;
                case "web": Web = Js.Bool(value); return true;
                case "max_artifact_retries": MaxArtifactRetries = value!.GetValue<long>(); return true;
                case "known_secrets": KnownSecrets = ((JsonArray)value!).Select(secret => Js.Str(secret)!).ToList(); return true;
                case "initial_source_data": InitialSourceData = ((JsonObject)value!).ToDictionary(entry => entry.Key, entry => Js.Str(entry.Value)!); return true;
                case "tool_toggles": ToolToggles = Host.Typed<Ish.Harness.Types.ToolToggles>(value); return true;
                default: return false;
            }
        }
    }

    /// <summary>The `Agent` of the case's `agent_definition`, built through the public constructor.</summary>
    public static Agent AgentOf(
        JsonNode? testCase, object? modelConfig, Counter calls, List<Context> held,
        Func<HostModelRequest, ModelChunks, ModelResponse>? model = null)
    {
        var definition = DefinitionOf(testCase);
        string? name = null;
        var shared = new Shared();
        List<Tool>? tools = null;
        Context? context = null;
        List<string>? skillPaths = null;
        foreach (var (key, value) in definition)
        {
            if (shared.Take(key, value)) continue;
            switch (key)
            {
                case "name": name = Js.Str(value); break;
                case "tools": tools = ((JsonArray)value!).Select(entry => ToolOf(entry!, calls)).ToList(); break;
                case "skill_paths": skillPaths = ((JsonArray)value!).Select(path => Js.Str(path)!).ToList(); break;
                case "context":
                    context = new Context();
                    foreach (var (entryKey, entryValue) in (Js.At(value, "set") as JsonObject) ?? new JsonObject())
                    {
                        context.Set(entryKey, entryValue!.DeepClone());
                    }
                    held.Add(context);
                    break;
                default:
                    throw new InvokeError($"the runner does not build the agent_definition member '{key}'");
            }
        }
        return new Agent(
            name: name, modelConfig: model is null ? modelConfig : null, instructions: shared.Instructions, tools: tools,
            maxTurns: shared.MaxTurns, context: context, skillPaths: skillPaths, modelHandler: model, sovereign: shared.Sovereign,
            passByReference: shared.PassByReference, sanitizeLiteralArguments: shared.SanitizeLiteralArguments, knownSecrets: shared.KnownSecrets,
            artifactBarrier: shared.ArtifactBarrier, maxArtifactRetries: shared.MaxArtifactRetries, initialSourceData: shared.InitialSourceData,
            toolToggles: shared.ToolToggles, finishGate: shared.FinishGate, web: shared.Web);
    }

    private static void WriteSkills(JsonNode? testCase)
    {
        if (Js.At(testCase, "skills") is not JsonObject skills) return;
        foreach (var (name, skill) in skills)
        {
            var directory = Path.Combine(StorageDir(), "skills", name);
            Directory.CreateDirectory(directory);
            File.WriteAllText(
                Path.Combine(directory, "SKILL.md"),
                $"---\nname: {name}\ndescription: {Js.Str(Js.At(skill, "description")) ?? ""}\n---\n{Js.Str(Js.At(skill, "body")) ?? ""}");
        }
    }

    /// <summary>`Agent(...definition).Run(user_prompt)` against the mock model; the response as JSON.</summary>
    public static JsonNode? BaseRun(JsonNode? testCase, JsonNode? modelConfig)
    {
        WriteSkills(testCase);
        var held = new List<Context>();
        try
        {
            var agent = AgentOf(testCase, Js.Clone(modelConfig), new Counter(), held);
            var response = agent.Run(PromptOf(testCase));
            BaseResponse = response;
            return Host.ToJson(response);
        }
        catch (IshException error)
        {
            throw InvokeError.From(error);
        }
        finally
        {
            foreach (var context in held)
            {
                context.Close();
            }
        }
    }

    private static string ErrorType(IshException error) =>
        error.GetType().Name.EndsWith("Error", StringComparison.Ordinal) ? error.GetType().Name[..^5] : error.GetType().Name;

    private static JsonObject Code(Action action)
    {
        try
        {
            action();
        }
        catch (IshException error)
        {
            return Js.Obj(("code", error.Code), ("error_type", ErrorType(error)));
        }
        return Js.Obj(("code", null), ("error_type", null));
    }

    private static string? ToolNameOf(JsonNode? testCase) => Js.Str(Js.At(Js.At(Js.At(Js.At(testCase, "agent_definition"), "tools"), 0), "name"));

    public static JsonNode? Run(string kind, JsonNode? testCase)
    {
        try
        {
            return kind switch
            {
                "agent_run_forms" => RunForms(testCase),
                "agent_run_options" => Coverage020.RunOptions(testCase),
                "agent_run_host_overrides" => Coverage020.AgentRunHostOverrides(testCase),
                "fleet_registered_order" => Coverage020.FleetRegisteredOrder(testCase),
                "fleet_drains_to_completed" => Coverage020.FleetDrain(testCase),
                "host_subagent_usage" => UsageProbes.HostSubagentUsage(testCase),
                "fleet_job_usage" => UsageProbes.FleetJobUsage(testCase),
                "stream_attempts" => UsageProbes.StreamAttempts(testCase),
                "chunk_refused" => UsageProbes.ChunkRefused(testCase),
                "pinned_close" => UsageProbes.PinnedClose(testCase),
                "sandbox_backend" => SandboxProbes.SandboxBackend(testCase),
                "sandbox_backend_sessions" => SandboxProbes.SandboxBackendSessions(testCase),
                "sandbox_container_options" => SandboxProbes.SandboxContainerOptions(testCase),
                "wasi_module_bytes" => Coverage020.Wasi(testCase),
                "agent_stream_definition" => StreamDefinition(testCase),
                "async_tool_blocking_run" => AsyncToolBlockingRun(testCase),
                "function_answers_later" => FunctionAnswersLater(testCase),
                "agent_borrows_context" => BorrowsContext(testCase),
                "agent_skill_paths" => SkillPaths(testCase),
                "tool_skill_catalog" => ToolSkillCatalog(testCase),
                "eval_suite_store" => EvalSuiteStore(),
                "stream_result_early" => StreamResultEarly(testCase),
                "optional_function_option" => OptionalFunctionOption(testCase),
                "sandbox_call_of_a_host_tool" => SandboxCallOfAHostTool(testCase),
                "function_less_host_values" => FunctionLessHostValues(testCase),
                _ => null,
            };
        }
        catch (IshException error)
        {
            return Js.Obj(("error", error.Message), ("code", error.Code));
        }
    }

    private static (string Request, object Routes, uint Mask) PublicCompose(Agent agent, string prompt, Agent over, Dictionary<string, object?> extra, Cancellation? cancellation)
    {
        var method = typeof(Agent).GetMethod("Compose", BindingFlags.NonPublic | BindingFlags.Instance)!;
        var tuple = method.Invoke(agent, [prompt, over, extra, cancellation])!;
        var type = tuple.GetType();
        return ((string)type.GetField("Item1")!.GetValue(tuple)!, type.GetField("Item2")!.GetValue(tuple)!, (uint)type.GetField("Item3")!.GetValue(tuple)!);
    }

    private static JsonNode RunForms(JsonNode? testCase)
    {
        var runOptions = Js.At(testCase, "run_options") as JsonObject ?? new JsonObject();
        var prompt = PromptOf(testCase);
        var publicModel = new Scripted();
        var formModel = new Scripted();
        var agent = AgentOf(testCase, null, new Counter(), [], publicModel.Call);
        var options = new Shared();
        foreach (var (key, value) in runOptions)
        {
            if (!options.Take(key, value)) throw new InvokeError($"the runner does not run with the option '{key}'");
        }
        var before = TraceRows().Count;
        var publicResponse = agent.Run(prompt, instructions: options.Instructions, maxTurns: options.MaxTurns, sovereign: options.Sovereign,
            passByReference: options.PassByReference, sanitizeLiteralArguments: options.SanitizeLiteralArguments, knownSecrets: options.KnownSecrets,
            artifactBarrier: options.ArtifactBarrier, maxArtifactRetries: options.MaxArtifactRetries, initialSourceData: options.InitialSourceData,
            toolToggles: options.ToolToggles, finishGate: options.FinishGate, web: options.Web);
        var publicRequests = RunRequestsSince(before);

        var definition = DefinitionOf(testCase);
        var request = new JsonObject();
        var handlers = new AgentHandlers();
        var tools = new List<HostTool>();
        var calls = new Counter();
        foreach (var (key, value) in definition)
        {
            if (key != "tools") request[key] = value!.DeepClone();
        }
        foreach (var (key, value) in runOptions) request[key] = value!.DeepClone();
        request["user_prompt"] = prompt;
        foreach (var entry in (Js.At(definition, "tools") as JsonArray) ?? [])
        {
            var result = Js.Clone(Js.At(entry, "result"));
            tools.Add(new HostTool
            {
                Descriptor = Js.Obj(
                    ("name", Js.Str(Js.At(entry, "name"))), ("description", Js.Str(Js.At(entry, "description")) ?? ""),
                    ("parameters", Js.Str(Js.At(entry, "parameters")) ?? "")),
                Handler = Host.ToolHandlerOf((_, _) => { calls.Count++; return Js.Clone(result); }),
            });
        }
        handlers = handlers with
        {
            Tools = tools,
            Model = Host.ModelHandlerFor((modelRequest, chunks) => formModel.Call(modelRequest, chunks)),
        };
        before = TraceRows().Count;
        var form = Js.FromEl(Js.El(Bridge.Run(request, handlers, null)));
        var formRequests = RunRequestsSince(before);
        return Js.Obj(
            ("requests_equal_bytes", publicRequests.Count != 0 && publicRequests.SequenceEqual(formRequests)),
            ("content_equal", publicResponse.Content == Js.Str(Js.At(form, "content"))),
            ("provider_messages_equal", Js.Eq(Js.ArrOf(publicModel.Messages), Js.ArrOf(formModel.Messages))));
    }

    private static JsonNode StreamDefinition(JsonNode? testCase)
    {
        var agent = AgentOf(testCase, null, new Counter(), [], new Scripted().Call);
        using var stream = agent.Stream(PromptOf(testCase));
        var events = new List<object?>();
        foreach (var item in stream) events.Add(item.EventType);
        var response = stream.Result();
        var ran = BaseResponse;
        return Js.Obj(
            ("event_types", Js.ArrOf(events)), ("result_content", response.Content),
            ("result_equals_run", ran is not null && response.Content == ran.Content && response.ToolCallsCount == ran.ToolCallsCount));
    }

    private static JsonNode AsyncToolBlockingRun(JsonNode? testCase)
    {
        var tool = ToolNameOf(testCase);
        var blockingCalls = new Counter();
        var asyncCalls = new Counter();
        var blocking = AgentOf(testCase, null, blockingCalls, [], new Scripted(tool).Call);
        JsonObject refused;
        try
        {
            blocking.Run(PromptOf(testCase));
            refused = Js.Obj(("code", null), ("error_type", null));
        }
        catch (IshException error)
        {
            refused = Js.Obj(("code", error.Code), ("error_type", ErrorType(error)));
        }
        var asynchronous = AgentOf(testCase, null, asyncCalls, [], new Scripted(tool).Call);
        var response = asynchronous.RunAsync(PromptOf(testCase)).GetAwaiter().GetResult();
        refused["invoked"] = blockingCalls.Count > 0;
        return Js.Obj(
            ("blocking", refused),
            ("asynchronous", Js.Obj(("content", response.Content), ("invoked", asyncCalls.Count > 0))));
    }

    /// <summary>A plain Tool whose function answers with a task.</summary>
    private static JsonNode FunctionAnswersLater(JsonNode? testCase)
    {
        static async Task<string> Later()
        {
            await Task.Yield();
            return "Sunny in x";
        }
        static Agent AgentWith(Scripted model) => new(
            name: "assistant", tools: [new Tool("get_weather", "Current weather for a city.", "city: string", (_, _) => Later())], modelHandler: model.Call);
        JsonObject refused;
        try
        {
            AgentWith(new Scripted("get_weather")).Run(PromptOf(testCase));
            refused = Js.Obj(("code", null), ("error_type", null));
        }
        catch (IshException error)
        {
            refused = Js.Obj(("code", error.Code), ("error_type", ErrorType(error)));
        }
        var model = new Scripted("get_weather");
        var response = AgentWith(model).RunAsync(PromptOf(testCase)).GetAwaiter().GetResult();
        return Js.Obj(
            ("blocking", refused),
            ("asynchronous", Js.Obj(("content", response.Content), ("model_saw_result", model.Messages[^1]!.ToJsonString().Contains("Sunny in x", StringComparison.Ordinal)))));
    }

    private static JsonNode BorrowsContext(JsonNode? testCase)
    {
        var held = new List<Context>();
        var model = new Scripted();
        var agent = AgentOf(testCase, null, new Counter(), held, model.Call);
        var context = held[0];
        agent.Run(PromptOf(testCase));
        var offered = model.Tools.Count > 0 ? model.Tools[0] : [];
        var system = model.Messages.Count > 0
            ? (Js.AsArray(model.Messages[0])?.Select(message => message).FirstOrDefault(message => Js.Str(Js.At(message, "role")) == "system"))
            : null;
        var systemText = string.Concat((Js.AsArray(Js.At(system, "content"))?.ToList() ?? new List<JsonNode?>())
            .Where(part => Js.Str(Js.At(part, "type")) == "text").Select(part => Js.Str(Js.At(part, "text")) ?? ""));
        var usable = true;
        JsonNode? value = null;
        try
        {
            var entry = context.Get("plan");
            value = entry is null ? null : Js.Clone(Js.At(Host.ToJson(entry), "value"));
        }
        catch (IshException)
        {
            usable = false;
        }
        context.Close();
        return Js.Obj(
            ("host_value_visible_to_run", systemText.Contains("plan", StringComparison.Ordinal)),
            ("context_tool_names_offered", offered.Count > 0), ("context_usable_after_run", usable),
            ("context_value_after_run", value), ("context_closed_by_run", !usable));
    }

    private static JsonNode SkillPaths(JsonNode? testCase)
    {
        WriteSkills(testCase);
        var skills = new Skills();
        skills.Register("host-skill", "---\nname: host-skill\ndescription: host\n---\nbody");
        var first = new Scripted();
        var second = new Scripted();
        AgentOf(testCase, null, new Counter(), [], first.Call).Run(PromptOf(testCase));
        AgentOf(testCase, null, new Counter(), [], second.Call).Run(PromptOf(testCase));
        bool released;
        try
        {
            skills.List();
            released = false;
        }
        catch (IshException)
        {
            released = true;
        }
        skills.Close();
        var offered = new[] { "activate_skill", "read_skill", "search_skills" };
        return Js.Obj(
            ("second_run_builds_fresh_catalog", second.Tools.Count > 0 && offered.All(name => second.Tools[0].Contains(name))),
            ("host_skills_object_released_by_run", released));
    }

    private static JsonNode ToolSkillCatalog(JsonNode? testCase)
    {
        var catalogs = new[] { new Skills(), new Skills() };
        foreach (var catalog in catalogs)
        {
            catalog.Register("deploy", "---\nname: deploy\ndescription: d\n---\nbody");
        }
        catalogs[1].Activate("deploy");
        var tools = new[] { "shut", "open" }.Select((name, index) =>
            new Tool(name, name, "city: string", (_, _) => "x", requiresSkill: "deploy", skills: catalogs[index])).ToArray();
        var model = new Scripted();
        new Agent(tools: tools, modelHandler: model.Call).Run(PromptOf(testCase));
        foreach (var catalog in catalogs)
        {
            catalog.Close();
        }
        return Js.Obj(("shut_offered", model.Tools[0].Contains("shut")), ("open_offered", model.Tools[0].Contains("open")));
    }

    private static JsonNode EvalSuiteStore()
    {
        using var store = new Persistence(mode: Ish.Harness.Types.WalMode.Memory);
        var cases = new[]
        {
            new Ish.Harness.Types.EvalArtifactCase
            {
                Id = "only",
                Observed = Js.Obj(("content", "one")),
                Expected = Js.Obj(("expected_output_contains", "one")),
            },
        };
        var suite = Evaluation.BuildSuite(cases, persistence: store, runId: "suite-1");
        var stored = Evaluation.LoadRun("suite-1", persistence: store);
        JsonArray Ids(IEnumerable<Ish.Harness.Types.CaseResult>? results) =>
            new((results ?? []).Select(result => (JsonNode?)JsonValue.Create(result.Id)).ToArray());
        return Js.Obj(("suite_case_ids", Ids(suite.Cases)), ("stored_case_ids", Ids(stored?.Cases)));
    }

    private static JsonNode StreamResultEarly(JsonNode? testCase)
    {
        var tool = ToolNameOf(testCase);
        var prompt = PromptOf(testCase);
        using var stream = AgentOf(testCase, null, new Counter(), [], new Scripted(tool).Call).Stream(prompt);
        var before = Code(() => stream.Result());
        stream.Next();
        var afterFirst = Code(() => stream.Result());
        foreach (var _ in stream) { }
        var done = stream.Result();
        var second = stream.Result();
        stream.Close();
        using var closing = AgentOf(testCase, null, new Counter(), [], new Scripted(tool).Call).Stream(prompt);
        closing.Next();
        closing.Close();
        return Js.Obj(
            ("before_first_pull", before), ("after_first_event", afterFirst),
            ("after_done", Js.Obj(("content", done.Content))),
            ("second_call_equal", Js.Eq(Host.ToJson(done), Host.ToJson(second))),
            ("closed_early", Code(() => closing.Result())));
    }

    private static readonly string[] HostMembers =
    [
        "cancellation", "engine", "fallback", "status_lookup", "model_handler", "async_model_handler", "draft_model_handler",
        "on_event", "on_lifecycle", "on_tool_stage", "policy_handler", "persistence_hooks",
    ];

    /// <summary>The (operation, payload) rows Rust's ABI trace file holds so far.</summary>
    private static List<(string Operation, string Payload)> TraceRows()
    {
        var path = Environment.GetEnvironmentVariable("ISH_ABI_TRACE_FILE");
        var rows = new List<(string, string)>();
        if (path is null || !File.Exists(path)) return rows;
        foreach (var line in File.ReadAllLines(path))
        {
            var tab = line.IndexOf('\t');
            rows.Add(tab < 0 ? (line, "") : (line[..tab], line[(tab + 1)..]));
        }
        return rows;
    }

    /// <summary>The agent.run requests Rust received since row `from` of its ABI trace.</summary>
    private static List<string> RunRequestsSince(int from) =>
        TraceRows().Skip(from).Where(row => row.Operation == "agent.run").Select(row => row.Payload).ToList();

    private static JsonNode SandboxCallOfAHostTool(JsonNode? testCase)
    {
        const string secret = "correct-horse-battery";
        var line = "found " + secret + " " + string.Concat(Enumerable.Repeat("word ", 30)) + "\n";
        using var sandbox = new Sandbox(rootDir: StorageDir());
        sandbox.WriteFile("log.txt", string.Concat(Enumerable.Repeat(line, 100)));
        using var masker = new SecretMasker(knownSecrets: [secret]);
        var shown = "";
        var look = new Tool("look", "Look.", "city: string", (arguments, cancellation) =>
        {
            shown = sandbox.Grep("found");
            return "looked";
        });
        var agent = new Agent(tools: [look], secretMasker: masker) { ModelHandler = new Scripted("look").Call };
        var content = agent.Run(PromptOf(testCase)).Content;
        // the answer names the file with all of the output
        var named = shown.Split([' ', '\t', '\r', '\n', '"', '\'', '`', '[', ']', '(', ')', ',', ';'])
            .Select(word => word.TrimEnd('.')).First(word => word.EndsWith(".out", StringComparison.Ordinal));
        var stored = File.ReadAllText(named);
        var masked = "found " + new string('*', secret.Length) + " word";
        return Js.Obj(("content", content), ("secret_stored", stored.Contains(secret, StringComparison.Ordinal)),
            ("masked_lines", stored.Split(masked).Length - 1));
    }

    private static JsonNode FunctionLessHostValues(JsonNode? testCase)
    {
        var prompt = PromptOf(testCase);
        var model = new Scripted("minify");
        var minify = new Tool("minify", "Minify.", "city: string", null!, operation: "schema.minify", basePayload: Js.Obj(("schema", Js.Obj(("type", "object"), ("title", "T")))));
        new Agent(tools: [minify]) { ModelHandler = model.Call }.Run(prompt);
        var bare = new Tool("bare", "Bare.", "city: string", null!);
        using var server = new McpServer("s", "1");
        JsonNode Refused(Action action)
        {
            try { action(); }
            catch (IshException error) { return Js.Obj(("code", error.Code), ("message", error.Message)); }
            return Js.Obj(("code", null), ("message", null));
        }
        var result = model.Messages[1]!.AsArray().First(message => Js.Str(Js.At(message, "role")) == "tool");
        return Js.Obj(
            ("operation_result", Js.Clone(Js.At(result, "content"))),
            ("tool", Refused(() => new Agent(tools: [bare]) { ModelHandler = new Scripted().Call }.Run(prompt))),
            ("workflow", Refused(() => new Agent(workflows: [bare]) { ModelHandler = new Scripted().Call }.Run(prompt))),
            ("subagent", Refused(() => new Agent(subagents: [new Subagent("helper", "Helps.", null!)]) { ModelHandler = new Scripted().Call }.Run(prompt))),
            ("mcp_server", Refused(() => server.Handle(Js.Obj(("jsonrpc", "2.0"), ("id", 1), ("method", "tools/list")), [bare]))));
    }

    private static JsonNode OptionalFunctionOption(JsonNode? testCase)
    {
        var prompt = PromptOf(testCase);
        var before = TraceRows().Count;
        var agent = AgentOf(testCase, null, new Counter(), [], new Scripted().Call);
        var without = agent.Run(prompt).Content;
        var cancellation = new Cancellation();
        var uncancelled = agent.Run(prompt, cancellation: cancellation).Content;
        var cancelled = new Cancellation();
        cancelled.Cancel();
        var withCancelled = agent.Run(prompt, cancellation: cancelled);
        var invoked = false;
        using var policy = new DataPolicy();
        policy.Check("fetch_page", "send_email", engine: (request, _) => { invoked = true; return new { allowed = true }; });
        var sentKeys = new SortedSet<string>(StringComparer.Ordinal);
        foreach (var (operation, payload) in TraceRows().Skip(before))
        {
            if (operation is not ("agent.run" or "agent.request.compose" or "data_policy.engine.check")) continue;
            JsonNode? request;
            try { request = JsonNode.Parse(payload); } catch (JsonException) { continue; }
            var members = (request as JsonObject)?["request"] as JsonObject ?? request as JsonObject;
            if (members is null) continue;
            foreach (var key in HostMembers) if (members.ContainsKey(key)) sentKeys.Add(key);
        }
        var sent = sentKeys.ToList();
        return Js.Obj(
            ("without_options", Js.Obj(("content", without))), ("with_uncancelled", Js.Obj(("content", uncancelled))),
            ("with_cancelled", Js.Obj(("stop_reason", withCancelled.StopReason.Value))),
            ("function_option_invoked", invoked), ("host_members_sent_to_rust", Js.ArrOf(sent.Select(key => (object?)key))));
    }
}

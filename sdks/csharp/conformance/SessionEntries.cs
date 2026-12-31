using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

/// <summary>The case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or acp).
/// run.py is the client of all three (see session_entries.py). `http` prints the port of `Agent.ServeHttp` and serves until standard input
/// ends; `acp` is `Agent.ServeAcp`; `sdk` runs the calls that arrive as JSON lines on standard input, one line of answer each.</summary>
internal sealed class SessionEntries
{
    private readonly Agent _agent;
    private AgentSession? _session;
    private SessionEventStream? _events;
    private AgentStream? _turn;

    /// <summary>An agent with functions of its own calls the handle's controls in their async forms.</summary>
    private readonly bool _asynchronous;

    private SessionEntries(Agent agent, bool asynchronous)
    {
        _agent = agent;
        _asynchronous = asynchronous;
    }

    /// <summary>The MCP servers a call names, as the SDK's type; null when it names no list.</summary>
    private static List<McpServerSpec>? Servers(JsonNode call) =>
        call["mcp_servers"] is { } given ? Host.Typed<List<McpServerSpec>>(given.DeepClone()) : null;

    /// <summary>The result of one form of a control: the async one for an agent with functions of its own.</summary>
    private T Either<T>(Func<T> now, Func<Task<T>> later) => _asynchronous ? later().GetAwaiter().GetResult() : now();

    private object? Either(Action now, Func<Task> later)
    {
        if (_asynchronous) later().GetAwaiter().GetResult();
        else now();
        return null;
    }

    public static void Run(JsonNode testCase)
    {
        string Text(string member) => (string)testCase[member]!;
        var modelConfig = Js.Obj(("provider", "openai_chat"), ("name", "gpt-4.1"));
        if (testCase["keyless"] is null)
        {
            modelConfig["base_url"] = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL");
            modelConfig["api_key"] = "conformance-test-key";
        }
        SecretMasker? masker = null;
        if (Js.Str(testCase["secret"]) is { } secret)
        {
            masker = new SecretMasker();
            masker.Register(secret);
        }
        var functions = new ObservedAgent(testCase);
        Skills? skills = null;
        if (testCase["skills"] is JsonArray given)
        {
            skills = new Skills();
            foreach (var skill in given) skills.Register(Js.Str(skill!["name"])!, Js.Str(skill["content"])!, Js.Str(skill["description"]));
        }
        var agent = new Agent(name: "conformance-session", instructions: "answer briefly", modelConfig: testCase["model"] is null ? modelConfig : null,
            persistence: new Persistence(path: Path.Combine(Text("storage_path"), "sessions.db")), sandbox: new Sandbox(rootDir: Text("workspace")),
            plan: new Plan(), contextWindowTokens: (long)testCase["context_window_tokens"]!,
            maxToolResultChars: testCase["max_tool_result_chars"]?.GetValue<long>(), secretMasker: masker, skills: skills,
            subagentDefinitions: testCase["subagent_definitions"] is JsonArray children ? children.Select(child => Host.Typed<SubagentDefinition>(child!)).ToList() : null,
            tools: functions.Tools(testCase["tools"]));
        if (testCase["model"] is not null) agent.ModelHandler = functions.Model;
        switch (Text("entry"))
        {
            case "acp":
                agent.ServeAcp(settingsFiles: (bool)testCase["settings_files"]!, authEnvNames: testCase["auth_env_names"]?.AsArray().Select(name => (string)name!).ToList());
                return;
            case "http":
                var server = agent.ServeHttp(allowSessionCwd: true, allowStdioMcpServers: true, authToken: "conformance");
                Say(Js.Obj(("port", server.Address().Port)));
                Console.In.ReadToEnd();
                server.Close();
                return;
        }
        var entries = new SessionEntries(agent, testCase["tools"] is not null);
        while (Console.In.ReadLine() is { } line)
        {
            try
            {
                var answer = Host.ToJson(entries.Call(JsonNode.Parse(line)!));
                Say(new JsonObject { ["ok"] = answer?.DeepClone() });
            }
            catch (IshException error)
            {
                Say(Js.Obj(("code", error.Code), ("error", error.Message)));
            }
        }
    }

    private object? Call(JsonNode call)
    {
        string Text(string member) => (string)call[member]!;
        switch (Text("do"))
        {
            case "start": return Opened(_agent.StartSession(cwd: Text("cwd"), interactive: call["interactive"]?.GetValue<bool>(), settingsFiles: call["settings_files"]?.GetValue<bool>(), commands: call["commands"]?.GetValue<bool>(),
                additionalFolders: call["additional_folders"]?.AsArray().Select(folder => (string)folder!).ToList(), mcpServers: Servers(call)));
            case "enqueue_parts": return _session!.Enqueue(Host.Typed<List<PromptPart>>(call["parts"]!.DeepClone()), messageId: Text("message_id"));
            case "resend_queued":
            {
                var read = _session!.Queue().Messages[0].Parts;
                var edited = Host.Typed<List<PromptPart>>(Host.ToJson(read));
                edited[0].Text = Text("text");
                var updated = _session!.UpdateQueued(Text("message_id"), parts: edited);
                return new JsonObject { ["queued"] = Host.ToJson(read), ["updated"] = Host.ToJson(updated.Parts) };
            }
            case "resend_restored":
            {
                var last = _session!.Checkpoints().Checkpoints[0].CheckpointId;
                var prompt = _session!.RestoreCheckpoint(last, new RestoreScope("conversation")).Conversation!.Prompt;
                var turn = _session!.PromptParts(prompt);
                JsonNode? started = null;
                while (turn.Next() is { } item)
                    if (item.EventType == "turn_start") started = Host.ToJson(Host.Typed<TurnStart>(Host.ToJson(item.Data)).Prompt);
                return new JsonObject { ["restored"] = Host.ToJson(prompt), ["started"] = started };
            }
            case "update_parts": return _session!.UpdateQueued(Text("message_id"), parts: Host.Typed<List<PromptPart>>(call["parts"]!.DeepClone()));
            case "prompt_parts": _session!.PromptParts(Host.Typed<List<PromptPart>>(call["parts"]!.DeepClone())); return null;
            case "typed_prompts":
            {
                var loaded = _agent.LoadSession(Text("session_id"));
                var events = loaded.Events(afterSequence: 0);
                JsonNode? Read(JsonNode? data) => Host.ToJson(Host.Typed<TurnStart>(data).Prompt);
                var ev = events.Next()!;
                while (ev.Kind != "turn_start") ev = events.Next()!;
                var answer = new JsonObject { ["stored"] = Read(Host.ToJson(ev.Payload)), ["later"] = Read(call["later"]?.DeepClone()) };
                loaded.Close();
                return answer;
            }
            case "load": return Opened(_agent.LoadSession(Text("session_id"), mcpServers: Servers(call)), (long?)call["after_sequence"] ?? 0);
            case "event": return _events!.Next();
            case "prompt": _turn = _session!.Prompt(Text("text")); return null;
            case "turn_event": return _turn!.Next();
            case "cancel": return Either(() => _session!.Cancel(), () => _session!.CancelAsync());
            case "answer_permission":
            {
                var option = new PermissionOptionId(Text("option_id"));
                return Either(() => _session!.AnswerPermission(Text("request_id"), option), () => _session!.AnswerPermissionAsync(Text("request_id"), option));
            }
            case "set_mode": return Either(() => _session!.SetMode(new SessionMode(Text("mode"))), () => _session!.SetModeAsync(new SessionMode(Text("mode"))));
            case "set_config": return Either(() => _session!.SetConfig(Text("key"), Text("value")), () => _session!.SetConfigAsync(Text("key"), Text("value")));
            case "config": return Either(() => _session!.Config(), () => _session!.ConfigAsync());
            case "jobs": return Either(() => _session!.Jobs(), () => _session!.JobsAsync());
            case "end_job": return Either(() => _session!.EndJob(Text("job_id")), () => _session!.EndJobAsync(Text("job_id")));
            case "rules": return Either(() => _session!.Rules(), () => _session!.RulesAsync());
            case "delete_rule": return Either(() => _session!.DeleteRule(Text("rule_id")), () => _session!.DeleteRuleAsync(Text("rule_id")));
            case "answer_question":
                return _session!.AnswerQuestion(Text("request_id"), selected: call["selected"]?.AsArray().Select(item => (string)item!).ToList(), text: (string?)call["text"]);
            case "answer_plan":
                return _session!.AnswerPlan(Text("request_id"), new PlanDecision(Text("decision")),
                    mode: call["mode"] is null ? null : new ApprovedPlanMode(Text("mode")), text: (string?)call["text"]);
            case "restore_checkpoint": return _session!.RestoreCheckpoint(Text("checkpoint_id"), new RestoreScope(Text("restore")));
            case "clear_checkpoint_files": return _session!.ClearCheckpointFiles();
            case "enqueue":
                return _session!.Enqueue(new[] { new PromptPart { Type = "text", Text = Text("text") } },
                    delivery: new MessageDelivery(Text("delivery")), messageId: Text("message_id"));
            case "add_folder": return _session!.RegisterFolder(Text("path"));
            case "set_trust": return _session!.SetTrust(Text("path"), new TrustDecision(Text("decision")), Text("content_hash"));
            case "fork":
                var source = _session!;
                var copy = Opened(source.Fork(checkpointId: (string?)call["checkpoint_id"]));
                source.Close();
                return copy;
            case "set_title": return _session!.SetTitle(Text("title"));
            case "compact": return _session!.Compact(instructions: Text("instructions"));
            case "job_output": return _session!.JobOutput(Text("job_id"), position: 0);
            case "history": return _session!.History(before: (long?)call["before"], limit: (long?)call["limit"]);
            case "search": return _agent.SearchSessions(Text("query"));
            case "close": _session!.Close(); return null;
            default: throw new InvalidOperationException($"unknown call {call.ToJsonString()}");
        }
    }

    private string? Opened(AgentSession session, long after = 0)
    {
        _session = session;
        _events = session.Events(afterSequence: after);
        return session.Id();
    }

    private static void Say(JsonNode value)
    {
        Console.Out.WriteLine(Js.Dump(value));
        Console.Out.Flush();
    }
}

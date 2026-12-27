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

    private SessionEntries(Agent agent)
    {
        _agent = agent;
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
            tools: functions.Tools(testCase["tools"]));
        if (testCase["model"] is not null) agent.ModelHandler = functions.Model;
        switch (Text("entry"))
        {
            case "acp":
                agent.ServeAcp(settingsFiles: (bool)testCase["settings_files"]!);
                return;
            case "http":
                var server = agent.ServeHttp(allowSessionCwd: true, allowStdioMcpServers: true, authToken: "conformance");
                Say(Js.Obj(("port", server.Address().Port)));
                Console.In.ReadToEnd();
                server.Close();
                return;
        }
        var entries = new SessionEntries(agent);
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
                additionalFolders: call["additional_folders"]?.AsArray().Select(folder => (string)folder!).ToList()));
            case "load": return Opened(_agent.LoadSession(Text("session_id")), (long?)call["after_sequence"] ?? 0);
            case "event": return _events!.Next();
            case "prompt": _turn = _session!.Prompt(Text("text")); return null;
            case "turn_event": return _turn!.Next();
            case "cancel": _session!.Cancel(); return null;
            case "answer_permission": _session!.AnswerPermission(Text("request_id"), new PermissionOptionId(Text("option_id"))); return null;
            case "set_mode": return _session!.SetMode(new SessionMode(Text("mode")));
            case "set_config": return _session!.SetConfig(Text("key"), Text("value"));
            case "answer_question":
                return _session!.AnswerQuestion(Text("request_id"), selected: call["selected"]!.AsArray().Select(item => (string)item!).ToList());
            case "answer_plan":
                return _session!.AnswerPlan(Text("request_id"), new PlanDecision(Text("decision")), mode: new ApprovedPlanMode(Text("mode")));
            case "restore_checkpoint": return _session!.RestoreCheckpoint(Text("checkpoint_id"), new RestoreScope(Text("restore")));
            case "clear_checkpoint_files": return _session!.ClearCheckpointFiles();
            case "enqueue":
                return _session!.Enqueue(new ContentPart[] { new TextPart { Type = "text", Text = Text("text") } },
                    delivery: new MessageDelivery(Text("delivery")), messageId: Text("message_id"));
            case "add_folder": return _session!.RegisterFolder(Text("path"));
            case "set_trust": return _session!.SetTrust(Text("path"), new TrustDecision(Text("decision")), Text("content_hash"));
            case "jobs": return _session!.Jobs();
            case "end_job": return _session!.EndJob(Text("job_id"));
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

// The case kind `session_functions`: an agent's own functions in its sessions, through the public surface of the SDK (Agent.StartSession,
// LoadSession, ServeHttp, ServeAcp). The member `session` of a case says what the agent has, what its model answers and how the session is
// driven; every runner reports the same observation.
using System.Diagnostics;
using System.Net.Http.Headers;
using System.Runtime.CompilerServices;
using System.Text;
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

/// <summary>The functions of one agent and what they saw.</summary>
internal sealed class ObservedAgent
{
    /// <summary>The longest any wait takes before the case fails.</summary>
    public static readonly TimeSpan Wait = TimeSpan.FromSeconds(30);

    /// <summary>What a function of the case does; `answer` when it names none.</summary>
    private static readonly string[] Behaviours = { "answer", "meet", "wait_for_cancel", "throw", "call_session" };

    private readonly JsonNode _spec;
    private readonly object _gate = new();
    private readonly List<string> _calls = new();
    private readonly List<HostModelRequest> _requests = new();
    private readonly CountdownEvent _meeting = new(2);
    private readonly ManualResetEventSlim _started = new();
    private readonly ManualResetEventSlim _cancelled = new();

    public ObservedAgent(JsonNode spec) => _spec = spec;

    public JsonArray Events { get; } = new();
    public JsonArray Policy { get; } = new();
    public JsonArray SessionCalls { get; } = new();

    /// <summary>What stands for the case's `secret` wherever the model can see it.</summary>
    public string Token { get; set; } = "";

    /// <summary>The session the function of `call_session` calls.</summary>
    public AgentSession? Session { get; set; }

    public JsonArray Calls()
    {
        lock (_gate) return Js.Arr(_calls.ToArray<object?>());
    }

    public int RequestCount()
    {
        lock (_gate) return _requests.Count;
    }

    public void AwaitStart()
    {
        if (!_started.Wait(Wait)) throw new InvokeError("the function never started");
    }

    public bool AwaitCancellation() => Calls().Count > 0 && _cancelled.Wait(Wait);

    private Func<JsonObject, Cancellation, object> Function(JsonNode item)
    {
        var (name, behaviour) = (Js.Str(item["name"])!, Js.Str(item["behaviour"]) ?? "answer");
        if (!Behaviours.Contains(behaviour)) throw new InvokeError($"unknown behaviour '{behaviour}' of '{name}'");
        return (arguments, cancellation) => Call(item, name, behaviour, arguments, cancellation);
    }

    private string Call(JsonNode item, string name, string behaviour, JsonObject arguments, Cancellation cancellation)
    {
        var given = Js.Str(arguments["order"] ?? arguments["prompt"]);
        lock (_gate) _calls.Add($"{name} {given}");
        if (behaviour == "meet") // returns only while the other session's call is in flight too
        {
            _meeting.Signal();
            if (!_meeting.Wait(Wait)) throw new InvalidOperationException("the other call never came");
        }
        if (behaviour == "wait_for_cancel")
        {
            _started.Set();
            if (cancellation.Wait(Wait.TotalSeconds)) _cancelled.Set();
        }
        if (behaviour == "throw") throw new InvalidOperationException($"{name} failed on {given}");
        if (behaviour == "call_session")
        {
            foreach (var call in SessionCases.Items(item["session_calls"]))
            {
                var answer = SessionCases.CallSession(Session!, call!);
                lock (_gate) SessionCalls.Add((JsonNode)answer);
            }
        }
        return Js.Str(item["result"]) ?? $"{name} handled {given}";
    }

    /// <summary>The first entry of `model` whose `match` (and `requires`, when it has one) is in the messages answers; an argument
    /// `$secret` is the token of the case's secret.</summary>
    private ModelResponse Model(HostModelRequest request, ModelChunks chunks)
    {
        var text = Js.Dump(Host.ToJson(request.Messages));
        lock (_gate) _requests.Add(request);
        var reply = SessionCases.Items(_spec["model"]).First(entry => text.Contains(Js.Str(entry!["match"])!, StringComparison.Ordinal)
            && text.Contains(Js.Str(entry["requires"]) ?? "", StringComparison.Ordinal))!;
        if (Js.Str(reply["throw"]) is { } failure) throw new InvalidOperationException(failure);
        return new ModelResponse
        {
            Content = Js.Str(reply["content"]),
            ToolCalls = SessionCases.Items(reply["tool_calls"]).Select(call => new ToolCall
            {
                Id = Js.Str(call!["id"])!, Name = Js.Str(call["name"])!, Arguments = Given((JsonObject)call["arguments"]!),
            }).ToList(),
        };
    }

    private JsonObject Given(JsonObject arguments) => new(arguments.Select(argument =>
        KeyValuePair.Create(argument.Key, Js.Str(argument.Value) == "$secret" ? JsonValue.Create(Token) : argument.Value?.DeepClone())));

    /// <summary>The messages of each model request.</summary>
    public List<string> History()
    {
        lock (_gate) return _requests.Select(request => Js.Dump(Host.ToJson(request.Messages))).ToList();
    }

    private object Decide(object? request)
    {
        var asked = Host.ToJson(request)!;
        lock (_gate)
        {
            Policy.Add((JsonNode)Js.Obj(("action", asked["action"]?.DeepClone()), ("target_tool", asked["target_tool"]?.DeepClone()),
                ("payload", asked["payload"]?.DeepClone())));
        }
        if (Js.Str(_spec["policy_throws"]) is { } failure) throw new InvalidOperationException(failure);
        var denied = SessionCases.Items(_spec["policy_denies"]).Any(item => JsonNode.DeepEquals(item, asked["payload"]));
        return new { allowed = !denied, reason = "denied by the policy" };
    }

    private void Event(StreamEvent item)
    {
        var members = Host.ToJson(item.Data) is JsonObject data
            ? Js.Arr(data.Select(member => member.Key).Order(StringComparer.Ordinal).ToArray<object?>())
            : null;
        lock (_gate) Events.Add((JsonNode)Js.Obj(("type", item.EventType), ("members", members)));
        if (Js.Str(_spec["on_event"]) == "fail") throw new InvalidOperationException("the event function failed");
    }

    private List<Tool> Tools(JsonNode? items) => SessionCases.Items(items).Select(item => new Tool(Js.Str(item!["name"])!, Js.Str(item["description"])!,
        "order: string", Function(item), readOnly: item["read_only"]?.GetValue<bool>(),
        requiresApproval: item["requires_approval"]?.GetValue<bool>(), mutates: item["mutates"]?.GetValue<bool>(),
        secretInputs: item["secret_inputs"] is { } paths ? SessionCases.Items(paths).Select(path => Js.Str(path)!).ToList() : null,
        maxResultChars: item["max_result_chars"]?.GetValue<long>())).ToList();

    /// <summary>The agent of the case, built from public values only.</summary>
    public Agent Agent(Persistence? store, JsonNode? tools)
    {
        var agent = new Agent
        {
            Name = "clerk",
            Instructions = "Answer briefly.",
            Persistence = store,
            Tools = Tools(tools),
            Workflows = Tools(_spec["workflows"]),
            Subagents = SessionCases.Items(_spec["subagents"]).Select(item => new Subagent(Js.Str(item!["name"])!, Js.Str(item["description"])!,
                Function(item))).ToList(),
        };
        if (_spec["model"] is not null) agent.ModelHandler = Model;
        else
        {
            agent.ModelConfig = new ModelConfig
            {
                Provider = ProviderKind.OpenaiChat, Name = "gpt-4.1", ApiKey = "conformance-test-key",
                BaseUrl = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL"),
            };
        }
        if (_spec["policy_denies"] is not null || _spec["policy_throws"] is not null)
        {
            agent.PolicyHandler = Decide;
            agent.SanitizeLiteralArguments = true;
        }
        if (_spec["on_event"] is not null) agent.OnEvent = Event;
        agent.MaxToolResultChars = _spec["max_tool_result_chars"]?.GetValue<long>();
        // tools Rust runs itself, as descriptors
        if (_spec["operation_tools"] is { } descriptors) agent.ContextTools = SessionCases.Items(descriptors).Select(item => (object)item!).ToList();
        if (_spec["persistence_hooks"] is not null)
        {
            agent.PersistenceHooks = new Dictionary<string, Func<JsonObject, Cancellation, object>> { ["start_trace"] = (_, _) => null! };
        }
        return agent;
    }

    /// <summary>The tool results of its own turn (after the last user message) each model request carried.</summary>
    public JsonArray ResultsRead()
    {
        lock (_gate)
        {
            return Js.Arr(_requests.Select(request => (object?)ToolResults(SessionCases.Items(Host.ToJson(request.Messages)).Reverse()
                .TakeWhile(message => Js.Str(message!["role"]) != "user").Reverse())).ToArray());
        }
    }

    private static JsonArray ToolResults(IEnumerable<JsonNode?> messages) => Js.Arr(messages.Where(message => Js.Str(message!["role"]) == "tool")
        .Select(message => (object?)string.Concat(SessionCases.Items(message!["content"]).Select(part => Js.Str(part!["text"])))).ToArray());

    /// <summary>What the functions saw: the calls in order, the policy requests, the tools offered with the first model request, the tool
    /// results the last one carried, and what the session answered a function that called it.</summary>
    public JsonObject Report()
    {
        lock (_gate)
        {
            var offered = SessionCases.Items(Host.ToJson(_requests.FirstOrDefault()?.Tools)).Select(tool => Js.Str(tool!["function"]!["name"]))
                .Order(StringComparer.Ordinal);
            return Js.Obj(
                ("calls", Js.Arr(_calls.ToArray<object?>())),
                ("policy", Policy.DeepClone()),
                ("offered", Js.Arr(offered.ToArray<object?>())),
                ("tool_results", ToolResults(SessionCases.Items(Host.ToJson(_requests.LastOrDefault()?.Messages)))),
                ("event_types", Js.Arr(Events.Select(item => (object?)item!["type"]!.DeepClone()).ToArray())),
                ("session_calls", SessionCalls.DeepClone()));
        }
    }
}

/// <summary>A client of the Agent Client Protocol over a child process's standard input and output, one JSON-RPC message per line.</summary>
internal sealed class AcpClient : IDisposable
{
    private readonly Process _child;
    private readonly Timer _watchdog;
    private int _nextId;

    public AcpClient()
    {
        var start = new ProcessStartInfo(Environment.ProcessPath!)
        {
            RedirectStandardInput = true, RedirectStandardOutput = true, UseShellExecute = false, StandardInputEncoding = new UTF8Encoding(false),
            StandardOutputEncoding = new UTF8Encoding(false),
        };
        // `dotnet Conformance.dll`: the assembly is the first argument; a program of its own needs none
        if (Path.GetFileNameWithoutExtension(Environment.ProcessPath!) == "dotnet") start.ArgumentList.Add(Environment.GetCommandLineArgs()[0]);
        start.Environment[SessionCases.AcpChild] = "1";
        _child = Process.Start(start)!;
        // a child that never answers ends the reads below
        _watchdog = new Timer(_ => _child.Kill(), null, 2 * ObservedAgent.Wait, Timeout.InfiniteTimeSpan);
    }

    public List<JsonNode> Updates { get; } = new();

    public JsonNode Request(string method, JsonObject parameters)
    {
        var id = ++_nextId;
        _child.StandardInput.Write(Js.Dump(Js.Obj(("jsonrpc", "2.0"), ("id", id), ("method", method), ("params", parameters))) + "\n");
        _child.StandardInput.Flush();
        while (true)
        {
            var line = _child.StandardOutput.ReadLine() ?? throw new InvokeError($"the ACP server ended before it answered {method}");
            var message = JsonNode.Parse(line)!;
            if (Js.Str(message["method"]) == "session/update") Updates.Add(message["params"]!["update"]!);
            else if (message["method"] is null && message["id"]?.GetValue<int>() == id) return message;
        }
    }

    /// <summary>Closes the child's input and waits for its end; its exit code.</summary>
    public int Close()
    {
        _child.StandardInput.Close();
        _child.StandardOutput.ReadToEnd();
        _child.WaitForExit();
        return _child.ExitCode;
    }

    public void Dispose()
    {
        _watchdog.Dispose();
        _child.Dispose();
    }
}

internal static class SessionCases
{
    /// <summary>Set in the child process that serves the agent of a case over the Agent Client Protocol.</summary>
    public const string AcpChild = "ISH_CONFORMANCE_ACP_CHILD";

    public static IEnumerable<JsonNode?> Items(JsonNode? node) => node as JsonArray ?? Enumerable.Empty<JsonNode?>();

    /// <summary>The answer of a run or a turn, or the code of the error it ended with.</summary>
    private static JsonObject Outcome(Func<AgentRunResponse> call)
    {
        try
        {
            var answer = call();
            return Js.Obj(("content", answer.Content), ("stop_reason", answer.StopReason.Value));
        }
        catch (IshException error)
        {
            return Js.Obj(("code", error.Code));
        }
    }

    /// <summary>What the session answers one call of a function that runs in its turn: a value, or the code of the error.</summary>
    public static JsonObject CallSession(AgentSession session, JsonNode call)
    {
        try
        {
            switch (Js.Str(call["call"]))
            {
                case "config":
                    return Js.Obj(("config", Js.Arr(session.Config().Select(option =>
                        (object?)Js.Obj(("key", option.Key), ("value", Host.ToJson(option.Value)))).ToArray())));
                case "set_mode":
                    return Js.Obj(("mode", session.SetMode(new SessionMode(Js.Str(call["mode"])!)).Value));
                case "prompt":
                    session.Prompt(Js.Str(call["text"])!);
                    return Js.Obj(("prompt", "started"));
                default:
                    throw new InvokeError($"unknown session call '{Js.Str(call["call"])}'");
            }
        }
        catch (IshException error)
        {
            return Js.Obj(("code", error.Code));
        }
    }

    /// <summary>One turn of a session read to its end; each permission request is recorded and gets the next of `answers`. `stop` is
    /// called while its function runs.</summary>
    private static JsonObject Turn(ObservedAgent observed, AgentSession session, JsonNode? prompt, Queue<string>? answers = null,
        JsonArray? permissions = null, Action? stop = null)
    {
        var stream = session.Prompt(Js.Str(prompt)!);
        foreach (var item in stream)
        {
            if (item.EventType == "permission_requested")
            {
                var data = Host.ToJson(item.Data)!;
                permissions!.Add((JsonNode)Js.Obj(("tool", data["tool"]!.DeepClone()), ("arguments", data["arguments"]!.DeepClone()),
                    ("calls_before", observed.Calls()),
                    ("options", Js.Arr(Items(data["options"]).Select(option => (object?)Js.Str(option!["option_id"])).ToArray()))));
                session.AnswerPermission(Js.Str(data["request_id"])!, new PermissionOptionId(answers!.Dequeue()));
            }
            if (stop is not null && item.EventType == "tool_start")
            {
                observed.AwaitStart();
                stop();
            }
        }
        return Outcome(stream.Result);
    }

    /// <summary>A session of a new agent of the case, of which the caller keeps no reference.</summary>
    [MethodImpl(MethodImplOptions.NoInlining)]
    private static AgentSession StartSession(ObservedAgent observed, Persistence store, JsonNode spec) =>
        StartSession(observed.Agent(store, spec["tools"]), spec);

    /// <summary>A session of the agent with the options the case gives, none by default.</summary>
    private static AgentSession StartSession(Agent agent, JsonNode spec) =>
        agent.StartSession(mode: Js.Str(spec["mode"]) is { } mode ? new SessionMode(mode) : null, interactive: Js.Bool(spec["interactive"]));

    /// <summary>Every prompt as a turn of one session.</summary>
    private static JsonObject DriveSession(JsonNode spec, Persistence store)
    {
        var observed = new ObservedAgent(spec);
        var permissions = new JsonArray();
        var answers = new Queue<string>(Items(spec["answers"]).Select(answer => Js.Str(answer)!));
        var session = StartSession(observed, store, spec);
        observed.Session = session;
        var turns = new JsonArray();
        try
        {
            if (spec["drop_agent"] is not null) // the session alone keeps the agent's functions
            {
                GC.Collect();
                GC.WaitForPendingFinalizers();
                GC.Collect();
            }
            foreach (var prompt in Items(spec["prompts"])) turns.Add((JsonNode)Turn(observed, session, prompt, answers, permissions));
        }
        finally
        {
            session.Close();
        }
        var output = observed.Report();
        output["function_cancelled"] = false;
        output["permissions"] = permissions;
        if (spec["as_in_run"] is not null) // the same agent and prompts through Run: the same outcome, functions, policy requests and events
        {
            var run = new ObservedAgent(spec);
            var agent = run.Agent(null, spec["tools"]);
            var runs = new JsonArray();
            foreach (var prompt in Items(spec["prompts"])) runs.Add((JsonNode)Outcome(() => agent.Run(Js.Str(prompt)!)));
            output["as_in_run"] = Js.Obj(("turns", JsonNode.DeepEquals(runs, turns)), ("calls", JsonNode.DeepEquals(run.Calls(), observed.Calls())),
                ("policy", JsonNode.DeepEquals(run.Policy, observed.Policy)), ("events", JsonNode.DeepEquals(run.Events, observed.Events)),
                ("tool_results", JsonNode.DeepEquals(run.ResultsRead(), observed.ResultsRead())));
        }
        output["turns"] = turns;
        return output;
    }

    /// <summary>The first turn is stopped while its function runs, by a cancel or a close of the session (the drive's name); then the other
    /// prompts.</summary>
    private static JsonObject DriveStopped(JsonNode spec, Persistence store)
    {
        var observed = new ObservedAgent(spec);
        var session = observed.Agent(store, spec["tools"]).StartSession();
        var closes = Js.Str(spec["drive"]) == "close";
        Action stop = closes ? session.Close : session.Cancel;
        var turns = new JsonArray();
        foreach (var prompt in Items(spec["prompts"]))
        {
            try
            {
                turns.Add((JsonNode)Turn(observed, session, prompt, stop: turns.Count == 0 ? stop : null));
            }
            catch (IshException error)
            {
                turns.Add((JsonNode)Js.Obj(("code", error.Code)));
            }
        }
        var cancelled = observed.AwaitCancellation();
        if (!closes) session.Close();
        var output = observed.Report();
        output["turns"] = turns;
        output["permissions"] = new JsonArray();
        output["function_cancelled"] = cancelled;
        return output;
    }

    /// <summary>One turn whose model gives the function the token of the case's `secret`: the calls the function got, and the places that
    /// show the secret or its token: the events of the turn, its permission requests, the log of the session, the file of the store and the
    /// model's history.</summary>
    private static JsonObject DriveSecret(JsonNode spec, string folder)
    {
        var observed = new ObservedAgent(spec);
        var (events, questions, log) = (new List<string>(), new List<string>(), new List<string>());
        var answers = new Queue<string>(Items(spec["answers"]).Select(answer => Js.Str(answer)!));
        var path = Path.Combine(folder, "sessions.db");
        JsonObject answered;
        using (var store = new Persistence(path: path))
        using (var masker = new SecretMasker())
        {
            observed.Token = masker.Register(Js.Str(spec["secret"])!);
            var agent = observed.Agent(store, spec["tools"]);
            agent.SecretMasker = masker;
            using var session = StartSession(agent, spec);
            var stream = session.Prompt(Js.Str(spec["prompts"]![0])!);
            foreach (var item in stream)
            {
                var (data, asked) = (Host.ToJson(item.Data), item.EventType == "permission_requested");
                (asked ? questions : events).Add(Js.Dump(data));
                if (asked) session.AnswerPermission(Js.Str(data!["request_id"])!, new PermissionOptionId(answers.Dequeue()));
            }
            answered = Outcome(stream.Result);
            using var stored = session.Events();
            foreach (var entry in stored)
            {
                log.Add(Js.Dump(entry.Payload));
                if (entry.Kind.Value == "turn_end") break;
            }
        }
        var places = new (string Name, List<string> Texts)[]
        {
            ("events", events), ("file", [File.ReadAllText(path, Encoding.Latin1)]), ("history", observed.History()), ("log", log), ("questions", questions),
        };
        JsonArray Shown(string text) => Js.Arr(places.Where(place => place.Texts.Any(item => item.Contains(text, StringComparison.Ordinal)))
            .Select(place => (object?)place.Name).ToArray());
        return Js.Obj(("turn", answered), ("calls", observed.Calls()), ("secret_in", Shown(Js.Str(spec["secret"])!)), ("token_in", Shown(observed.Token)));
    }

    /// <summary>One agent, one session per prompt, both turns at once.</summary>
    private static JsonObject DriveTwoSessions(JsonNode spec, Persistence store)
    {
        var observed = new ObservedAgent(spec);
        var agent = observed.Agent(store, spec["tools"]);
        var prompts = Items(spec["prompts"]).ToList();
        var sessions = prompts.Select(_ => agent.StartSession()).ToList();
        var running = sessions.Zip(prompts, (session, prompt) =>
            Task.Factory.StartNew(() => Turn(observed, session, prompt), TaskCreationOptions.LongRunning)).ToList();
        var turns = running.Select(turn => (object?)turn.GetAwaiter().GetResult()).ToArray();
        foreach (var session in sessions) session.Close();
        var calls = observed.Calls().Select(call => Js.Str(call)).Order(StringComparer.Ordinal);
        return Js.Obj(("turns", Js.Arr(turns)), ("calls", Js.Arr(calls.ToArray<object?>())));
    }

    /// <summary>A session started by the first of `agents` (each a list of tools) and loaded by every later one, each with a
    /// store of its own on the same file; one prompt per agent.</summary>
    private static JsonObject DriveLoad(JsonNode spec, string path)
    {
        var (turns, permissions, calls, offered, ids) = (new JsonArray(), new JsonArray(), new JsonArray(), new JsonArray(), new List<string?>());
        var answers = new Queue<string>(Items(spec["answers"]).Select(answer => Js.Str(answer)!));
        JsonNode? results = null;
        foreach (var tools in Items(spec["agents"]))
        {
            var observed = new ObservedAgent(spec);
            using var store = new Persistence(path: path);
            var agent = observed.Agent(store, tools);
            using var session = ids.Count == 0 ? StartSession(agent, spec) : agent.LoadSession(ids[0]!);
            turns.Add((JsonNode)Turn(observed, session, spec["prompts"]![ids.Count], answers, permissions));
            ids.Add(session.Id());
            var report = observed.Report();
            calls.Add(report["calls"]!.DeepClone());
            offered.Add(report["offered"]!.DeepClone());
            results = report["tool_results"]!.DeepClone();
        }
        return Js.Obj(("turns", turns), ("permissions", permissions), ("same_session", ids.Distinct().Count() == 1), ("calls", calls), ("offered", offered),
            ("tool_results", results));
    }

    /// <summary>The folder of the case's sandbox, with its `files`.</summary>
    private static string WriteFiles(JsonNode spec, string folder)
    {
        var root = Path.Combine(folder, "work");
        foreach (var (name, text) in spec["files"]!.AsObject())
        {
            var path = Path.Combine(root, name);
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            File.WriteAllText(path, Js.Str(text));
        }
        return root;
    }

    /// <summary>The text of each of the case's `files` now, null for one that is gone.</summary>
    private static JsonObject ReadFiles(JsonNode spec, string root)
    {
        var files = new JsonObject();
        foreach (var (name, _) in spec["files"]!.AsObject())
        {
            var path = Path.Combine(root, name);
            files[name] = File.Exists(path) ? File.ReadAllText(path) : null;
        }
        return files;
    }

    /// <summary>A session started in the folder `cwd`, which is then removed; each of `loads` loads it, with a `cwd` or none, and prompts it
    /// or is refused.</summary>
    private static JsonObject DriveMovedFolder(JsonNode spec, string folder)
    {
        var (observed, root, loads) = (new ObservedAgent(spec), WriteFiles(spec, folder), new JsonArray());
        var moved = Path.Combine(root, Js.Str(spec["cwd"])!);
        using (var store = new Persistence(path: Path.Combine(folder, "sessions.db")))
        using (var sandbox = new Sandbox(rootDir: root))
        {
            var agent = observed.Agent(store, spec["tools"]);
            agent.Sandbox = sandbox;
            string started;
            using (var first = agent.StartSession(cwd: Js.Str(spec["cwd"]))) started = first.Id()!;
            Directory.Delete(moved, recursive: true);
            foreach (var load in Items(spec["loads"]))
            {
                AgentSession session;
                try
                {
                    session = Js.Str(load!["cwd"]) is { } cwd ? agent.LoadSession(started, cwd: cwd) : agent.LoadSession(started);
                }
                catch (IshException error)
                {
                    var saysWhy = error.Message.StartsWith(Js.Str(load!["refusal"])!, StringComparison.Ordinal)
                        && error.Message.EndsWith(Js.Str(load["advice"]) ?? "", StringComparison.Ordinal);
                    loads.Add((JsonNode)Js.Obj(("refused", error.Code), ("says_why", saysWhy)));
                    continue;
                }
                using (session)
                {
                    var answered = Turn(observed, session, load["prompt"]);
                    loads.Add((JsonNode)Js.Obj(("same_session", session.Id() == started), ("turn", answered), ("files", ReadFiles(spec, root))));
                }
            }
        }
        return Js.Obj(("loads", loads), ("folder_came_back", Directory.Exists(moved)), ("model_requests", observed.RequestCount()));
    }

    /// <summary>An agent with a sandbox that holds `files`; for each of `cwds` a session with that folder and the prompt, or the refusal of
    /// its start.</summary>
    private static JsonObject DriveFolders(JsonNode spec, string folder)
    {
        var (observed, root, sessions) = (new ObservedAgent(spec), WriteFiles(spec, folder), new JsonArray());
        using (var store = new Persistence(path: Path.Combine(folder, "sessions.db")))
        using (var sandbox = new Sandbox(rootDir: root))
        {
            var agent = observed.Agent(store, spec["tools"]);
            agent.Sandbox = sandbox;
            foreach (var cwd in Items(spec["cwds"]).Select(item => Js.Str(item)!))
            {
                AgentSession session;
                try
                {
                    session = agent.StartSession(cwd: cwd);
                }
                catch (IshException error)
                {
                    sessions.Add((JsonNode)Js.Obj(("refused", error.Code), ("names_the_cwd", error.Message.StartsWith($"cwd '{cwd}' ", StringComparison.Ordinal))));
                    continue;
                }
                using (session) sessions.Add((JsonNode)Turn(observed, session, spec["prompts"]![0]));
            }
        }
        return Js.Obj(("sessions", sessions), ("files", ReadFiles(spec, root)), ("model_requests", observed.RequestCount()),
            ("tool_results", observed.Report()["tool_results"]!.DeepClone()));
    }

    /// <summary>The session API of ServeHttp, driven by a plain HTTP client.</summary>
    private static JsonObject DriveHttp(JsonNode spec, Persistence store)
    {
        var observed = new ObservedAgent(spec);
        using var server = observed.Agent(store, spec["tools"]).ServeHttp(port: 0, authToken: "conformance");
        var address = server.Address();
        using var client = new HttpClient(new HttpClientHandler { UseProxy = false }) { Timeout = ObservedAgent.Wait };
        client.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", "conformance");
        var status = new JsonArray();
        string Post(string path, JsonObject body)
        {
            using var content = new StringContent(Js.Dump(body), Encoding.UTF8, "application/json");
            using var response = client.PostAsync($"http://{address.Host}:{address.Port}{path}", content).GetAwaiter().GetResult();
            status.Add((int)response.StatusCode);
            return response.Content.ReadAsStringAsync().GetAwaiter().GetResult();
        }
        var created = JsonNode.Parse(Post("/api/sessions", Js.Obj()))!;
        var reply = Post($"/api/sessions/{Js.Str(created["session_id"])}/prompt", Js.Obj(("text", Js.Str(spec["prompts"]![0]))));
        var events = reply.Split('\n').Where(line => line.StartsWith("data: ", StringComparison.Ordinal)).Select(line => JsonNode.Parse(line["data: ".Length..])!).ToList();
        IEnumerable<JsonNode> Of(string kind) => events.Where(item => Js.Str(item["kind"]) == kind).Select(item => item["payload"]!);
        return Js.Obj(
            ("status", status),
            ("calls", observed.Calls()),
            ("tool_results", Js.Arr(Of("tool_end").Select(payload => (object?)Js.Obj(("name", payload["name"]?.DeepClone()),
                ("status", payload["status"]?.DeepClone()), ("result", payload["result"]?.DeepClone()))).ToArray())),
            ("text", string.Concat(Of("token").Select(payload => Js.Str(payload["text"])))),
            ("stop_reason", Js.Arr(Of("turn_end").Select(payload => (object?)Js.Str(payload["stop_reason"])).ToArray())));
    }

    /// <summary>The child process of DriveAcp: the agent of the case, served on standard input and output until the client closes them.</summary>
    public static void ServeAcp()
    {
        var spec = JsonNode.Parse(Environment.GetEnvironmentVariable("ISH_CONFORMANCE_CASE_JSON")!)!["session"]!;
        new ObservedAgent(spec).Agent(null, spec["tools"]).ServeAcp();
    }

    private static JsonObject DriveAcp(JsonNode spec, string folder)
    {
        using var client = new AcpClient();
        var initialized = client.Request("initialize", Js.Obj(("protocolVersion", 1), ("clientCapabilities", Js.Obj())));
        var created = client.Request("session/new", Js.Obj(("cwd", folder), ("mcpServers", Js.Arr())));
        var answered = client.Request("session/prompt", Js.Obj(("sessionId", Js.Str(created["result"]?["sessionId"])),
            ("prompt", Js.Arr(Js.Obj(("type", "text"), ("text", Js.Str(spec["prompts"]![0])))))));
        var exitCode = client.Close();
        IEnumerable<JsonNode> Of(string kind) => client.Updates.Where(update => Js.Str(update["sessionUpdate"]) == kind);
        return Js.Obj(
            ("protocol_version", initialized["result"]?["protocolVersion"]?.DeepClone()),
            ("tool_results", Js.Arr(Of("tool_call_update").Select(update => (object?)Js.Obj(("status", update["status"]?.DeepClone()),
                ("result", update["rawOutput"]?.DeepClone()))).ToArray())),
            ("text", string.Concat(Of("agent_message_chunk").Select(update => Js.Str(update["content"]?["text"])))),
            ("stop_reason", Js.Str(answered["result"]?["stopReason"])),
            ("error", Js.Str(answered["error"]?["message"])),
            ("exit_code", exitCode));
    }

    private static JsonObject Drive(JsonNode spec, string folder)
    {
        var path = Path.Combine(folder, "sessions.db");
        var name = Js.Str(spec["drive"]);
        if (name == "acp") return DriveAcp(spec, folder);
        if (name == "load") return DriveLoad(spec, path);
        if (name == "folders") return DriveFolders(spec, folder);
        if (name == "secret") return DriveSecret(spec, folder);
        if (name == "moved_folder") return DriveMovedFolder(spec, folder);
        Func<JsonNode, Persistence, JsonObject> drive = name switch
        {
            "session" => DriveSession,
            "cancel" or "close" => DriveStopped,
            "two_sessions" => DriveTwoSessions,
            "http" => DriveHttp,
            _ => throw new InvokeError($"unknown drive '{name}'"),
        };
        using var store = new Persistence(path: path);
        return drive(spec, store);
    }

    /// <summary>The observation of a session_functions case; an agent the SDK or Rust refuses gives the refusal's code and whether its
    /// message begins with the name of the case's `refused_member`.</summary>
    public static JsonObject Results(JsonNode testCase)
    {
        var (spec, folder) = (testCase["session"]!, Js.Str(testCase["storage_path"])!);
        Directory.CreateDirectory(folder);
        try
        {
            return Drive(spec, folder);
        }
        catch (IshException error)
        {
            var named = Js.Str(spec["refused_member"]) is { } member && error.Message.StartsWith($"{member}: ", StringComparison.Ordinal);
            return Js.Obj(("refused", error.Code), ("names_the_member", named));
        }
    }
}

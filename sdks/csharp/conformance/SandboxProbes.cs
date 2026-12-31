// The case kinds of the sandboxes that are no folder of this machine: an application's own functions, and what a container's options are refused for before
// any engine is asked. Each runs its scenario through the SDK's public classes.
using System.Collections.Concurrent;
using System.Text.Json.Nodes;
using System.Text.RegularExpressions;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class SandboxProbes
{
    /// <summary>An application's sandbox without a machine behind it: files in a dictionary, and commands answered as a shell would answer the text ish sends
    /// (its closing marks carry the id of the call).</summary>
    private sealed class AppSandbox
    {
        private readonly ConcurrentDictionary<string, byte[]> _files = new();
        private readonly ManualResetEventSlim _second = new();
        public readonly ConcurrentQueue<SandboxCommand> Asked = new();
        public readonly ConcurrentQueue<string?> Closed = new(), UploadedFor = new(), DownloadedFor = new();

        public string Text(string path) => _files.TryGetValue(path, out var content) ? System.Text.Encoding.UTF8.GetString(content) : "";

        public SandboxCommandResult Execute(SandboxCommand request)
        {
            Asked.Enqueue(request);
            var command = request.Command;
            if (command.Contains("refuse this"))
                throw new InvalidOperationException("the box is full");
            if (command.Contains("no box today"))
                throw new SandboxUnavailableError("there is no box", new SandboxUnavailableDetails());
            if (command.Contains("lost the box"))
                throw new SandboxGoneError("the box is gone");
            if (command.Contains("stop the work"))
                throw new CancelledError("the work was stopped", new CancelledDetails());
            var said = "ran in the app";
            if (command.Contains("wait for the second"))
                said = _second.Wait(TimeSpan.FromSeconds(20)) ? "both ran" : "alone";
            else if (command.Contains("the second"))
                _second.Set();
            var mark = Regex.Match(command, "#ISH-[0-9A-Za-z_-]+").Value;
            if (Written(command) is { } word)
                return new SandboxCommandResult { Output = $"\n{mark} {word}\n{mark} end\n", ExitCode = 0 };
            return new SandboxCommandResult { Output = $"\n{mark} done 0 {said.Length}\n{mark} end\n{said}", ExitCode = 0 };
        }

        /// <summary>The answer to the two scripts around the upload of a file that is written: nothing is at its path yet, and it is put there under its
        /// name.</summary>
        private string? Written(string command)
        {
            var moved = Regex.Match(command, "p='([^']*)'; t='([^']*)'");
            if (moved.Success && command.Contains("say ok"))
            {
                _files.TryRemove(moved.Groups[2].Value, out var content);
                _files[moved.Groups[1].Value] = content!;
                return "ok";
            }
            return command.Contains("say missing") ? "missing" : null;
        }

        public IReadOnlyList<SandboxFile> Upload(SandboxUpload request)
        {
            UploadedFor.Enqueue(request.SessionId);
            var failed = new List<SandboxFile>();
            foreach (var file in request.Files)
            {
                if (file.Path.StartsWith("/locked/", StringComparison.Ordinal))
                    failed.Add(new SandboxFile { Path = file.Path, Error = SandboxFileProblem.PermissionDenied });
                else
                    _files[file.Path] = file.Content ?? [];
            }
            return failed;
        }

        public IReadOnlyList<SandboxFile> Download(SandboxDownload request)
        {
            DownloadedFor.Enqueue(request.SessionId);
            return request.Paths.Select(path => _files.TryGetValue(path, out var content)
                ? new SandboxFile { Path = path, Content = content }
                : new SandboxFile { Path = path, Error = SandboxFileProblem.FileNotFound }).ToList();
        }
    }

    private static JsonArray Shown(IReadOnlyList<SandboxFile> files) =>
        new(files.Select(file => (JsonNode?)Js.Obj(("path", file.Path), ("bytes", file.Content is null ? null : new JsonArray(file.Content.Select(b => (JsonNode?)JsonValue.Create((int)b)).ToArray())),
            ("error", file.Error?.Value))).ToArray());

    private static JsonObject Failure(Action call)
    {
        try
        {
            call();
            return Js.Obj(("code", null), ("message", null));
        }
        catch (IshException error)
        {
            return Js.Obj(("code", error.Code), ("message", error.Message));
        }
    }

    /// <summary>An application's functions as the sandbox of an agent's tools and of the application's own calls.</summary>
    public static JsonNode SandboxBackend(JsonNode? testCase)
    {
        var app = new AppSandbox();
        var backend = new SandboxBackend(execute: app.Execute, uploadFiles: app.Upload, downloadFiles: app.Download, close: session => app.Closed.Enqueue(session.SessionId), workingDir: "/work");
        var sandbox = new Sandbox(backend: backend);
        var output = Js.Obj(("working_dir", sandbox.WorkingDir()), ("root_dir", sandbox.RootDir));
        var first = Task.Run(() => sandbox.Execute("wait for the second"));
        output["second"] = sandbox.Execute("the second");
        output["first"] = first.GetAwaiter().GetResult();
        var asked = app.Asked.First(command => command.Command.Contains("the second") && !command.Command.Contains("wait for"));
        output["asked"] = Js.Obj(("session_id", asked.SessionId), ("timeout_given", asked.Timeout > 0));
        output["uploaded"] = Shown(sandbox.UploadFiles([new SandboxFile { Path = "/work/a.bin", Content = [0, 159, 255] }, new SandboxFile { Path = "/locked/b", Content = [] }]));
        output["downloaded"] = Shown(sandbox.DownloadFiles(["/work/none", "/work/a.bin"]));
        output["failed"] = Failure(() => sandbox.Execute("refuse this"));
        output["unavailable"] = Failure(() => sandbox.Execute("no box today"));
        output["gone"] = Failure(() => sandbox.Execute("lost the box"));
        output["cancelled"] = Failure(() => sandbox.Execute("stop the work"));
        output["unknown_session"] = Failure(() => sandbox.Execute("the second", sessionId: "nobody"))["code"]?.DeepClone();

        var before = app.Asked.Count;
        Agent AgentThatRuns(string command)
        {
            var answers = new Queue<ModelResponse>([
                new ModelResponse { ToolCalls = [new ToolCall { Id = "call-1", Name = "bash", Arguments = new JsonObject { ["command"] = command } }] },
                new ModelResponse { Content = "done" }]);
            return new Agent(modelHandler: (_, _) => answers.Dequeue(), sandbox: sandbox);
        }

        output["agent"] = AgentThatRuns("build it").Run("Build it.").Content;
        output["agent_without_a_box"] = Failure(() => AgentThatRuns("no box today").Run("Build it."))["code"]?.DeepClone();
        output["agent_cancelled"] = Failure(() => AgentThatRuns("stop the work").Run("Build it."))["code"]?.DeepClone();
        output["agent_ran_in_app"] = app.Asked.Skip(before).Any(command => command.Command.Contains("build it"));
        backend.Close();
        output["after_backend_close"] = sandbox.Execute("still there");
        sandbox.Close();
        output["closed_sessions"] = new JsonArray(app.Closed.Select(id => (JsonNode?)id).ToArray());
        return output;
    }

    /// <summary>The folder of a session is mounted in its container, and its sandbox option has the one value of that.</summary>
    private static JsonObject ContainerSession()
    {
        var folder = Directory.CreateTempSubdirectory("ish-container-session-").FullName;
        try
        {
            using var sandbox = new Sandbox(container: new ContainerOptions { Image = "img:1", Engine = ContainerEngine.Podman, MountWorkspace = true });
            var agent = new Agent(modelHandler: (_, _) => new ModelResponse { Content = "done" }, sandbox: sandbox);
            var refused = Failure(() => _ = agent.StartSession(cwd: folder, sandbox: SandboxMode.Off));
            using var session = agent.StartSession(cwd: folder, sandbox: SandboxMode.Container);
            var state = session.Info().Sandbox;
            return new JsonObject
            {
                ["refused"] = refused["code"]?.DeepClone(),
                ["mode"] = state.Mode.ToString(),
                ["files"] = state.Files.ToString(),
                ["network"] = state.Network.ToString(),
                ["backend"] = state.Backend.ToString(),
                ["write_roots"] = state.WriteRoots.Count,
            };
        }
        finally
        {
            Directory.Delete(folder, recursive: true);
        }
    }

    /// <summary>An agent whose sandbox is an application's functions, asked in sessions over one store. The text of a prompt is the command (`write` and a
    /// path: the file) its model calls a tool with; the model then answers with what it was told of the call.</summary>
    private sealed class SandboxSessions
    {
        private readonly List<(string Id, string Name)> _names = [];
        private readonly string _mark; // a command that ran on this machine would leave this file
        private readonly SandboxBackend _backend;
        private readonly Persistence _store;
        public readonly AppSandbox App = new();
        public readonly Sandbox Sandbox;
        public readonly Agent Agent;

        public SandboxSessions(string folder, SandboxScope? scope = null)
        {
            _mark = Path.Combine(folder, "ran-here");
            _backend = new SandboxBackend(execute: App.Execute, uploadFiles: App.Upload, downloadFiles: App.Download, close: session => App.Closed.Enqueue(session.SessionId),
                workingDir: "/work", scope: scope);
            Sandbox = new Sandbox(backend: _backend);
            _store = new Persistence(path: Path.Combine(folder, "sessions.db"));
            Agent = new Agent(modelHandler: Answer, sandbox: Sandbox, persistence: _store);
        }

        private ModelResponse Answer(HostModelRequest request, ModelChunks chunks)
        {
            var last = request.Messages[^1];
            var text = string.Concat((last.Content ?? []).OfType<TextPart>().Select(part => part.Text));
            if (last.Role == "tool") return new ModelResponse { Content = text };
            var call = text.StartsWith("write ", StringComparison.Ordinal)
                ? new ToolCall { Id = "call-1", Name = "write", Arguments = new JsonObject { ["path"] = text[6..], ["content"] = "kept" } }
                : new ToolCall { Id = "call-1", Name = "bash", Arguments = new JsonObject { ["command"] = $"{text}; echo x > '{_mark.Replace('\\', '/')}'" } };
            return new ModelResponse { ToolCalls = [call] };
        }

        public AgentSession Start(string name)
        {
            var session = Agent.StartSession(mode: SessionMode.Auto);
            _names.Add((session.Id()!, name));
            return session;
        }

        /// <summary>What the model said of the call it made for this prompt.</summary>
        public string? Ask(AgentSession session, string text)
        {
            var stream = session.Prompt(text);
            foreach (var _ in stream) { }
            return stream.Result().Content;
        }

        /// <summary>The ids the functions were given, under the names of the sessions here.</summary>
        public JsonArray Who(IEnumerable<string?> ids) =>
            new(ids.Select(id => (JsonNode?)(id is null ? null : _names.Where(known => known.Id == id).Select(known => known.Name).FirstOrDefault("unknown"))).ToArray());

        /// <summary>For whom the commands with this text ran, each once.</summary>
        public JsonArray RanFor(string text) => Who(App.Asked.Where(command => command.Command.Contains(text)).Select(command => command.SessionId).Distinct());

        public JsonObject RanForEach(params string[] texts) => Js.Obj(texts.Select(text => (text, (object?)RanFor(text))).ToArray());

        public bool RanHere => File.Exists(_mark);

        public void Close()
        {
            Sandbox.Close();
            _backend.Close();
            _store.Close();
        }
    }

    /// <summary>`scope: "session"`, the default: each session is told apart by its id, and is closed with it.</summary>
    private static JsonObject SessionsOfTheirOwn(string folder)
    {
        var here = new SandboxSessions(folder);
        var app = here.App;
        var one = here.Start("one");
        var two = here.Start("two");
        var oneId = one.Id()!;
        var output = Js.Obj(("ids_differ", oneId != two.Id()));
        var state = one.Info().Sandbox;
        output["state"] = Js.Obj(("mode", state.Mode.ToString()), ("backend", state.Backend.ToString()), ("files", state.Files.ToString()), ("network", state.Network.ToString()));
        output["told"] = new JsonArray(here.Ask(one, "first step"), here.Ask(one, "next step"), here.Ask(two, "other step"));
        output["ran_for"] = here.RanForEach("first step", "next step", "other step");
        here.Ask(two, "write /work/two.txt");
        output["uploaded_for"] = here.Who(app.UploadedFor.Distinct());
        output["written"] = app.Text("/work/two.txt");
        app.DownloadedFor.Clear();
        here.Sandbox.DownloadFiles(["/work/two.txt"], sessionId: oneId);
        here.Sandbox.Execute("asked directly", sessionId: two.Id());
        here.Sandbox.Execute("outside a session");
        output["direct"] = Js.Obj(("download", here.Who(app.DownloadedFor)), ("execute", here.RanFor("asked directly")), ("outside", here.RanFor("outside a session")));
        output["refused"] = here.Ask(one, "refuse this");
        output["gone"] = here.Ask(one, "lost the box");
        output["unavailable"] = Failure(() => here.Ask(one, "no box today"));
        output["after_the_errors"] = here.Ask(one, "step after");
        output["closed_before"] = here.Who(app.Closed);
        one.Close();
        output["closed_with_one"] = here.Who(app.Closed);
        output["closed_session"] = Failure(() => here.Sandbox.Execute("too late", sessionId: oneId))["code"]?.DeepClone();
        var again = here.Agent.LoadSession(oneId);
        output["loaded"] = here.Ask(again, "loaded step");
        output["loaded_for"] = here.RanFor("loaded step");
        again.Close();
        two.Close();
        output["closed_with_both"] = here.Who(app.Closed);
        here.Close();
        output["closed_at_the_end"] = here.Who(app.Closed);
        output["ran_on_this_machine"] = here.RanHere;
        return output;
    }

    /// <summary>`scope: "shared"`: no session is told of, and none closes it.</summary>
    private static JsonObject SandboxSharedBySessions(string folder)
    {
        var here = new SandboxSessions(folder, SandboxScope.Shared);
        var one = here.Start("one");
        var two = here.Start("two");
        here.Ask(one, "first step");
        here.Ask(two, "other step");
        here.Ask(two, "write /work/two.txt");
        var output = Js.Obj(("ran_for", here.RanForEach("first step", "other step")), ("uploaded_for", here.Who(here.App.UploadedFor.Distinct())));
        one.Close();
        two.Close();
        output["closed_with_the_sessions"] = here.Who(here.App.Closed);
        here.Close();
        output["closed_at_the_end"] = here.Who(here.App.Closed);
        output["ran_on_this_machine"] = here.RanHere;
        return output;
    }

    /// <summary>An application's functions as the sandbox of sessions: whose sandbox each call means, when it is told that one is over, and what a failure
    /// becomes.</summary>
    public static JsonNode SandboxBackendSessions(JsonNode? testCase)
    {
        JsonObject In(string scope, Func<string, JsonObject> sessions) =>
            sessions(Directory.CreateDirectory(Path.Combine(Js.Str(Js.At(testCase, "storage_path"))!, scope)).FullName);

        return Js.Obj(("session", In("session", SessionsOfTheirOwn)), ("shared", In("shared", SandboxSharedBySessions)));
    }

    /// <summary>What a container is refused for before any engine is asked.</summary>
    public static JsonNode SandboxContainerOptions(JsonNode? testCase)
    {
        static JsonObject Refusal(ContainerOptions container, string? rootDir = null, long? maxMemoryBytes = null, bool? network = null) =>
            Failure(() => _ = new Sandbox(container: container, rootDir: rootDir, maxMemoryBytes: maxMemoryBytes, network: network));
        static string ClosedWithoutNetwork()
        {
            using var sandbox = new Sandbox(container: new ContainerOptions { Image = "img:1" }, network: false);
            return "accepted";
        }
        static JsonObject CommandWithoutNetwork()
        {
            using var sandbox = new Sandbox(container: new ContainerOptions { Image = "img:1", Network = true });
            return Failure(() => sandbox.Execute("true", network: false));
        }

        return Js.Obj(
            ("network_off_with_a_network", Refusal(new ContainerOptions { Image = "img:1", Network = true }, network: false)),
            ("network_off_without_one", ClosedWithoutNetwork()),
            ("command_network_off", CommandWithoutNetwork()),
            ("shared_workspace", Refusal(new ContainerOptions { Image = "img:1", Scope = SandboxScope.Shared, MountWorkspace = true })),
            ("session", ContainerSession()),
            ("with_root_dir", Refusal(new ContainerOptions { Image = "img:1" }, rootDir: "/x")),
            ("with_folder_limit", Refusal(new ContainerOptions { Image = "img:1" }, maxMemoryBytes: 1)),
            ("key_in_environment", Refusal(new ContainerOptions { Image = "img:1", Environment = new Dictionary<string, string> { ["OPENAI_API_KEY"] = "x" } })),
            ("no_image", Refusal(new ContainerOptions { Image = "" })),
            ("relative_working_dir", Refusal(new ContainerOptions { Image = "img:1", WorkingDir = "work" })));
    }
}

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
        public readonly ConcurrentQueue<string?> Closed = new();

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
            var said = "ran in the app";
            if (command.Contains("wait for the second"))
                said = _second.Wait(TimeSpan.FromSeconds(20)) ? "both ran" : "alone";
            else if (command.Contains("the second"))
                _second.Set();
            var mark = Regex.Match(command, "#ISH-[0-9A-Za-z_-]+").Value;
            return new SandboxCommandResult { Output = $"\n{mark} done 0 {said.Length}\n{mark} end\n{said}", ExitCode = 0 };
        }

        public IReadOnlyList<SandboxFile> Upload(SandboxUpload request)
        {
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

        public IReadOnlyList<SandboxFile> Download(SandboxDownload request) =>
            request.Paths.Select(path => _files.TryGetValue(path, out var content)
                ? new SandboxFile { Path = path, Content = content }
                : new SandboxFile { Path = path, Error = SandboxFileProblem.FileNotFound }).ToList();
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

    /// <summary>What a container is refused for before any engine is asked.</summary>
    public static JsonNode SandboxContainerOptions(JsonNode? testCase)
    {
        static JsonObject Refusal(ContainerOptions container, string? rootDir = null, long? maxMemoryBytes = null) =>
            Failure(() => _ = new Sandbox(container: container, rootDir: rootDir, maxMemoryBytes: maxMemoryBytes));

        return Js.Obj(
            ("shared_workspace", Refusal(new ContainerOptions { Image = "img:1", Scope = SandboxScope.Shared, MountWorkspace = true })),
            ("session", ContainerSession()),
            ("with_root_dir", Refusal(new ContainerOptions { Image = "img:1" }, rootDir: "/x")),
            ("with_folder_limit", Refusal(new ContainerOptions { Image = "img:1" }, maxMemoryBytes: 1)),
            ("key_in_environment", Refusal(new ContainerOptions { Image = "img:1", Environment = new Dictionary<string, string> { ["OPENAI_API_KEY"] = "x" } })),
            ("no_image", Refusal(new ContainerOptions { Image = "" })),
            ("relative_working_dir", Refusal(new ContainerOptions { Image = "img:1", WorkingDir = "work" })));
    }
}

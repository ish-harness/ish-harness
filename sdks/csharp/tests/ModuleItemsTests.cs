using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>Module items: FilesystemTools, ResolvePersistence and the Tool/Workflow/Subagent factories of Functions.</summary>
public static class ModuleItemsTests
{
    [Test]
    public static void ModuleFilesystemToolsBindRustToolsToASandbox()
    {
        using var temp = Check.Temp();
        using var sandbox = new LocalSandbox(rootDir: temp.Path);
        var toolSet = Functions.FilesystemTools(sandbox);
        var names = toolSet.Tools.Select(tool => tool["name"]?.ToString()).ToList();
        Check.That(names.Contains("read_file") && !names.Contains("eval_code"), "tools " + string.Join(",", names));
        Check.That(toolSet.Tools.All(tool => tool["operation"] is not null && tool["base_payload"] is not null), "Rust operation tools bound to the sandbox");
        toolSet.Dispose();
        Check.That(sandbox.Ls() is not null, "a sandbox the caller passed stays open");
        using (var fromRoot = Functions.FilesystemTools(rootDir: temp.Path))
            Check.Equal(toolSet.Tools.Count, fromRoot.Tools.Count, "tools of rootDir");
        Check.Equal("sandboxOrPath must be a sandbox or a path string, not number", Check.Throws<InvalidArgumentException>(() => Functions.FilesystemTools(42), "an int is not a sandbox").Message, "Rust's message");
    }

    [Test]
    public static void ModuleFilesystemToolsOwnTheSandboxTheyOpenForAPath()
    {
        using var temp = Check.Temp();
        using var client = new IshClient();
        var toolSet = Functions.FilesystemTools(temp.Path);
        var payload = JsonSerializer.SerializeToElement(toolSet.Tools[0]["base_payload"]);
        var handle = payload.GetProperty("handle").GetString()!;
        client.SandboxLs(new SandboxLsRequest { Handle = handle });
        toolSet.Dispose();
        Check.Throws<Exception>(() => client.SandboxLs(new SandboxLsRequest { Handle = handle }), "disposing the tool set closes the sandbox it opened");
        toolSet.Dispose();
    }

    [Test]
    public static void ModuleResolvePersistenceOpensOrReturnsAStore()
    {
        using var opened = Functions.ResolvePersistence(mode: PersistenceResolveRequestMode.Memory)!;
        Check.That(ReferenceEquals(opened, Functions.ResolvePersistence(opened)), "an open store is returned as it is");
        using var temp = Check.Temp();
        var path = Path.Combine(temp.Path, "store.db");
        using var file = Functions.ResolvePersistence(path)!;
        Check.That(File.Exists(path), "store file");
        Check.Throws<Exception>(() => Functions.ResolvePersistence("postgres://db/x"), "Rust refuses other backends");
    }

    [Test]
    public static void ModuleResolvePersistenceLeavesTheKindOfTheArgumentToRust()
    {
        var refused = Check.Throws<IshException>(() => Functions.ResolvePersistence(42), "Rust refuses an argument that is neither a path nor a store");
        Check.That(refused.Message.Contains("persistence must be null, a path string or a PersistenceStore"), "Rust's message");
        var missing = Check.Throws<IshException>(() => new DurableWorkflow(Functions.ProcessClient, "wf", (PersistenceStore)null!), "Rust requires a store");
        Check.That(missing.Message.Contains("persistence is required"), "Rust's message");
    }

    [Test]
    public static void ModuleFactoriesBuildPrimitives()
    {
        var tool = Functions.Tool("echo", (JsonElement arguments, CancellationToken _) => (object?)arguments.ToString());
        Check.Equal("echo", tool.Name, "tool name");
        var workflow = Functions.Workflow((JsonElement arguments, CancellationToken _) => (object?)"done", new Dictionary<string, object?> { ["name"] = "flow" });
        Check.That(workflow is not null, "workflow");
        var subagent = Functions.Subagent((string task, string? context, CancellationToken _) => (object?)task, options: new Dictionary<string, object?> { ["name"] = "helper" });
        Check.That(subagent is not null, "subagent");
    }
}

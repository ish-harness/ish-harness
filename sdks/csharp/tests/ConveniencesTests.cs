using System.Text.Json;

namespace Ish.Harness.Tests;

/// <summary>Generated conveniences that close the gaps against the removed hand-written SDK: facade tool shortcuts, byte
/// and duration helpers, key/value maps, the storage directory, plan tools and the Rust-held approval session.</summary>
public static class ConveniencesTests
{
    [Test]
    public static void ConvenienceFacadeAgentToolsAreNonEmpty()
    {
        using var client = new IshClient();
        using var memory = new MemoryStore(client);
        Check.That(memory.AgentTools().Count > 0, "memory tools empty");
        using var catalog = new SkillCatalog(client);
        Check.That(catalog.AgentTools().Count > 0, "skill tools empty");
        using var temp = Check.Temp();
        using var sandbox = new Sandbox(client, new SandboxCreateRequest { RootDir = temp.Path });
        var names = string.Join(",", sandbox.AgentTools().Select(tool => tool["name"]?.ToString()));
        Check.That(names.Contains("read_file"), "sandbox tools lack read_file: " + names);
    }

    [Test]
    public static void ConvenienceFacadesWrapHandlesOnlyThroughFromHandle()
    {
        // A public (IshClient, string) constructor would let new Sandbox(client, "dir") compile and treat "dir" as a handle.
        var facades = typeof(IshClient).Assembly.GetExportedTypes()
            .Where(type => type.GetMethod("FromHandle", [typeof(IshClient), typeof(string)]) is not null).ToList();
        Check.That(facades.Count >= 10, "facades with FromHandle: " + facades.Count);
        foreach (var type in facades)
            Check.That(type.GetConstructor([typeof(IshClient), typeof(string)]) is null, type.Name + " exposes a public (IshClient, string) constructor");

        using var client = new IshClient();
        using var temp = Check.Temp();
        var created = client.SandboxCreate(new SandboxCreateRequest { RootDir = temp.Path });
        using var sandbox = Sandbox.FromHandle(client, created.Handle);
        Check.Equal(created.Handle, sandbox.Handle, "wrapped handle");
        sandbox.WriteFile(new SandboxWriteFileRequest { Path = "a.txt", Content = "x" });
        Check.That(File.ReadAllText(Path.Combine(temp.Path, "a.txt")) == "x", "write through the wrapped handle");
    }

    [Test]
    public static void ConvenienceBytesAndDurationsRoundTripOnTheWire()
    {
        var wasm = new SandboxWasmExecuteRequest { ModuleBytes = [0, 97, 115, 109], StdinBytes = [1, 2, 3] };
        Check.Equal("AGFzbQ==", wasm.ModuleB64, "module base64");
        Check.That(wasm.StdinBytes!.SequenceEqual(new byte[] { 1, 2, 3 }), "stdin bytes");
        var json = JsonSerializer.Serialize(wasm, IshJson.Options);
        Check.That(json.Contains("AGFzbQ=="), "base64 missing on the wire");
        Check.That(!json.Contains("ModuleBytes"), "convenience property leaked onto the wire");

        var request = new ModelConfigProvidersItem { TimeoutDuration = TimeSpan.FromMilliseconds(1500) };
        Check.Equal(1.5, request.Timeout!.Value, "timeout seconds");
        Check.That(!JsonSerializer.Serialize(request, IshJson.Options).Contains("TimeoutDuration"), "duration leaked onto the wire");
    }

    [Test]
    public static void ConvenienceSourceDataMapBuildsKeyValuePairs()
    {
        var request = new SubagentTaskPrepareRequest { Prompt = "p", SourceDataMap = new Dictionary<string, string> { ["a"] = "1" } };
        Check.Equal(1, request.SourceData.Count, "pairs");
        Check.Equal("a", request.SourceData[0].Key, "key");
        Check.Equal("1", request.SourceData[0].Value, "value");
    }

    [Test]
    public static void ConvenienceContextStoreExposesStorageDirectoryAndPlanHandleTools()
    {
        using var client = new IshClient();
        using var temp = Check.Temp();
        using var context = new ContextStore(client, new ContextCreateRequest { StorageDir = temp.Path });
        Check.That(Path.GetFileName(context.StorageDirectory) == Path.GetFileName(temp.Path), "storage directory " + context.StorageDirectory);
        using var plain = new ContextStore(client);
        Check.That(plain.StorageDirectory is null, "unbound context has no storage directory");

        using var plan = client.PlanCreateHandle();
        Check.That(plan.AgentTools().Tools.Count > 0, "plan tools empty");
    }

    [Test]
    public static void ConvenienceApprovalResumeSessionIsHeldInRust()
    {
        using var client = new IshClient();
        using var temp = Check.Temp();
        using var store = new PersistenceStore(client, new PersistenceCreateRequest { Path = Path.Combine(temp.Path, "p.sqlite"), Mode = PersistenceCreateRequestMode.DiskSync });
        store.SaveSnapshot(new PersistenceSnapshotSaveRequest
        {
            SnapshotId = "snap_s",
            Payload = new Dictionary<string, object?>
            {
                ["snapshot_id"] = "snap_s", ["trace_id"] = "tr_s", ["status"] = "pending_approval", ["step_index"] = 0,
                ["history_json"] = "[]", ["pending_actions_json"] = """[{"id":"call_1","name":"write","arguments":{}}]""",
            },
        });
        using var session = new ApprovalResumeSession(client, new ApprovalResumeSessionBeginRequest { SnapshotId = "snap_s" }, store);
        var before = session.State();
        Check.That(!before.Finished, "session starts unfinished");
        var saved = session.SaveProgress(new ApprovalResumeSessionSaveProgressRequest { History = [] });
        Check.That(saved.Revision is not null, "save_progress returns a revision");
        Check.That(session.Finish(), "finish");
        Check.Throws<IshException>(() => session.Finish(), "second finish");
    }
}

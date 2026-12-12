using System.Text.Json;
using static Ish.Harness.Tests.PortSupport;

namespace Ish.Harness.Tests;

/// <summary>Ports of the document index, memory, context, sandbox, data table, skill and evaluation assertions of
/// sdks/csharp/tests (Program.cs, OpsCoverageChecks.cs, OpsMutationChecks.cs). See sdks/generator/TEST_PORT_LEDGER.md.</summary>
public static class PortContextDataTests
{
    // Program.cs:48
    [Test]
    public static void PortDocumentIndexAnswersFromRustAndRefusesAClosedHandle()
    {
        using var client = new IshClient();
        const string source = "service:\n  name: ledger\n  retries: 4\n";
        var index = new DocumentIndex(client, new DocumentIndexCreateRequest { Source = source });
        using (index)
        {
            Check.That(index.Inspect().Contains("format=yaml"), "Rust did not detect the document's YAML format");
            Check.That(index.Search(new DocumentIndexSearchRequest { Query = "ledger" }).Contains("ledger"), "Rust document search did not find the fixture");
            Check.That(index.Compare(new DocumentIndexCompareRequest { Queries = [new DocumentIndexCompareRequestQueriesItem { Label = "name", Query = "ledger" }] }).Contains("name:"), "Rust did not compare the labeled query");
            Check.Equal("path=service.name\n\"ledger\"", index.Read(new DocumentIndexReadRequest { Path = "service.name" }), "path read");
            Check.Equal(source, index.Read(new DocumentIndexReadRequest { Full = true }), "full read");
            Check.Equal(2L, index.Stats().SearchCalls, "search counter");
        }
        ExpectIshError(() => index.Stats(), "Invalid document index handle", "closed document index");
    }

    // Program.cs:96
    [Test]
    public static void PortClosedMemoryHandleIsRefusedByRust()
    {
        using var client = new IshClient();
        var memory = new MemoryStore(client);
        memory.Dispose();
        memory.Dispose();
        ExpectIshError(() => memory.Get(new MemoryGetRequest { Key = "post-close" }), "Invalid memory handle", "closed memory");
    }

    // Program.cs:131
    [Test]
    public static void PortSandboxDefaultRootEqualsExplicitDot()
    {
        using var client = new IshClient();
        using var work = Check.Temp();
        File.WriteAllText(Path.Combine(work.Path, "README.md"), "root readme\n");
        var previous = Directory.GetCurrentDirectory();
        Directory.SetCurrentDirectory(work.Path);
        try
        {
            using var implicitSandbox = new Sandbox(client);
            using var explicitSandbox = new Sandbox(client, new SandboxCreateRequest { RootDir = "." });
            var implicitRead = implicitSandbox.ReadFile(new SandboxReadFileRequest { Path = "README.md" });
            Check.Equal(implicitRead, explicitSandbox.ReadFile(new SandboxReadFileRequest { Path = "README.md" }), "implicit and explicit root read");
            Check.That(implicitRead.Contains("root readme"), $"read did not return the file: {implicitRead}");
        }
        finally { Directory.SetCurrentDirectory(previous); }
    }

    // Program.cs:167
    [Test]
    public static void PortSandboxTimeoutIsOmittedUnlessSet()
    {
        var unset = JsonDocument.Parse(Raw(new SandboxExecuteRequest { Handle = "h", Command = "true" })).RootElement;
        Check.That(!unset.TryGetProperty("timeout", out _), "an unset timeout must be omitted so Rust applies its default");
        var set = JsonDocument.Parse(Raw(new SandboxExecuteRequest { Handle = "h", Command = "true", Timeout = 1.25 })).RootElement;
        Check.Equal(1.25, set.GetProperty("timeout").GetDouble(), "explicit timeout");
    }

    // Program.cs:197
    [Test]
    public static void PortNonPortableContextValueNeverReachesRust()
    {
        using var client = new IshClient();
        using var context = new ContextStore(client);
        var original = context.Set(new ContextSetRequest { Key = "portable", Value = "original", ExpectedRev = 0 });
        Action hostValue = () => { };
        var error = Check.Throws<Exception>(() => context.Set(new ContextSetRequest { Key = "portable", Value = hostValue, ExpectedRev = 0 }), "a host value in a context request");
        Check.That(error is NotSupportedException || error.InnerException is NotSupportedException, $"unexpected failure: {error}");
        var entry = context.Get(new ContextGetRequest { Key = "portable" });
        Check.Equal("original", El(entry?.Value).GetString(), "the rejected replacement changed the Rust entry");
        Check.Equal(original + 1, context.Set(new ContextSetRequest { Key = "portable", Value = "updated", ExpectedRev = original }), "revision after the compare-and-set");
    }

    // Program.cs:351
    [Test]
    public static void PortDurableContextAndMemoryNamespacesPersistAndIsolate()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using var persistence = new PersistenceStore(client, new PersistenceCreateRequest { Path = Path.Combine(dir.Path, "state.db"), Mode = PersistenceCreateRequestMode.DiskSync });
        var blank = Check.Throws<IshException>(() => new ContextStore(client, new ContextCreateRequest { Namespace = " \t " }, persistence), "blank context namespace");
        Check.Equal("persistence_handle and namespace must not be empty", blank.Message, "durable context namespace validation");
        var blankMemory = Check.Throws<IshException>(() => new MemoryStore(client, new MemoryCreateRequest { Namespace = " \t " }, persistence), "blank memory namespace");
        Check.Equal("persistence_handle and namespace must not be empty", blankMemory.Message, "durable memory namespace validation");

        using (var durable = new ContextStore(client, new ContextCreateRequest { Namespace = "customer-42" }, persistence))
            durable.Set(new ContextSetRequest { Key = "profile", Value = new { name = "Ada" } });
        using (var reopened = new ContextStore(client, new ContextCreateRequest { Namespace = "customer-42" }, persistence))
            Check.Equal("Ada", El(reopened.Get(new ContextGetRequest { Key = "profile" })?.Value).GetProperty("name").GetString(), "reopened context value");
        using (var isolated = new ContextStore(client, new ContextCreateRequest { Namespace = "customer-43" }, persistence))
            Check.That(!isolated.Has(new ContextHasRequest { Key = "profile" }), "durable context leaked across namespaces");

        var user = new MemoryCreateRequest { Namespace = "customer-42", DefaultScope = "user" };
        using (var durableMemory = new MemoryStore(client, user, persistence))
            durableMemory.Store(new MemoryStoreRequest { Key = "preference", Content = "prefers concise answers" });
        using (var reopenedMemory = new MemoryStore(client, user, persistence))
        {
            Check.Equal("prefers concise answers", reopenedMemory.Get(new MemoryGetRequest { Key = "preference" }), "reopened memory value");
            Check.Equal(1, reopenedMemory.Search(new MemorySearchRequest { Query = "concise" }).Results.Count, "reopened searchable entries");
        }
        using (var isolatedMemory = new MemoryStore(client, new MemoryCreateRequest { Namespace = "customer-43", DefaultScope = "user" }, persistence))
            Check.That(isolatedMemory.Get(new MemoryGetRequest { Key = "preference" }) is null, "durable memory leaked across namespaces");
    }

    // OpsCoverageChecks.cs:213
    [Test]
    public static void PortOpsContextListInspectStatsStoragePathAndCompaction()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using var context = new ContextStore(client);
        context.Set(new ContextSetRequest { Key = "notes", Value = "alpha\nbeta\n" });
        Check.Equal(1, context.List().Count, "listed entries");
        Check.Equal("notes", context.List()[0].Key, "listed key");
        Check.That(context.InspectDocument(new ContextDocumentInspectRequest { Key = "notes" }).Contains("format=text"), "Rust did not inspect the stored document");
        Check.Equal(11L, context.DocumentStats(new ContextDocumentStatsRequest { Key = "notes" }).SourceCharacters, "document statistics");
        var resolved = client.ContextCheckStoragePath(new ContextCheckStoragePathRequest { StorageDir = dir.Path, Filename = "file.txt" }).Path;
        Check.Equal("file.txt", Path.GetFileName(resolved), "resolved storage path");
        Check.Throws<IshException>(() => client.ContextCheckStoragePath(new ContextCheckStoragePathRequest { StorageDir = dir.Path, Filename = "../escape.txt" }), "storage path traversal");
        context.Clear();
        Check.Equal(0, context.List().Count, "entries after clear");

        var messages = Enumerable.Range(0, 10).Select(i => new ContextCompactMessagesRequestMessagesItem { Role = "user", Content = "m" + i }).ToArray();
        var compacted = client.ContextCompactMessages(new ContextCompactMessagesRequest { Messages = messages, MaxMessages = 4, KeepFirst = 1, KeepLast = 2 });
        var kept = (compacted.ValueKind == JsonValueKind.Array ? compacted : compacted.GetProperty("messages")).EnumerateArray().ToArray();
        Check.Equal(4, kept.Length, "compacted message count");
        Check.Equal("m0", kept[0].GetProperty("content").GetString(), "first kept message");
        Check.Equal("system", kept[1].GetProperty("role").GetString(), "summary message role");
        Check.Equal("m9", kept[3].GetProperty("content").GetString(), "last kept message");
    }

    // OpsMutationChecks.cs:67
    [Test]
    public static void PortOpsObjectTableBlobTableAndContextFileValues()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        using var objects = client.DataObjectCreateHandle();
        Check.Equal(0L, objects.Len().Count, "empty object table length");
        var reference = objects.Store(new DataObjectStoreRequest { Text = "payload" }).Reference;
        Check.Equal(1L, objects.Len().Count, "length after store");
        Check.That(objects.Contains(new DataObjectContainsRequest { Reference = reference }).Contains, "stored reference missing");
        Check.That(!objects.Contains(new DataObjectContainsRequest { Reference = "sha256:absent" }).Contains, "absent reference reported present");
        Check.That(El(objects.Delete(new DataObjectDeleteRequest { Reference = reference })).GetProperty("deleted").GetBoolean(), "stored reference not deleted");
        Check.That(!El(objects.Delete(new DataObjectDeleteRequest { Reference = reference })).GetProperty("deleted").GetBoolean(), "reference deleted twice");
        Check.That(!objects.Contains(new DataObjectContainsRequest { Reference = reference }).Contains, "deleted reference still present");
        objects.Store(new DataObjectStoreRequest { Text = "one" });
        objects.Store(new DataObjectStoreRequest { Text = "two" });
        Check.Equal(2L, objects.Len().Count, "length after two stores");
        objects.Clear();
        Check.Equal(0L, objects.Len().Count, "length after clear");

        using var blobs = client.DataBlobCreateHandle(new DataBlobCreateRequest { Directory = Path.Combine(dir.Path, "mut-blobs") });
        blobs.Store(new DataBlobStoreRequest { Bytes = [1, 2, 3] });
        blobs.Clear();
        Check.Equal(0L, blobs.CacheStats().CachedBytes, "blob cache bytes after clear");

        var written = client.ContextFileWrite(new ContextFileWriteRequest { StorageDir = Directory.CreateDirectory(Path.Combine(dir.Path, "ctx")).FullName, Filename = "note.txt", Content = "hello" }).Path;
        Check.That(Path.GetFileName(written) == "note.txt" && File.Exists(written) && File.ReadAllText(written) == "hello", "Rust did not report the written context file path");
    }

    // OpsCoverageChecks.cs:367
    [Test]
    public static void PortOpsSkillCatalogRegisterListTransitionAndDeactivate()
    {
        using var client = new IshClient();
        using var catalog = new SkillCatalog(client);
        catalog.Register(new SkillsRegisterRequest { Name = "s1", Description = "first skill", Content = "content one" });
        var listed = catalog.List();
        Check.Equal(1, listed.Count, "listed skills");
        Check.That(listed[0][0] == "s1" && listed[0][1] == "first skill", "listed skill name and description");
        var transition = catalog.ActivationTransition(new SkillsActivationTransitionRequest { ActiveSkills = [], SkillName = "s1" });
        Check.That(transition.ActiveSkills.SequenceEqual(["s1"]) && transition.Evicted.Count == 0, "activation transition");
        catalog.Activate(new SkillsActivateRequest { Name = "s1" });
        Check.Equal(0, catalog.Deactivate(new SkillsDeactivateRequest { Name = "s1" }).Count, "skills left after deactivation");
        Check.Equal(0, catalog.ActiveSkills().Count, "active skills");
    }

    // OpsMutationChecks.cs:209
    [Test]
    public static void PortOpsSkillSearchPathLoadsAndCatalogPromptListsSkills()
    {
        using var client = new IshClient();
        using var dir = Check.Temp();
        var demo = Directory.CreateDirectory(Path.Combine(dir.Path, "skills", "demo")).FullName;
        File.WriteAllText(Path.Combine(demo, "SKILL.md"), "---\nname: demo\ndescription: demo skill\n---\nbody text\n");
        using var catalog = new SkillCatalog(client);
        var loaded = catalog.AddSearchPath(new SkillsAddSearchPathRequest { Path = Path.Combine(dir.Path, "skills") });
        Check.Equal(1, loaded.Loaded.Count, "loaded skill count");
        Check.Equal("demo", loaded.Loaded[0], "loaded skill name");
        Check.Equal(0, loaded.Diagnostics.Count, "skill load diagnostics");
        catalog.Register(new SkillsRegisterRequest { Name = "manual", Description = "a manual skill", Content = "manual content" });
        var prompt = catalog.GetCatalogPrompt();
        Check.That(prompt.Contains("manual") && prompt.Contains("demo") && !prompt.Contains("~MUTATED"), $"skill catalog prompt: {prompt}");
    }

    // OpsCoverageChecks.cs:235
    [Test]
    public static void PortOpsEvaluationIdsConcurrencyAssertionsAndClaimedRuns()
    {
        using var client = new IshClient();
        var evaluation = new EvaluationClient(client);
        Check.That(evaluation.CaseId(new EvalCaseIdRequest { Input = "hello" }) == evaluation.CaseId(new EvalCaseIdRequest { Input = "hello" })
            && evaluation.CaseId(new EvalCaseIdRequest { Input = "hello" }) != evaluation.CaseId(new EvalCaseIdRequest { Input = "bye" }), "case ids were not stable and distinct");
        Check.Equal(1L, evaluation.NormalizeConcurrency(new EvalNormalizeConcurrencyRequest { Concurrency = 0 }), "concurrency 0");
        Check.Equal(4L, evaluation.NormalizeConcurrency(), "default concurrency");
        var validated = evaluation.ValidateCases(new EvalValidateCasesRequest { Cases = [new Dictionary<string, object?> { ["input"] = "x", ["expected_output_contains"] = "y" }] });
        Check.That(validated.Count == 1 && !string.IsNullOrEmpty(validated[0]["id"]?.ToString()), "Rust did not assign an id to the case");
        var failed = evaluation.AssertCase(new EvalAssertRequest { Content = "nope", ExpectedOutputContains = "y" });
        Check.That(!failed.Passed && failed.Failures.Count == 1, "Rust did not report the failed assertion");
        var aggregate = evaluation.Aggregate(new EvalAggregateRequest { Results = [new Dictionary<string, object?> { ["passed"] = true }, new Dictionary<string, object?> { ["passed"] = false }] });
        Check.That(aggregate.Total == 2 && aggregate.Passed == 1 && aggregate.AccuracyPct == 50.0, "Rust did not aggregate results");

        using var store = new PersistenceStore(client);
        evaluation.ClaimRun(new EvalRunClaimRequest { Handle = store.Handle, RunId = "run-1" });
        var artifact = Raw(client.EvalSuite(new EvalSuiteRequest { Cases = [PassingCase()] }));
        var saved = evaluation.SaveClaimedRun(new EvalRunSaveClaimedRequest { Handle = store.Handle, RunId = "run-1", ArtifactJson = artifact });
        Check.That(saved.Saved, "Rust did not persist the claimed evaluation run");
        var savedArtifact = JsonDocument.Parse(saved.ArtifactJson).RootElement;
        Check.Equal(2, savedArtifact.GetProperty("artifact_version").GetInt32(), "artifact version");
        Check.Equal(1, savedArtifact.GetProperty("aggregate").GetProperty("passed").GetInt32(), "aggregate passed");
        evaluation.ClaimRun(new EvalRunClaimRequest { Handle = store.Handle, RunId = "run-2" });
        Check.That(evaluation.ReleaseRunClaim(new EvalRunReleaseRequest { Handle = store.Handle, RunId = "run-2" }), "Rust did not release the run claim");
        Check.That(!evaluation.ReleaseRunClaim(new EvalRunReleaseRequest { Handle = store.Handle, RunId = "run-2" }), "Rust released the run claim twice");
    }

    // OpsMutationChecks.cs:94
    [Test]
    public static void PortOpsEvaluationParseJsonlAndListedRuns()
    {
        using var client = new IshClient();
        var evaluation = new EvaluationClient(client);
        var cases = evaluation.ParseJsonl(new EvalParseJsonlRequest { Text = "{\"input\":\"alpha\",\"expected_output_contains\":\"beta\"}\n{\"input\":\"gamma\"}\n" });
        Check.Equal(2, cases.Count, "parsed case count");
        Check.Equal("alpha", cases[0].Input, "first input");
        Check.Equal("beta", El(cases[0].Extra!["expected_output_contains"]).GetString(), "first expectation");
        Check.Equal("gamma", cases[1].Input, "second input");
        Check.Equal(evaluation.CaseId(new EvalCaseIdRequest { Input = "alpha" }), El(cases[0].Extra!["id"]).GetString(), "parsed case id");

        using var store = new PersistenceStore(client);
        var artifact = Raw(client.EvalSuite(new EvalSuiteRequest { Cases = [PassingCase()] }));
        evaluation.SaveRun(new EvalRunSaveRequest { Handle = store.Handle, RunId = "run-list-1", ArtifactJson = artifact });
        var runs = evaluation.ListRuns(new EvalRunListRequest { Handle = store.Handle });
        Check.Equal(1, runs.Count, "listed run count");
        Check.Equal("run-list-1", runs[0].RunId, "listed run id");
    }

    // The old EvalArtifactCase { Id = "c1", Observed = {output:y}, Expected = {output:y} }.
    private static EvalSuiteRequestCasesItem PassingCase() => new()
    {
        Id = "c1",
        Observed = new Dictionary<string, object?> { ["output"] = "y" },
        Expected = new Dictionary<string, object?> { ["output"] = "y" },
    };
}

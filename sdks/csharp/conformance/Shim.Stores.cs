// Shim.Stores.cs is TEST-HARNESS GLUE, not SDK code (see Shim.cs).
// Positional adapters over the generated facades (PersistenceStore, ContextStore, MemoryStore, SkillCatalog), the
// generated typed handles (DataObjectHandle, DataBlobHandle, ScratchpadHandle, PlanHandle, AgentsMdHandle, Bm25Handle)
// and typed client methods. Each member builds the generated request record and returns the response reshaped to
// the type the runner reads; none of them decides anything.

using System.Text.Json;
using Ish.Harness;
using Gen = Ish.Harness;

namespace Ish.Conformance.Glue;

public enum SideEffectCapabilityTier { StableIdempotency, StatusLookup, Neither }

/// <summary>Adapter over the generated PersistenceStore facade.</summary>
public sealed class PersistenceStore : IDisposable
{
    public sealed record Snapshot(JsonElement Payload, long Revision);
    public sealed record SnapshotSaveResult(bool Saved, long? Revision);
    public sealed record RingBufferStats(ulong Head, ulong DurableSequence, ulong Buffered, ulong Capacity);
    public enum SideEffectStatus { PendingIntent, CommittedIntent, Executed, Completed, Failed, ManualReconciliationRequired }
    public sealed record SideEffectIntent(string IntentId, string StepId, string IdempotencyKey,
        string ToolName, string ArgumentsJson, SideEffectCapabilityTier CapabilityTier,
        SideEffectStatus Status, double CreatedAt, double UpdatedAt, string? ResultJson = null,
        string? ErrorMessage = null);
    public sealed record IrreversibleIntentClaim(bool Claimed, string? CompletedResultJson);

    /// <summary>The generated facade.</summary>
    internal readonly Gen.PersistenceStore F;
    public string Handle => F.Handle;

    public PersistenceStore(IshClient client, string? path = null, string? mode = null,
        ulong? capacity = null, string? overflowPolicy = null) =>
        F = new Gen.PersistenceStore(client.G, new PersistenceCreateRequest
        {
            Path = path,
            Mode = J.En<PersistenceCreateRequestMode>(mode),
            Capacity = (long?)capacity,
            OverflowPolicy = J.En<PersistenceCreateRequestOverflowPolicy>(overflowPolicy),
        });

    private PersistenceStore(Gen.PersistenceStore facade) => F = facade;

    /// <summary>The generated connector opener; the connector serves filtered queries itself (no scan mode), as upstream.</summary>
    public static PersistenceStore FromConnector(IshClient client, Gen.IStorageConnector connector,
        string? mode = null, ulong? capacity = null, string? overflowPolicy = null) =>
        new(client.G.OpenStorageConnector(new PersistenceOpenConnectorRequest
        {
            Mode = J.En<PersistenceOpenConnectorRequestMode>(mode),
            Capacity = (long?)capacity,
            OverflowPolicy = J.En<PersistenceOpenConnectorRequestOverflowPolicy>(overflowPolicy),
        }, connector));

    public static PersistenceStore FromWorkflowAdapter(IshClient client, IWorkflowStepStore adapter) =>
        new(client.G.OpenWorkflowStepStore(adapter));

    public RingBufferStats GetRingBufferStats()
    {
        var stats = F.GetRingBufferStats();
        return new RingBufferStats((ulong)stats.Head, (ulong)stats.DurableSeq, (ulong)stats.Buffered, (ulong)stats.Capacity);
    }

    public void StartTrace(string traceId, string? agentName = null, string? inputPrompt = null, double? startTime = null) =>
        F.StartTrace(new PersistenceTraceStartRequest { TraceId = traceId, AgentName = agentName, InputPrompt = inputPrompt, StartTime = startTime });

    public void FinishTrace(string traceId, string? status = null, double? endTime = null) =>
        F.FinishTrace(new PersistenceTraceFinishRequest { TraceId = traceId, Status = status, EndTime = endTime });

    public JsonElement ListTraces(ulong? limit = null) => J.El(F.ListTraces(new PersistenceTraceListRequest { Limit = (long?)limit }));

    public void LogSpan(string spanId, string traceId, string name, string entityType,
        JsonElement? output = null, string? parentSpanId = null, double? durationMs = null) =>
        F.LogSpan(new PersistenceSpanLogRequest
        {
            SpanId = spanId, TraceId = traceId, Name = name, EntityType = entityType,
            Output = output, ParentSpanId = parentSpanId, DurationMs = durationMs,
        });

    public JsonElement ListSpans(string traceId) => J.El(F.ListSpans(new PersistenceSpanListRequest { TraceId = traceId }));

    public void SaveSessionMessage(string sessionId, string role, string? content = null,
        JsonElement? toolCalls = null, string? toolCallId = null, string? name = null, double? createdAt = null) =>
        F.SaveSessionMessage(new PersistenceSessionSaveMessageRequest
        {
            SessionId = sessionId, Role = role, Content = content, ToolCalls = toolCalls,
            ToolCallId = toolCallId, Name = name, CreatedAt = createdAt,
        });

    public JsonElement GetSessionMessages(string sessionId) =>
        J.El(F.GetSessionMessages(new PersistenceSessionGetMessagesRequest { SessionId = sessionId }));

    public string SaveStep(string workflowId, string stepName, string? snapshotId = null, string? stepKey = null,
        string? status = null, JsonElement? input = null, JsonElement? output = null,
        string? error = null, double? durationMs = null) =>
        F.SaveStep(new PersistenceStepSaveRequest
        {
            WorkflowId = workflowId, StepName = stepName, SnapshotId = snapshotId, StepKey = stepKey, Status = status,
            Input = input, Output = output, Error = error, DurationMs = durationMs,
        });

    public JsonElement? GetStep(string snapshotId) => J.ElOrNull(F.GetStep(new PersistenceStepGetRequest { SnapshotId = snapshotId }));

    public JsonElement ListWorkflows(ulong? limit = null) => J.El(F.ListWorkflows(new PersistenceWorkflowListRequest { Limit = (long?)limit }));

    public IrreversibleIntentClaim ClaimIrreversibleIntent(SideEffectIntent intent)
    {
        var result = F.ClaimIrreversibleIntent(new PersistenceIntentClaimIrreversibleRequest
        {
            Intent = new PersistenceIntentClaimIrreversibleRequestIntent
            {
                IntentId = intent.IntentId, StepId = intent.StepId, IdempotencyKey = intent.IdempotencyKey,
                ToolName = intent.ToolName, ArgumentsJson = intent.ArgumentsJson,
                CapabilityTier = J.En<PersistenceIntentClaimIrreversibleRequestIntentCapabilityTier>(intent.CapabilityTier.ToString())!.Value,
                Status = intent.Status.ToString(), CreatedAt = intent.CreatedAt, UpdatedAt = intent.UpdatedAt,
                ResultJson = intent.ResultJson, ErrorMessage = intent.ErrorMessage,
            },
        });
        return new IrreversibleIntentClaim(result.Claimed,
            result.CompletedResultJson is JsonElement { ValueKind: JsonValueKind.String } completed ? completed.GetString() : null);
    }

    public ulong UpdateIntentStatus(string intentId, SideEffectStatus status, string? resultJson = null, string? error = null) =>
        (ulong)F.UpdateIntentStatus(new PersistenceIntentUpdateRequest
        {
            IntentId = intentId, Status = J.En<PersistenceIntentUpdateRequestStatus>(status.ToString()),
            ResultJson = resultJson, Error = error,
        });

    public void SaveSnapshot(string snapshotId, JsonElement payload, double? updatedAt = null) =>
        F.SaveSnapshot(new PersistenceSnapshotSaveRequest { SnapshotId = snapshotId, Payload = payload, UpdatedAt = updatedAt });

    public Snapshot? GetSnapshot(string snapshotId)
    {
        var result = F.GetSnapshot(new PersistenceSnapshotGetRequest { SnapshotId = snapshotId });
        return result?.Payload is null || result.Revision is null ? null : new Snapshot(J.El(result.Payload), result.Revision.Value);
    }

    public SnapshotSaveResult SaveSnapshotClaimed(string snapshotId, long expectedRevision, string claimToken,
        JsonElement payload, double? updatedAt = null)
    {
        var result = F.SaveSnapshotClaimed(new PersistenceSnapshotSaveClaimedRequest
        {
            SnapshotId = snapshotId, ExpectedRevision = expectedRevision, ClaimToken = claimToken, Payload = payload, UpdatedAt = updatedAt,
        });
        return new SnapshotSaveResult(result.Saved, result.Revision);
    }

    public bool ClaimResume(string snapshotId, long expectedRevision, string claimToken) =>
        F.ClaimResume(new PersistenceSnapshotClaimResumeRequest { SnapshotId = snapshotId, ExpectedRevision = expectedRevision, ClaimToken = claimToken });

    public bool FinishResume(string snapshotId, string claimToken, string status) =>
        F.FinishResume(new PersistenceSnapshotFinishResumeRequest
        {
            SnapshotId = snapshotId, ClaimToken = claimToken,
            Status = J.En<PersistenceSnapshotFinishResumeRequestStatus>(status)!.Value,
        });

    public void SetDiagnosticCapacity(int capacity) => F.SetDiagnosticCapacity(new PersistenceTelemetryRequest { DiagnosticCapacity = capacity });
    public JsonElement Diagnostics() => J.El(F.Diagnostics()).GetProperty("diagnostics");
    public void ClearDiagnostics() => F.ClearDiagnostics();
    public void RecordDiagnostic(string operation, string errorType, string message, double? timestamp = null) =>
        F.RecordDiagnostic(new PersistenceTelemetryRequest { Operation = operation, ErrorType = errorType, Message = message, Timestamp = timestamp });
    public void RecordCommitLatency(double elapsedMs) => F.RecordCommitLatency(new PersistenceTelemetryRequest { ElapsedMs = elapsedMs });
    public JsonElement GetCommitLatencyPercentiles() => J.El(F.GetCommitLatencyPercentiles());
    public void Flush() => F.Flush();
    public void Dispose() => F.Dispose();
}

/// <summary>Adapter over the typed `runner.checkpoint.*` operations on a persistence handle.</summary>
public sealed class RunnerCheckpointStore : IDisposable
{
    private readonly IshClient _client;
    private readonly Gen.PersistenceStore _store;
    public string Handle => _store.Handle;

    public RunnerCheckpointStore(IshClient client, string persistenceHandle)
    {
        _client = client;
        _store = Gen.PersistenceStore.FromHandle(client.G, persistenceHandle);
    }

    public JsonElement? Get(string runId) =>
        J.ElOrNull(_client.G.RunnerCheckpointGet(new RunnerCheckpointGetRequest { Handle = Handle, RunId = runId }).Checkpoint);

    public JsonElement Reconcile(string runId, ulong expectedRevision, ulong sequence, JsonElement state) =>
        J.El(_client.G.RunnerCheckpointReconcile(new RunnerCheckpointReconcileRequest
        {
            Handle = Handle, RunId = runId, ExpectedRevision = (long)expectedRevision, Sequence = (long)sequence, State = J.Dict(state),
        }).Checkpoint);

    public void Flush() => _store.Flush();
    public void Dispose() => _store.Dispose();
}

/// <summary>Adapter over the generated ContextStore facade (and the typed context file/tool operations).</summary>
public sealed class ContextStore : IDisposable
{
    private readonly IshClient _client;
    internal readonly Gen.ContextStore F;
    public string Handle => F.Handle;
    public string? StorageDirectory { get; }

    public ContextStore(IshClient client, string? storageDirectory = null)
    {
        _client = client;
        StorageDirectory = storageDirectory is null ? null
            : client.G.ContextStorageCreate(new ContextStorageCreateRequest { StorageDir = storageDirectory }).Path;
        F = new Gen.ContextStore(client.G);
    }

    public ContextStore(IshClient client, PersistenceStore persistence, string @namespace, string? storageDirectory = null)
    {
        _client = client;
        StorageDirectory = storageDirectory is null ? null
            : client.G.ContextStorageCreate(new ContextStorageCreateRequest { StorageDir = storageDirectory }).Path;
        F = new Gen.ContextStore(client.G, new ContextCreateRequest { Namespace = @namespace }, persistence.F);
    }

    public void Set(string key, object? value, string? author = null, string? description = null, double? timestamp = null) =>
        _ = SetWithRevision(key, value, null, author, description, timestamp);

    public ulong SetWithRevision(string key, object? value, ulong? expectedRevision, string? author = null, string? description = null, double? timestamp = null) =>
        (ulong)F.Set(new ContextSetRequest
        {
            Key = key, Value = J.Value(value), Author = author, Description = description, Timestamp = timestamp,
            ExpectedRev = (long?)expectedRevision,
        });

    public JsonElement? Get(string key) => J.ElOrNull(F.Get(new ContextGetRequest { Key = key }));
    public bool Has(string key) => F.Has(new ContextHasRequest { Key = key });
    public bool Delete(string key, ulong? expectedRevision = null) =>
        F.Delete(new ContextDeleteRequest { Key = key, ExpectedRev = (long?)expectedRevision }).Deleted;

    public string SearchDocument(string key, string query, int? limit = null) =>
        F.SearchDocument(new ContextDocumentSearchRequest { Key = key, Query = query, Limit = limit });

    public string CompareDocument(string key, IEnumerable<(string Label, string Query)> queries, int? limitEach = null) =>
        F.CompareDocument(new ContextDocumentCompareRequest
        {
            Key = key, LimitEach = limitEach,
            Queries = queries.Select(query => new ContextDocumentCompareRequestQueriesItem { Label = query.Label, Query = query.Query }).ToArray(),
        });

    public string ReadDocument(string key, int? startLine = null, int? endLine = null, string? path = null, bool? full = null) =>
        F.ReadDocument(new ContextDocumentReadRequest { Key = key, StartLine = startLine, EndLine = endLine, Path = path, Full = full });

    public JsonElement? ReadLines(string key, int? startLine = null, int? endLine = null) =>
        J.ElOrNull(F.ReadLines(new ContextReadLinesRequest { Key = key, StartLine = startLine, EndLine = endLine }));

    public JsonElement? ReadBytes(string key, int? offset = null, int? limit = null) =>
        J.ElOrNull(F.ReadBytes(new ContextReadBytesRequest { Key = key, Offset = offset, Limit = limit }));

    public string ReadFormattedSlice(string key, int? startLine = null, int? endLine = null) =>
        F.ReadFormattedSlice(new ContextReadFormattedRequest { Key = key, StartLine = startLine, EndLine = endLine });

    public string SearchFormatted(string key, string query, bool? useRegex = null, int? maxMatches = null) =>
        F.SearchFormatted(new ContextSearchFormattedRequest { Key = key, Query = query, UseRegex = useRegex, MaxMatches = maxMatches });

    public string ListFormatted() => F.ListFormatted();

    public IReadOnlyList<Tool> AgentTools(string? agentName = null, string? defaultKey = null) =>
        Tool.FromDescriptors(_client.G.ContextAgentTools(new ContextAgentToolsRequest
        {
            Handle = Handle, AgentName = agentName, DefaultKey = defaultKey, StorageDir = StorageDirectory,
        }).Tools);

    public string WriteFile(string filename, string content) =>
        _client.G.ContextFileWrite(new ContextFileWriteRequest { StorageDir = StorageDirectory!, Filename = filename, Content = content }).Path;

    public string ReadFile(string filename) =>
        _client.G.ContextFileRead(new ContextFileReadRequest { StorageDir = StorageDirectory!, Filename = filename }).Content;

    public IReadOnlyList<JsonElement> Grep(string key, string pattern, int? contextLines = null, int? maxMatches = null) =>
        F.Grep(new ContextGrepRequest { Key = key, Pattern = pattern, ContextLines = contextLines, MaxMatches = maxMatches })
            .Select(match => J.El(match)).ToArray();

    public long Append(string key, string content, string? author = null, long? expectedRevision = null) =>
        F.Append(new ContextAppendRequest { Key = key, Content = content, Author = author, ExpectedRev = expectedRevision });

    public long ReplaceLines(string key, int startLine, int endLine, string replacement, string? author = null, long? expectedRevision = null) =>
        F.ReplaceLines(new ContextReplaceLinesRequest
        {
            Key = key, StartLine = startLine, EndLine = endLine, Replacement = replacement, Author = author, ExpectedRev = expectedRevision,
        });

    public string ListSections(string key) => F.ListSections(new ContextSectionsRequest { Key = key });

    public string Section(string key, string? heading = null, int? maxDepth = null, int? index = null) =>
        F.Section(new ContextSectionRequest { Key = key, Heading = heading, MaxDepth = maxDepth, Index = index });

    public string Project(string key, string path) => F.Project(new ContextProjectRequest { Key = key, Path = path });

    public long Patch(string key, string path, object? content, string? author = null, long? expectedRevision = null) =>
        F.Patch(new ContextPatchRequest { Key = key, Path = path, Content = content, Author = author, ExpectedRev = expectedRevision });

    public void Dispose() => F.Dispose();
}

public sealed record MemoryEntry(string Scope, string Key, string Content);
public sealed record MemorySearchResult(IReadOnlyList<MemoryEntry> Entries, string PromptBlock);

/// <summary>Adapter over the generated MemoryStore facade.</summary>
public sealed class MemoryStore : IDisposable
{
    private readonly IshClient _client;
    internal readonly Gen.MemoryStore F;

    public MemoryStore(IshClient client, string? defaultScope = null)
    {
        _client = client;
        F = new Gen.MemoryStore(client.G, new MemoryCreateRequest { DefaultScope = defaultScope });
    }

    public MemoryStore(IshClient client, PersistenceStore persistence, string @namespace, string? defaultScope = null)
    {
        _client = client;
        F = new Gen.MemoryStore(client.G, new MemoryCreateRequest { Namespace = @namespace, DefaultScope = defaultScope }, persistence.F);
    }

    public void Store(string key, string content, string? scope = null) =>
        F.Store(new MemoryStoreRequest { Key = key, Content = content, Scope = scope });

    public string? Get(string key, string? scope = null) => F.Get(new MemoryGetRequest { Key = key, Scope = scope });

    public MemorySearchResult Search(string query, string? scope = null)
    {
        var result = F.Search(new MemorySearchRequest { Query = query, Scope = scope });
        return new MemorySearchResult(result.Results.Select(item => new MemoryEntry(item.Scope, item.Key, item.Content)).ToArray(), result.PromptBlock);
    }

    public string RecallFormatted(string query, string? scope = null) => F.RecallFormatted(new MemoryRecallRequest { Query = query, Scope = scope });
    public string GetSystemPromptBlock() => F.GetSystemPromptBlock();

    public IReadOnlyList<Tool> AgentTools() =>
        Tool.FromDescriptors(_client.G.MemoryAgentTools(new MemoryAgentToolsRequest { Handle = F.Handle }).Tools);

    public void Clear() => F.Clear();
    public void Dispose() => F.Dispose();
}

public sealed record SkillLoadResult(IReadOnlyList<string> Loaded, IReadOnlyList<(string Path, string Message)> Diagnostics);
public sealed record SkillActivation(string Name, string Description, string Content,
    IReadOnlyList<string> ActiveSkills, IReadOnlyList<string> Evicted);

/// <summary>Adapter over the generated SkillCatalog facade.</summary>
public sealed class SkillCatalog : IDisposable
{
    private readonly IshClient _client;
    internal readonly Gen.SkillCatalog F;

    public SkillCatalog(IshClient client)
    {
        _client = client;
        F = new Gen.SkillCatalog(client.G);
    }

    public void Register(string name, string description, string content) =>
        F.Register(new SkillsRegisterRequest { Name = name, Description = description, Content = content });

    public SkillLoadResult AddSearchPath(string path)
    {
        var result = F.AddSearchPath(new SkillsAddSearchPathRequest { Path = path });
        return new SkillLoadResult(result.Loaded, result.Diagnostics.Select(item => (item[0], item[1])).ToArray());
    }

    public bool Remove(string name) => F.Remove(new SkillsRemoveRequest { Name = name });
    public string? Get(string name) => F.Get(new SkillsGetRequest { Name = name });

    public IReadOnlyList<string> Search(string query, int? limit = null) =>
        F.Search(new SkillsSearchRequest { Query = query, Limit = limit });

    /// <summary>The typed request cannot carry a format outside the schema enum; such a value goes through the untyped
    /// Invoke so that Rust, not the glue, rejects it.</summary>
    public string GetCatalogPrompt(int? maxItems = null, string? catalogFormat = null)
    {
        SkillsPromptRequestCatalogFormat? format;
        try { format = J.En<SkillsPromptRequestCatalogFormat>(catalogFormat); }
        catch (JsonException)
        {
            return _client.Call("skills.prompt", new { handle = F.Handle, max_items = maxItems, catalog_format = catalogFormat })
                .GetProperty("prompt").GetString()!;
        }
        return F.GetCatalogPrompt(new SkillsPromptRequest { MaxItems = maxItems, CatalogFormat = format });
    }

    public IReadOnlyList<Tool> AgentTools(int? maxActive = null) =>
        Tool.FromDescriptors(_client.G.SkillsAgentTools(new SkillsAgentToolsRequest { Handle = F.Handle, MaxActive = maxActive }).Tools);

    public SkillActivation ActivateCurrent(string name, int? maxActive = null)
    {
        var result = F.Activate(new SkillsActivateRequest { Name = name, MaxActive = maxActive });
        return new SkillActivation(result.Name, result.Description, result.Content, result.ActiveSkills, result.Evicted);
    }

    public IReadOnlyList<string> ActiveSkills() => F.ActiveSkills();

    public IReadOnlyList<string> ListFiles(string skillDirectory, string? subdirectory = null) =>
        F.ListFiles(new SkillsListFilesRequest { SkillDir = skillDirectory, Subdir = subdirectory });

    public string ReadReference(string skillDirectory, string skillName, string relativePath) =>
        F.ReadReference(new SkillsReadReferenceRequest { SkillDir = skillDirectory, SkillName = skillName, RelativePath = relativePath });

    public (JsonElement Frontmatter, string Body) ParseMarkdown(string content)
    {
        var result = F.ParseMarkdown(new SkillsParseMarkdownRequest { Content = content });
        return (J.El(result.Frontmatter), result.Body);
    }

    public void Dispose() => F.Dispose();
}

/// <summary>Adapter over the generated DataObjectHandle.</summary>
public sealed class ObjectTable : IDisposable
{
    private readonly RawHandle _h;
    public ObjectTable(IshClient client) => _h = RawHandle.Open(client.G, "DataObjectCreate");
    public string GetHandle() => _h.Id;
    public int Count => (int)_h.Call("Len").Count;
    public string Store(string text) => _h.Call("Store", new DataObjectStoreRequest { Text = text }).Reference;
    public string Store(byte[] bytes) => _h.Call("Store", new DataObjectStoreRequest { Bytes = bytes.Select(value => (long)value).ToArray() }).Reference;
    public byte[]? Get(string reference) =>
        ((DataObjectGetResponse)_h.Call("Get", new DataObjectGetRequest { Reference = reference })).Bytes?.Select(value => (byte)value).ToArray();
    public string? GetString(string reference) => _h.Call("GetStr", new DataObjectGetStrRequest { Reference = reference }).Text;
    public bool Contains(string reference) => _h.Call("Contains", new DataObjectContainsRequest { Reference = reference }).Contains;
    public void Clear() => _h.Call("Clear");
    public bool Delete(string reference) => _h.Call("Delete", new DataObjectDeleteRequest { Reference = reference }).Deleted;
    public void Dispose() => _h.Dispose();
}

public sealed record BlobData(string Reference, JsonElement Metadata);

/// <summary>Adapter over the generated DataBlobHandle.</summary>
public sealed class BlobTable : IDisposable
{
    private readonly RawHandle _h;
    public BlobTable(IshClient client, string? directory = null, long? cacheCapacityBytes = null) =>
        _h = RawHandle.Open(client.G, "DataBlobCreate", new DataBlobCreateRequest { Directory = directory, CacheCapacityBytes = cacheCapacityBytes });
    public string GetHandle() => _h.Id;

    public BlobData Store(string text, string? mimeType = null, string? filename = null) =>
        Stored((DataBlobStoreResponse)_h.Call("Store", new DataBlobStoreRequest { Text = text, MimeType = mimeType, Filename = filename }));

    public BlobData Store(byte[] bytes, string? mimeType = null, string? filename = null) =>
        Stored((DataBlobStoreResponse)_h.Call("Store", new DataBlobStoreRequest { Bytes = bytes.Select(value => (long)value).ToArray(), MimeType = mimeType, Filename = filename }));

    private static BlobData Stored(DataBlobStoreResponse result) => new(result.Reference, J.El(result.Metadata));

    public byte[] Get(string reference) => ((DataBlobGetResponse)_h.Call("Get", new DataBlobGetRequest { Reference = reference })).Bytes.Select(value => (byte)value).ToArray();
    public JsonElement Metadata(string reference) => J.El((object)_h.Call("Metadata", new DataBlobMetadataRequest { Reference = reference }).Metadata);
    public bool Contains(string reference) => _h.Call("Contains", new DataBlobContainsRequest { Reference = reference }).Contains ?? false;
    public string GetPath(string reference) => _h.Call("Path", new DataBlobPathRequest { Reference = reference }).Path!;

    public (long CachedBytes, long CacheCapacityBytes) CacheStats()
    {
        var result = _h.Call("CacheStats");
        return ((long)result.CachedBytes, (long)result.CacheCapacityBytes);
    }

    public void Clear() => _h.Call("Clear");
    public void Dispose() => _h.Dispose();
}

/// <summary>Adapter over the generated ScratchpadHandle.</summary>
public sealed class LwwScratchpad : IDisposable
{
    private readonly RawHandle _h;
    public LwwScratchpad(IshClient client, string? nodeId = null) =>
        _h = RawHandle.Open(client.G, "ScratchpadCreate", new ScratchpadCreateRequest { NodeId = nodeId });
    public void Set(string key, object? value, double? timestamp = null) =>
        _h.Call("Set", new ScratchpadSetRequest { Key = key, Value = J.Value(value), Timestamp = timestamp });
    public JsonElement? Get(string key) =>
        _h.Call("Get", new ScratchpadGetRequest { Key = key }).Value is JsonElement { ValueKind: not (JsonValueKind.Null or JsonValueKind.Undefined) } value ? value : null;
    public JsonElement Export() => J.El((object)_h.Call("Export"));
    public int Merge(object entries) => (int)_h.Call("Merge", new ScratchpadMergeRequest { Entries = J.Dict(entries) }).Merged;
    public void Dispose() => _h.Dispose();
}

/// <summary>Adapter over the generated PlanHandle.</summary>
public sealed class Plan : IDisposable
{
    public sealed record PlanStep(string Id, string Title, string Status, string? Notes);
    private readonly RawHandle _h;
    public Plan(IshClient client) => _h = RawHandle.Open(client.G, "PlanCreate");

    public string Update(IEnumerable<JsonElement> steps) =>
        _h.Call("Update", new PlanUpdateRequest
        {
            Steps = steps.Select(step => step.Deserialize<PlanUpdateRequestStepsItem>(IshJson.Options)!).ToArray(),
        }).Markdown;

    public IReadOnlyList<PlanStep> Steps() =>
        ((PlanStepsResponse)_h.Call("Steps")).Steps.Select(step => new PlanStep(step.Id, step.Title, J.Str(step.Status), step.Notes)).ToArray();

    public string ToMarkdown() => _h.Call("Markdown").Markdown;
    public IReadOnlyList<Tool> AgentTools() => Tool.FromDescriptors(_h.Call("AgentTools").Tools);
    public void Dispose() => _h.Dispose();
}

/// <summary>Adapter over the generated AgentsMdHandle.</summary>
public sealed class AgentsMdMemory : IDisposable
{
    private readonly RawHandle _h;
    public AgentsMdMemory(IshClient client, string? path = null) =>
        _h = RawHandle.Open(client.G, "AgentsMdCreate", new AgentsMdCreateRequest { Path = path });
    public string Load() => _h.Call("Load").Content;
    public void Append(string content) => _h.Call("Append", new AgentsMdAppendRequest { Content = content });
    public void AppendPitfall(string pitfall, string? context = null) =>
        _h.Call("AppendPitfall", new AgentsMdAppendPitfallRequest { Pitfall = pitfall, Context = context });
    public void Dispose() => _h.Dispose();
}

public sealed record Bm25Hit(int DocumentId, double Score, JsonElement? Metadata);

/// <summary>Adapter over the generated Bm25Handle.</summary>
public sealed class BM25Index : IDisposable
{
    private readonly RawHandle _h;
    public BM25Index(IshClient client, double? k1 = null, double? b = null) =>
        _h = RawHandle.Open(client.G, "Bm25Create", new Bm25CreateRequest { K1 = k1, B = b });
    public int DocumentCount => (int)_h.Call("NumDocs").NumDocs;
    public IReadOnlyList<string> Tokenize(string text) => _h.Call("Tokenize", new Bm25TokenizeRequest { Text = text }).Tokens;
    public int AddDocument(string text, object? metadata = null) =>
        (int)_h.Call("Add", new Bm25AddRequest { Text = text, Metadata = metadata is null ? null : J.Value(metadata) }).DocId;
    public IReadOnlyList<Bm25Hit> Search(string query, int? topK = null) =>
        ((Bm25SearchResponse)_h.Call("Search", new Bm25SearchRequest { Query = query, TopK = topK })).Results.Select(hit => new Bm25Hit((int)hit.DocId, hit.Score,
            hit.Metadata is JsonElement { ValueKind: not JsonValueKind.Null } metadata ? metadata : null)).ToArray();
    public void Dispose() => _h.Dispose();
}

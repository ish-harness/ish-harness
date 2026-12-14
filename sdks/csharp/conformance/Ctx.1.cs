// run_case locals declared by Phase1 (main.rs run_case lines 2241-3206).
using System.Text.Json.Nodes;
using Ish.Harness;

namespace Ish.Harness.Conformance;

public sealed partial class Ctx
{
    public List<JsonNode?>? History;
    public bool IsHostModel;
    public JsonNode? ModelValue;
    public string? SharedContextHandle;
    public bool StorageConnectorTest;
    public MemoryConnector? AgentTraceConnector;
    public List<PersistenceStore> ConnectorStores = new();
    public string? AgentTraceHandle;
    public bool NeedsCheckpoint;
    public string? CheckpointHandle;
    public string? PlanningHandle;
    public string? DurableMemoryPersistenceHandle;
    public string? PortableMemoryHandle;
    public string? SkillCatalogHandle;
    public string? AttachedSecretMaskerHandle;
    public string? AttachedDataPolicyHandle;
    public string? AttachedObjectTableHandle;
    public string? BlobTableHandle;
    public List<JsonNode?> ConfiguredTools = new();
    public JsonObject ToolFlags = new();
    public string AgentName = "";
    public bool OmitSys;
    public List<string> BaseParts = new();
    public string BaseInstructions = "";
    public List<JsonNode?> RustSubagents = new();
    public List<(string, string)> PromptSubagents = new();
    public string? ContextBlock;
    public string? SystemPrompt;
    public JsonObject AgentReq = new();
    public bool HasPolicy;
    public bool HasLifecycle;
    public AgentCallbackState State = null!;
    public JsonNode? Result;
    public bool Failed;
    public string? ErrorMessage;
    public bool RaisedError;
    public ulong? RaisedCallbackId;
    public string? RaisedCode;
    public List<JsonNode?>? StreamSummary;
    public string? StreamedContent;
    public JsonNode? StreamMetrics;
    public JsonNode? ModelConfigErrors;
    public JsonNode? ImplicitContextResults;
    public JsonNode? TraceContextResults;
    public JsonNode? StorageConnectorResults;
    public JsonNode? CheckpointResults;
    public JsonNode? ContextResultPublication;
    public JsonNode? DecisionResults;
    public JsonNode? OtelResolution;
    public JsonNode? OtelWrapperResolution;
    public JsonNode? OtelLifecycleSpans;
    public JsonNode? OtelNetworkExport;
    public JsonNode? OtelMetricsSnapshot;
    public JsonNode? OtelDirectMetricsSnapshot;
    public bool? OtelDirectMetricsClosedRejected;
}

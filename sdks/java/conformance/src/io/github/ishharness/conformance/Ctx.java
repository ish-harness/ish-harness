package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.PersistenceStore;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.function.Function;

/**
 * The locals of the Rust runner's run_case: one public mutable field per top-level `let`, camelCase of the Rust name.
 * CaseSetup fills the setup half, CaseProbes reads it and fills the rest.
 */
public final class Ctx {
  // preamble
  public String caseJson;
  public JsonNode testCase;
  public String kind;
  public String mockUrl;
  public List<String> ownedHandles = new ArrayList<>();
  public List<Probes.TempDirGuard> tempGuards = new ArrayList<>();

  // setup (CaseSetup.run)
  public List<JsonNode> history;
  public boolean isHostModel;
  public JsonNode modelValue;
  public String sharedContextHandle;
  public boolean storageConnectorTest;
  public Host.MemoryConnector agentTraceConnector;
  public List<PersistenceStore> connectorStores = new ArrayList<>();
  public String agentTraceHandle;
  public boolean needsCheckpoint;
  public String checkpointHandle;
  public String planningHandle;
  public String durableMemoryPersistenceHandle;
  public String portableMemoryHandle;
  public String skillCatalogHandle;
  public String attachedSecretMaskerHandle;
  public String attachedDataPolicyHandle;
  public String attachedObjectTableHandle;
  public String blobTableHandle;
  public List<JsonNode> configuredTools = new ArrayList<>();
  public ObjectNode toolFlags;
  public String agentName;
  public boolean omitSys;
  public List<String> baseParts = new ArrayList<>();
  public String baseInstructions;
  public List<JsonNode> rustSubagents;
  /** Rust Vec<(String, String)>: each entry is {name, description}. */
  public List<Map.Entry<String, String>> promptSubagents;
  public String contextBlock;
  public String systemPrompt;
  public ObjectNode agentReq;
  public boolean hasPolicy;
  public boolean hasLifecycle;
  public Probes.AgentCallbackState state;
  public JsonNode result;
  public boolean failed;
  public String errorMessage;
  public boolean raisedError;
  public Long raisedCallbackId;
  public String raisedCode;
  public List<JsonNode> streamSummary;
  public String streamedContent;
  public JsonNode streamMetrics;
  public JsonNode modelConfigErrors;
  public JsonNode implicitContextResults;
  public JsonNode traceContextResults;
  public JsonNode storageConnectorResults;
  public JsonNode checkpointResults;
  public JsonNode contextResultPublication;
  public JsonNode decisionResults;
  public JsonNode otelResolution;
  public JsonNode otelWrapperResolution;
  public JsonNode otelLifecycleSpans;
  public JsonNode otelNetworkExport;
  public JsonNode otelMetricsSnapshot;
  public JsonNode otelDirectMetricsSnapshot;
  public Boolean otelDirectMetricsClosedRejected;

  // probes (CaseProbes.finish); Rust Value::Null starts as a Jackson NullNode
  public JsonNode stateVal = Host.F.nullNode();
  public JsonNode durableStateResults = Host.F.nullNode();
  public JsonNode documentResults = Host.F.nullNode();
  public JsonNode sandboxKernelIsolationResults = Host.F.nullNode();
  public JsonNode sandboxWebResults = Host.F.nullNode();
  public JsonNode protocolResults = Host.F.nullNode();
  public JsonNode protocolEventProbes = Host.F.nullNode();
  public JsonNode skillResults = Host.F.nullNode();
  public JsonNode skillLimitResults = Host.F.nullNode();
  public JsonNode promptResults = Host.F.nullNode();
  public JsonNode securityResults = Host.F.nullNode();
  public JsonNode dataPlaneResults = Host.F.nullNode();
  public JsonNode portableHelperResults = Host.F.nullNode();
  public JsonNode abiValidationProbeResults = Host.F.nullNode();
  public JsonNode planResults = Host.F.nullNode();
  public JsonNode memoryResults = Host.F.nullNode();
  public JsonNode eventResults = Host.F.nullNode();
  public JsonNode mailboxA2aLimitResults = Host.F.nullNode();
  public JsonNode workflowResults = Host.F.nullNode();
  public JsonNode evaluationResults = Host.F.nullNode();
  public JsonNode persistenceResults = Host.F.nullNode();
  public JsonNode persistenceLimitResults = Host.F.nullNode();
  public JsonNode httpServerPolicyResults = Host.F.nullNode();
  public JsonNode skillBundleResults = Host.F.nullNode();
  public JsonNode hostModelResults = Host.F.nullNode();
  public JsonNode finalContent;
  public JsonNode toolArgsOut;
  public JsonNode toolCallsOut;
  public JsonNode toolMetadataResults;
  public JsonNode toolErrorResults;
  public JsonNode uErrorResults;
  public JsonNode leftoverResults;
  public Function<String, JsonNode> leftoverResult;
  public JsonNode metricSrc;
  public JsonNode promptTokens;
  public JsonNode completionTokens;
  public JsonNode totalTokens;
  public JsonNode totalCostUsd;
  public JsonNode traceId;
  public JsonNode verification;
  public JsonNode operationSequenceResults;
  public JsonNode abi;
  public List<JsonNode> eventsOut;

  // task C fields
}

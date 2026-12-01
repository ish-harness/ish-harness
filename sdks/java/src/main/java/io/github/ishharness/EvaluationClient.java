package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.ArrayList;
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Evaluation scoring, artifact, gate, and run-history operations owned by Rust. */
public final class EvaluationClient {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;

  /** Typed evaluation-case assertions encoded with the Rust ABI field names. */
  public static final class EvalCase {
    private final com.fasterxml.jackson.databind.node.ObjectNode value = JSON.createObjectNode();

    public EvalCase(String input) {
      value.put("input", Objects.requireNonNull(input, "input"));
    }

    private EvalCase(JsonNode source) {
      value.setAll((com.fasterxml.jackson.databind.node.ObjectNode) source.deepCopy());
    }

    public static EvalCase fromJson(JsonNode source) {
      return new EvalCase(Objects.requireNonNull(source, "source"));
    }

    public EvalCase id(String id) {
      value.put("id", id);
      return this;
    }

    public EvalCase expectedTools(Collection<String> tools) {
      value.set("expected_tools", JSON.valueToTree(tools));
      return this;
    }

    public EvalCase forbiddenTools(Collection<String> tools) {
      value.set("forbidden_tools", JSON.valueToTree(tools));
      return this;
    }

    public EvalCase expectedOutputContains(String text) {
      value.put("expected_output_contains", text);
      return this;
    }

    public EvalCase expectedRegex(String regex) {
      value.put("expected_regex", regex);
      return this;
    }

    public EvalCase maxTurns(int turns) {
      value.put("max_turns", turns);
      return this;
    }

    public EvalCase maxTokens(int tokens) {
      value.put("max_tokens", tokens);
      return this;
    }

    public EvalCase expectedOutputSchema(JsonNode schema) {
      value.set("expected_output_schema", Objects.requireNonNull(schema, "schema").deepCopy());
      return this;
    }

    public EvalCase expectedToolSequence(Collection<String> sequence) {
      value.set("expected_tool_sequence", JSON.valueToTree(sequence));
      return this;
    }

    public EvalCase expectedToolCalls(Collection<JsonNode> calls) {
      value.set("expected_tool_calls", JSON.valueToTree(calls));
      return this;
    }

    public String input() {
      return value.path("input").asText();
    }

    public String id() {
      return value.path("id").asText(null);
    }

    public JsonNode toJson() {
      return value.deepCopy();
    }
  }

  /** Captured source case used to build or replay a Rust evaluation artifact. */
  public static final class EvalArtifactCase {
    private final com.fasterxml.jackson.databind.node.ObjectNode value = JSON.createObjectNode();

    public EvalArtifactCase(String id, JsonNode observed, JsonNode expected) {
      value.put("id", Objects.requireNonNull(id, "id"));
      value.set("observed", Objects.requireNonNull(observed, "observed").deepCopy());
      value.set("expected", Objects.requireNonNull(expected, "expected").deepCopy());
    }

    public EvalArtifactCase input(String input) {
      value.put("input", input);
      return this;
    }

    public EvalArtifactCase tags(Collection<String> tags) {
      value.set("tags", JSON.valueToTree(tags));
      return this;
    }

    public JsonNode toJson() {
      return value.deepCopy();
    }
  }

  public EvaluationClient(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
  }

  public String caseId(String input) {
    return invoke("eval.case_id", Map.of("input", input)).path("id").asText();
  }

  public int normalizeConcurrency(Integer concurrency) {
    JsonNode request =
        concurrency == null
            ? invoke("eval.normalize_concurrency", Map.of())
            : invoke("eval.normalize_concurrency", Map.of("concurrency", concurrency));
    return request.path("concurrency").asInt();
  }

  public List<EvalCase> validateCases(Collection<EvalCase> cases) {
    JsonNode result =
        invoke(
            "eval.validate_cases", Map.of("cases", cases.stream().map(EvalCase::toJson).toList()));
    List<EvalCase> normalized = new ArrayList<>();
    result.path("cases").forEach(item -> normalized.add(EvalCase.fromJson(item)));
    return List.copyOf(normalized);
  }

  public List<EvalCase> parseJsonl(String text) {
    List<EvalCase> parsed = new ArrayList<>();
    invoke("eval.parse_jsonl", Map.of("text", text)).path("cases")
        .forEach(item -> parsed.add(EvalCase.fromJson(item)));
    return List.copyOf(parsed);
  }

  public String formatScoreboard(JsonNode suite) {
    return invoke("eval.format_scoreboard", Map.of("suite", suite)).path("scoreboard").asText();
  }

  public JsonNode evaluateCase(JsonNode request) {
    return client.invoke("eval.case", request);
  }

  public JsonNode evaluateCase(EvalCase request) {
    return client.invoke("eval.case", request.toJson());
  }

  public JsonNode assertCase(JsonNode request) {
    return client.invoke("eval.assert", request);
  }

  public JsonNode aggregate(List<JsonNode> results) {
    return invoke("eval.aggregate", Map.of("results", results));
  }

  public JsonNode buildArtifact(List<JsonNode> cases) {
    return invoke("eval.suite", Map.of("cases", cases));
  }

  public JsonNode buildArtifactCases(Collection<EvalArtifactCase> cases) {
    return invoke(
        "eval.suite", Map.of("cases", cases.stream().map(EvalArtifactCase::toJson).toList()));
  }

  JsonNode finalizeRun(List<EvalCase> cases, List<? extends JsonNode> captures,
      boolean captureArtifact, boolean captureInputs, String handle, String runId) {
    var payload = JSON.createObjectNode();
    payload.set("cases", JSON.valueToTree(cases.stream().map(EvalCase::toJson).toList()));
    payload.set("captures", JSON.valueToTree(captures));
    payload.put("capture_artifact", captureArtifact);
    payload.put("capture_inputs", captureInputs);
    if (handle != null) { payload.put("handle", handle); payload.put("run_id", runId); }
    return client.invoke("eval.suite", payload);
  }

  JsonNode prepareRun(Collection<EvalCase> cases, int concurrency, boolean captureArtifact,
      boolean captureInputs, String handle, String runId) {
    ObjectNode payload = JSON.createObjectNode();
    payload.set("cases", JSON.valueToTree(cases.stream().map(EvalCase::toJson).toList()));
    payload.put("concurrency", concurrency);
    payload.put("capture_artifact", captureArtifact);
    payload.put("capture_inputs", captureInputs);
    if (handle != null || runId != null) {
      if (handle != null) payload.put("handle", handle);
      if (runId != null) payload.put("run_id", runId);
    }
    try {
      return client.invoke("eval.run.prepare", payload);
    } catch (IshClient.IshException error) {
      if (error.getMessage() != null && error.getMessage().contains("already exists")) {
        throw new IllegalArgumentException(error.getMessage(), error);
      }
      throw error;
    }
  }

  JsonNode prepareScheduledRun(Collection<EvalCase> cases, int concurrency, boolean captureArtifact,
      boolean captureInputs, String handle, String runId) {
    ObjectNode payload = JSON.createObjectNode();
    payload.set("cases", JSON.valueToTree(cases.stream().map(EvalCase::toJson).toList()));
    payload.put("concurrency", concurrency);
    payload.put("capture_artifact", captureArtifact);
    payload.put("capture_inputs", captureInputs);
    payload.put("scheduler", true);
    if (handle != null || runId != null) {
      if (handle != null) payload.put("handle", handle);
      if (runId != null) payload.put("run_id", runId);
    }
    try {
      return client.invoke("eval.run.prepare", payload);
    } catch (IshClient.IshException error) {
      if (error.getMessage() != null && error.getMessage().contains("already exists")) {
        throw new IllegalArgumentException(error.getMessage(), error);
      }
      throw error;
    }
  }

  String startRunCaseTimer() {
    return client.invoke("eval.run.record_case", JSON.valueToTree(Map.of("start_timer", true)))
        .path("timer_handle").asText();
  }

  JsonNode recordRunCase(EvalCase item, JsonNode agentResult, String executionError,
      String timerHandle) {
    return recordRunCase(item, agentResult, executionError, timerHandle, null, null);
  }

  JsonNode recordRunCase(EvalCase item, JsonNode agentResult, String executionError,
      String timerHandle, String runHandle, String assignmentId) {
    ObjectNode payload = JSON.createObjectNode();
    payload.set("case", item.toJson());
    if (executionError != null) {
      ObjectNode error = JSON.createObjectNode().put("execution_error", executionError);
      payload.set("agent_result", error);
    } else {
      payload.set("agent_result", agentResult);
    }
    payload.put("timer_handle", timerHandle);
    if (runHandle != null) payload.put("run_handle", runHandle);
    if (assignmentId != null) payload.put("assignment_id", assignmentId);
    return client.invoke("eval.run.record_case", payload);
  }

  JsonNode recordRunCancelled(EvalCase item, String timerHandle,
      String runHandle, String assignmentId) {
    ObjectNode payload = JSON.createObjectNode();
    payload.set("case", item.toJson());
    payload.set("agent_result", JSON.createObjectNode().put("cancelled", true));
    payload.put("timer_handle", timerHandle);
    if (runHandle != null) payload.put("run_handle", runHandle);
    if (assignmentId != null) payload.put("assignment_id", assignmentId);
    return client.invoke("eval.run.record_case", payload);
  }

  JsonNode finishRun(String status, Collection<EvalCase> cases,
      List<? extends JsonNode> captures, boolean captureArtifact, boolean captureInputs,
      String handle, String runId) {
    ObjectNode payload = JSON.createObjectNode().put("status", status);
    if ("completed".equals(status)) {
      payload.set("cases", JSON.valueToTree(cases.stream().map(EvalCase::toJson).toList()));
      payload.set("captures", JSON.valueToTree(captures));
      payload.put("capture_artifact", captureArtifact);
      payload.put("capture_inputs", captureInputs);
    }
    if (handle != null || runId != null) {
      if (handle != null) payload.put("handle", handle);
      if (runId != null) payload.put("run_id", runId);
    }
    return client.invoke("eval.run.finish", payload);
  }

  JsonNode finishScheduledRun(String status, String runHandle) {
    ObjectNode payload = JSON.createObjectNode().put("status", status).put("run_handle", runHandle);
    return client.invoke("eval.run.finish", payload);
  }

  public JsonNode replayArtifact(JsonNode artifact) {
    return invoke("eval.replay_artifact", Map.of("artifact", artifact)).path("artifact");
  }

  JsonNode replayArtifactForExecution(JsonNode artifact) {
    return invoke("eval.replay_artifact", Map.of("artifact", artifact));
  }

  public JsonNode aggregateByTag(JsonNode artifact) {
    return invoke("eval.aggregate_by_tag", Map.of("artifact", artifact));
  }

  public JsonNode qualityGate(JsonNode artifact, JsonNode policy) {
    return invoke("eval.quality_gate", Map.of("artifact", artifact, "policy", policy));
  }

  public JsonNode diff(JsonNode beforeArtifact, JsonNode afterArtifact) {
    try {
      return invoke(
          "eval.diff",
          Map.of(
              "before_artifact_json", JSON.writeValueAsString(beforeArtifact),
              "after_artifact_json", JSON.writeValueAsString(afterArtifact)));
    } catch (Exception error) {
      if (error instanceof IshClient.IshException ishError) throw ishError;
      throw new IllegalArgumentException("Could not serialize evaluation artifacts", error);
    }
  }

  public JsonNode saveRun(String persistenceHandle, String runId, JsonNode artifact) {
    try {
      invoke(
          "eval.run.save",
          Map.of(
              "handle", persistenceHandle,
              "run_id", runId,
              "artifact_json", JSON.writeValueAsString(artifact)));
      return artifact.deepCopy();
    } catch (Exception error) {
      if (error instanceof IshClient.IshException ishError) throw ishError;
      throw new IllegalArgumentException("Could not serialize evaluation artifact", error);
    }
  }

  public void claimRun(String persistenceHandle, String runId) {
    invoke("eval.run.claim", Map.of("handle", persistenceHandle, "run_id", runId));
  }

  public boolean releaseRunClaim(String persistenceHandle, String runId) {
    return invoke("eval.run.release", Map.of("handle", persistenceHandle, "run_id", runId))
        .path("released")
        .asBoolean();
  }

  public JsonNode saveClaimedRun(String persistenceHandle, String runId, JsonNode artifact) {
    final String artifactJson;
    try {
      artifactJson = JSON.writeValueAsString(artifact);
    } catch (Exception error) {
      throw new IllegalArgumentException("Could not serialize evaluation artifact", error);
    }
    JsonNode saved =
        invoke(
            "eval.run.save_claimed",
            Map.of("handle", persistenceHandle, "run_id", runId, "artifact_json", artifactJson));
    try {
      return JSON.readTree(saved.path("artifact_json").asText());
    } catch (Exception error) {
      throw new IllegalStateException("Rust returned an invalid saved evaluation artifact", error);
    }
  }

  public JsonNode getRun(String persistenceHandle, String runId) {
    JsonNode encoded =
        invoke("eval.run.get", Map.of("handle", persistenceHandle, "run_id", runId))
            .get("artifact_json");
    if (encoded == null || encoded.isNull()) return null;
    try {
      return JSON.readTree(encoded.asText());
    } catch (Exception error) {
      throw new IshClient.IshException("Rust returned invalid evaluation JSON", error);
    }
  }

  public List<JsonNode> listRuns(String persistenceHandle, int limit) {
    List<JsonNode> runs = new ArrayList<>();
    invoke("eval.run.list", Map.of("handle", persistenceHandle, "limit", limit))
        .path("runs")
        .forEach(run -> runs.add(run.deepCopy()));
    return List.copyOf(runs);
  }

  public List<JsonNode> listRuns(String persistenceHandle) {
    return listRuns(persistenceHandle, 100);
  }

  private JsonNode invoke(String operation, Map<String, ?> payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  private static List<JsonNode> iterable(JsonNode array) {
    List<JsonNode> values = new ArrayList<>();
    array.forEach(value -> values.add(value.deepCopy()));
    return values;
  }
}

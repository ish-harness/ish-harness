// Utilities.java is TEST-HARNESS GLUE, not SDK code. Adapters over the generated HttpServerPolicy and EvaluationClient
// facades and the generated model.decide / prompt.assemble / model.cacheable_text operations. Each member builds the
// generated request record (J.req) and returns what the runner reads; none of them decides anything.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.Collection;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

final class DecisionsClient {
  private final IshClient client;
  private final Map<String, Object> connection = new LinkedHashMap<>();

  DecisionsClient(IshClient client, String provider, String model, String baseUrl, String apiKey) {
    this.client = client;
    connection.put("provider", provider);
    connection.put("model", model);
    connection.put("base_url", baseUrl);
    connection.put("api_key", apiKey);
  }

  JsonNode decide(String input, JsonNode questions, JsonNode options) {
    Map<String, Object> request = new LinkedHashMap<>(connection);
    request.put("input", input);
    request.put("questions", questions);
    options.fields().forEachRemaining(entry -> request.put(entry.getKey(), entry.getValue()));
    return J.translate(() -> J.node(client.ops().modelDecide(IshJson.MAPPER.convertValue(request, ModelDecideRequest.class))));
  }
}

final class PromptAssembler {
  record Subagent(String name, String description) {}
  record ContextProjection(String key, String value) {}

  private final IshClient client;

  PromptAssembler(IshClient client) {
    this.client = client;
  }

  String assemble(String baseInstructions, List<Subagent> subagents, List<ContextProjection> projections, String contextBlock) {
    return J.translate(() -> client.ops().promptAssemble(J.req(PromptAssembleRequest.class, "base_instructions", baseInstructions,
        "context_block", contextBlock, "subagents", subagents, "context_projections", projections)).prompt());
  }
}

final class PromptCache {
  private PromptCache() {}

  static JsonNode markCacheableText(IshClient client, String content) {
    return J.translate(() -> J.node(client.ops().modelCacheableText(J.req(ModelCacheableTextRequest.class, "content", content)))).path("block");
  }
}

final class EvaluationClient {
  static final class EvalCase {
    private final ObjectNode value = J.JSON.createObjectNode();

    EvalCase(String input) {
      value.put("input", input);
    }

    EvalCase id(String id) { value.put("id", id); return this; }
    EvalCase expectedOutputContains(String text) { value.put("expected_output_contains", text); return this; }
    ObjectNode toJson() { return value.deepCopy(); }

    static EvalCase of(JsonNode source) {
      EvalCase item = new EvalCase(source.path("input").asText());
      item.value.setAll((ObjectNode) source.deepCopy());
      return item;
    }
  }

  private final io.github.ishharness.EvaluationClient facade;
  private final IshClient client;

  EvaluationClient(IshClient client) {
    this.client = client;
    facade = new io.github.ishharness.EvaluationClient(client.ops());
  }

  JsonNode buildArtifact(List<JsonNode> cases) {
    return J.translate(() -> J.node(facade.buildSuite(J.req(EvalSuiteRequest.class, "cases", cases))));
  }

  JsonNode aggregateByTag(JsonNode artifact) {
    return J.translate(() -> J.node(facade.aggregateByTag(J.req(EvalAggregateByTagRequest.class, "artifact", artifact))));
  }

  JsonNode qualityGate(JsonNode artifact, JsonNode policy) {
    return J.translate(() -> J.node(facade.qualityGate(J.req(EvalQualityGateRequest.class, "artifact", artifact, "policy", policy))));
  }

  JsonNode replayArtifact(JsonNode artifact) {
    return J.translate(() -> J.node(facade.replayArtifact(J.req(EvalReplayArtifactRequest.class, "artifact", artifact)))).path("artifact");
  }

  List<EvalCase> parseJsonl(String text) {
    return J.translate(() -> EventBus.list(J.node(facade.parseJsonl(J.req(EvalParseJsonlRequest.class, "text", text)))).stream().map(EvalCase::of).toList());
  }

  String formatScoreboard(JsonNode suite) {
    return J.translate(() -> facade.formatScoreboard(J.req(EvalFormatScoreboardRequest.class, "suite", suite)));
  }

  JsonNode diff(JsonNode before, JsonNode after) {
    return J.translate(() -> J.node(facade.diff(J.req(EvalDiffRequest.class, "before_artifact_json", before.toString(), "after_artifact_json", after.toString()))));
  }

  void saveRun(String handle, String runId, JsonNode artifact) {
    J.translate(() -> facade.saveRun(J.req(EvalRunSaveRequest.class, "handle", handle, "run_id", runId, "artifact_json", artifact.toString())));
  }

  JsonNode getRun(String handle, String runId) {
    String encoded = J.translate(() -> facade.getRun(J.req(EvalRunGetRequest.class, "handle", handle, "run_id", runId)));
    return encoded == null ? null : IshJson.parse(encoded);
  }

  List<JsonNode> listRuns(String handle) {
    return J.translate(() -> EventBus.list(J.node(facade.listRuns(J.req(EvalRunListRequest.class, "handle", handle)))));
  }

  JsonNode finalizeRun(Collection<EvalCase> cases, List<? extends JsonNode> captures, boolean captureArtifact, boolean captureInputs, String handle, String runId) {
    List<ObjectNode> wire = new ArrayList<>();
    cases.forEach(item -> wire.add(item.toJson()));
    return J.translate(() -> J.node(facade.finishRun(J.req(EvalRunFinishRequest.class, "cases", wire, "captures", captures,
        "capture_artifact", captureArtifact, "capture_inputs", captureInputs, "handle", handle, "run_id", runId)))).path("result");
  }
}

final class HttpServerPolicy {
  record RequestValidation(boolean allowed, int status, String error) {}
  record RoutePlan(String action, String prompt, boolean ndjson, String topic, String snapshotId, boolean approved, JsonNode feedback, String path) {}

  private final io.github.ishharness.HttpServerPolicy facade;

  HttpServerPolicy(IshClient client) {
    facade = new io.github.ishharness.HttpServerPolicy(client.ops());
  }

  void validateBind() {
    validateBindOptions(null, null, null);
  }

  void validateBind(String host, boolean hasAuthToken) {
    validateBindOptions(host, hasAuthToken, null);
  }

  double validateBindOptions(String host, Boolean hasAuthToken, Double timeout) {
    return J.translate(() -> facade.validateBind(J.req(ServerValidateBindRequest.class, "host", host, "has_auth_token", hasAuthToken, "request_timeout_seconds", timeout)).requestTimeoutSeconds());
  }

  RequestValidation validateRequest() {
    return validateRequest(null, null, null, null, null, null);
  }

  RequestValidation validateRequest(String authorization, String authToken, long contentLength, long maxBodyBytes) {
    return validateRequest(authorization, authToken, contentLength, maxBodyBytes, null, null);
  }

  RequestValidation validateRequest(String authorization, String authToken, long contentLength, long maxBodyBytes, String transferEncoding, Boolean hasContentLength) {
    return validateRequest(authorization, authToken, (Long) contentLength, (Long) maxBodyBytes, transferEncoding, hasContentLength);
  }

  private RequestValidation validateRequest(String authorization, String authToken, Long contentLength, Long maxBodyBytes, String transferEncoding, Boolean hasContentLength) {
    JsonNode value = J.translate(() -> J.node(facade.validateRequest(J.req(ServerValidateRequestRequest.class,
        "authorization", authorization, "auth_token", authToken, "content_length", contentLength, "max_body_bytes", maxBodyBytes,
        "transfer_encoding", transferEncoding, "has_content_length", hasContentLength))));
    return new RequestValidation(value.path("allowed").asBoolean(), value.path("status").asInt(), text(value, "error"));
  }

  RoutePlan planRoute(String method, String target) {
    return planRoute(method, target, null, null);
  }

  RoutePlan planRoute(String method, String target, String body, String accept) {
    JsonNode value = J.translate(() -> J.node(facade.planRoute(J.req(ServerRouteRequest.class, "method", method, "target", target, "body", body, "accept", accept))));
    return new RoutePlan(value.path("action").asText(), text(value, "prompt"), value.path("ndjson").asBoolean(), text(value, "topic"), text(value, "snapshot_id"),
        value.path("approved").asBoolean(false), value.has("feedback") && !value.path("feedback").isNull() ? value.path("feedback") : null, text(value, "path"));
  }

  private static String text(JsonNode value, String name) {
    return value.hasNonNull(name) ? value.path(name).asText() : null;
  }
}

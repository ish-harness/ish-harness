package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;

/** Test helpers: one decision of the engine Rust keeps for a policy, asked through Rust (data_policy.engine.check, or
 * data_policy.engine.sanitize for a sanitize request), and the Rust-side checks of a policy handle. */
final class PolicyTestSupport {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private PolicyTestSupport() {}

  static JsonNode raw(DataPlanePolicy policy, JsonNode request) {
    return raw(policy, request, null);
  }

  static JsonNode raw(DataPlanePolicy policy, JsonNode request, IshClient.CancellationToken token) {
    Cancellation cancellation = token == null ? null : token.signal;
    if (request.path("action").asText().equals("sanitize")) {
      String sanitized = policy.sanitizeWithEngine(DataPolicyEngineSanitizeRequest.builder()
          .payload(request.path("payload").asText("")).build(), null, cancellation);
      return MAPPER.valueToTree(Map.of("allowed", true, "sanitized_payload", sanitized));
    }
    DataPolicyEngineCheckRequest.Builder check = DataPolicyEngineCheckRequest.builder();
    if (request.has("target_tool")) check.targetTool(request.path("target_tool").asText());
    return MAPPER.valueToTree(policy.checkWithEngine(check.build(), null, cancellation));
  }

  static boolean check(DataPlanePolicy policy, String agent, String source, String target) {
    return Boolean.TRUE.equals(policy.check(DataPolicyCheckRequest.builder().agentName(agent).sourceTool(source).targetTool(target).build()));
  }

  static String sanitize(DataPlanePolicy policy, String payload) {
    return policy.sanitize(DataPolicySanitizeRequest.builder().payload(payload).build());
  }
}

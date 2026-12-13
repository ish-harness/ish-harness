package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest: provider normalisation and model cascades are decided by Rust. */
class PortCModelTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  @Test
  void modelProviderNormalizationLeavesModelNameSemanticsToRust() throws Exception {
    try (var ish = new IshClient()) {
      var typed = ish.modelProviderNormalize(ModelProviderNormalizeRequest.builder().provider("openai_chat").model("").build());
      assertFalse(typed.model().isBlank(), "Rust did not choose a model for an empty name");
      // Raw call: the temperature member is not part of the typed request.
      ObjectNode nonFinite = MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "x").put("temperature", Double.NaN);
      assertEquals("{\"provider\":\"openai_chat\",\"model\":\"x\",\"temperature\":\"NaN\"}", MAPPER.writeValueAsString(nonFinite));
      // The SDK encoder writes the bare token NaN; Rust rejects a payload with a non-finite number (invalid_argument).
      assertEquals("{\"provider\":\"openai_chat\",\"model\":\"x\",\"temperature\":NaN}", new String(IshJson.bytes(nonFinite)));
      var rejected = assertThrows(InvalidArgumentException.class, () -> ish.invoke("model.provider.normalize", nonFinite));
      assertEquals("payload contains a non-finite number (NaN or Infinity)", rejected.getMessage());
      // A whitespace-only model name is Rust's decision too.
      var blank = ish.invoke("model.provider.normalize", MAPPER.createObjectNode().put("model", " "));
      assertTrue(blank.isObject(), blank.toString());
    }
  }

  @Test
  void emptyModelNameIsRejectedWhenBuildingACascade() {
    try (var ish = new IshClient()) {
      var empty = ModelConfigProvidersItem.builder().provider(ModelConfigProvidersItemProvider.OPENAI_CHAT).model("").build();
      assertThrows(IshException.class, () -> new ModelCascade(List.of((JsonNode) MAPPER.valueToTree(empty))));
    }
  }

  @Test
  void providerSettingsOutsideRuntimeBoundsAreDeferredToRust() {
    try (var ish = new IshClient()) {
      ObjectNode provider = MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "deferred-validation")
          .put("timeout", -1).put("retry_attempts", 11).put("max_output_tokens", 0);
      // Rust refuses a zero output budget unless runtime validation is deferred.
      assertThrows(IshException.class, () -> ish.invoke("model.provider.normalize", provider));
      provider.put("defer_runtime_validation", true);
      JsonNode normalized = ish.invoke("model.provider.normalize", provider);
      assertEquals("deferred-validation", normalized.path("model").asText());
      // A negative price is refused even when other runtime checks are deferred.
      provider.put("prompt_cost_per_million_tokens", -1);
      var error = assertThrows(IshException.class, () -> ish.invoke("model.provider.normalize", provider));
      assertTrue(error.getMessage().contains("prompt_cost_per_million_tokens must be non-negative"), error.getMessage());
    }
  }

  @Test
  void modelCascadeBuildsRustProviderConfiguration() {
    try (var ish = new IshClient()) {
      var cascade = new ModelCascade(List.of(
          MAPPER.createObjectNode().put("provider", "openai_chat").put("model", "primary").put("temperature", 0.2),
          MAPPER.createObjectNode().put("provider", "anthropic").put("model", "backup").put("retry_attempts", 1)));
      JsonNode request = new IshClient.AgentRequest("unused", "system", "prompt").model(cascade.toModelConfig()).toJson();
      assertEquals("primary", request.path("model").path("providers").get(0).path("model").asText());
      assertEquals("backup", request.path("model").path("providers").get(1).path("model").asText());
      assertFalse(new ModelCascade(List.of(MAPPER.createObjectNode().put("model", "defaulted"))).toModelConfig().path("providers").get(0).has("provider"));

      var typed = new ModelCascade(List.of((JsonNode) MAPPER.valueToTree(ModelConfigProvidersItem.builder()
          .provider(ModelConfigProvidersItemProvider.ANTHROPIC).model("typed-backup")
          .temperature(0.1).timeout(12.0).retryAttempts(2L)
          .extra(Map.of("max_output_tokens", 256, "extra_headers", Map.of("X-Provider", "typed"))).build())));
      JsonNode first = typed.toModelConfig().path("providers").get(0);
      assertEquals("typed-backup", first.path("model").asText());
      assertEquals("anthropic", first.path("provider").asText());
      assertEquals(12, first.path("timeout").asInt());
      assertEquals("typed", first.path("extra_headers").path("X-Provider").asText());

      assertThrows(IshException.class, () -> new ModelCascade(List.<JsonNode>of()));
      assertThrows(IshException.class, () -> new ModelCascade(List.of(
          MAPPER.createObjectNode().put("model", "outer").set("providers", MAPPER.createArrayNode()))));

      var validation = ish.abiValidate(AbiValidateRequest.builder().operation("agent.run").payload(request).build());
      assertTrue(validation.valid(), String.valueOf(validation));
    }
  }
}

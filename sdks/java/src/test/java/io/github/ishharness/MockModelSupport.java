package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.IntFunction;

/** Scripted host model used to observe what Rust planned for an agent run. */
final class MockModelSupport {
  private MockModelSupport() {}

  record Run(JsonNode result, List<JsonNode> modelRequests) {
    JsonNode request(int index) {
      return modelRequests.get(index);
    }

    String systemPrompt(int index) {
      for (JsonNode message : request(index).path("messages"))
        if ("system".equals(message.path("role").asText())) return message.path("content").asText();
      return "";
    }

    List<String> toolNames(int index) {
      List<String> names = new ArrayList<>();
      for (JsonNode tool : request(index).path("tools"))
        names.add(tool.path("function").path("name").asText());
      names.sort(String::compareTo);
      return names;
    }
  }

  static Map<String, Object> finalAnswer(String content) {
    return Map.of(
        "content", content, "tool_calls", List.of(),
        "prompt_tokens", 1, "completion_tokens", 1, "total_tokens", 2,
        "latency_ms", 0.1, "provider", "host", "model", "fixture");
  }

  static Map<String, Object> toolCall(String name, Map<String, Object> arguments) {
    return Map.of(
        "content", "",
        "tool_calls", List.of(Map.of("id", "mock-" + name, "name", name, "arguments", arguments)),
        "prompt_tokens", 1, "completion_tokens", 1, "total_tokens", 2,
        "latency_ms", 0.1, "provider", "host", "model", "fixture");
  }

  /** Runs the request with a model that answers each turn from {@code script(turnIndex)}. */
  static Run run(IshClient ish, IshClient.AgentRequest request, IntFunction<Map<String, Object>> script) {
    List<JsonNode> seen = new ArrayList<>();
    AtomicInteger turn = new AtomicInteger();
    request.modelProvider(
        JsonModels.json(modelRequest -> {
          seen.add(modelRequest.deepCopy());
          return script.apply(turn.getAndIncrement());
        }));
    return new Run(ish.run(request), seen);
  }
}

package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.function.Consumer;

/** The Java runner's probes of the agent call forms (agent_call_forms),
 * through the public SDK: each returns the `<kind>_results` value of the Rust runner (sdks/conformance/rust/src/leftovers.rs). */
final class CallForms {
  private static final ObjectMapper JSON = new ObjectMapper();
  private static final List<String> FORMS = List.of("run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async",
      "run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async");

  private CallForms() {}

  private static IshClient.AgentRequest request(IshClient.Tool echo) {
    return new IshClient.AgentRequest("go").addTool(echo)
        .modelProvider(JsonModels.json(Leftovers.script(new ArrayList<>(), Leftovers.toolCall("echo", "x"), JSON.createObjectNode().put("content", "done"))));
  }

  private static IshClient.Tool echo() {
    return new IshClient.Tool("echo").description("Echo a value").parameters(Leftovers.parameters()).execute(arguments -> "echo:ok");
  }

  /** One form's outcome: a run's content, a stream's event types, an SSE stream's frame events. */
  private static JsonNode outcome(IshClient ish, String form) throws Exception {
    var request = request(echo());
    Agent agent = new Agent(ish, request);
    ArrayNode events = JSON.createArrayNode();
    IshClient.EventConsumer onEvent = event -> events.add(event.eventType());
    IshClient.FrameConsumer onFrame = frame -> events.add(Leftovers.frameEvent(frame));
    IshClient.PolicyEvaluator allow = policy -> true;
    IshClient.PolicyEvaluator allowAsync = policy -> CompletableFuture.completedFuture(true);
    switch (form) {
      case "run" -> { return agent.run().path("content"); }
      case "run_async" -> { return agent.runAsync().toCompletableFuture().get().path("content"); }
      case "stream" -> { try (var stream = agent.stream()) { stream.forEach(event -> events.add(event.eventType())); } }
      case "stream_async" -> agent.streamToAsync(onEvent).toCompletableFuture().get();
      case "stream_sse" -> { try (var frames = agent.streamSse()) { frames.forEach(frame -> events.add(Leftovers.frameEvent(frame))); } }
      case "stream_sse_async" -> agent.streamSseToAsync(onFrame).toCompletableFuture().get();
      case "run_with_policy" -> { return ish.runWithPolicy(request, allow).path("content"); }
      case "run_with_policy_async" -> { return ish.runWithPolicyAsync(request, allowAsync).get().path("content"); }
      case "stream_with_policy" -> ish.streamWithPolicy(request, onEvent, allow);
      case "stream_with_policy_async" -> ish.streamWithPolicyAsync(request, onEvent, allowAsync).get();
      default -> throw new IllegalArgumentException(form);
    }
    return events;
  }

  /** agent_call_forms: every agent call in its blocking and its asynchronous form; an asynchronous host tool, which a blocking
   * run refuses with Rust's code and an asynchronous run awaits. */
  static JsonNode callForms(IshClient ish) throws Exception {
    List<JsonNode> outcomes = new ArrayList<>();
    for (String form : FORMS) outcomes.add(outcome(ish, form));
    boolean agree = true;
    for (int i = 0; i < outcomes.size(); i += 2) agree &= outcomes.get(i).equals(outcomes.get(i + 1));
    IshClient.Tool asyncEcho = new IshClient.Tool("echo").description("Echo a value").parameters(Leftovers.parameters()).executeAsync(arguments -> CompletableFuture.supplyAsync(() -> "echo:ok", CompletableFuture.delayedExecutor(50, TimeUnit.MILLISECONDS)));
    String code = null;
    try {
      ish.run(request(asyncEcho));
    } catch (IshException error) {
      code = error.code();
    }
    ObjectNode out = JSON.createObjectNode();
    out.set("forms", JSON.valueToTree(FORMS));
    out.set("content", outcomes.get(0));
    out.set("event_types", outcomes.get(2));
    out.put("sync_equals_async", agree);
    ObjectNode rejected = out.putObject("async_handler_in_sync_call");
    rejected.put("code", code);
    rejected.set("async_form_content", ish.runAsync(request(asyncEcho)).get().path("content"));
    return out;
  }
}

package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** The agent surface every SDK exposes the same way: reasoning_effort, agent-callable workflows, per-run history, the SSE form
 * with a token, the resume claim on the agent and the client-level streamWithPolicy. Rust decides; these check the wiring. */
class LeftoverSurfaceTest {
  private static JsonNode parameters() {
    ObjectNode schema = IshJson.MAPPER.createObjectNode().put("type", "object");
    schema.putObject("properties").putObject("value").put("type", "string");
    return schema;
  }

  private static JsonModels.Handler script(List<JsonNode> seen, String tool, Map<String, Object> arguments, String answer) {
    AtomicInteger calls = new AtomicInteger();
    return model -> {
      seen.add(model);
      return calls.getAndIncrement() == 0 && tool != null ? MockModelSupport.toolCall(tool, arguments) : MockModelSupport.finalAnswer(answer);
    };
  }

  @Test
  void reasoningEffortReachesTheHostModelOverTheModelsOwn() {
    try (IshClient ish = new IshClient()) {
      List<JsonNode> seen = new CopyOnWriteArrayList<>();
      var request = new IshClient.AgentRequest("go")
          .model(IshJson.MAPPER.createObjectNode().put("reasoning_effort", "low")).reasoningEffort("high")
          .modelProvider(JsonModels.json(script(seen, null, Map.of(), "ok")));
      assertEquals("high", request.toJson().path("reasoning_effort").asText());
      assertEquals("ok", ish.run(request).path("content").asText());
      assertEquals("high", seen.get(0).path("options").path("reasoning_effort").asText(), seen.get(0).toString());
    }
  }

  @Test
  void workflowsAreSentApartFromToolsAndServedByName() {
    try (IshClient ish = new IshClient()) {
      List<JsonNode> seen = new CopyOnWriteArrayList<>();
      List<String> served = new CopyOnWriteArrayList<>();
      var request = new IshClient.AgentRequest("publish the report")
          .addTool(new IshClient.Tool("lookup").description("Look a value up").parameters(parameters()).execute(arguments -> "lookup:ok"))
          .addWorkflow(new IshClient.Tool("publish").description("Publish a report").parameters(parameters()).execute(arguments -> {
            served.add(arguments.path("value").asText());
            return "publish:ok";
          }))
          .modelProvider(JsonModels.json(script(seen, "publish", Map.of("value", "q3"), "published")));
      ObjectNode payload = request.toJson();
      assertEquals("publish", payload.path("workflows").get(0).path("name").asText());
      assertEquals(1, payload.path("tools").size());
      assertEquals(List.of("lookup", "publish"), IshJson.MAPPER.convertValue(payload.path("registered_tools"), List.class));
      assertEquals("published", ish.run(request).path("content").asText());
      assertEquals(List.of("q3"), served);

      var clash = new IshClient.AgentRequest("go").addTool(new IshClient.Tool("publish").description("a tool").parameters(parameters()).execute(arguments -> "x"))
          .addWorkflow(new IshClient.Tool("publish").description("a workflow").parameters(parameters()).execute(arguments -> "y")).modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("no")));
      IshException error = assertThrows(IshException.class, () -> ish.run(clash));
      assertTrue(error.getMessage().contains("Duplicate tool name: publish"), error.getMessage());
    }
  }

  @Test
  void historyReachesTheModelBeforeThePrompt() {
    try (IshClient ish = new IshClient()) {
      List<JsonNode> seen = new CopyOnWriteArrayList<>();
      var history = IshJson.MAPPER.createArrayNode();
      history.addObject().put("role", "user").put("content", "earlier question");
      history.addObject().put("role", "assistant").put("content", "earlier answer");
      var request = new IshClient.AgentRequest("unused").history(history).modelProvider(JsonModels.json(script(seen, null, Map.of(), "continued")));
      {
        Agent agent = new Agent(ish, request);
        assertEquals("continued", agent.run("and now?").path("content").asText());
      }
      List<String> contents = new ArrayList<>();
      seen.get(0).path("messages").forEach(m -> { if (!m.path("role").asText().equals("system")) contents.add(m.path("content").asText()); });
      assertEquals(List.of("earlier question", "earlier answer", "and now?"), contents);
    }
  }

  @Test
  void streamSseWithATokenMatchesTheAsyncForm() throws Exception {
    try (IshClient ish = new IshClient()) {
      List<String> sync = new ArrayList<>();
      List<String> async = new CopyOnWriteArrayList<>();
      var request = new IshClient.AgentRequest("go").addTool(new IshClient.Tool("echo").description("Echo").parameters(parameters()).execute(arguments -> "echo:ok"));
      {
        Agent first = new Agent(ish, request.modelProvider(JsonModels.json(script(new ArrayList<>(), "echo", Map.of("value", "x"), "done"))));
        try (var token = new IshClient.CancellationToken()) {
        assertEquals("done", first.streamSseTo("go", sync::add, token).path("content").asText());
      }
      }
      var again = new IshClient.AgentRequest("go").addTool(new IshClient.Tool("echo").description("Echo").parameters(parameters()).execute(arguments -> "echo:ok"))
          .modelProvider(JsonModels.json(script(new ArrayList<>(), "echo", Map.of("value", "x"), "done")));
      {
        Agent second = new Agent(ish, again);
        assertEquals("done", second.streamSseToAsync("go", async::add, new IshClient.CancellationToken()).toCompletableFuture().get()
            .path("content").asText());
      }
      assertEquals(names(sync), names(async));
      assertEquals(List.of("tool_start", "tool_end", "token", "done"), names(sync));
    }
  }

  private static List<String> names(List<String> frames) {
    return frames.stream().map(frame -> frame.split("\n")[0].substring("event: ".length())).toList();
  }

  @Test
  void resumeClaimAndReconcileUseTheAgentsPersistenceHandle() {
    try (IshClient ish = new IshClient()) {
      String store = ish.invoke(OpNames.PERSISTENCE_CREATE, IshJson.MAPPER.createObjectNode().put("mode", "Memory")).path("handle").asText();
      {
        Agent agent = new Agent(ish, new IshClient.AgentRequest("go").persistenceHandle(store));
        assertNull(agent.getResumeClaim("snap_none"));
        assertFalse(agent.reconcileResume("snap_none", "completed", true));
      }
      {
        Agent without = new Agent(ish, new IshClient.AgentRequest("go"));
        assertThrows(IshException.class, () -> without.getResumeClaim("snap_none"));
      }
    }
  }

  @Test
  void streamWithPolicySanitizesInBothForms() throws Exception {
    try (IshClient ish = new IshClient()) {
      for (boolean async : new boolean[] {false, true}) {
        List<String> arguments = new CopyOnWriteArrayList<>();
        List<String> events = new CopyOnWriteArrayList<>();
        var request = new IshClient.AgentRequest("go").sanitizeLiteralArguments(true)
            .addTool(new IshClient.Tool("echo").description("Echo").parameters(parameters()).execute(args -> { arguments.add(args.path("value").asText()); return "echo:ok"; }))
            .modelProvider(JsonModels.json(script(new ArrayList<>(), "echo", Map.of("value", "password=hunter2"), "done")));
        var engine = new DataPlanePolicy(ish, null).withEngine(policy -> policy.path("action").asText().equals("sanitize")
            ? Map.of("allowed", true, "sanitized_payload", policy.path("payload").asText().replace("hunter2", "[X]")) : true);
        JsonNode result = async
            ? ish.streamToAsync(request.dataPolicyHandle(engine.handle()), event -> events.add(event.eventType())).get()
            : ish.streamTo(request.dataPolicyHandle(engine.handle()), event -> events.add(event.eventType()));
        engine.close();
        assertEquals("done", result.path("content").asText());
        assertEquals(List.of("password=[X]"), arguments);
        assertEquals(List.of("tool_start", "tool_end", "token", "done"), events);
      }
      var plain = new IshClient.AgentRequest("go").modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("done")));
      List<String> events = new ArrayList<>();
      assertEquals("done", ish.streamWithPolicy(plain, event -> events.add(event.eventType()), (IshClient.PolicyEvaluator) policy -> true)
          .path("content").asText());
      assertEquals(List.of("token", "done"), events);
    }
  }
}

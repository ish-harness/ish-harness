package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/** The `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes. */
final class PublicSurface {
  private PublicSurface() {}

  static JsonNode run(JsonNode testCase) {
    String probe = testCase.path("probe").asText();
    return switch (probe) {
      case "refused_with_a_wait" -> refusedWithAWait();
      case "fleet_store_warnings" -> fleetStoreWarnings();
      case "run_claim" -> runClaim();
      case "pulls" -> pulls();
      case "cancelled_calls" -> cancelledCalls();
      case "model_settings" -> modelSettings();
      case "debug_text_pairs" -> debugTextPairs();
      case "configuration_calls_nothing" -> configurationCallsNothing();
      default -> throw new IllegalStateException("no probe " + probe);
    };
  }

  private static String codeOf(Runnable call) {
    try {
      call.run();
    } catch (IshError error) {
      return error.getCode();
    }
    return null;
  }

  private static List<ChatMessage> systemMessage(String text) {
    return List.of(new ChatMessage().withRole("system").withContent(List.of(new TextPart().withType("text").withText(text))));
  }

  private static JsonNode debugTextPairs() {
    String text = new AgentRequestLayerResponse().withRequest(List.of(Map.of("name", "conformance-name", "value", "conformance-value"))).toString();
    return Host.F.objectNode().put("placeholder", text.contains("<redacted>")).put("name", text.contains("conformance-name")).put("value", text.contains("conformance-value"));
  }

  private static JsonNode modelSettings() {
    String name = "openai_chat:gpt-4.1";
    Object tool = Map.of("name", "lookup", "description", "Look up a word", "parameters", Map.of("type", "object"));
    Model model = new Model(name).withMessages(systemMessage("from the constructor")).withTools(List.of(tool));
    model.generate("first");
    model.generate("second", new ModelGenerateRequest().withMessages(systemMessage("from the call")));
    // the provider answers after 20 seconds: only the constructor's timeout ends the call sooner
    long started = System.nanoTime();
    String failed = codeOf(() -> new Model(name).withTimeout(0.5).generate("ish-hang-until-cancelled"));
    String timeout = System.nanoTime() - started < TimeUnit.SECONDS.toNanos(15) ? failed : "late";
    String refused = codeOf(() -> new Model(name).withModelConfig(Map.of("provider", "openai_chat", "name", "gpt-4.1")).generate("third"));
    return Host.F.objectNode().put("timeout", timeout).put("model_config", refused);
  }

  private static JsonNode cancelledCalls() {
    Cancellation stopModel = new Cancellation();
    CompletableFuture.delayedExecutor(500, TimeUnit.MILLISECONDS).execute(stopModel::cancel);
    String model = codeOf(() -> new Model("openai_chat:gpt-4.1").generate("ish-hang-until-cancelled", new ModelGenerateRequest().withCancellation(stopModel)));

    Cancellation stopRun = new Cancellation();
    Graph graph = new Graph(new GraphOptions().withEntry("stop"));
    graph.addNode("stop", (state, cancellation) -> {
      stopRun.cancel();
      return Map.of();
    });
    graph.addNode("after", (state, cancellation) -> Map.of());
    graph.addEdge("stop", "after");
    graph.addEdge("after", "END");
    try (graph; Workflow workflow = new Workflow("cancelled-calls", new WorkflowOptions())) {
      String run = codeOf(() -> workflow.runGraph(graph, Map.of(), new WorkflowGraphRunRequest().withCancellation(stopRun)));
      return Host.F.objectNode().put("model", model).put("workflow", run);
    }
  }

  private static JsonNode refusedWithAWait() {
    Map<String, Object> model = Map.of("provider", "openai_chat", "name", "gpt-4.1", "base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL") + "/refusing",
        "api_key", "conformance-test-key", "retry_attempts", 1);
    try {
      new Agent().withModelConfig(model).run("x");
    } catch (ModelFailureError error) {
      return Host.F.objectNode().put("code", error.getCode()).put("retry_after_seconds", error.getDetails().getRetryAfterSeconds());
    }
    return Host.F.objectNode().putNull("code");
  }

  private static ArrayNode codes(String name) {
    ArrayNode codes = Host.F.arrayNode();
    String path = Path.of(System.getenv("ISH_CONFORMANCE_STORAGE_DIR"), name).toString();
    try (Fleet fleet = new Fleet(List.of(), new FleetOptions().withDbPath(path))) {
      Optional.ofNullable(fleet.warnings()).orElse(List.of()).forEach(warning -> codes.add(warning.getCode()));
    }
    return codes;
  }

  private static JsonNode fleetStoreWarnings() {
    ObjectNode out = Host.F.objectNode();
    out.set("private", codes("private.db"));
    out.set("linked", codes("fleet.db"));
    return out;
  }

  private static JsonNode runClaim() {
    try (Persistence persistence = new Persistence(new PersistenceOptions())) {
      List<EvalCase> cases = List.of(new EvalCase().withId("a").withInput("x"));
      EvalRunPrepareRequest options = new EvalRunPrepareRequest().withPersistence(persistence).withRunId("run-1");
      EvalRunReleaseRequest store = new EvalRunReleaseRequest().withPersistence(persistence);
      try (EvalRun abandoned = Evaluation.prepareRun(cases, options)) {
        boolean claimed = false;
        try {
          Evaluation.prepareRun(cases, options).close();
        } catch (IshError error) {
          claimed = true;
        }
        EvalRunReleaseResponse released = Evaluation.releaseRunClaim("run-1", store);
        EvalRunReleaseResponse again = Evaluation.releaseRunClaim("run-1", store);
        Evaluation.prepareRun(cases, options).close();
        return Host.F.objectNode().put("claimed", claimed).put("released", released.getReleased()).put("run_id", released.getRunId())
            .put("released_again", again.getReleased()).put("prepared_again", true);
      }
    }
  }

  private static ArrayNode texts(List<String> items) {
    ArrayNode texts = Host.F.arrayNode();
    items.forEach(texts::add);
    return texts;
  }

  private static JsonNode configurationCallsNothing() {
    List<String> called = Collections.synchronizedList(new ArrayList<>());
    Tool tool = new Tool("lookup_order", "Look up an order by its number.", "order: string", (arguments, cancellation) -> {
      called.add("lookup_order " + arguments.path("order").asText());
      return "shipped";
    });
    Agent agent = new Agent().withTools(List.of(tool)).withModelHandler((request, chunks) -> {
      called.add("model");
      if (request.getMessages().getLast().getRole().equals("tool")) {
        return new ModelResponse().withContent("done");
      }
      ObjectNode arguments = Host.F.objectNode().put("order", "A1");
      return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call_1").withName("lookup_order").withArguments(arguments)));
    });
    AgentConfigurationResponse configuration = agent.configuration();
    ObjectNode out = Host.F.objectNode();
    out.set("tools", texts(configuration.getTools()));
    out.set("models", Host.toJson(configuration.getModels()));
    out.set("called", texts(called));
    agent.run("Find order A1.");
    out.set("called_by_a_run", texts(called));
    return out;
  }

  private static String text(StreamEvent event) {
    return event.getData() instanceof JsonNode node ? node.asText() : String.valueOf(event.getData());
  }

  private static JsonNode pulls() {
    CountDownLatch gate = new CountDownLatch(1);
    Agent agent = new Agent().withModelHandler((request, chunks) -> {
      chunks.send("a");
      try {
        gate.await(30, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      List.of("b", "c", "d").forEach(chunks::send);
      return new ModelResponse().withContent("abcd");
    });
    try (AgentStream stream = agent.stream("x")) {
      while (!"token".equals(String.valueOf(stream.nextAsync().join().get().getEventType()))) {
        continue;
      }
      Cancellation stop = new Cancellation();
      CompletableFuture<Optional<StreamEvent>> waiting = stream.nextAsync(new AgentStreamAdvanceRequest().withCancellation(stop));
      stop.cancel();
      String cancelled = waiting.handle((event, error) -> error == null ? "an event" : ((IshError) (error instanceof CompletionException ? error.getCause() : error)).getCode()).join();
      CompletableFuture<Optional<StreamEvent>> first = stream.nextAsync();
      CompletableFuture<Optional<StreamEvent>> second = stream.nextAsync();
      gate.countDown();
      ObjectNode out = Host.F.objectNode().put("cancelled", cancelled);
      out.putArray("texts").add(text(first.join().get())).add(text(second.join().get())).add(text(stream.next().get()));
      while (stream.nextAsync().join().isPresent()) {
        continue;
      }
      return out.put("content", stream.result().getContent());
    }
  }
}

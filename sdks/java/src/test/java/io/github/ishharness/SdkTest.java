package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.function.Function;
import org.junit.jupiter.api.Test;

/** The 0.2.0 surface end to end over the native library (ISH_NATIVE_LIBRARY): objects are values, functions are plain functions, nothing opens a client. */
class SdkTest {
  @Test
  void anUnencodableAgentRequestNeverCallsTheModel() {
    var calls = new java.util.concurrent.atomic.AtomicInteger();
    var agent = new Agent().withModelHandler((request, chunks) -> {
      calls.incrementAndGet();
      return answer(request, chunks);
    });
    var invalid = new Object() {
      public String getBroken() { throw new IllegalStateException("cannot encode"); }
    };
    assertThrows(RuntimeException.class, () -> agent.run("hello", new AgentRunRequest().withModelConfig(invalid)));
    assertEquals(0, calls.get());
  }

  private static ModelResponse answer(HostModelRequest request, ModelChunks chunks) {
    return new ModelResponse().withContent("hello from the host model");
  }

  private static Agent agent() {
    return new Agent().withName("assistant").withModelHandler(SdkTest::answer);
  }

  @Test
  void anAgentRunsOnAHostModel() {
    AgentRunResponse result = agent().run("Say hello.");
    assertEquals("hello from the host model", result.getContent());
  }

  @Test
  void anAgentRunsAsynchronously() throws Exception {
    assertEquals("hello from the host model", agent().runAsync("Say hello.").get().getContent());
  }

  @Test
  void anAgentStreamIsIterableAndHasAResult() {
    try (AgentStream stream = agent().stream("Say hello.")) {
      List<String> types = new ArrayList<>();
      for (StreamEvent event : stream) {
        types.add(event.getEventType());
      }
      assertFalse(types.isEmpty());
      assertEquals("hello from the host model", stream.result().getContent());
    }
  }

  @Test
  void aToolIsAPlainFunctionTheModelCalls() {
    List<String> seen = new ArrayList<>();
    Tool weather = new Tool("get_weather", "Current weather for a city.", "city: string", (args, cancel) -> {
      seen.add(args.get("city").asText());
      return "Sunny";
    });
    int[] turns = {0};
    Agent withTool = new Agent().withTools(List.of(weather)).withModelHandler((request, chunks) -> {
      if (turns[0]++ == 0) {
        ObjectNode arguments = new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode().put("city", "Oslo");
        return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("1").withName("get_weather").withArguments(arguments)));
      }
      return new ModelResponse().withContent("done");
    });
    assertEquals("done", withTool.run("Weather?").getContent());
    assertEquals(List.of("Oslo"), seen);
  }

  @Test
  void aHandleClassIsMadeByItsConstructor() {
    Context context = new Context(new ContextOptions());
    context.set("plan", Map.of("steps", 3));
    assertNotNull(context.get("plan"));
    context.close();
    context.close();
  }

  @Test
  void aGraphRunsItsHostFunctions() {
    Graph graph = new Graph(new GraphOptions().withEntry("plan"));
    graph.addNode("plan", (args, cancel) -> Map.of("planned", true));
    graph.addEdge("plan", "END");
    assertNotNull(new Workflow("trip-1", new WorkflowOptions()).runGraph(graph, Map.of("city", "Oslo")));
  }

  @Test
  void aHostFunctionsFailureIsAnErrorWithAKnownCode() {
    Tool boom = new Tool("echo", "Echo", "text: string", (args, cancel) -> {
      throw new IllegalStateException("host tool failed");
    });
    java.util.concurrent.atomic.AtomicInteger turns = new java.util.concurrent.atomic.AtomicInteger();
    Agent failing = new Agent().withTools(List.of(boom)).withToolErrors(ToolErrorPolicy.RAISE).withModelHandler((request, chunks) -> {
      if (turns.incrementAndGet() == 1) {
        ObjectNode arguments = new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode().put("text", "hi");
        return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call_1").withName("echo").withArguments(arguments)));
      }
      return new ModelResponse().withContent("done");
    });
    IshError error = assertThrows(IshError.class, () -> failing.run("go"));
    assertEquals("host_callback_failed", error.getCode(), error.getMessage());
    assertTrue(error.getMessage().contains("host tool failed"), error.getMessage());
    assertTrue(error.getCause() instanceof IllegalStateException, "the host's own error is the cause");
  }

  /** 2^53 + 1 has no exact double: it goes to Rust in a request and comes back in its answer as the same integer. */
  @Test
  void anIntegerAbove2To53RoundTripsExactly() {
    try (Context context = new Context(new ContextOptions())) {
      context.set("n", 9007199254740993L);
      assertEquals("9007199254740993", String.valueOf(context.get("n").getValue()));
    }
  }

  /** The texts that once stood for numbers JSON has no form for are texts; such a number beside one is refused. */
  @Test
  void aTextIsSentAsItIsWhateverItLooksLike() {
    var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
    try (Context context = new Context(new ContextOptions())) {
      for (String text : List.of("\0ish:NaN\0", "\0ish:+Inf\0", "\0ish:-Inf\0", "\0ish:invalid\0", "\0ish", "1e+9990", "\"\0ish\":[1e+9990]", "1e+9001", "\"1e+9002\" \\ 1e+9003")) {
        Map<String, Object> want = Map.of(text, List.of(text), "arguments", List.of(text));
        context.set(text, want);
        assertEquals(mapper.valueToTree(want), mapper.valueToTree(context.get(text).getValue()), text);
        for (double number : new double[] {Double.NaN, Double.POSITIVE_INFINITY, Double.NEGATIVE_INFINITY}) {
          IshError error = assertThrows(IshError.class, () -> context.set(text, Map.of(text, List.of(text, number))));
          assertEquals("invalid_argument", error.getCode(), error.getMessage());
        }
      }
    }
  }

  /** A prompt that reads like what the SDK writes beside a request for Rust reaches the model as it was given. */
  @Test
  void aPromptThatReadsLikeARecordArrivesAsGiven() {
    var agent = new Agent().withModelHandler((request, chunks) -> new ModelResponse()
        .withContent(((TextPart) request.getMessages().get(request.getMessages().size() - 1).getContent().get(0)).getText()));
    for (String text : List.of("\0ish", "1e+9990", "\"\0ish\":[1e+9990]", "[1e+9990]")) {
      assertEquals(text, agent.run(text).getContent());
    }
  }

  private static String closedContext(List<java.lang.ref.WeakReference<Object>> watched) {
    Context first = new Context(new ContextOptions());
    String handle = io.github.ishharness.internal.Handled.id(first);
    first.close();
    assertEquals("handle_closed", assertThrows(IshError.class, () -> first.get("k")).getCode());
    watched.add(new java.lang.ref.WeakReference<>(first));
    return handle;
  }

  /** A release of a closed handle (the cleaner of an object closed before) answers closed=false, every time, and touches no other handle; the closed object stays closed. */
  @Test
  void releasingAHandleAfterItsCloseIsHarmless() {
    List<java.lang.ref.WeakReference<Object>> watched = new ArrayList<>();
    String handle = closedContext(watched);
    try (Context second = new Context(new ContextOptions())) {
      second.set("k", 1);
      ObjectNode request = io.github.ishharness.internal.Wire.object();
      request.put("handle", handle);
      for (int i = 0; i < 2; i++) {
        assertFalse(Ish.call("handle.release", request).get("closed").asBoolean(), "a release of the closed handle answered closed");
      }
      HandleLifetimeTest.requireCollected(watched);
      assertEquals("1", String.valueOf(second.get("k").getValue()));
      assertFalse(Ish.call("handle.release", request).get("closed").asBoolean(), "a release of the closed handle answered closed");
    }
  }

  @Test
  void aCancelledAgentRunReturnsAResultWithStopReasonCancelled() throws Exception {
    Cancellation cancellation = new Cancellation();
    cancellation.cancel();
    CompletableFuture<AgentRunResponse> future = agent().runAsync("go", new AgentRunRequest().withCancellation(cancellation));
    assertEquals(StopReason.CANCELLED, future.get().getStopReason());
  }

  @Test
  void aPositionalArgumentReplacesTheMemberSetOnTheRequest() {
    String masked = Security.sanitize("mail me at ann@example.com", new SecuritySanitizeRequest().withPayload("nothing to see").withMaskPii(true));
    assertFalse(masked.contains("ann@example.com"));
    assertFalse(masked.contains("nothing to see"));
  }

  @Test
  void aCarriedMemberSetOnTheRequestIsStillSentAsTheClassValue() {
    // An error names a URL's host and port only, so the two differ by port.
    RemoteAgent remote = new RemoteAgent().withUrl("http://127.0.0.1:9/from-the-class");
    IshError error = assertThrows(IshError.class, () -> remote.run("hi", new RemoteAgentRunRequest().withUrl("http://127.0.0.1:8/from-the-request")));
    assertTrue(error.getMessage().contains("127.0.0.1:9/"), error.getMessage());
    assertFalse(error.getMessage().contains("127.0.0.1:8/"), error.getMessage());
  }

  @Test
  void anExtraKeyReachesRustsRequest() {
    Plan plan = new Plan();
    Function<String, List<PlanStepUpdate>> steps = key -> List.of(new PlanStepUpdate().withId("s1").withTitle("t")
        .withExtra(Map.<String, com.fasterxml.jackson.databind.JsonNode>of(key, com.fasterxml.jackson.databind.node.TextNode.valueOf("x"))));
    plan.updateSteps(steps.apply("vendor_flag"));
    IshError error = assertThrows(IshError.class, () -> plan.updateSteps(steps.apply("title")));
    assertEquals("invalid_argument", error.getCode());
  }
}

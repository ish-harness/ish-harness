package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** Behaviour of the generated Java SDK against the shared native core (ISH_NATIVE_LIBRARY). */
class SdkTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  /** Agent handlers with only the host tools and the model handler set. */
  private static AgentHandlers handlers(List<HostTool> tools, ModelHandler model) {
    return new AgentHandlers().withTools(tools).withModel(model);
  }

  private static IshClient client() {
    return IshClient.open(new ClientOptions());
  }

  @Test
  void anOperationReturnsItsTypedResponse() {
    IshClient c = client();
    CryptoSha256Response response = c.cryptoSha256(new CryptoSha256Request().withText("abc"));
    assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", response.sha256());
  }

  @Test
  void aClosedClientFailsWithRustsError() {
    IshClient c = client();
    c.close();
    c.close();
    assertTrue(c.isClosed());
    ClientClosedException error = assertInstanceOf(ClientClosedException.class,
        assertThrows(IshException.class, () -> c.cryptoSha256(new CryptoSha256Request())));
    assertEquals("client_closed", error.code);
    assertEquals("the ISH client is closed", error.getMessage());
  }

  @Test
  void rustRefusesANonFiniteNumberAndAnUnknownEnumValue() {
    IshClient c = client();
    AgentRunRequest nan = new AgentRunRequest().withTimeout(Double.NaN);
    IshException error = assertThrows(IshException.class, () -> c.agentRun(nan, new AgentHandlers(), null));
    assertEquals("invalid_argument", error.code);
    AgentRunRequest bad = new AgentRunRequest().withToolErrors(new AgentRunRequestToolErrors("bogus"));
    error = assertThrows(IshException.class, () -> c.agentRun(bad, new AgentHandlers(), null));
    assertTrue(error.getMessage().contains("tool_errors must be"), error.getMessage());
  }

  @Test
  void aFacadeOwnsItsHandleAndCloseIsIdempotent() {
    IshClient c = client();
    Scratchpad scratch = Scratchpad.create(c, new ScratchpadCreateRequest());
    assertFalse(scratch.handleId().isEmpty());
    scratch.close();
    scratch.close();
    IshException error = assertThrows(IshException.class, scratch::handleId);
    assertInstanceOf(HandleClosedException.class, error);
    assertEquals("handle_closed", error.code);
  }

  @Test
  void theAsyncFormMatchesTheBlockingForm() throws Exception {
    IshClient c = client();
    CryptoSha256Request request = new CryptoSha256Request().withText("abc");
    CryptoSha256Response blocking = c.cryptoSha256(request);
    CryptoSha256Response asynchronous = c.cryptoSha256Async(request).get(30, TimeUnit.SECONDS);
    assertEquals(blocking, asynchronous);
  }

  private static ModelHandler hostModel(AtomicInteger calls) {
    return ModelHandler.blocking((request, chunks, cancel) -> {
      int n = calls.getAndIncrement();
      boolean hasToolResult = request.messages().stream().flatMap(List::stream).anyMatch(m -> m.role().equals(Optional.of("tool")));
      if (n == 0 && !hasToolResult) {
        ToolCall call = new ToolCall().withId("call_1").withName("echo").withArguments(MAPPER.readTree("{\"text\":\"hi\"}"));
        return new ModelResponse().withToolCalls(List.of(call));
      }
      return new ModelResponse().withContent("done");
    });
  }

  private static HostTool echo(ToolHandler handler) {
    return new HostTool(new ToolDescriptor().withName("echo").withDescription("Echo"), handler);
  }

  @Test
  void anAgentRunServesHostToolsAndAHostModel() {
    IshClient c = client();
    List<JsonNode> seen = new CopyOnWriteArrayList<>();
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> {
      assertEquals("echo", name);
      seen.add(arguments);
      return MAPPER.getNodeFactory().textNode("echoed");
    });
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunResponse response = c.agentRun(new AgentRunRequest().withUserPrompt("say hi"), handlers, null);
    assertEquals("done", response.content());
    assertEquals(1L, response.toolCallsCount());
    assertEquals(1, seen.size());
  }

  @Test
  void anAsynchronousHandlerServesTheAsyncForm() throws Exception {
    IshClient c = client();
    ToolHandler tool = ToolHandler.asynchronous((name, arguments, cancel) -> CompletableFuture.completedFuture(MAPPER.getNodeFactory().textNode("async")));
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunResponse response = c.agentRunAsync(new AgentRunRequest().withUserPrompt("go"), handlers, null).get(60, TimeUnit.SECONDS);
    assertEquals("done", response.content());
  }

  @Test
  void aFailingHostToolReportsItsOwnMessage() {
    IshClient c = client();
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> {
      throw new IllegalStateException("boom");
    });
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunRequest request = new AgentRunRequest().withUserPrompt("x").withToolErrors(AgentRunRequestToolErrors.RAISE);
    IshException error = assertThrows(IshException.class, () -> c.agentRun(request, handlers, null));
    assertEquals("host_callback_failed", error.code);
    assertTrue(error.getMessage().contains("boom"), error.getMessage());
    assertEquals("boom", error.getCause().getMessage());
  }

  @Test
  void anAgentStreamIteratesEventsAndReturnsTheResult() {
    IshClient c = client();
    AgentHandlers handlers = handlers(List.of(), hostModel(new AtomicInteger(1)));
    try (AgentStream stream = c.agentStream(new AgentRunRequest().withUserPrompt("x"), handlers, null)) {
      List<Map<String, JsonNode>> events = new ArrayList<>();
      stream.forEach(events::add);
      assertFalse(events.isEmpty());
      assertEquals("done", stream.result().orElseThrow().content());
    }
  }

  @Test
  void anAgentStreamIteratesAsynchronouslyThroughAPublisher() throws Exception {
    IshClient c = client();
    AgentHandlers handlers = handlers(List.of(), hostModel(new AtomicInteger(1)));
    try (AgentStream stream = c.agentStream(new AgentRunRequest().withUserPrompt("x"), handlers, null)) {
      CompletableFuture<List<Map<String, JsonNode>>> events = new CompletableFuture<>();
      List<Map<String, JsonNode>> seen = new CopyOnWriteArrayList<>();
      stream.aiter().subscribe(new java.util.concurrent.Flow.Subscriber<>() {
        private java.util.concurrent.Flow.Subscription subscription;

        @Override
        public void onSubscribe(java.util.concurrent.Flow.Subscription given) {
          subscription = given;
          given.request(Long.MAX_VALUE);
        }

        @Override
        public void onNext(Map<String, JsonNode> item) {
          seen.add(item);
        }

        @Override
        public void onError(Throwable error) {
          events.completeExceptionally(error);
        }

        @Override
        public void onComplete() {
          events.complete(seen);
        }
      });
      assertFalse(events.get(30, TimeUnit.SECONDS).isEmpty());
      assertEquals("done", stream.result().orElseThrow().content());
    }
  }

  @Test
  void aCancellationFiresOnceAndWakesItsWaiters() {
    Cancellation cancellation = new Cancellation();
    assertFalse(cancellation.wait(0.01));
    cancellation.cancel();
    cancellation.cancel();
    assertTrue(cancellation.isCancelled());
    assertTrue(cancellation.wait(null));
  }

  @Test
  void aCancelledRunStopsItsHostCallback() throws Exception {
    IshClient c = client();
    Cancellation cancel = new Cancellation();
    CompletableFuture<Void> started = new CompletableFuture<>();
    CompletableFuture<Void> stopped = new CompletableFuture<>();
    ToolHandler tool = ToolHandler.blocking((name, arguments, token) -> {
      started.complete(null);
      while (!token.isCancelled()) {
        Thread.sleep(10);
      }
      stopped.complete(null);
      return MAPPER.getNodeFactory().textNode("late");
    });
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    CompletableFuture<AgentRunResponse> run = c.agentRunAsync(new AgentRunRequest().withUserPrompt("x"), handlers, cancel);
    started.get(30, TimeUnit.SECONDS);
    cancel.cancel();
    stopped.get(30, TimeUnit.SECONDS);
    assertThrows(Exception.class, () -> run.get(30, TimeUnit.SECONDS).content().isEmpty());
  }
}

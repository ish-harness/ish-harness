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

  private static Client client() {
    return Client.open(ClientOptions.builder().build());
  }

  @Test
  void anOperationReturnsItsTypedResponse() {
    Client c = client();
    CryptoSha256Response response = c.cryptoSha256(CryptoSha256Request.builder().text("abc").build());
    assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", response.sha256());
  }

  @Test
  void aClosedClientFailsWithRustsError() {
    Client c = client();
    c.close();
    c.close();
    assertTrue(c.isClosed());
    ClientClosedException error = assertInstanceOf(ClientClosedException.class,
        assertThrows(IshException.class, () -> c.cryptoSha256(CryptoSha256Request.builder().build())));
    assertEquals(Optional.of("client_closed"), error.code);
    assertEquals("the ISH client is closed", error.getMessage());
  }

  @Test
  void rustRefusesANonFiniteNumberAndAnUnknownEnumValue() {
    Client c = client();
    AgentRunRequest nan = AgentRunRequest.builder().timeout(Double.NaN).build();
    IshException error = assertThrows(IshException.class, () -> c.agentRun(nan, AgentHandlers.builder().build(), null));
    assertEquals(Optional.of("invalid_argument"), error.code);
    AgentRunRequest bad = AgentRunRequest.builder().toolErrors(new AgentRunRequestToolErrors("bogus")).build();
    error = assertThrows(IshException.class, () -> c.agentRun(bad, AgentHandlers.builder().build(), null));
    assertTrue(error.getMessage().contains("tool_errors must be"), error.getMessage());
  }

  @Test
  void aFacadeOwnsItsHandleAndCloseIsIdempotent() {
    Client c = client();
    Scratchpad scratch = Scratchpad.create(c, ScratchpadCreateRequest.builder().build());
    assertFalse(scratch.handleId().isEmpty());
    scratch.close();
    scratch.close();
    IshException error = assertThrows(IshException.class, scratch::handleId);
    assertInstanceOf(HandleClosedException.class, error);
    assertEquals(Optional.of("handle_closed"), error.code);
  }

  @Test
  void theAsyncFormMatchesTheBlockingForm() throws Exception {
    Client c = client();
    CryptoSha256Request request = CryptoSha256Request.builder().text("abc").build();
    CryptoSha256Response blocking = c.cryptoSha256(request);
    CryptoSha256Response asynchronous = c.cryptoSha256Async(request).get(30, TimeUnit.SECONDS);
    assertEquals(blocking, asynchronous);
  }

  private static ModelHandler hostModel(AtomicInteger calls) {
    return ModelHandler.blocking((request, chunks, cancel) -> {
      int n = calls.getAndIncrement();
      boolean hasToolResult = request.messages().stream().flatMap(List::stream).anyMatch(m -> m.role().equals(Optional.of("tool")));
      if (n == 0 && !hasToolResult) {
        ToolCall call = ToolCall.builder().id("call_1").name("echo").arguments(MAPPER.readTree("{\"text\":\"hi\"}")).build();
        return ModelResponse.builder().toolCalls(List.of(call)).build();
      }
      return ModelResponse.builder().content("done").build();
    });
  }

  private static HostTool echo(ToolHandler handler) {
    return new HostTool(ToolDescriptor.builder().name("echo").description("Echo").build(), handler);
  }

  @Test
  void anAgentRunServesHostToolsAndAHostModel() {
    Client c = client();
    List<JsonNode> seen = new CopyOnWriteArrayList<>();
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> {
      assertEquals("echo", name);
      seen.add(arguments);
      return MAPPER.getNodeFactory().textNode("echoed");
    });
    AgentHandlers handlers = AgentHandlers.builder().tools(List.of(echo(tool))).model(hostModel(new AtomicInteger())).build();
    AgentRunResponse response = c.agentRun(AgentRunRequest.builder().userPrompt("say hi").build(), handlers, null);
    assertEquals("done", response.content());
    assertEquals(1L, response.toolCallsCount());
    assertEquals(1, seen.size());
  }

  @Test
  void anAsynchronousHandlerServesTheAsyncForm() throws Exception {
    Client c = client();
    ToolHandler tool = ToolHandler.asynchronous((name, arguments, cancel) -> CompletableFuture.completedFuture(MAPPER.getNodeFactory().textNode("async")));
    AgentHandlers handlers = AgentHandlers.builder().tools(List.of(echo(tool))).model(hostModel(new AtomicInteger())).build();
    AgentRunResponse response = c.agentRunAsync(AgentRunRequest.builder().userPrompt("go").build(), handlers, null).get(60, TimeUnit.SECONDS);
    assertEquals("done", response.content());
  }

  @Test
  void aFailingHostToolReportsItsOwnMessage() {
    Client c = client();
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> {
      throw new IllegalStateException("boom");
    });
    AgentHandlers handlers = AgentHandlers.builder().tools(List.of(echo(tool))).model(hostModel(new AtomicInteger())).build();
    AgentRunRequest request = AgentRunRequest.builder().userPrompt("x").toolErrors(AgentRunRequestToolErrors.RAISE).build();
    IshException error = assertThrows(IshException.class, () -> c.agentRun(request, handlers, null));
    assertEquals(Optional.of("host_callback_failed"), error.code);
    assertTrue(error.getMessage().contains("boom"), error.getMessage());
    assertEquals("boom", error.getCause().getMessage());
  }

  @Test
  void anAgentStreamIteratesEventsAndReturnsTheResult() {
    Client c = client();
    AgentHandlers handlers = AgentHandlers.builder().model(hostModel(new AtomicInteger(1))).build();
    try (AgentStream stream = c.agentStream(AgentRunRequest.builder().userPrompt("x").build(), handlers, null)) {
      List<Map<String, JsonNode>> events = new ArrayList<>();
      stream.forEach(events::add);
      assertFalse(events.isEmpty());
      assertEquals("done", stream.result().orElseThrow().content());
    }
  }

  @Test
  void anAgentStreamIteratesAsynchronouslyThroughAPublisher() throws Exception {
    Client c = client();
    AgentHandlers handlers = AgentHandlers.builder().model(hostModel(new AtomicInteger(1))).build();
    try (AgentStream stream = c.agentStream(AgentRunRequest.builder().userPrompt("x").build(), handlers, null)) {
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
    Client c = client();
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
    AgentHandlers handlers = AgentHandlers.builder().tools(List.of(echo(tool))).model(hostModel(new AtomicInteger())).build();
    CompletableFuture<AgentRunResponse> run = c.agentRunAsync(AgentRunRequest.builder().userPrompt("x").build(), handlers, cancel);
    started.get(30, TimeUnit.SECONDS);
    cancel.cancel();
    stopped.get(30, TimeUnit.SECONDS);
    assertThrows(Exception.class, () -> run.get(30, TimeUnit.SECONDS).content().isEmpty());
  }
}

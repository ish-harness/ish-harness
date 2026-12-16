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
    assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", response.getSha256());
  }

  @Test
  void aClosedClientFailsWithRustsError() {
    IshClient c = client();
    c.close();
    c.close();
    assertTrue(c.isClosed());
    ClientClosedException error = assertInstanceOf(ClientClosedException.class,
        assertThrows(IshException.class, () -> c.cryptoSha256(new CryptoSha256Request())));
    assertEquals(Optional.of("client_closed"), error.code);
    assertEquals("the ISH client is closed", error.getMessage());
  }

  @Test
  void rustRefusesANonFiniteNumberAndAnUnknownEnumValue() {
    IshClient c = client();
    AgentRunRequest nan = new AgentRunRequest().withTimeout(Double.NaN);
    IshException error = assertThrows(IshException.class, () -> c.agentRun(nan, new AgentHandlers(), null));
    assertEquals(Optional.of("invalid_argument"), error.code);
    AgentRunRequest bad = new AgentRunRequest().withToolErrors(new ToolErrorPolicy("bogus"));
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
    assertEquals(Optional.of("handle_closed"), error.code);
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
      boolean hasToolResult = request.getMessages().stream().anyMatch(m -> m.getRole().equals("tool"));
      if (n == 0 && !hasToolResult) {
        ToolCall call = new ToolCall().withId("call_1").withName("echo").withArguments(MAPPER.readTree("{\"text\":\"hi\"}"));
        return new ModelResponse().withToolCalls(List.of(call));
      }
      return new ModelResponse().withContent("done");
    });
  }

  private static HostTool echo(ToolHandler handler) {
    return new HostTool().withDescriptor(new ToolDescriptor().withName("echo").withDescription("Echo").withParameters(MAPPER.createObjectNode())).withHandler(handler);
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
    assertEquals("done", response.getContent());
    assertEquals(1L, response.getToolCallsCount());
    assertEquals(1, seen.size());
  }

  @Test
  void anAsynchronousHandlerServesTheAsyncForm() throws Exception {
    IshClient c = client();
    ToolHandler tool = ToolHandler.asynchronous((name, arguments, cancel) -> CompletableFuture.completedFuture(MAPPER.getNodeFactory().textNode("async")));
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunResponse response = c.agentRunAsync(new AgentRunRequest().withUserPrompt("go"), handlers, null).get(60, TimeUnit.SECONDS);
    assertEquals("done", response.getContent());
  }

  @Test
  void aFailingHostToolReportsItsOwnMessage() {
    IshClient c = client();
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> {
      throw new IllegalStateException("boom");
    });
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunRequest request = new AgentRunRequest().withUserPrompt("x").withToolErrors(ToolErrorPolicy.RAISE);
    IshException error = assertThrows(IshException.class, () -> c.agentRun(request, handlers, null));
    assertEquals(Optional.of("host_callback_failed"), error.code);
    assertTrue(error.getMessage().contains("boom"), error.getMessage());
    assertEquals("boom", error.getCause().getMessage());
  }

  @Test
  void anAgentStreamIteratesEventsAndReturnsTheResult() {
    IshClient c = client();
    AgentHandlers handlers = handlers(List.of(), hostModel(new AtomicInteger(1)));
    try (AgentStream stream = c.agentStream(new AgentRunRequest().withUserPrompt("x"), handlers, null)) {
      List<StreamEvent> events = new ArrayList<>();
      stream.forEach(events::add);
      assertFalse(events.isEmpty());
      assertTrue(stream.next().isEmpty() && stream.next().isEmpty());
      assertEquals("done", stream.result().orElseThrow().getContent());
    }
  }

  @Test
  void anAgentStreamIteratesAsynchronouslyThroughAPublisher() throws Exception {
    IshClient c = client();
    AgentHandlers handlers = handlers(List.of(), hostModel(new AtomicInteger(1)));
    try (AgentStream stream = c.agentStream(new AgentRunRequest().withUserPrompt("x"), handlers, null)) {
      CompletableFuture<List<StreamEvent>> events = new CompletableFuture<>();
      List<StreamEvent> seen = new CopyOnWriteArrayList<>();
      stream.aiter().subscribe(new java.util.concurrent.Flow.Subscriber<>() {
        private java.util.concurrent.Flow.Subscription subscription;

        @Override
        public void onSubscribe(java.util.concurrent.Flow.Subscription given) {
          subscription = given;
          given.request(Long.MAX_VALUE);
        }

        @Override
        public void onNext(StreamEvent item) {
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
      assertEquals("done", stream.result().orElseThrow().getContent());
    }
  }

  @Test
  void aCancellationFiresOnceAndWakesItsWaiters() {
    Cancellation cancellation = new Cancellation();
    AtomicInteger unsubscribed = new AtomicInteger();
    Runnable stop = cancellation.onCancel(unsubscribed::incrementAndGet);
    stop.run();
    assertFalse(cancellation.wait(0.01));
    cancellation.cancel();
    cancellation.cancel();
    assertEquals(0, unsubscribed.get());
    assertTrue(cancellation.isCancelled());
    assertTrue(cancellation.wait(null));
    assertEquals("invalid_argument", assertThrows(IshException.class, () -> cancellation.wait(-1.0)).code.orElse(null));
    assertEquals("invalid_argument", assertThrows(IshException.class, () -> cancellation.wait(Double.NaN)).code.orElse(null));
  }

  @Test
  void cancellationIsOptionalAndHostErrorsUseCatalogueCodesAndTypes() {
    IshClient c = client();
    AgentHandlers handlers = handlers(List.of(), hostModel(new AtomicInteger(1)));
    assertEquals("done", c.agentRun(new AgentRunRequest().withUserPrompt("hi"), handlers).getContent());
    assertEquals("Ish", new IshException("msg").type());

    NativeCallException emptyEnvelope = assertInstanceOf(NativeCallException.class, assertThrows(IshException.class, () -> Json.readEnvelope(c.library().normalize(""))));
    assertEquals(Optional.of("envelope_malformed"), emptyEnvelope.code);
    assertEquals("NativeCall", emptyEnvelope.type());

    NativeCallException nulByte = assertInstanceOf(NativeCallException.class,
        assertThrows(IshException.class, () -> c.library().call("crypto.sha256", "{\"text\":\"a\0b\"}")));
    assertEquals(Optional.of("nul_byte"), nulByte.code);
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
    assertThrows(Exception.class, () -> run.get(30, TimeUnit.SECONDS).getContent().isEmpty());
  }

  @Test
  void nullErrorDetailsAndNonObjectDecodeAndNulPathAreHandledConsistently() throws Exception {
    ApprovalRequiredException err = new ApprovalRequiredException("msg", null);
    assertTrue(err.details.isEmpty());

    IshException decodeErr = assertThrows(IshException.class,
        () -> A2aEndpointRegisterResponse.decode(com.fasterxml.jackson.databind.node.NullNode.getInstance()));
    assertEquals(Optional.of("decode_failed"), decodeErr.code);

    IshException nulErr = assertThrows(IshException.class, () -> Kernel.load("bad\0path"));
    assertEquals(Optional.of("nul_byte"), nulErr.code);

    try (IshClient opened = IshClient.openAsync(new ClientOptions()).get(30, TimeUnit.SECONDS)) {
      opened.closeAsync().get(30, TimeUnit.SECONDS);
      assertTrue(opened.isClosed());
    }
  }

  @Test
  void aCancellationReadsTheTokenStateRustHolds() {
    Cancellation cancellation = new Cancellation();
    Cancellation other = new Cancellation();
    Native library = Kernel.load(null);
    assertFalse(cancellation.isCancelled());
    assertFalse(library.tokenIsCancelled(cancellation.tokenId()));
    // A cancel of Rust's own token (not through the SDK object) is what isCancelled reports.
    library.tokenCancel(cancellation.tokenId());
    assertTrue(cancellation.isCancelled());
    assertFalse(other.isCancelled());
    other.cancel();
    assertTrue(library.tokenIsCancelled(other.tokenId()));
  }

  @Test
  void aHandlersCancellationSeesItsCallsTokenAndItsOwnAndReleasesItsToken() {
    Native library = Kernel.load(null);
    long call = library.tokenCreate();
    long before = library.tokenLiveCount();
    Cancellation handler = new Cancellation(library, call, true);
    assertTrue(handler.blocking());
    assertFalse(handler.isCancelled());
    library.tokenCancel(call);
    assertTrue(handler.isCancelled());
    assertEquals(before + 1, library.tokenLiveCount());
    handler.release();
    assertEquals(before, library.tokenLiveCount());
    library.tokenRelease(call);
    Cancellation own = new Cancellation(library, 0, false);
    assertFalse(own.isCancelled());
    own.cancel();
    assertTrue(own.isCancelled());
    own.release();
  }

  @Test
  void aBlockingCallRefusesAnAsynchronousHandlerBeforeInvokingIt() throws Exception {
    AtomicInteger invoked = new AtomicInteger();
    ToolHandler registeredAsync = ToolHandler.asynchronous((name, arguments, cancel) -> {
      invoked.incrementAndGet();
      return CompletableFuture.completedFuture(arguments);
    });
    IshClient c = client();
    IshException error = assertThrows(IshException.class, () -> graph(c, registeredAsync, false));
    assertEquals(Optional.of("async_handler_in_sync_call"), error.code);
    assertEquals(0, invoked.get(), "the asynchronous handler was not invoked");
  }

  @Test
  void cancellingTheFutureOfAnAsyncCallCancelsTheRustOperation() throws Exception {
    assertTrue(futureCancelReachesTheHandler(new Cancellation()));
  }

  @Test
  void cancellingTheFutureOfAnAsyncCallThatGaveNoCancellationCancelsTheRustOperation() throws Exception {
    assertTrue(futureCancelReachesTheHandler(null));
  }

  private boolean futureCancelReachesTheHandler(Cancellation given) throws Exception {
    java.util.concurrent.CountDownLatch started = new java.util.concurrent.CountDownLatch(1);
    java.util.concurrent.atomic.AtomicBoolean saw = new java.util.concurrent.atomic.AtomicBoolean();
    ToolHandler waits = ToolHandler.blocking((name, arguments, cancel) -> {
      started.countDown();
      for (int i = 0; i < 1000 && !cancel.isCancelled(); i++) {
        Thread.sleep(5);
      }
      saw.set(cancel.isCancelled());
      return arguments;
    });
    IshClient c = client();
    CompletableFuture<?> future = graphAsync(c, waits, given);
    assertTrue(started.await(10, TimeUnit.SECONDS));
    assertTrue(future.cancel(true));
    for (int i = 0; i < 1000 && !saw.get(); i++) {
      Thread.sleep(5);
    }
    assertTrue(future.isCancelled());
    return saw.get();
  }

  private static WorkflowGraphRunRequest graphRequest() throws Exception {
    return WorkflowGraphRunRequest.decode(MAPPER.readTree("{\"workflow_id\":\"w\",\"initial_state\":{\"n\":0},\"graph\":{\"entry\":\"a\",\"max_steps\":5,"
        + "\"nodes\":[{\"id\":\"a\",\"kind\":\"step\",\"handler\":\"h\"}],\"edges\":{\"a\":[\"END\"]}}}"));
  }

  private static void graph(IshClient c, ToolHandler handler, boolean async) {
    JsonNode created = Json.readEnvelope(Kernel.load(null).call("persistence.create", "{\"mode\":\"Memory\"}"));
    DurableWorkflow workflow = DurableWorkflow.borrow(c, created.path("handle").asText(), new DurableWorkflowOptions());
    try {
      workflow.runGraph(request(), Map.of("h", handler), null, null);
    } finally {
      c.closeHandle(created.path("handle").asText());
    }
  }

  private static CompletableFuture<?> graphAsync(IshClient c, ToolHandler handler, Cancellation given) {
    JsonNode created = Json.readEnvelope(Kernel.load(null).call("persistence.create", "{\"mode\":\"Memory\"}"));
    DurableWorkflow workflow = DurableWorkflow.borrow(c, created.path("handle").asText(), new DurableWorkflowOptions());
    return workflow.runGraphAsync(request(), Map.of("h", handler), null, given);
  }

  private static WorkflowGraphRunRequest request() {
    try {
      return graphRequest();
    } catch (Exception error) {
      throw new IllegalStateException(error);
    }
  }

  @Test
  void aStreamClosesLocallyAndStillRaisesRustsErrorWhenRustsCloseFails() {
    IshClient c = client();
    long before = Kernel.load(null).tokenLiveCount();
    AgentStream stream = c.agentStream(new AgentRunRequest().withUserPrompt("x"), handlers(List.of(), hostModel(new AtomicInteger(1))), null);
    stream.forEach(event -> {});
    c.close();
    IshException error = assertThrows(IshException.class, stream::close);
    assertEquals(Optional.of("client_closed"), error.code);
    stream.close();
    assertEquals(before, Kernel.load(null).tokenLiveCount());
  }

  @Test
  void aSubscriptionCancelStopsTheRustStream() throws Exception {
    IshClient c = client();
    AgentStream stream = c.agentStream(new AgentRunRequest().withUserPrompt("x"), handlers(List.of(), hostModel(new AtomicInteger(1))), null);
    java.util.concurrent.atomic.AtomicReference<java.util.concurrent.Flow.Subscription> held = new java.util.concurrent.atomic.AtomicReference<>();
    stream.aiter().subscribe(new java.util.concurrent.Flow.Subscriber<StreamEvent>() {
      @Override public void onSubscribe(java.util.concurrent.Flow.Subscription subscription) { held.set(subscription); }
      @Override public void onNext(StreamEvent item) {}
      @Override public void onError(Throwable error) {}
      @Override public void onComplete() {}
    });
    held.get().cancel();
    Optional<String> code = Optional.empty();
    for (int i = 0; i < 400 && code.isEmpty(); i++) {
      try {
        stream.next();
        Thread.sleep(5);
      } catch (IshException closed) {
        code = closed.code;
      }
    }
    assertEquals(Optional.of("stream_closed"), code);
  }
}

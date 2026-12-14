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

  /** An agent request with only the prompt, the timeout and the tool-error policy set. */
  private static AgentRunRequest request(Optional<String> userPrompt, Optional<Double> timeout, Optional<AgentRunRequestToolErrors> toolErrors) {
    return new AgentRunRequest(
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // circuitBreakerThreshold, lifecycleObservers, model, reasoningEffort
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // tools, workflows, maxTurns, agentName
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // preset, sovereign, speculativeDraftModel, speculativeGate
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // subagents, maxDepth, passByReference, traceId
        Optional.empty(), // systemPrompt
        userPrompt, // userPrompt
        Optional.empty(), Optional.empty(), // history, approvedActions
        timeout, // timeout
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // maxCostUsd, costRateProvenance, promptCostPerMillionTokens, completionCostPerMillionTokens
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // cachedPromptCostPerMillionTokens, cacheWriteCostPerMillionTokens, maxTotalTokens, structuredOutputSchema
        Optional.empty(), Optional.empty(), // structuredOutputRetries, onBudgetExceeded
        toolErrors, // toolErrors
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // autoVirtualize, virtualizeThreshold, contextOffload, tombstoneObservations
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // tombstoneThreshold, contextCompaction, compactionTurnThreshold, enableCircuitBreaker
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // skipRustDeref, resolveSourceDataInRust, sanitizeLiteralArguments, maxUnfoldedCalls
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // knownSecrets, expectedArtifacts, artifactBarrier, maxArtifactRetries
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // initialSourceData, inheritedSourceData, workerId, guardrails
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // blobTableHandle, objectTableHandle, persistenceHandle, sessionId
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // hostPersistence, dataPolicyHandle, secretMaskerHandle, dataPlanePolicy
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // checkpointRunId, resumeCheckpoint, executionFingerprint, traceContext
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextWindowTokens, skillCatalogHandle, instructions, hostSubagents
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // registeredTools, delegation, contextHandle, contextKeys
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextStorageDir, contextDefaultKey, maxActiveSkills, maxSkillPromptItems
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // catalogFormat, streamHandle, contextTools, contextHostEntries
        Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // contextProjections, contextPrompt, skillPrompt, hostWarnings
        Map.of() // extra
    );
  }

  /** Agent handlers with only the host tools and the model handler set. */
  private static AgentHandlers handlers(List<HostTool> tools, ModelHandler model) {
    return new AgentHandlers(tools, List.of(), List.of(), Map.of(), Optional.empty(), Optional.empty(), Optional.of(model), Optional.empty(), Optional.empty(), Optional.empty());
  }

  private static Client client() {
    return Client.open(new ClientOptions());
  }

  @Test
  void anOperationReturnsItsTypedResponse() {
    Client c = client();
    CryptoSha256Response response = c.cryptoSha256(new CryptoSha256Request(Optional.of("abc"), Optional.empty(), Optional.empty(), Map.of()));
    assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", response.sha256());
  }

  @Test
  void aClosedClientFailsWithRustsError() {
    Client c = client();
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
    Client c = client();
    AgentRunRequest nan = request(Optional.empty(), Optional.of(Double.NaN), Optional.empty());
    IshException error = assertThrows(IshException.class, () -> c.agentRun(nan, new AgentHandlers(), null));
    assertEquals("invalid_argument", error.code);
    AgentRunRequest bad = request(Optional.empty(), Optional.empty(), Optional.of(new AgentRunRequestToolErrors("bogus")));
    error = assertThrows(IshException.class, () -> c.agentRun(bad, new AgentHandlers(), null));
    assertTrue(error.getMessage().contains("tool_errors must be"), error.getMessage());
  }

  @Test
  void aFacadeOwnsItsHandleAndCloseIsIdempotent() {
    Client c = client();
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
    Client c = client();
    CryptoSha256Request request = new CryptoSha256Request(Optional.of("abc"), Optional.empty(), Optional.empty(), Map.of());
    CryptoSha256Response blocking = c.cryptoSha256(request);
    CryptoSha256Response asynchronous = c.cryptoSha256Async(request).get(30, TimeUnit.SECONDS);
    assertEquals(blocking, asynchronous);
  }

  private static ModelHandler hostModel(AtomicInteger calls) {
    return ModelHandler.blocking((request, chunks, cancel) -> {
      int n = calls.getAndIncrement();
      boolean hasToolResult = request.messages().stream().flatMap(List::stream).anyMatch(m -> m.role().equals(Optional.of("tool")));
      if (n == 0 && !hasToolResult) {
        ToolCall call = new ToolCall(Optional.of("call_1"), Optional.of("echo"), Optional.of(MAPPER.readTree("{\"text\":\"hi\"}")), Map.of());
        return new ModelResponse(
            Optional.empty(), // content
            Optional.of(List.of(call)), // toolCalls
            Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // promptTokens, cachedPromptTokens, cacheWriteTokens, completionTokens
            Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // reasoningTokens, totalTokens, latencyMs, provider
            Optional.empty(), Optional.empty(), Optional.empty() // model, estimatedCostUsd, costRateProvenance
        );
      }
      return new ModelResponse(
          Optional.of("done"), // content
          Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // toolCalls, promptTokens, cachedPromptTokens, cacheWriteTokens
          Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // completionTokens, reasoningTokens, totalTokens, latencyMs
          Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty() // provider, model, estimatedCostUsd, costRateProvenance
      );
    });
  }

  private static HostTool echo(ToolHandler handler) {
    return new HostTool(new ToolDescriptor(
          Optional.of("echo"), // name
          Optional.empty(), // operation
          Optional.of("Echo"), // description
          Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // parameters, basePayload, argumentsField, requiresApproval
          Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // secretInputs, rawHandles, exposedToModel, readOnly
          Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // returnDirect, parallelSafe, mutates, staged
          Optional.empty(), Optional.empty(), Optional.empty(), Optional.empty(), // unfoldable, unfoldStrategy, requiresSkill, skillCatalogHandle
          Optional.empty(), Optional.empty(), Map.of() // resultTextField, entityType, extra
      ), handler);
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
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunResponse response = c.agentRun(request(Optional.of("say hi"), Optional.empty(), Optional.empty()), handlers, null);
    assertEquals("done", response.content());
    assertEquals(1L, response.toolCallsCount());
    assertEquals(1, seen.size());
  }

  @Test
  void anAsynchronousHandlerServesTheAsyncForm() throws Exception {
    Client c = client();
    ToolHandler tool = ToolHandler.asynchronous((name, arguments, cancel) -> CompletableFuture.completedFuture(MAPPER.getNodeFactory().textNode("async")));
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunResponse response = c.agentRunAsync(request(Optional.of("go"), Optional.empty(), Optional.empty()), handlers, null).get(60, TimeUnit.SECONDS);
    assertEquals("done", response.content());
  }

  @Test
  void aFailingHostToolReportsItsOwnMessage() {
    Client c = client();
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> {
      throw new IllegalStateException("boom");
    });
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    AgentRunRequest request = request(Optional.of("x"), Optional.empty(), Optional.of(AgentRunRequestToolErrors.RAISE));
    IshException error = assertThrows(IshException.class, () -> c.agentRun(request, handlers, null));
    assertEquals("host_callback_failed", error.code);
    assertTrue(error.getMessage().contains("boom"), error.getMessage());
    assertEquals("boom", error.getCause().getMessage());
  }

  @Test
  void anAgentStreamIteratesEventsAndReturnsTheResult() {
    Client c = client();
    AgentHandlers handlers = handlers(List.of(), hostModel(new AtomicInteger(1)));
    try (AgentStream stream = c.agentStream(request(Optional.of("x"), Optional.empty(), Optional.empty()), handlers, null)) {
      List<Map<String, JsonNode>> events = new ArrayList<>();
      stream.forEach(events::add);
      assertFalse(events.isEmpty());
      assertEquals("done", stream.result().orElseThrow().content());
    }
  }

  @Test
  void anAgentStreamIteratesAsynchronouslyThroughAPublisher() throws Exception {
    Client c = client();
    AgentHandlers handlers = handlers(List.of(), hostModel(new AtomicInteger(1)));
    try (AgentStream stream = c.agentStream(request(Optional.of("x"), Optional.empty(), Optional.empty()), handlers, null)) {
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
    AgentHandlers handlers = handlers(List.of(echo(tool)), hostModel(new AtomicInteger()));
    CompletableFuture<AgentRunResponse> run = c.agentRunAsync(request(Optional.of("x"), Optional.empty(), Optional.empty()), handlers, cancel);
    started.get(30, TimeUnit.SECONDS);
    cancel.cancel();
    stopped.get(30, TimeUnit.SECONDS);
    assertThrows(Exception.class, () -> run.get(30, TimeUnit.SECONDS).content().isEmpty());
  }
}

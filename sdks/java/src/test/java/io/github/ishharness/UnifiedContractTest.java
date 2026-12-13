package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.math.BigInteger;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** The Rust-owned contract for errors, host callback failures, streaming and cancellation (u-errors), as the Java SDK exposes it:
 * Rust's text and code verbatim, the typed error of the code with the host error as cause, one Rust pull stream, one cancel code. */
class UnifiedContractTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static JsonNode parameters() {
    ObjectNode schema = MAPPER.createObjectNode().put("type", "object");
    schema.putObject("properties").putObject("value").put("type", "string");
    return schema;
  }

  // One host tool and a scripted host model: call 1 asks for the tool, call 2 answers "done".
  private static IshClient.AgentRequest request(IshClient.CancellableToolHandler tool, AtomicInteger calls) {
    return new IshClient.AgentRequest("go").addTool(new IshClient.Tool("lookup").description("probe tool").parameters(parameters()).execute(tool)).modelProvider(JsonModels.json(model -> {
      ObjectNode response = MAPPER.createObjectNode();
      if (calls.getAndIncrement() == 0) response.putArray("tool_calls").addObject().put("id", "call_1").put("name", "lookup")
          .putObject("arguments").put("value", "x");
      else response.put("content", "done");
      return response;
    }));
  }

  // ------------------------------------------------------------------------------------------ errors (C1, C2)

  @Test
  void everyCatalogueTypeHasTheHostFacingConstructorAndItsFirstCode() {
    var details = MAPPER.createObjectNode().put("reason", "needs sign-off");
    var approval = new ApprovalRequiredException("needs sign-off", details);
    assertEquals("approval_required", approval.code());
    assertEquals("needs sign-off", approval.reason());
    var cause = new IllegalStateException("root");
    var budget = new BudgetExceededException("over", null, cause);
    assertEquals("budget_exceeded", budget.code());
    assertSame(cause, budget.getCause());
  }

  @Test
  void theFailureReportCarriesTypeMessageCodeAndDetails() throws Exception {
    JsonNode plain = MAPPER.readTree(IshJson.failureReport(new IllegalArgumentException("bad input")));
    assertEquals(MAPPER.readTree("{\"type\":\"IllegalArgumentException\",\"message\":\"bad input\"}"), plain);
    var typed = MAPPER.readTree(IshJson.failureReport(new ApprovalRequiredException("r", MAPPER.createObjectNode().put("reason", "r"))));
    assertEquals("ApprovalRequiredException", typed.path("type").asText());
    assertEquals("approval_required", typed.path("code").asText());
    assertEquals("r", typed.path("details").path("reason").asText());
  }

  @Test
  void aMissingBlobRaisesBlobNotFoundWithRustsText() {
    try (IshClient ops = new IshClient()) {
      String blob = ops.dataBlobCreate().handle();
      try {
        var error = assertThrows(BlobNotFoundException.class,
            () -> ops.invoke("data.blob.get", Map.of("handle", blob, "reference", "blob://missing")));
        assertEquals("blob_not_found", error.code());
        assertEquals(IshJson.parse(error.responseJson()).path("error").asText(), error.getMessage());
      } finally {
        ops.closeHandle(blob);
      }
    }
  }

  // --------------------------------------------------------------------------------- host callback failures (C4)

  @Test
  void aHostToolApprovalPausesTheRunWithRustsTextAndTheHostErrorAsCause() {
    try (IshClient ish = new IshClient()) {
      var thrown = new ApprovalRequiredException("needs sign-off", MAPPER.createObjectNode().put("reason", "needs sign-off"));
      var error = assertThrows(ApprovalRequiredException.class, () -> ish.run(request((arguments, token) -> {
        throw thrown;
      }, new AtomicInteger())));
      assertEquals("approval_required", error.code());
      assertEquals("Approval required: needs sign-off", error.getMessage());
      assertSame(thrown, error.getCause());
    }
  }

  @Test
  void raiseModeFailsWithHostCallbackFailedWhoseCauseIsTheHostError() {
    try (IshClient ish = new IshClient()) {
      var thrown = new IllegalStateException("conformance tool failure");
      var error = assertThrows(HostCallbackFailedException.class, () -> ish.run(request((arguments, token) -> {
        throw thrown;
      }, new AtomicInteger()).toolErrors("raise")));
      assertSame(thrown, error.getCause());
      assertEquals("tool", error.callbackKind());
      assertTrue(error.getMessage().contains("conformance tool failure"), error.getMessage());
    }
  }

  @Test
  void reportModeShowsTheModelRustsToolErrorText() {
    try (IshClient ish = new IshClient()) {
      List<JsonNode> seen = new ArrayList<>();
      AtomicInteger calls = new AtomicInteger();
      var request = new IshClient.AgentRequest("go").addTool(new IshClient.Tool("lookup").description("probe tool").parameters(parameters()).execute((arguments, token) -> {
        throw new IllegalStateException("conformance tool failure");
      })).modelProvider(JsonModels.json(model -> {
        seen.add(model);
        ObjectNode response = MAPPER.createObjectNode();
        if (calls.getAndIncrement() == 0) response.putArray("tool_calls").addObject().put("id", "c").put("name", "lookup").putObject("arguments");
        else response.put("content", "done");
        return response;
      }));
      assertEquals("done", ish.run(request).path("content").asText());
      assertTrue(seen.get(1).toString().contains("Error executing tool 'lookup': conformance tool failure"), seen.get(1).toString());
    }
  }

  // ------------------------------------------------------------------------------------------------ streaming (C5)

  @Test
  void theStreamIsLazyVerbatimAndEndsWithTheRunResult() throws Exception {
    try (IshClient ish = new IshClient()) {
      AtomicInteger calls = new AtomicInteger();
      List<String> types = new ArrayList<>();
      try (IshClient.AgentStream stream = ish.stream(request((arguments, token) -> "found", calls))) {
        Thread.sleep(100);
        assertEquals(0, calls.get(), "the run starts at the first pull");
        for (StreamEvent event : stream) types.add(event.eventType());
        assertEquals("done", stream.result().path("content").asText());
      }
      assertEquals(List.of("tool_start", "tool_end", "token", "done"), types);
    }
  }

  @Test
  void anEarlyStopClosesTheRustStreamAndRaisesNothing() {
    try (IshClient ish = new IshClient()) {
      AtomicBoolean finished = new AtomicBoolean();
      IshClient.AgentStream stream = ish.stream(request((arguments, token) -> {
        Thread.sleep(200);
        finished.set(true);
        return "slow";
      }, new AtomicInteger()));
      assertNotNull(stream.next());
      stream.close();
      assertFalse(stream.next());
      assertNull(stream.result(), "a stopped run has no result");
    }
  }

  @Test
  void aConsumerFailureClosesTheStreamAndIsTheCauseOfStreamHandlerFailed() {
    try (IshClient ish = new IshClient()) {
      var failure = new IllegalStateException("consumer broke");
      var error = assertThrows(StreamHandlerFailedException.class, () -> ish.streamTo(request((arguments, token) -> "found", new AtomicInteger()),
          event -> {
            throw failure;
          }));
      assertSame(failure, error.getCause());
      assertEquals("stream_handler_failed", error.code());
    }
  }

  // ---------------------------------------------------------------------------------------------- cancellation (C6)

  @Test
  void aPreCancelledTokenFailsWithStreamCancelled() {
    try (IshClient ish = new IshClient()) {
      var token = new IshClient.CancellationToken();
      token.cancel();
      var error = assertThrows(CancelledException.class, () -> ish.run(request((arguments, own) -> "found", new AtomicInteger()), token));
      assertEquals("stream_cancelled", error.code());
    }
  }

  @Test
  void aCancelReachesTheRunningHostToolAndUsesOneCode() throws Exception {
    try (IshClient ish = new IshClient()) {
      var token = new IshClient.CancellationToken();
      CountDownLatch started = new CountDownLatch(1);
      AtomicBoolean saw = new AtomicBoolean();
      Thread.ofVirtual().start(() -> {
        try {
          if (started.await(10, TimeUnit.SECONDS)) token.cancel();
        } catch (InterruptedException ignored) {
          Thread.currentThread().interrupt();
        }
      });
      var error = assertThrows(CancelledException.class, () -> ish.run(request((arguments, own) -> {
        started.countDown();
        try {
          for (int i = 0; i < 1000 && !own.isCancelled(); i++) Thread.sleep(10);
        } catch (InterruptedException interrupted) {
          // Rust abandoned the request: the kernel interrupts its thread
        }
        saw.set(own.isCancelled());
        return "late";
      }, new AtomicInteger()), token));
      assertEquals("stream_cancelled", error.code());
      assertTrue(saw.get(), "the tool saw its own cancellation");
    }
  }

  @Test
  void cancellingTheAsyncFutureStopsRustBeforeTheFutureCompletes() throws Exception {
    try (IshClient ish = new IshClient()) {
      CountDownLatch started = new CountDownLatch(1);
      AtomicBoolean toolEnded = new AtomicBoolean();
      CompletableFuture<JsonNode> future = ish.runAsync(request((arguments, own) -> {
        started.countDown();
        try {
          Thread.sleep(10_000);
        } catch (InterruptedException interrupted) {
          // interrupted when Rust abandons the request
        }
        toolEnded.set(true);
        return "late";
      }, new AtomicInteger()));
      assertTrue(started.await(10, TimeUnit.SECONDS));
      assertTrue(future.cancel(true));
      assertTrue(future.isDone(), "cancel returns after Rust stopped");
      var error = assertThrows(ExecutionException.class, future::get);
      assertInstanceOf(CancelledException.class, error.getCause());
      assertEquals("stream_cancelled", ((IshException) error.getCause()).code());
    }
  }

  // ------------------------------------------------------------------------------------------- event bus wait (C7)

  @Test
  void aWaitingPollEndsWithStreamCancelledWhenItsCancellationFires() throws Exception {
    try (IshClient ops = new IshClient()) {
      String bus = ops.eventsCreate().handle();
      try {
        String subscription = ops.eventsSubscribe(EventsSubscribeRequest.builder().handle(bus).build()).subscription();
        Cancellation cancellation = new Cancellation();
        Thread.ofVirtual().start(() -> {
          try {
            Thread.sleep(100);
          } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
          }
          cancellation.cancel();
        });
        long start = System.nanoTime();
        var error = assertThrows(CancelledException.class,
            () -> ops.eventsPoll(EventsPollRequest.builder().subscription(subscription).waitMs(10_000L).build(), cancellation));
        assertEquals("stream_cancelled", error.code());
        assertTrue(System.nanoTime() - start < TimeUnit.SECONDS.toNanos(5), "the wait ended at the cancellation");
      } finally {
        ops.closeHandle(bus);
      }
    }
  }

  // --------------------------------------------------------------------------------------------- JSON numbers (C8)

  @Test
  void bigIntegersSurviveAndNonFiniteNumbersAreRejectedByRust() {
    try (IshClient ops = new IshClient()) {
      String bus = ops.eventsCreate().handle();
      try {
        String subscription = ops.eventsSubscribe(EventsSubscribeRequest.builder().handle(bus).build()).subscription();
        ops.eventsPublish(EventsPublishRequest.builder().handle(bus).topic("n")
            .payload(MAPPER.createObjectNode().put("n", new BigInteger("9007199254740993"))).build());
        String message = ops.eventsPoll(EventsPollRequest.builder().subscription(subscription).build()).messages().get(0);
        assertTrue(message.contains("9007199254740993"), message);
        var error = assertThrows(InvalidArgumentException.class,
            () -> ops.eventsPublish(EventsPublishRequest.builder().handle(bus).topic("n").payload(Map.of("n", Double.POSITIVE_INFINITY)).build()));
        assertEquals("payload contains a non-finite number (NaN or Infinity)", error.getMessage());
      } finally {
        ops.closeHandle(bus);
      }
    }
  }
}

package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpServer;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.*;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Flow;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;

/**
 * How a stream ends when its run fails or is cancelled, the same in every SDK: the loop ends with no error after the events, and {@code result()}
 * reports the run's own outcome (its failure with its code and message, or the response with stop reason cancelled). A session turn that fails ends
 * its prompt stream and the session's event stream with turn_end (stop reason error, the failure's message).
 */
class StreamOutcomeTest {
  private static final ObjectMapper JSON = new ObjectMapper();
  private static HttpServer server;
  private static Map<String, Object> failingModelConfig;

  /** A loopback model server that refuses every request (HTTP 400): a session turn fails. */
  @BeforeAll
  static void startFailingModel() throws IOException {
    server = HttpServer.create(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0);
    server.createContext("/", exchange -> {
      exchange.getRequestBody().readAllBytes();
      byte[] body = "{\"error\":{\"message\":\"the provider is down\",\"type\":\"invalid_request_error\"}}".getBytes(StandardCharsets.UTF_8);
      exchange.getResponseHeaders().add("Content-Type", "application/json");
      exchange.sendResponseHeaders(400, body.length);
      exchange.getResponseBody().write(body);
      exchange.close();
    });
    server.start();
    failingModelConfig = new LinkedHashMap<>();
    failingModelConfig.put("provider", "openai_chat");
    failingModelConfig.put("name", "fixture");
    failingModelConfig.put("base_url", "http://127.0.0.1:" + server.getAddress().getPort() + "/v1");
    failingModelConfig.put("api_key", "fixture");
    failingModelConfig.put("retry_attempts", 0);
  }

  @AfterAll
  static void stopFailingModel() {
    server.stop(0);
  }

  private static Agent failingAgent() {
    return new Agent().withModelHandler((request, sink) -> {
      throw new IllegalStateException("the model is down");
    });
  }

  /** The result of a stream whose run failed: the run's own failure, with its code and message. */
  private static void assertRunFailure(AgentStream stream, String message) {
    IshError error = assertThrows(IshError.class, stream::result);
    assertEquals("model_failure", error.getCode());
    assertTrue(error.getMessage().contains(message), error.getMessage());
  }

  @Test
  void aFailedStreamedRunEndsTheLoopAndItsResultReportsTheFailure() {
    try (AgentStream stream = failingAgent().stream("x")) {
      List<StreamEvent> events = new ArrayList<>();
      for (StreamEvent event : stream) {
        events.add(event);
      }
      assertEquals(List.of(), events);
      assertRunFailure(stream, "the model is down");
    }
  }

  @Test
  void aFailedStreamedRunEndsTheAsyncLoopAndItsResultReportsTheFailure() throws Exception {
    try (AgentStream stream = failingAgent().streamAsync("x").get(30, TimeUnit.SECONDS)) {
      List<StreamEvent> events = new ArrayList<>();
      CompletableFuture<Throwable> ended = new CompletableFuture<>();
      stream.aiter().subscribe(new Flow.Subscriber<StreamEvent>() {
        @Override
        public void onSubscribe(Flow.Subscription subscription) {
          subscription.request(Long.MAX_VALUE);
        }

        @Override
        public void onNext(StreamEvent item) {
          events.add(item);
        }

        @Override
        public void onError(Throwable error) {
          ended.complete(error);
        }

        @Override
        public void onComplete() {
          ended.complete(null);
        }
      });
      assertEquals(null, ended.get(30, TimeUnit.SECONDS), "the async loop over a failed run");
      assertEquals(List.of(), events);
      assertRunFailure(stream, "the model is down");
    }
  }

  /** A subscriber that records what it is told, asking for `demands` in turn. */
  private static final class Recording implements Flow.Subscriber<StreamEvent> {
    final List<StreamEvent> events = new ArrayList<>();
    final CompletableFuture<Throwable> ended = new CompletableFuture<>();
    private final long[] demands;
    private final Runnable onEvent;
    Flow.Subscription subscription;

    Recording(Runnable onEvent, long... demands) {
      this.onEvent = onEvent;
      this.demands = demands;
    }

    @Override
    public void onSubscribe(Flow.Subscription subscription) {
      this.subscription = subscription;
      for (long n : demands) {
        subscription.request(n);
      }
    }

    @Override
    public void onNext(StreamEvent item) {
      events.add(item);
      onEvent.run();
    }

    @Override
    public void onError(Throwable error) {
      ended.complete(error);
    }

    @Override
    public void onComplete() {
      ended.complete(null);
    }
  }

  private static Agent answeringAgent() {
    return new Agent().withModelHandler((request, sink) -> new ModelResponse().withContent("done"));
  }

  private static Throwable told(AgentStream stream, long... demands) throws Exception {
    Recording recording = new Recording(() -> {}, demands);
    stream.aiter().subscribe(recording);
    return recording.ended.get(30, TimeUnit.SECONDS);
  }

  @Test
  void demandBeyondTheLargestCountStaysTheLargestCount() throws Exception {
    try (AgentStream stream = answeringAgent().stream("x")) {
      assertEquals(null, told(stream, Long.MAX_VALUE, Long.MAX_VALUE));
    }
  }

  @Test
  void demandThatIsNotPositiveIsRefusedByRust() throws Exception {
    for (long[] demands : new long[][] {{0}, {-5}, {1, -5}}) {
      try (AgentStream stream = answeringAgent().stream("x")) {
        Throwable error = told(stream, demands);
        assertTrue(error instanceof IshError, String.valueOf(error));
        assertEquals("invalid_argument", ((IshError) error).getCode());
      }
    }
  }

  @Test
  void closingTheStreamInsideOnNextStillEndsTheSubscriber() throws Exception {
    try (AgentStream stream = answeringAgent().stream("x")) {
      Recording recording = new Recording(stream::close, Long.MAX_VALUE);
      stream.aiter().subscribe(recording);
      assertEquals(null, recording.ended.get(30, TimeUnit.SECONDS));
      assertEquals(1, recording.events.size());
    }
  }

  @Test
  void aClosedStreamAnswersItsPullsAndSubscribersWithoutThrowing() throws Exception {
    AgentStream stream = answeringAgent().stream("x");
    stream.close();
    CompletableFuture<?> pulled = stream.nextAsync();
    pulled.handle((event, error) -> null).get(30, TimeUnit.SECONDS);
    Recording recording = new Recording(() -> {}, 1);
    stream.aiter().subscribe(recording);
    recording.ended.handle((end, error) -> null).get(30, TimeUnit.SECONDS);
  }

  @Test
  void aCancelledStreamedRunEndsTheLoopAndItsResultIsCancelled() {
    Cancellation cancellation = new Cancellation();
    Agent agent = new Agent().withModelHandler((request, sink) -> {
      cancellation.cancel();
      return new ModelResponse().withContent("done");
    });
    try (AgentStream stream = agent.stream("x", new AgentRunRequest().withCancellation(cancellation))) {
      for (StreamEvent event : stream) {
        assertNotNull(event);
      }
      assertEquals(StopReason.CANCELLED, stream.result().getStopReason());
    }
  }

  @Test
  void aFailedSessionTurnEndsItsStreamsWithTurnEndAndItsResultReportsTheFailure() {
    try (AgentSession session = new Agent().withModelConfig(failingModelConfig).startSession()) {
      try (AgentStream turn = session.prompt("x")) {
        StreamEvent last = null;
        for (StreamEvent event : turn) {
          last = event;
        }
        assertNotNull(last);
        assertEquals("turn_end", last.getEventType());
        JsonNode data = JSON.valueToTree(last.getData());
        assertEquals("error", data.path("stop_reason").asText());
        assertTrue(data.path("message").asText().contains("the provider is down"), data.toString());
        assertRunFailure(turn, "the provider is down");
      }
      try (SessionEventStream log = session.events()) {
        CoreEvent ended = null;
        for (CoreEvent event : log) {
          if (CoreEventKind.TURN_END.equals(event.getKind())) {
            ended = event;
            break;
          }
        }
        assertNotNull(ended, "turn_end in the session's event stream");
        assertEquals("error", ended.getPayload().path("stop_reason").asText());
        assertTrue(ended.getPayload().path("message").asText().contains("the provider is down"), ended.getPayload().toString());
      }
    }
  }
}

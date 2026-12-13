package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.ByteArrayOutputStream;
import java.net.Socket;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** The generated AgentHttpServer is a handle over the Rust HTTP server (ish_ffi_http_server_open): Rust binds, reads, admits, routes,
 * frames and cancels; the tests drive the real socket (port 0) and assert what an HTTP client sees and what the adapter callbacks
 * observe. */
class PortAgentHttpServerTest {
  private static final JsonNodeFactory NODES = JsonNodeFactory.instance;

  private static ObjectNode object() {
    return NODES.objectNode();
  }

  private static HttpResponse<String> send(HttpRequest request) throws Exception {
    return HttpClient.newHttpClient().send(request, HttpResponse.BodyHandlers.ofString());
  }

  /** Sends request over a raw socket and reads the response until the server closes the connection. */
  private static String raw(int port, String request) throws Exception {
    try (var socket = new Socket("127.0.0.1", port)) {
      socket.setSoTimeout(5_000);
      socket.getOutputStream().write(request.getBytes(StandardCharsets.ISO_8859_1));
      var bytes = new ByteArrayOutputStream();
      byte[] buffer = new byte[1024];
      try {
        int count;
        while ((count = socket.getInputStream().read(buffer)) >= 0) bytes.write(buffer, 0, count);
      } catch (java.net.SocketException resetAfterResponse) {
        // the server may reset the socket after the response
      }
      return bytes.toString(StandardCharsets.UTF_8);
    }
  }

  private interface ServerBody {
    void run(AgentHttpServer server, URI base) throws Exception;
  }

  /** Opens and starts a server with options, runs body and stops the server. */
  private static void serve(HttpAgentAdapter adapter, HttpServerOptions options, ServerBody body) throws Exception {
    try (var ish = new IshClient()) {
      var server = new AgentHttpServer(ish, adapter, options);
      try {
        HttpServerStartResponse started = server.start();
        body.run(server, URI.create("http://127.0.0.1:" + started.port()));
      } finally {
        server.stop();
      }
    }
  }

  private static HttpServerOptions.Builder port0() {
    return HttpServerOptions.builder().port(0L);
  }

  /** Collects the adapter's callbacks by name. */
  private static final class Adapter {
    private HttpAgentAdapter.RunCallback run;
    private HttpAgentAdapter.StreamCallback stream;
    private HttpAgentAdapter.EventsCallback events;
    private HttpAgentAdapter.LookupApprovalCallback lookupApproval;
    private HttpAgentAdapter.ResumeCallback resume;
    private HttpAgentAdapter.ApprovalRequiredCallback onApprovalRequired;

    Adapter run(HttpAgentAdapter.RunCallback value) {
      run = value;
      return this;
    }

    Adapter stream(HttpAgentAdapter.StreamCallback value) {
      stream = value;
      return this;
    }

    Adapter events(HttpAgentAdapter.EventsCallback value) {
      events = value;
      return this;
    }

    Adapter lookupApproval(HttpAgentAdapter.LookupApprovalCallback value) {
      lookupApproval = value;
      return this;
    }

    Adapter resume(HttpAgentAdapter.ResumeCallback value) {
      resume = value;
      return this;
    }

    Adapter onApprovalRequired(HttpAgentAdapter.ApprovalRequiredCallback value) {
      onApprovalRequired = value;
      return this;
    }

    HttpAgentAdapter build() {
      return new HttpAgentAdapter(run, stream, events, lookupApproval, resume, onApprovalRequired, null, null, null, null, null, null);
    }
  }

  private static Adapter echo() {
    return new Adapter().run((prompt, cancellation) -> object().put("content", "received:" + prompt));
  }

  @Test
  void theSettingsCarryRustsDefaultsAndNothingListensBeforeStart() throws Exception {
    try (var ish = new IshClient()) {
      var server = new AgentHttpServer(ish, echo().build(), null);
      assertEquals("127.0.0.1", server.settings().host());
      assertEquals(8000L, server.settings().port());
      assertEquals(1_048_576L, server.settings().maxBodyBytes());
      assertFalse(server.address().listening());
      assertFalse(server.handle().isEmpty());
      assertEquals(server.handle(), server.settings().handle());
      assertTrue(server.stop().stopped());
      assertTrue(server.stop().stopped(), "stopping again is a no-op");
    }
  }

  @Test
  void startBindsAFreePortAndStopEndsTheListener() throws Exception {
    try (var ish = new IshClient()) {
      var server = new AgentHttpServer(ish, echo().build(), port0().build());
      HttpServerStartResponse started = server.start();
      assertTrue(started.listening());
      assertEquals("127.0.0.1", started.host());
      assertTrue(started.port() > 0);
      assertEquals(started.port(), server.address().port());
      assertTrue(server.address().listening());
      assertTrue(server.stop().stopped());
      assertThrows(java.io.IOException.class, () -> raw(started.port().intValue(), "GET /health HTTP/1.1\r\nHost: x\r\n\r\n"));
    }
  }

  @Test
  void runWithoutAHandlerIsRefusedByRust() throws Exception {
    try (var ish = new IshClient()) {
      assertThrows(IshException.class, () -> new AgentHttpServer(ish, new Adapter().build(), null));
    }
  }

  @Test
  void agentHttpServerUsesSharedRustRouteAndSecurityPolicy() throws Exception {
    serve(echo().build(), port0().authToken("server-secret").build(), (server, base) -> {
      assertEquals(401, send(HttpRequest.newBuilder(base.resolve("/health")).GET().build()).statusCode());
      var health = send(HttpRequest.newBuilder(base.resolve("/health")).header("Authorization", "Bearer server-secret").GET().build());
      assertEquals(200, health.statusCode());
      assertEquals("{\"status\":\"ok\"}", health.body());
      var run = send(HttpRequest.newBuilder(base.resolve("/run")).header("Content-Type", "application/json")
          .header("Authorization", "Bearer server-secret").POST(HttpRequest.BodyPublishers.ofString("{\"prompt\":\"hello\"}")).build());
      assertEquals(200, run.statusCode());
      assertEquals("{\"content\":\"received:hello\"}", run.body());
      var wrong = send(HttpRequest.newBuilder(base.resolve("/run")).header("Authorization", "Bearer nope")
          .POST(HttpRequest.BodyPublishers.ofString("{\"prompt\":\"hello\"}")).build());
      assertEquals(401, wrong.statusCode());
      assertEquals(404, send(HttpRequest.newBuilder(base.resolve("/nowhere")).header("Authorization", "Bearer server-secret").GET().build()).statusCode());
    });
  }

  @Test
  void agentHttpServerPropagatesRustWebhookValidationFailure() throws Exception {
    var adapter = new Adapter().run((prompt, cancellation) -> {
      throw new ApprovalRequiredException("Approval required: " + "approval required", JsonNodeFactory.instance.objectNode().put("snapshot_id", "snap-1").put("reason", "approval required").set("action", object().put("name", "protected_tool")));
    }).build();
    serve(adapter, port0().webhookUrl("   ").webhookTimeoutSeconds(1.0).build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/run?prompt=test")).POST(HttpRequest.BodyPublishers.noBody()).build());
      assertEquals(500, response.statusCode());
      assertTrue(response.body().contains("server.notify_webhook URL is invalid"), response.body());
    });
  }

  @Test
  void approvalRequiredIs202WithResumeUrlNotifiesTheHostHookAndRoutesLookupAndResume() throws Exception {
    var action = object().put("name", "protected_tool");
    var notified = new AtomicReference<ApprovalRequiredException>();
    var resumed = new AtomicReference<String>();
    var adapter = new Adapter()
        .run((prompt, cancellation) -> {
          throw new ApprovalRequiredException("Approval required: " + "needs a human", JsonNodeFactory.instance.objectNode().put("snapshot_id", "snap-7").put("reason", "needs a human").set("action", action));
        })
        .lookupApproval((snapshot, cancellation) -> object().put("snapshot", snapshot).put("status", "pending"))
        .resume((snapshot, approved, feedback, cancellation) -> {
          resumed.set(snapshot + ":" + approved + ":" + feedback);
          return object().put("content", "resumed");
        })
        .onApprovalRequired((approval, cancellation) -> { notified.set(approval); return null; })
        .build();
    serve(adapter, port0().publicBaseUrl("https://agents.example.com").build(), (server, base) -> {
      var pending = send(HttpRequest.newBuilder(base.resolve("/run?prompt=go")).POST(HttpRequest.BodyPublishers.noBody()).build());
      assertEquals(202, pending.statusCode(), pending.body());
      assertTrue(pending.body().contains("\"snapshot_id\":\"snap-7\""), pending.body());
      assertTrue(pending.body().contains("https://agents.example.com/v1/approvals/snap-7"), pending.body());
      for (int attempt = 0; attempt < 500 && notified.get() == null; attempt++) Thread.sleep(10);
      assertNotNull(notified.get());
      assertEquals("snap-7", notified.get().snapshotId());
      assertEquals("needs a human", notified.get().reason());
      assertEquals("protected_tool", notified.get().action().path("name").asText());
      var lookup = send(HttpRequest.newBuilder(base.resolve("/v1/approvals/snap-7")).GET().build());
      assertEquals(200, lookup.statusCode(), lookup.body());
      assertTrue(lookup.body().contains("\"status\":\"pending\""), lookup.body());
      var resume = send(HttpRequest.newBuilder(base.resolve("/v1/approvals/snap-7"))
          .POST(HttpRequest.BodyPublishers.ofString("{\"approved\":true,\"feedback\":\"fine\"}")).build());
      assertEquals(200, resume.statusCode(), resume.body());
      assertTrue(resume.body().contains("resumed"), resume.body());
      assertEquals("snap-7:true:\"fine\"", resumed.get());
    });
  }

  @Test
  void anApprovalResultWithoutASnapshotIdIsA500() throws Exception {
    var adapter = new Adapter()
        .run((prompt, cancellation) -> Map.of("approval_required", Map.of("reason", "needs review", "action", Map.of("tool", "t"))))
        .build();
    serve(adapter, port0().build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/run?prompt=x")).POST(HttpRequest.BodyPublishers.noBody()).build());
      assertEquals(500, response.statusCode());
      assertEquals("{\"error\":\"approval request is missing snapshot_id\"}", response.body());
    });
  }

  @Test
  void agentHttpServerWritesSharedErrorFramesWhenStreamingCallbackFails() throws Exception {
    var closed = new AtomicBoolean();
    var adapter = echo().stream((prompt, cancellation) -> (Iterable<Object>) () -> new Closing(closed) {
      int index;

      @Override
      public boolean hasNext() {
        if (index > 0) throw new IllegalStateException("stream callback failed");
        return true;
      }

      @Override
      public Object next() {
        index++;
        return object().put("type", "delta").put("text", "first");
      }
    }).build();
    serve(adapter, port0().build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/stream?prompt=test")).header("Accept", "text/event-stream").GET().build());
      assertEquals(200, response.statusCode());
      assertEquals("data: {\"text\":\"first\",\"type\":\"delta\"}\n\nevent: error\ndata: {\"error\":\"stream callback failed\"}\n\n", response.body());
      for (int attempt = 0; attempt < 500 && !closed.get(); attempt++) Thread.sleep(10);
      assertTrue(closed.get(), "the producer is closed once the stream ended");
    });
  }

  /** An iterator that records its close. */
  private abstract static class Closing implements Iterator<Object>, AutoCloseable {
    private final AtomicBoolean closed;

    Closing(AtomicBoolean closed) {
      this.closed = closed;
    }

    @Override
    public void close() {
      closed.set(true);
    }
  }

  @Test
  void streamEventsReachTheClientInOrderAsNdjson() throws Exception {
    var adapter = echo().stream((prompt, cancellation) -> List.of(Map.of("n", 0), Map.of("n", 1), Map.of("n", 2))).build();
    serve(adapter, port0().build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/stream?prompt=x&format=ndjson")).GET().build());
      assertEquals(200, response.statusCode());
      assertEquals(List.of("{\"n\":0}", "{\"n\":1}", "{\"n\":2}"), response.body().lines().filter(line -> !line.isBlank()).toList());
    });
  }

  @Test
  void eventsReceiveTheTopicAndReachTheClient() throws Exception {
    var topic = new AtomicReference<String>();
    var adapter = echo().events((name, cancellation) -> {
      topic.set(name);
      return List.of(Map.of("topic", name));
    }).build();
    serve(adapter, port0().build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/events?topic=agent%2Fdone")).GET().build());
      assertEquals(200, response.statusCode());
      assertEquals("agent/done", topic.get());
      assertTrue(response.body().contains("agent/done"), response.body());
    });
  }

  private static void assertCancelledAfterDisconnect(String path, boolean events) throws Exception {
    var cancellation = new AtomicReference<IshClient.CancellationToken>();
    var producing = new CountDownLatch(1);
    HttpAgentAdapter.StreamCallback source = (name, token) -> {
      cancellation.set(token);
      return (Iterable<Object>) () -> new Iterator<Object>() {
        @Override
        public boolean hasNext() {
          return !token.isCancelled();
        }

        @Override
        public Object next() {
          producing.countDown();
          try {
            Thread.sleep(200); // the client leaves while Rust waits for this pull
          } catch (InterruptedException cancelled) {
            Thread.currentThread().interrupt();
          }
          return Map.of("text", "x".repeat(1024));
        }
      };
    };
    var builder = echo();
    if (events) builder.events(source::stream);
    else builder.stream(source);
    serve(builder.build(), port0().build(), (server, base) -> {
      try (var socket = new Socket("127.0.0.1", base.getPort())) {
        socket.getOutputStream().write(("GET " + path + " HTTP/1.1\r\nHost: x\r\nAccept: text/event-stream\r\n\r\n").getBytes(StandardCharsets.US_ASCII));
        String head = new String(socket.getInputStream().readNBytes(15), StandardCharsets.US_ASCII);
        assertEquals("HTTP/1.1 200 OK", head);
        socket.getInputStream().readNBytes(1024);
      }
      assertTrue(producing.await(5, TimeUnit.SECONDS));
      for (int attempt = 0; attempt < 500 && !cancellation.get().isCancelled(); attempt++) Thread.sleep(10);
      assertTrue(cancellation.get().isCancelled(), "the callback should observe the client disconnect");
    });
  }

  @Test
  void agentHttpServerSignalsStreamingCallbackAfterClientDisconnect() throws Exception {
    assertCancelledAfterDisconnect("/stream?prompt=disconnect", false);
  }

  @Test
  void agentHttpServerSignalsEventCallbackAfterClientDisconnect() throws Exception {
    assertCancelledAfterDisconnect("/events?topic=watch", true);
  }

  @Test
  void aClientThatLeavesCancelsTheRunningRunHandler() throws Exception {
    var started = new CountDownLatch(1);
    var cancelled = new CountDownLatch(1);
    var adapter = new Adapter().run((prompt, cancellation) -> {
      started.countDown();
      try {
        new CountDownLatch(1).await();
      } catch (InterruptedException interrupted) {
        if (cancellation.isCancelled()) cancelled.countDown();
        throw interrupted;
      }
      return null;
    }).build();
    serve(adapter, port0().build(), (server, base) -> {
      try (var socket = new Socket("127.0.0.1", base.getPort())) {
        socket.getOutputStream().write("POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 17\r\n\r\n{\"prompt\":\"slow\"}".getBytes(StandardCharsets.US_ASCII));
        assertTrue(started.await(5, TimeUnit.SECONDS));
      }
      assertTrue(cancelled.await(5, TimeUnit.SECONDS), "the run handler's token is cancelled and its thread interrupted");
    });
  }

  @Test
  void theHandlerTimeoutCancelsTheRunAndIsRusts504() throws Exception {
    var cancelled = new CountDownLatch(1);
    var adapter = new Adapter().run((prompt, cancellation) -> {
      try {
        new CountDownLatch(1).await();
      } catch (InterruptedException interrupted) {
        if (cancellation.isCancelled()) cancelled.countDown();
        throw interrupted;
      }
      return null;
    }).build();
    serve(adapter, port0().handlerTimeoutMs(200L).build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/run?prompt=x")).POST(HttpRequest.BodyPublishers.noBody()).build());
      assertEquals(504, response.statusCode());
      assertEquals("{\"error\":\"Request handler timed out\"}", response.body());
      assertTrue(cancelled.await(5, TimeUnit.SECONDS));
    });
  }

  @Test
  void theDefaultHandlerDeadlineCancelsTheRunToken() throws Exception {
    var adapter = new Adapter().run((prompt, cancellation) -> {
      for (int attempt = 0; attempt < 500 && !cancellation.isCancelled(); attempt++) Thread.sleep(10);
      throw new IllegalStateException(cancellation.isCancelled() ? "cancelled" : "not cancelled");
    }).build();
    serve(adapter, port0().requestTimeoutSeconds(0.2).build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/run?prompt=x")).POST(HttpRequest.BodyPublishers.noBody()).build());
      assertEquals(500, response.statusCode());
      assertEquals("{\"error\":\"context deadline exceeded\"}", response.body());
    });
  }

  @Test
  void agentHttpServerTimesOutIncompleteRequestBodies() throws Exception {
    serve(echo().build(), port0().requestTimeoutSeconds(0.2).build(), (server, base) -> {
      String response = raw(base.getPort(), "POST /run HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n"
          + "Content-Length: 20\r\nConnection: close\r\n\r\n{}");
      assertTrue(response.startsWith("HTTP/1.1 408"), response);
      assertTrue(response.contains("\"error\":\"Request timed out\""), response);
    });
  }

  @Test
  void agentHttpServerRefusesABodyOverTheLimitBeforeRunningTheAgent() throws Exception {
    var calls = new AtomicInteger();
    var adapter = new Adapter().run((prompt, cancellation) -> {
      calls.incrementAndGet();
      return object();
    }).build();
    serve(adapter, port0().maxBodyBytes(16L).build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/run"))
          .POST(HttpRequest.BodyPublishers.ofString("{\"prompt\":\"much longer than sixteen bytes\"}")).build());
      assertEquals(413, response.statusCode());
      assertEquals("{\"error\":\"Request body too large\"}", response.body());
      assertEquals(0, calls.get());
      var within = send(HttpRequest.newBuilder(base.resolve("/run")).POST(HttpRequest.BodyPublishers.ofString("{}")).build());
      assertEquals(200, within.statusCode());
      assertEquals(1, calls.get());
    });
  }

  @Test
  void agentHttpServerUsesRustPolicyForTransferFraming() throws Exception {
    serve(echo().build(), port0().build(), (server, base) -> {
      String body = "{\"prompt\":\"chunked body\"}";
      String chunk = Integer.toHexString(body.getBytes(StandardCharsets.UTF_8).length);
      String chunked = raw(base.getPort(), "POST /run HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
          + chunk + "\r\n" + body + "\r\n0\r\n\r\n");
      assertTrue(chunked.startsWith("HTTP/1.1 200"), chunked);
      assertTrue(chunked.contains("received:chunked body"), chunked);
      String conflicting = raw(base.getPort(), "POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nTransfer-Encoding: chunked\r\n"
          + "Connection: close\r\n\r\n0\r\n\r\n");
      assertTrue(conflicting.startsWith("HTTP/1.1 400"), conflicting);
    });
  }

  @Test
  void aHandlerTheAdapterDoesNotProvideIsAnsweredWith501ByRust() throws Exception {
    serve(echo().build(), port0().build(), (server, base) -> {
      for (String path : List.of("/stream?prompt=x", "/v1/approvals/s")) {
        var response = send(HttpRequest.newBuilder(base.resolve(path)).GET().build());
        assertEquals(501, response.statusCode(), path + " " + response.body());
      }
      // Without events, GET /events is Rust's empty event stream: the 200 head only.
      String events = raw(base.getPort(), "GET /events?topic=t HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
      assertEquals("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n", events);
    });
  }

  @Test
  void aBodyThatIsNotUtf8IsRustsBadRequest() throws Exception {
    var calls = new AtomicInteger();
    var adapter = new Adapter().run((prompt, cancellation) -> {
      calls.incrementAndGet();
      return object();
    }).build();
    serve(adapter, port0().build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/run"))
          .POST(HttpRequest.BodyPublishers.ofByteArray(new byte[] {'{', (byte) 0xFF, (byte) 0xFE, '}'})).build());
      assertEquals(400, response.statusCode(), response.body());
      assertEquals("{\"error\":\"Request body is not valid UTF-8\"}", response.body());
      assertEquals(0, calls.get());
    });
  }

  @Test
  void aFailingRunHandlerIsA500FromRust() throws Exception {
    var adapter = new Adapter().run((prompt, cancellation) -> {
      throw new IllegalStateException("model unavailable");
    }).build();
    serve(adapter, port0().build(), (server, base) -> {
      var response = send(HttpRequest.newBuilder(base.resolve("/run?prompt=x")).POST(HttpRequest.BodyPublishers.noBody()).build());
      assertEquals(500, response.statusCode());
      assertEquals("{\"error\":\"model unavailable\"}", response.body());
    });
  }
}

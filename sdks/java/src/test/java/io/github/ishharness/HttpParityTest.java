package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.net.Socket;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.List;
import org.junit.jupiter.api.Test;

/** The agent HTTP server behaviours Rust owns for every SDK: admission from the request head before any body byte is read, the
 * default handler deadline, the events keepalive and a resumed run that needs approval again. */
class HttpParityTest {
  /** The status line answered to a request head alone (the body is never sent), and the milliseconds it took. */
  private static String[] head(int port, String head) throws Exception {
    try (var socket = new Socket("127.0.0.1", port)) {
      socket.setSoTimeout(3_000);
      long start = System.nanoTime();
      socket.getOutputStream().write(head.getBytes(StandardCharsets.US_ASCII));
      socket.getOutputStream().flush();
      String status = new BufferedReader(new InputStreamReader(socket.getInputStream(), StandardCharsets.US_ASCII)).readLine();
      return new String[] {status, Long.toString((System.nanoTime() - start) / 1_000_000)};
    }
  }

  private static HttpAgentAdapter agent() {
    return new HttpAgentAdapter((prompt, cancellation) -> {
      throw new IllegalStateException("an unadmitted request reached the handler");
    }, null, (topic, cancellation) -> (Iterable<Object>) () -> new java.util.Iterator<Object>() {
      @Override
      public boolean hasNext() {
        while (!cancellation.isCancelled()) {
          try {
            Thread.sleep(20);
          } catch (InterruptedException stop) {
            return false;
          }
        }
        return false;
      }

      @Override
      public Object next() {
        throw new java.util.NoSuchElementException();
      }
    }, (id, cancellation) -> {
      try {
        Thread.sleep(60_000);
      } catch (InterruptedException deadline) {
        throw new IllegalStateException("interrupted");
      }
      return JsonNodeFactory.instance.objectNode();
    }, (id, approved, feedback, cancellation) -> {
      throw new ApprovalRequiredException("Approval required: " + "again", JsonNodeFactory.instance.objectNode().put("snapshot_id", "s2").put("reason", "again").set("action", JsonNodeFactory.instance.objectNode()));
    }, null, null, null, null, null, null, null);
  }

  @Test
  void unauthenticatedHugeBodyIsRefusedBeforeTheBodyIsSent() throws Exception {
    try (var ish = new IshClient()) {
      var server = new AgentHttpServer(ish, agent(), HttpServerOptions.builder().port(0L).authToken("s3cret").maxBodyBytes(1024L).build());
      try {
        int port = server.start().port().intValue();
        String[] answer = head(port, "POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 104857600\r\n\r\n");
        assertTrue(answer[0].startsWith("HTTP/1.1 401") && Long.parseLong(answer[1]) < 2_000, String.join(" after ms ", answer));
        answer = head(port, "POST /run HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 104857600\r\n\r\n");
        assertTrue(answer[0].startsWith("HTTP/1.1 413"), answer[0]);
        answer = head(port, "POST /elsewhere HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 10\r\n\r\n");
        assertTrue(answer[0].startsWith("HTTP/1.1 404"), answer[0]);
      } finally {
        server.stop();
      }
    }
  }

  @Test
  void deadlineKeepaliveAndResumeApprovalComeFromRust() throws Exception {
    try (var ish = new IshClient()) {
      var server = new AgentHttpServer(ish, agent(), HttpServerOptions.builder().port(0L).maxBodyBytes(1024L)
          .requestTimeoutSeconds(0.3).keepaliveSeconds(0.2).build());
      try {
        URI base = URI.create("http://127.0.0.1:" + server.start().port());
        HttpClient http = HttpClient.newHttpClient();
        var lookup = http.send(HttpRequest.newBuilder(base.resolve("/v1/approvals/s1")).GET().build(), HttpResponse.BodyHandlers.ofString());
        assertEquals("{\"error\":\"context deadline exceeded\"}", lookup.body());
        var resume = http.send(HttpRequest.newBuilder(base.resolve("/resume/s1")).POST(HttpRequest.BodyPublishers.ofString("{}")).build(),
            HttpResponse.BodyHandlers.ofString());
        assertEquals(202, resume.statusCode(), resume.body());
        var events = http.send(HttpRequest.newBuilder(base.resolve("/events")).timeout(Duration.ofSeconds(3)).GET().build(),
            HttpResponse.BodyHandlers.ofLines());
        List<String> first = events.body().limit(1).toList();
        assertEquals(List.of(": keepalive"), first);
      } finally {
        server.stop();
      }
    }
  }

  @Test
  void streamSseYieldsRustStreamEventFrames() throws Exception {
    try (var ish = new IshClient()) {
      var request = new IshClient.AgentRequest("m", "system", "hi");
      request.modelProvider(JsonModels.json(model -> MockModelSupport.finalAnswer("done")));
      List<String> frames = new java.util.ArrayList<>();
      {
        Agent agent = new Agent(ish, request);
        assertEquals("done", agent.streamSseTo("hi", frames::add).path("content").asText());
      }
      assertFalse(frames.isEmpty());
      for (String frame : frames) {
        String[] lines = frame.split("\n");
        JsonNode payload = IshJson.MAPPER.readTree(lines[1].substring("data: ".length()));
        assertEquals("event: " + payload.path("event").asText(), lines[0], frame);
        assertTrue(payload.has("data"), frame);
      }
    }
  }
}


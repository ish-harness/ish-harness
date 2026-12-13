package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import java.io.IOException;
import java.io.StringReader;
import java.io.StringWriter;
import java.time.Duration;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Behaviour fixed after the swap review: stream-handler failures, forward-compatible responses, the handler-timeout
 * conversion, the MCP stdio loop, a retryable fleet close and the exception constructor. Hand-written test. */
class ReviewFixesTest {
  private static Object finalAnswer(String content) {
    return Map.of("content", content, "tool_calls", List.of(), "prompt_tokens", 1, "completion_tokens", 1);
  }

  // A failing stream consumer closes the Rust stream with its failure: Rust stops the run with the stream_handler_failed code
  // and the consumer's exception is the cause.
  @Test
  void streamHandlerThatThrowsEndsTheRunWithStreamHandlerFailed() {
    try (IshClient client = new IshClient()) {
      IshException error = assertThrows(IshException.class, () -> client.streamTo(
          new IshClient.AgentRequest("hi").agentName("java-stream-fail").modelProvider(JsonModels.json(r -> finalAnswer("done"))), event -> {
            throw new IllegalStateException("on_event exploded");
          }));
      assertEquals("stream_handler_failed", error.code(), String.valueOf(error.responseJson()));
      assertTrue(error.getMessage().contains("on_event exploded"), error.getMessage());
      assertNotNull(error.getCause());
    }
  }

  // The ABI check accepts newer minors, so a newer Rust may add response members: responses decode, requests stay strict.
  @Test
  void responsesIgnoreMembersANewerRustAdds() throws Exception {
    A2aCreateResponse response = IshJson.MAPPER.readValue("{\"handle\":\"a2a_1\",\"added_in_a_newer_minor\":{\"x\":1}}", A2aCreateResponse.class);
    assertEquals("a2a_1", response.handle());
    // A response whose operation name contains "request" is still a response.
    ServerValidateRequestResponse validated = IshJson.MAPPER.readValue("{\"allowed\":true,\"status\":200,\"new_member\":1}", ServerValidateRequestResponse.class);
    assertTrue(validated.allowed());
    assertThrows(com.fasterxml.jackson.databind.exc.UnrecognizedPropertyException.class,
        () -> IshJson.MAPPER.readValue("{\"handle\":\"a2a_1\",\"bogus\":1}", A2aClearRequest.class));
  }

  // Every line, a blank one included, goes to Rust: it answers a blank line with its parse error and the loop keeps serving.
  @Test
  void mcpStdioSkipsBlankLinesAndKeepsServing() throws Exception {
    try (IshClient client = new IshClient()) {
      McpServer server = new McpServer(client);
      StringWriter out = new StringWriter();
      assertEquals(2L, server.serveStdio(new StringReader("\n\r\n{bad\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n"), out));
      String[] lines = out.toString().strip().split("\n");
      assertEquals(2, lines.length, out.toString());
      assertTrue(lines[0].contains("-32700"), lines[0]);
      assertTrue(lines[1].contains("\"id\":1"), lines[1]);
    }
  }

  // A failed close leaves the fleet open: close is retried instead of becoming a silent no-op.
  @Test
  void fleetCloseIsRetryableAfterAFailure() {
    try (IshClient client = new IshClient()) {
      var fleet = new AsyncDelegationFleet(Map.of("worker", (text, job) -> "ok"));
      client.closeHandle(fleet.handle()); // the native fleet is gone behind the wrapper's back
      assertThrows(IshException.class, fleet::close);
      assertThrows(IshException.class, fleet::close, "the failure did not mark the fleet closed");
    }
  }

  @Test
  void exceptionWithMessageAndCause() {
    Throwable cause = new IllegalStateException("root");
    IshException error = new IshException("wrapped", cause);
    assertEquals("wrapped", error.getMessage());
    assertSame(cause, error.getCause());
    assertNull(error.responseJson());
  }

  // Closing a client releases client state only; the native library stays loaded, so another client still works.
  @Test
  void closingAClientKeepsTheLibraryLoadedForTheNextOne() {
    IshClient first = new IshClient();
    first.close();
    try (IshClient second = new IshClient()) {
      assertTrue(second.abiVersion() > 0);
    }
  }
}

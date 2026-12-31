package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;

import io.github.ishharness.types.ModelResponse;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.List;
import java.util.function.Consumer;
import org.junit.jupiter.api.Test;

/** An ordinary run, stream and session, read to their end, closed unread and left early, warn of nothing. */
class QuietRunTest {
  private static void readToEnd(AgentStream stream) {
    for (var event : stream) {}
    stream.result();
    stream.close();
  }

  private static void leftEarly(AgentStream stream) {
    for (var event : stream) break;
    stream.close();
  }

  private static void closedUnread(AgentStream stream) {
    stream.close();
  }

  /** The child's part. */
  public static void main(String[] args) {
    Agent agent = new Agent().withModelHandler((request, sink) -> new ModelResponse().withContent("done"));
    agent.run("x");
    for (Consumer<AgentStream> turn : List.<Consumer<AgentStream>>of(QuietRunTest::readToEnd, QuietRunTest::leftEarly, QuietRunTest::closedUnread)) {
      turn.accept(agent.stream("x"));
      AgentSession session = agent.startSession();
      turn.accept(session.prompt("x"));
      session.close();
    }
  }

  @Test
  void ordinaryRunsStreamsAndSessionsPrintNoWarning() throws Exception {
    // a child process, so that all of standard error is read, the library's own lines too
    Process process = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-XX:TieredStopAtLevel=1", "-cp", System.getProperty("java.class.path"), QuietRunTest.class.getName()).redirectErrorStream(true).start();
    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
    assertEquals(0, process.waitFor(), output);
    assertFalse(output.contains("ish: warning"), output);
  }
}

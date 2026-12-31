package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;

import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.stream.Collectors;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/**
 * A process that closes a session and exits at once ends cleanly: the closed notice of the agent's functions may still be on its way.
 */
class AgentHostCloseTest {
  private static Agent serving() {
    return new Agent()
        .withTools(List.of(new Tool("echo", "Echo", "text: string", (args, cancel) -> args)))
        .withModelHandler((request, sink) -> new ModelResponse().withContent("done"));
  }

  /** A run that waits for its model while the JVM shuts down, and a shutdown hook of the application that waits for the run. */
  private static void exitDuringARun() throws InterruptedException {
    CountDownLatch asked = new CountDownLatch(1);
    Agent agent = new Agent().withModelHandler((request, sink) -> {
      asked.countDown();
      new CompletableFuture<Void>().join();
      return new ModelResponse();
    });
    CompletableFuture<AgentRunResponse> run = agent.runAsync("x");
    asked.await();
    Runtime.getRuntime().addShutdownHook(new Thread(() -> {
      IshError error = (IshError) run.handle((answer, failure) -> failure).join().getCause();
      System.out.println("the run ended: " + error.getCode());
    }));
    System.exit(0);
  }

  /** A child JVM of the tests below. It ends by returning from main or by `System.exit`. */
  public static void main(String[] args) throws Exception {
    if (args[0].equals("running")) {
      exitDuringARun();
    }
    serving().startSession().close();
    if (args[0].equals("exit")) {
      System.exit(0);
    }
  }

  private static void run(String part, Map<String, String> environment) throws Exception {
    assertEquals("", outputOf(part, environment));
  }

  /** What one child JVM writes, which must exit with 0 (without the JVM's own lines on the options the environment gives it). */
  private static String outputOf(String part, Map<String, String> environment) throws Exception {
    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED", "-XX:TieredStopAtLevel=1",
        "-XX:ErrorFile=target/hs_err_pid%p.log", "-cp", System.getProperty("java.class.path"), AgentHostCloseTest.class.getName(), part);
    builder.environment().putAll(environment);
    builder.redirectErrorStream(true);
    Process process = builder.start();
    String output = process.inputReader(StandardCharsets.UTF_8).lines().filter(line -> !line.startsWith("Picked up ")).collect(Collectors.joining("\n"));
    assertEquals(0, process.waitFor(), output);
    return output;
  }

  /** Rust sends nothing once the JVM shuts down, the end of a run included: a hook that waits for the run gets an error, and the JVM ends. */
  @Test
  @Timeout(value = 60, threadMode = Timeout.ThreadMode.SEPARATE_THREAD)
  void aShutdownHookThatWaitsForARunDoesNotHoldTheJvm() throws Exception {
    assertEquals("the run ended: spawn_failed", outputOf("running", Map.of()));
  }

  @Test
  void aProcessThatClosesASessionAndExitsAtOnceEndsCleanly() throws Exception {
    ExecutorService together = Executors.newFixedThreadPool(4);
    try {
      List<Future<?>> children = new ArrayList<>();
      for (int i = 0; i < 50; i++) {
        String part = i % 2 == 0 ? "return" : "exit";
        children.add(together.submit(() -> {
          run(part, Map.of());
          return null;
        }));
      }
      for (Future<?> child : children) {
        child.get();
      }
    } finally {
      together.shutdownNow();
    }
  }
}

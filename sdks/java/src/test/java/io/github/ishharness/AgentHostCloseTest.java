package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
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
import org.junit.jupiter.api.io.TempDir;

/**
 * The handle of an agent's functions is closed when the call that opened it ends. When that close fails, the session the call made is closed too before the
 * error is raised. And a process that closes a session and exits at once ends cleanly: the closed notice of the agent's functions may still be on its way.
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

  /** A child JVM of the tests below. It ends by returning from main, by `System.exit`, or after a start whose close fails. */
  public static void main(String[] args) throws Exception {
    if (args[0].equals("running")) {
      exitDuringARun();
    }
    if (args[0].equals("failing close")) {
      try {
        serving().startSession();
        System.err.println("the close did not fail");
      } catch (IshError error) {
        if (!error.getMessage().contains("fault injected into operation 'handle.close'")) {
          throw error;
        }
      }
      return;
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

  /** Rust fails every handle.close in a child JVM (ISH_ABI_FAULT_INJECT is read once per process); its trace shows which handles were to be closed. */
  @Test
  void aSessionWhoseFunctionsHandleFailsToCloseIsClosedBeforeTheError(@TempDir Path folder) throws Exception {
    String hooked = System.getenv("ISH_TEST_HOOK_LIBRARY");
    assertTrue(hooked != null && !hooked.isEmpty(), "ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote.");
    Path trace = folder.resolve("abi.txt");
    run("failing close", Map.of("ISH_NATIVE_LIBRARY", hooked, "ISH_ABI_FAULT_INJECT", "handle.close", "ISH_ABI_TRACE_FILE", trace.toString()));
    String sent = Files.readString(trace);
    assertTrue(sent.contains("handle.close\t{\"handle\":\"agent_session_"), "the session was not closed:\n" + sent);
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

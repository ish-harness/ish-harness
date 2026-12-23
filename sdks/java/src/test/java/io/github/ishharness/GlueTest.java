package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Native;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.types.*;
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Flow;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** The glue a language cannot leave to Rust: the future of an async call, the host sessions of a call, asynchronous iteration, a handler's cancellation and the release of a collected fleet. The model is a host model handler (no provider, no key). */
class GlueTest {
  private static Agent agentAnswering(String... chunks) {
    return new Agent().withModelHandler((request, sink) -> {
      for (String chunk : chunks) {
        sink.send(chunk);
      }
      return new ModelResponse().withContent("done");
    });
  }

  /** The host sessions registered with the native library (each serves one call or one retained object). */
  static int liveSessions() throws Exception {
    Field sessions = Native.class.getDeclaredField("sessions");
    sessions.setAccessible(true);
    return ((Map<?, ?>) sessions.get(Ish.library())).size();
  }

  private static void collectEverything() {
    for (int i = 0; i < 5; i++) {
      System.gc();
      try {
        Thread.sleep(40);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
    }
  }

  @Test
  void cancellingACompletedFutureLeavesItsSharedCancellationAlone() {
    Cancellation shared = new Cancellation();
    CompletableFuture<AgentRunResponse> future = agentAnswering().runAsync("x", new AgentRunRequest().withCancellation(shared));
    assertEquals("done", future.join().getContent());
    assertFalse(future.cancel(true), "a completed future cannot be cancelled");
    assertFalse(shared.isCancelled(), "cancelling a completed future cancelled the Cancellation other calls share");
  }

  /** The Cancellation a handler receives reads its call's token too: once the call is cancelled, `await` returns at once and `onCancel` runs at once, before (or without) the request's own cancel notice. */
  @Test
  void aHandlersAwaitAndOnCancelSeeACallThatIsAlreadyCancelled() {
    Cancellation call = new Cancellation();
    call.cancel();
    Cancellation request = new Cancellation(call.tokenId(), false);
    long began = System.nanoTime();
    assertTrue(request.await(10.0), "await answered not cancelled although the call was cancelled");
    assertTrue(System.nanoTime() - began < TimeUnit.SECONDS.toNanos(5), "await slept although the call was cancelled");
    AtomicBoolean ran = new AtomicBoolean();
    request.onCancel(() -> ran.set(true));
    assertTrue(ran.get(), "onCancel did not run although the call was cancelled");
  }

  /** `await()` with no timeout is the Cancellation's own wait (never `Object.wait`): it returns once the cancellation fires. */
  @Test
  void awaitWithNoTimeoutReturnsOnceCancelled() throws Exception {
    Cancellation cancel = new Cancellation();
    CompletableFuture<Boolean> woke = CompletableFuture.supplyAsync(cancel::await);
    cancel.cancel();
    assertTrue(woke.get(20, TimeUnit.SECONDS));
  }

  /** An agent whose first turn calls `echo`; the tool signals `started`, then waits on its own request's cancellation. */
  private static Agent waitingInATool(CountDownLatch started) {
    Tool echo = new Tool("echo", "Echo", "text: string", (args, cancel) -> {
      started.countDown();
      cancel.await(30.0);
      return "stopped";
    });
    AtomicInteger turns = new AtomicInteger();
    return new Agent().withTools(List.of(echo)).withModelHandler((request, sink) -> {
      if (turns.incrementAndGet() == 1) {
        ObjectNode arguments = new ObjectMapper().createObjectNode().put("text", "hi");
        return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call_1").withName("echo").withArguments(arguments)));
      }
      return new ModelResponse().withContent("done");
    });
  }

  /** Cancelling one call's future cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a later call under it runs to its end. */
  @Test
  void cancellingACallsFutureLeavesTheCallersSharedCancellationAlone() throws Exception {
    CountDownLatch started = new CountDownLatch(1);
    Cancellation shared = new Cancellation();
    CompletableFuture<AgentRunResponse> future = waitingInATool(started).runAsync("x", new AgentRunRequest().withCancellation(shared));
    assertTrue(started.await(20, TimeUnit.SECONDS), "the tool never started");
    assertTrue(future.cancel(true));
    assertFalse(shared.isCancelled(), "cancelling one call's future cancelled the Cancellation other calls share");
    assertEquals("done", agentAnswering().run("x", new AgentRunRequest().withCancellation(shared)).getContent(), "a later call under the shared Cancellation");
  }

  /** Closing one call's stream cancels that call only: the Cancellation the caller shares with other calls stays uncancelled and a later call under it runs to its end. */
  @Test
  void closingACallsStreamLeavesTheCallersSharedCancellationAlone() throws Exception {
    CountDownLatch started = new CountDownLatch(1);
    Cancellation shared = new Cancellation();
    AgentStream stream = waitingInATool(started).stream("x", new AgentRunRequest().withCancellation(shared));
    CompletableFuture<?> pulling = CompletableFuture.runAsync(stream::next);
    assertTrue(started.await(20, TimeUnit.SECONDS), "the tool never started");
    stream.close();
    assertFalse(shared.isCancelled(), "closing one call's stream cancelled the Cancellation other calls share");
    assertEquals("done", agentAnswering().run("x", new AgentRunRequest().withCancellation(shared)).getContent(), "a later call under the shared Cancellation");
    pulling.handle((value, error) -> null).get(20, TimeUnit.SECONDS);
  }

  @Test
  void aCallRustRefusedToStartReleasesItsHostSession() throws Exception {
    Cancellation released = new Cancellation();
    released.tokenId();
    released.release(); // Rust refuses a released token: the call is never started
    int before = liveSessions();
    IshError error = assertThrows(IshError.class, () -> agentAnswering().stream("x", new AgentRunRequest().withCancellation(released)));
    assertEquals("spawn_failed", error.getCode());
    assertEquals(before, liveSessions(), "the host session of a call Rust never started stayed registered");
  }

  /** A subscriber that asks for each next event from another thread, after the one before was delivered. */
  private static final class OneAtATime implements Flow.Subscriber<StreamEvent> {
    private final ExecutorService requests;
    private final CountDownLatch completed = new CountDownLatch(1);
    private final AtomicInteger seen = new AtomicInteger();
    private Flow.Subscription subscription;

    OneAtATime(ExecutorService requests) {
      this.requests = requests;
    }

    @Override
    public void onSubscribe(Flow.Subscription given) {
      subscription = given;
      given.request(1);
    }

    @Override
    public void onNext(StreamEvent item) {
      seen.incrementAndGet();
      requests.execute(() -> subscription.request(1));
    }

    @Override
    public void onError(Throwable error) {
      completed.countDown();
    }

    @Override
    public void onComplete() {
      completed.countDown();
    }
  }

  @Test
  void aRequestThatArrivesWhileAnEventIsDeliveredIsNotLost() throws Exception {
    ExecutorService requests = Executors.newFixedThreadPool(2);
    try {
      String[] chunks = new String[40];
      java.util.Arrays.fill(chunks, "x");
      for (int round = 0; round < 20; round++) {
        try (AgentStream stream = agentAnswering(chunks).stream("x")) {
          OneAtATime subscriber = new OneAtATime(requests);
          stream.aiter().subscribe(subscriber);
          assertTrue(subscriber.completed.await(30, TimeUnit.SECONDS), "the publisher stopped pulling after " + subscriber.seen.get() + " events with demand outstanding");
        }
      }
    } finally {
      requests.shutdownNow();
    }
  }

  /**
   * Cancelling one job of a fleet cancels that job's request only (Rust's __ish_cancel notice for its id; no call's token is cancelled): the
   * handler blocked in Cancellation.await wakes, keeps running and still answers, and Rust waits for that answer; the handler of the other job
   * running beside it is not cancelled.
   */
  @Test
  void cancellingOneFleetJobWakesOnlyItsOwnHandlerWhichKeepsRunningAndAnswers() throws Exception {
    Map<String, CountDownLatch> started = Map.of("a", new CountDownLatch(1), "b", new CountDownLatch(1));
    Map<String, Boolean> woke = new java.util.concurrent.ConcurrentHashMap<>();
    Map<String, Boolean> finished = new java.util.concurrent.ConcurrentHashMap<>();
    Subagent worker = new Subagent("worker", "Waits on its cancellation.", (args, cancel) -> {
      String prompt = args.get("prompt").asText();
      started.get(prompt).countDown();
      woke.put(prompt, cancel.await(prompt.equals("a") ? 10.0 : 3.0));
      try {
        Thread.sleep(50); // still running after the notice
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      finished.put(prompt, true);
      return "stopped " + prompt;
    });
    try (Fleet fleet = new Fleet(List.of(worker), new FleetOptions())) {
      String a = fleet.launch("worker", "a").getJob().getJobId();
      String b = fleet.launch("worker", "b").getJob().getJobId();
      assertTrue(started.get("a").await(20, TimeUnit.SECONDS) && started.get("b").await(20, TimeUnit.SECONDS), "the jobs never started");
      fleet.cancel(a);
      fleet.drain();
      assertEquals(Map.of("a", true, "b", false), Map.copyOf(woke), "cancelling job a woke the handlers");
      assertEquals(Map.of("a", true, "b", true), Map.copyOf(finished), "Rust did not wait for the cancelled handler's answer");
      assertEquals("cancelled", fleet.get(a).getStatus());
      AsyncJob job = fleet.get(b);
      assertEquals("completed", job.getStatus());
      assertEquals("stopped b", job.getResult());
    }
  }

  /**
   * A fleet records a job handler's failure as the job's error and no error envelope ever names it: Rust says so in its answer to the failure
   * report, and the error object is dropped then, not kept for the life of the fleet.
   */
  @Test
  void aFailedHandlersErrorIsDroppedOnceRustSaysNoErrorWillNameIt() throws Exception {
    List<WeakReference<Object>> raised = java.util.Collections.synchronizedList(new ArrayList<>());
    Subagent worker = new Subagent("worker", "Fails.", (args, cancel) -> {
      RuntimeException error = new IllegalStateException("boom " + args.get("prompt").asText());
      raised.add(new WeakReference<>(error));
      throw error;
    });
    try (Fleet fleet = new Fleet(List.of(worker), new FleetOptions())) {
      List<String> jobs = new ArrayList<>();
      for (int number = 0; number < 3; number++) {
        jobs.add(fleet.launch("worker", Integer.toString(number)).getJob().getJobId());
      }
      fleet.drain();
      for (String job : jobs) {
        assertEquals("failed", fleet.get(job).getStatus());
      }
      assertTrue(fleet.get(jobs.get(0)).getError().contains("boom 0"), "the job's error is the handler's message");
      assertEquals(3, raised.size());
      long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
      while (raised.stream().anyMatch(error -> error.get() != null) && System.nanoTime() < deadline) {
        collectEverything();
      }
      assertEquals(0, raised.stream().filter(error -> error.get() != null).count(), "errors the fleet keeps of its handlers");
    }
  }

  /** An error whose message cannot be read. */
  private static final class Unreadable extends RuntimeException {
    @Override
    public String getMessage() {
      throw new IllegalStateException("no text");
    }
  }

  /** A handler's error whose getMessage throws is reported by its class name: the request is answered and the run ends with that failure. */
  @Test
  void aFailureWhoseTextCannotBeReadStillAnswersItsRequest() {
    Agent agent = new Agent().withModelHandler((request, sink) -> {
      throw new Unreadable();
    });
    IshError error = assertThrows(IshError.class, () -> agent.run("x"));
    assertEquals("model_failure", error.getCode());
    assertTrue(error.getMessage().contains("Unreadable"), error.getMessage());
  }

  /** Whether Rust still serves the fleet handle (asked by id). */
  private static boolean fleetOpen(String handle) {
    ObjectNode request = Wire.object();
    request.put("handle", handle);
    try {
      Ish.call("async_fleet.list", request);
    } catch (IshError error) {
      return false;
    }
    return true;
  }

  private static String launchOnTemporaryFleet(CountDownLatch started, CountDownLatch release, List<WeakReference<Object>> watched) {
    Subagent worker = new Subagent("worker", "Blocks until released.", (args, cancel) -> {
      started.countDown();
      try {
        release.await(60, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      return "done";
    });
    Fleet fleet = new Fleet(List.of(worker), new FleetOptions());
    fleet.launch("worker", "p");
    watched.add(new WeakReference<>(fleet));
    return fleet.handleId();
  }

  @Test
  void theCleanerOfACollectedFleetDoesNotWaitForItsRunningHandler() throws Exception {
    CountDownLatch started = new CountDownLatch(1);
    CountDownLatch release = new CountDownLatch(1);
    try {
      List<WeakReference<Object>> watched = new ArrayList<>();
      String handle = launchOnTemporaryFleet(started, release, watched);
      assertTrue(started.await(20, TimeUnit.SECONDS), "the job never started");
      HandleLifetimeTest.requireCollected(watched);
      // Well under the 10 s a close waits for a cancelled handler (CANCELLED_CALL_GRACE): a close from the cleaner would still be waiting.
      long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
      while (fleetOpen(handle)) {
        assertTrue(System.nanoTime() < deadline, "the collected fleet stayed open while its handler ran: its cleaner waited for the handler");
        collectEverything();
      }
    } finally {
      release.countDown();
    }
  }

  @Test
  void aChunkSentAfterTheRunEndedIsRefused() {
    ModelChunks[] kept = new ModelChunks[1];
    Agent agent = new Agent().withModelHandler((request, sink) -> {
      kept[0] = sink;
      return new ModelResponse().withContent("done");
    });
    try (AgentStream stream = agent.stream("x")) {
      for (StreamEvent event : stream) {
        assertTrue(event != null);
      }
    }
    IshError error = assertThrows(IshError.class, () -> kept[0].send("late"));
    assertEquals("chunk_refused", error.getCode());
  }

  /** An error from a pull in the loop closes the stream at once (not at collection), so the result is stream_closed; a stream left open would answer stream_not_finished. Rust fails every pull in a child JVM (ISH_ABI_FAULT_INJECT is read once per process). */
  @Test
  void anErrorFromAPullInTheLoopClosesTheStream() throws Exception {
    ProcessBuilder builder = new ProcessBuilder(java.nio.file.Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED", "-cp",
        System.getProperty("java.class.path"), GlueTest.class.getName());
    String hooked = System.getenv("ISH_TEST_HOOK_LIBRARY");
    org.junit.jupiter.api.Assertions.assertTrue(hooked != null && !hooked.isEmpty(), "ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote.");
    builder.environment().put("ISH_NATIVE_LIBRARY", hooked);
    builder.environment().put("ISH_ABI_FAULT_INJECT", "agent.stream.advance");
    builder.redirectErrorStream(true);
    Process process = builder.start();
    String output = new String(process.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8).trim();
    assertEquals(0, process.waitFor(), output);
    assertEquals("loop failed; result stream_closed", output.substring(output.lastIndexOf('\n') + 1), output);
  }

  /** The child JVM of anErrorFromAPullInTheLoopClosesTheStream: it prints whether the loop failed and the code of the result that follows. */
  public static void main(String[] args) {
    AgentStream stream = agentAnswering("a").stream("x");
    String loop = "loop ended";
    try {
      for (StreamEvent event : stream) {
        loop = "loop yielded " + event;
      }
    } catch (IshError error) {
      loop = "loop failed";
    }
    String result;
    try {
      result = "result " + stream.result().getStopReason();
    } catch (IshError error) {
      result = "result " + error.getCode();
    }
    System.out.println(loop + "; " + result);
  }
}

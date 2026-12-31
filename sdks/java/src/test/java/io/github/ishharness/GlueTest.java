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
    Cancellation request = new Cancellation(call.tokenId());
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
    return io.github.ishharness.internal.Handled.id(fleet);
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

  /** The first pull of a stream names no event (`after` is not sent), the next one the event handed out. The requests are read from the core's trace, which a process opens once: a child JVM streams. */
  @Test
  void theFirstPullOfAStreamNamesNoEvent(@org.junit.jupiter.api.io.TempDir java.nio.file.Path folder) throws Exception {
    java.nio.file.Path trace = folder.resolve("abi.txt");
    ProcessBuilder builder = new ProcessBuilder(java.nio.file.Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED", "-cp",
        System.getProperty("java.class.path"), PullChild.class.getName());
    builder.environment().put("ISH_ABI_TRACE_FILE", trace.toString());
    Process child = builder.redirectErrorStream(true).start();
    String output = new String(child.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
    assertEquals(0, child.waitFor(), output);
    List<String> pulls = java.nio.file.Files.readAllLines(trace).stream().filter(line -> line.startsWith("agent.stream.advance\t")).toList();
    assertTrue(pulls.size() > 1 && !pulls.get(0).contains("\"after\"") && pulls.get(1).contains("\"after\":"), pulls::toString);
  }

  /** The child's part. */
  public static final class PullChild {
    public static void main(String[] args) {
      agentAnswering("a").stream("x").forEach(event -> {});
      System.exit(0);
    }
  }

  /** The jobs of a fleet go on when the call that waits for them is cancelled: that call fails with stream_cancelled and a later one waits for them again. The core says when it runs the drain: it writes each operation it starts to the file ISH_ABI_TRACE_FILE names, which it reads once per process, so the test runs in a child JVM. */
  @Test
  void aCancelledDrainLeavesTheJobsRunning(@org.junit.jupiter.api.io.TempDir java.nio.file.Path folder) throws Exception {
    ProcessBuilder builder = new ProcessBuilder(java.nio.file.Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED", "-cp",
        System.getProperty("java.class.path"), DrainChild.class.getName());
    builder.environment().put("ISH_ABI_TRACE_FILE", folder.resolve("abi.txt").toString());
    Process child = builder.redirectErrorStream(true).start();
    String output = new String(child.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
    assertEquals(0, child.waitFor(), output);
    assertTrue(output.contains("the drain was cancelled"), output);
  }

  /** The child's part. */
  public static final class DrainChild {
    public static void main(String[] args) throws Exception {
      cancelADrainOnceTheCoreRunsIt();
      System.out.println("the drain was cancelled");
      System.exit(0);
    }
  }

  /** Whether the core has started a fleet drain in this process. */
  private static boolean drainStarted() throws java.io.IOException {
    java.nio.file.Path trace = java.nio.file.Path.of(System.getenv("ISH_ABI_TRACE_FILE"));
    return java.nio.file.Files.exists(trace) && java.nio.file.Files.readString(trace).contains("async_fleet.drain\t");
  }

  private static void cancelADrainOnceTheCoreRunsIt() throws Exception {
    CountDownLatch started = new CountDownLatch(1);
    CountDownLatch release = new CountDownLatch(1);
    Subagent worker = new Subagent("worker", "Blocks until released.", (args, cancel) -> {
      started.countDown();
      try {
        release.await(60, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      return "done";
    });
    try (Fleet fleet = new Fleet(List.of(worker), new FleetOptions())) {
      String job = fleet.launch("worker", "x").getJob().getJobId();
      assertTrue(started.await(20, TimeUnit.SECONDS), "the job never started");
      Cancellation cancellation = new Cancellation();
      CompletableFuture<IshError> ended = new CompletableFuture<>();
      Thread.ofPlatform().daemon().start(() -> {
        try {
          fleet.drain(new AsyncFleetDrainRequest().withTimeoutSeconds(60).withCancellation(cancellation));
          ended.complete(null);
        } catch (IshError error) {
          ended.complete(error);
        }
      });
      long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(20);
      while (!drainStarted()) {
        assertTrue(System.nanoTime() < deadline, "the drain never started");
        Thread.sleep(5);
      }
      cancellation.cancel();
      assertEquals("stream_cancelled", ended.get(20, TimeUnit.SECONDS).getCode());
      assertEquals("running", fleet.get(job).getStatus());
      release.countDown();
      assertTrue(fleet.drain(new AsyncFleetDrainRequest().withTimeoutSeconds(30)).getIdle(), "the fleet is not idle after its job ended");
      assertEquals("completed", fleet.get(job).getStatus());
    } finally {
      release.countDown();
    }
  }

  private static Agent sessionAgent() {
    return new Agent().withSessionId("alone").withModelConfig(Map.of("provider", "openai_chat", "name", "fixture", "api_key", "fixture"));
  }

  /** A pull whose future the caller cancels, or whose time runs out, takes no event: the next pull has it. */
  @Test
  void aPullWhoseFutureWasGivenUpTakesNoEvent() throws Exception {
    CountDownLatch release = new CountDownLatch(1);
    Agent agent = new Agent().withModelHandler((request, sink) -> {
      sink.send("a");
      try {
        release.await(60, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
      sink.send("b");
      return new ModelResponse().withContent("done");
    });
    try (AgentStream stream = agent.stream("x")) {
      while (!"a".equals(String.valueOf(stream.next().get().getData()))) {
        continue;
      }
      assertTrue(stream.nextAsync().cancel(true));
      CompletableFuture<java.util.Optional<StreamEvent>> timed = stream.nextAsync().orTimeout(1, TimeUnit.MILLISECONDS);
      java.util.concurrent.CompletionException late = assertThrows(java.util.concurrent.CompletionException.class, timed::join);
      assertTrue(late.getCause() instanceof java.util.concurrent.TimeoutException, String.valueOf(late.getCause()));
      release.countDown();
      assertEquals("b", String.valueOf(stream.nextAsync().join().get().getData()));
    } finally {
      release.countDown();
    }
  }

  /** An event that cannot be decoded fails the pull that took it, once, blocking or not; the next pull goes on behind it. */
  @Test
  void anEventThatCannotBeDecodedFailsItsPullOnly() throws Exception {
    try (AgentStream stream = agentAnswering("a", "b", "c").stream("x")) {
      Field cell = AgentStream.class.getDeclaredField("stream");
      cell.setAccessible(true);
      PullQueue<String> pulls = new PullQueue<>("agent.stream.advance", (HandleCell) cell.get(stream), answer -> {
        String text = answer.path("event").path("data").asText();
        if (text.equals("a") || text.equals("b")) {
          throw new IllegalArgumentException("cannot decode " + text);
        }
        return text;
      }, outcome -> {});
      List<String> seen = new ArrayList<>();
      for (int pull = 0; !seen.contains("c"); pull++) {
        try {
          seen.add(pull % 2 == 0 ? pulls.next(null, false) : pulls.nextAsync(null, false).join());
        } catch (IllegalArgumentException | java.util.concurrent.CompletionException error) {
          seen.add(error instanceof IllegalArgumentException ? error.getMessage() : error.getCause().getMessage());
        }
      }
      assertEquals(List.of("cannot decode a", "cannot decode b", "c"), seen.subList(seen.size() - 3, seen.size()));
    }
  }

  private static final List<String> LAYER_REQUESTS = java.util.Collections.synchronizedList(new ArrayList<>());

  static void recordLayers(java.lang.foreign.MemorySegment operation, java.lang.foreign.MemorySegment payload) {
    if (operation.reinterpret(Long.MAX_VALUE).getString(0).equals("agent.request.layer")) {
      LAYER_REQUESTS.add(payload.reinterpret(Long.MAX_VALUE).getString(0));
    }
  }

  /** The agent's own members are the only layer of a session, as in every SDK: nothing lies over them. */
  @Test
  void aSessionStartAndLoadSendTheAgentsMembersAsOneLayer() throws Exception {
    Class<?> pointer = java.lang.foreign.MemorySegment.class;
    java.lang.invoke.MethodHandle recorder = java.lang.invoke.MethodHandles.lookup()
        .findStatic(GlueTest.class, "recordLayers", java.lang.invoke.MethodType.methodType(void.class, pointer, pointer));
    Agent agent = sessionAgent();
    Field handles = Native.class.getDeclaredField("handles");
    handles.setAccessible(true);
    @SuppressWarnings("unchecked")
    var original = (java.util.Map<String, java.lang.invoke.MethodHandle>) handles.get(Ish.library());
    var recording = new java.util.HashMap<>(original);
    recording.computeIfPresent("ish_ffi_call", (symbol, call) -> java.lang.invoke.MethodHandles.foldArguments(call, recorder));
    handles.set(Ish.library(), recording);
    LAYER_REQUESTS.clear();
    try (AgentSession session = agent.startSession(); AgentSession loaded = agent.loadSession(session.id())) {
      assertEquals(session.id(), loaded.id());
    } finally {
      handles.set(Ish.library(), original);
    }
    assertEquals(2, LAYER_REQUESTS.size());
    for (String request : LAYER_REQUESTS) {
      com.fasterxml.jackson.databind.JsonNode layers = Wire.parse(request).get("layers");
      assertEquals(1, layers.size(), request);
      assertEquals("alone", layers.get(0).get("session_id").textValue());
    }
  }
  @Test
  void typedErrorDetailsFollowTheCatalogue() {
    for (boolean present : new boolean[] {true, false}) {
      String details = present ? "{\"reason\":\"r\",\"total_tokens\":7,\"total_cost_usd\":0.5,\"kind\":4}" : "{\"kind\":\"x\"}";
      var raised = assertThrows(io.github.ishharness.errors.BudgetExceededError.class,
          () -> Wire.readEnvelope("{\"ok\":false,\"error\":\"x\",\"code\":\"budget_exceeded\",\"details\":" + details + "}"));
      var typed = raised.getDetails();
      if (present) {
        assertEquals("r", typed.getReason());
        assertEquals(7L, typed.getTotalTokens());
        assertEquals(0.5, typed.getTotalCostUsd());
        assertEquals(null, typed.getKind());
      } else {
        assertEquals(null, typed); // a required member is missing
      }
    }
  }
  @Test
  void theRecordOfAnErrorTheCallerMadeIsItsDetailsAsGiven() {
    var details = new io.github.ishharness.errors.BudgetExceededDetails().withKind("x"); // no required member
    var made = new io.github.ishharness.errors.BudgetExceededError("spent", details);
    org.junit.jupiter.api.Assertions.assertSame(details, made.getDetails());
    details.withReason("changed after");
    assertEquals("changed after", made.getRawDetails().get("reason").textValue());
    assertEquals("x", made.getRawDetails().get("kind").textValue());
  }
  @Test
  void aTypedErrorRaisedInAToolArrivesWithItsCodeMessageAndDetails() {
    Tool tool = new Tool("echo", "Echo", "", (arguments, cancel) -> {
      throw new io.github.ishharness.errors.BudgetExceededError("spent", new io.github.ishharness.errors.BudgetExceededDetails().withKind("x"));
    });
    Agent agent = new Agent().withTools(java.util.List.of(tool)).withToolErrors("raise").withModelHandler((request, sink) ->
        new ModelResponse().withToolCalls(java.util.List.of(new ToolCall().withId("call_1").withName("echo")
            .withArguments(new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode()))));
    var arrived = assertThrows(io.github.ishharness.errors.BudgetExceededError.class, () -> agent.run("x"));
    assertEquals("budget_exceeded", arrived.getCode());
    assertEquals("spent", arrived.getMessage());
    assertEquals("x", arrived.getRawDetails().get("kind").textValue());
    assertEquals(null, arrived.getDetails());
  }
  @Test
  void nulInNativeArgumentUsesCatalogueError() {
    var error = assertThrows(IshError.class, () -> io.github.ishharness.internal.Kernel.load().call("bad\0name", "{}"));
    assertEquals("nul_byte", error.getCode());
  }
}

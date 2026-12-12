package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** Ported from IshClientTest.asyncDelegationFleetUsesRustToolsAndSchedulesHostCallback, and the generated AsyncDelegationFleet
 * (ish_ffi_async_jobs_open_fleet): Rust owns the job threads, the job store, cancellation and drain; the tests supply the handlers. */
class PortAsyncFleetTest {
  private static String status(AsyncDelegationFleet fleet, String jobId) {
    return fleet.get(jobId).status();
  }

  private static void awaitStatus(AsyncDelegationFleet fleet, String jobId, String expected) throws Exception {
    for (int attempt = 0; attempt < 500 && !expected.equals(status(fleet, jobId)); attempt++) Thread.sleep(10);
    assertEquals(expected, status(fleet, jobId));
  }

  @Test
  void asyncDelegationFleetUsesRustToolsAndSchedulesHostCallback() throws Exception {
    try (IshClient ish = IshClient.load()) {
      var prompt = new AtomicReference<String>();
      var callbackFinished = new CountDownLatch(1);
      try (var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("fleet_worker", (text, job) -> {
        prompt.set(text);
        callbackFinished.countDown();
        return "worker done";
      }))) {
        assertEquals(6, fleet.tools().size());
        var request = new IshClient.AgentRequest("fixture", "Delegate then answer.", "Inspect this");
        fleet.addTools(request);
        var run = MockModelSupport.run(ish, request, turn -> turn == 0
            ? MockModelSupport.toolCall("launch_subagent", Map.of("subagent_name", "fleet_worker", "prompt", "inspect the workspace"))
            : MockModelSupport.finalAnswer("delegation accepted"));
        assertEquals("delegation accepted", run.result().path("content").asText());
        assertTrue(callbackFinished.await(5, TimeUnit.SECONDS));
        assertEquals("inspect the workspace", prompt.get());
        assertEquals(6, run.toolNames(0).size());
        assertTrue(fleet.drain(5.0).idle());
        var jobs = fleet.list();
        assertEquals(1, jobs.size());
        assertEquals("completed", jobs.get(0).status());
        assertEquals("worker done", jobs.get(0).result());
        assertEquals("fleet_worker", jobs.get(0).subagentName());
      }
    }
  }

  @Test
  void registerSubagentAddsANameToTheRunningRustFleet() throws Exception {
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("echo", (text, job) -> text))) {
      var added = ish.ops().asyncFleetRegisterSubagent(AsyncFleetRegisterSubagentRequest.builder().handle(fleet.handle()).name("late").build());
      assertTrue(added.registered());
      assertEquals(List.of("echo", "late"), added.subagents());
      assertFalse(ish.ops().asyncFleetRegisterSubagent(AsyncFleetRegisterSubagentRequest.builder().handle(fleet.handle()).name("late").build()).registered());
      assertThrows(IshException.class, () -> ish.ops().asyncFleetRegisterSubagent(
          AsyncFleetRegisterSubagentRequest.builder().handle(fleet.handle()).name(" ").build()));
    }
  }

  @Test
  void registerSubagentAddsSyncAndAsyncHandlersToARunningFleet() throws Exception {
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of())) {
      assertThrows(IshException.class, () -> fleet.launch("late", "x"), "an unregistered subagent is refused by Rust");
      fleet.registerSubagent("late", (prompt, job) -> "sync:" + prompt);
      fleet.registerSubagent("later", AsyncDelegationFleet.SubagentHandler.async(prompt -> java.util.concurrent.CompletableFuture.supplyAsync(() -> "async:" + prompt)));
      fleet.registerSubagent("failing", AsyncDelegationFleet.SubagentHandler.async(prompt -> java.util.concurrent.CompletableFuture.failedFuture(new IllegalStateException("stage failed"))));
      String sync = fleet.launch("late", "a").job().jobId();
      String async = fleet.launch("later", "b").job().jobId();
      String failing = fleet.launch("failing", "c").job().jobId();
      assertTrue(fleet.drain(5.0).idle());
      assertEquals("sync:a", fleet.get(sync).result());
      assertEquals("async:b", fleet.get(async).result());
      assertEquals("failed", fleet.get(failing).status());
      assertTrue(String.valueOf(fleet.get(failing).error()).contains("stage failed"), String.valueOf(fleet.get(failing)));
      assertThrows(IshException.class, () -> fleet.registerSubagent(" ", (prompt, job) -> "x"), "Rust validates the name");
      assertThrows(IshException.class, () -> fleet.launch(" ", "x"));
    }
  }

  @Test
  void anAsyncSubagentIsCancelledWithItsJob() throws Exception {
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of())) {
      var pending = new java.util.concurrent.CompletableFuture<String>();
      var started = new CountDownLatch(1);
      var stageCancelled = new CountDownLatch(1);
      pending.whenComplete((value, error) -> { if (pending.isCancelled()) stageCancelled.countDown(); });
      fleet.registerSubagent("slow", AsyncDelegationFleet.SubagentHandler.async(prompt -> {
        started.countDown();
        return pending;
      }));
      String jobId = fleet.launch("slow", "wait").job().jobId();
      assertTrue(started.await(5, TimeUnit.SECONDS));
      fleet.cancel(jobId);
      assertTrue(fleet.drain(5.0).idle());
      assertEquals("cancelled", status(fleet, jobId));
      // Rust's cancel notice reaches the stage on the callback thread; wait for it rather than racing it.
      assertTrue(stageCancelled.await(5, TimeUnit.SECONDS), "the stage is cancelled with the job");
    }
  }

  @Test
  void launchRunsTheHandlerAndRustRecordsTheResult() throws Exception {
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("echo", (text, job) -> "echo:" + text + ":" + job.jobId().isEmpty()))) {
      var launched = fleet.launch("echo", "hello");
      String jobId = launched.job().jobId();
      assertFalse(jobId.isEmpty());
      assertTrue(fleet.drain(5.0).idle());
      var job = fleet.get(jobId);
      assertEquals("completed", job.status());
      assertEquals("echo:hello:false", job.result());
      assertEquals("hello", job.prompt());
      assertNull(fleet.get("no-such-job"));
      assertEquals(List.of(jobId), fleet.list().stream().map(AsyncFleetListResponseJobsItem::jobId).toList());
      assertFalse(fleet.handle().isEmpty());
      assertFalse(fleet.storeHandle().isEmpty());
    }
  }

  @Test
  void aFailingHandlerFailsTheJobAndAnUnknownSubagentIsRefusedByRust() throws Exception {
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("boom", (text, job) -> {
      throw new IllegalStateException("handler exploded");
    }))) {
      String jobId = fleet.launch("boom", "go").job().jobId();
      assertTrue(fleet.drain(5.0).idle());
      var job = fleet.get(jobId);
      assertEquals("failed", job.status());
      assertTrue(job.error().contains("handler exploded"), job.error());
      var refused = assertThrows(IshException.class, () -> fleet.launch("nobody", "go"));
      assertTrue(refused.getMessage().contains("Unknown subagent 'nobody'"), refused.getMessage());
      assertEquals(1, fleet.list().size());
    }
  }

  @Test
  void cancelStopsTheRunningHandlerAndRustRecordsTheJobAsCancelled() throws Exception {
    var started = new CountDownLatch(1);
    var stopped = new CountDownLatch(1);
    var interrupted = new AtomicBoolean();
    var sawCancelled = new AtomicBoolean();
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("slow", (text, job) -> {
      started.countDown();
      try {
        Thread.sleep(60_000);
      } catch (InterruptedException stop) {
        interrupted.set(true);
        sawCancelled.set(job.isCancelled());
        stopped.countDown();
        throw stop;
      }
      return "never";
    }))) {
      String jobId = fleet.launch("slow", "wait").job().jobId();
      assertTrue(started.await(5, TimeUnit.SECONDS));
      assertEquals("running", status(fleet, jobId));
      assertFalse(fleet.drain(0.2).idle());
      fleet.cancel(jobId);
      assertTrue(fleet.drain(5.0).idle());
      // Rust records the job cancelled when it abandons the request; the interrupted handler thread
      // finishes on its own, so wait for it rather than racing it.
      assertTrue(stopped.await(5, TimeUnit.SECONDS), "the handler thread is interrupted");
      assertTrue(interrupted.get(), "the handler thread is interrupted");
      assertTrue(sawCancelled.get(), "the handler's job is cancelled");
      awaitStatus(fleet, jobId, "cancelled");
    }
  }

  @Test
  void aHandlerThatPollsItsJobStopsOnCancel() throws Exception {
    var started = new CountDownLatch(1);
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("poll", (text, job) -> {
      started.countDown();
      while (!job.isCancelled()) Thread.onSpinWait();
      job.throwIfCancelled();
      return "never";
    }))) {
      String jobId = fleet.launch("poll", "wait").job().jobId();
      assertTrue(started.await(5, TimeUnit.SECONDS));
      fleet.cancel(jobId);
      assertTrue(fleet.drain(5.0).idle());
      awaitStatus(fleet, jobId, "cancelled");
    }
  }

  @Test
  void closeCancelsRunningJobsAndIsIdempotent() throws Exception {
    var started = new CountDownLatch(2);
    var stopped = new CountDownLatch(2);
    var fleet = new AsyncDelegationFleet(IshClient.load().ops(), Map.of("slow", (text, job) -> {
      started.countDown();
      try {
        Thread.sleep(60_000);
      } catch (InterruptedException stop) {
        stopped.countDown();
        throw stop;
      }
      return "never";
    }));
    try {
      fleet.launch("slow", "one");
      fleet.launch("slow", "two");
      assertTrue(started.await(5, TimeUnit.SECONDS));
      fleet.close();
      assertTrue(stopped.await(5, TimeUnit.SECONDS), "close cancels every running handler");
      fleet.close();
      assertThrows(IshException.class, fleet::list);
    } finally {
      fleet.close();
    }
  }

  @Test
  void handlersRunConcurrentlyOnRustThreads() throws Exception {
    var both = new CountDownLatch(2);
    var threads = new ArrayList<Thread>();
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("meet", (text, job) -> {
      synchronized (threads) {
        threads.add(Thread.currentThread());
      }
      both.countDown();
      assertTrue(both.await(5, TimeUnit.SECONDS), "the two handlers must overlap");
      return text;
    }))) {
      fleet.launch("meet", "a");
      fleet.launch("meet", "b");
      assertTrue(fleet.drain(10.0).idle());
      assertEquals(2, fleet.list().stream().filter(job -> job.status().equals("completed")).count());
      assertEquals(2, threads.stream().distinct().count());
    }
  }

  @Test
  void aDurableDatabasePathIsPassedToRust() throws Exception {
    var dir = java.nio.file.Files.createTempDirectory("fleet");
    var db = dir.resolve("jobs.db");
    try (IshClient ish = IshClient.load(); var fleet = new AsyncDelegationFleet(ish.ops(), Map.of("echo", (text, job) -> text), db.toString())) {
      fleet.launch("echo", "kept");
      assertTrue(fleet.drain(5.0).idle());
      assertTrue(java.nio.file.Files.exists(db));
    }
  }

  @Test
  void aBlankSubagentNameIsRefusedByRust() {
    try (IshClient ish = IshClient.load()) {
      assertThrows(IshException.class, () -> new AsyncDelegationFleet(ish.ops(), Map.of(" ", (text, job) -> text)));
    }
  }
}

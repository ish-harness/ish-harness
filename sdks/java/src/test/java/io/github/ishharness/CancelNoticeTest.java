package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.types.ModelResponse;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import org.junit.jupiter.api.Test;

/** A `__ish_cancel` notice delivered right after the request it names reaches the handler: the request is registered on the notifying thread, not by its worker. */
class CancelNoticeTest {
  /** An id no request of Rust has: a request that is over is not started. */
  private static final long NEVER_ISSUED = 1L << 62;

  /** Rust can give a request up before its thread runs: its function is not started. */
  @Test
  void aRequestThatIsOverBeforeItsThreadRunsStartsNoHandler() throws Exception {
    new Agent().withModelHandler((request, chunks) -> new ModelResponse().withContent("done")).run("x");
    assertEquals(2, Ish.library().callbackOnLoop(1, 0), "request 1 is over");
    AtomicInteger started = new AtomicInteger();
    CountDownLatch served = new CountDownLatch(1);
    Session.Route work = (name, arguments, cancel, id) -> {
      started.incrementAndGet();
      return CompletableFuture.<JsonNode>completedFuture(null);
    };
    Session.Route last = (name, arguments, cancel, id) -> {
      served.countDown();
      return CompletableFuture.<JsonNode>completedFuture(null);
    };
    Session session = new Session(Map.of("work", work, "last", last), null, true, List.of());
    try {
      for (int i = 0; i < 20; i++) {
        session.notify(1, "work", "{}");
      }
      session.notify(NEVER_ISSUED, "last", "{}");
      assertTrue(served.await(10, TimeUnit.SECONDS), "no thread ran");
      Thread.sleep(100);
      assertEquals(0, started.get(), "the function of a request that is over was started");
    } finally {
      session.release();
    }
  }

  /** The child's part: the first of a handler's cancel callbacks throws. */
  public static void main(String[] args) throws Exception {
    CountDownLatch registered = new CountDownLatch(1);
    CountDownLatch second = new CountDownLatch(1);
    Session.Route route = (name, arguments, cancel, id) -> {
      cancel.onCancel(() -> {
        throw new IllegalStateException("first callback");
      });
      cancel.onCancel(second::countDown);
      registered.countDown();
      return new CompletableFuture<JsonNode>();
    };
    Session session = new Session(Map.of("work", route), null, true, List.of());
    session.notify(NEVER_ISSUED, "work", "{}");
    if (!registered.await(10, TimeUnit.SECONDS)) System.exit(1);
    session.notify(0, "__ish_cancel", "{\"id\":" + NEVER_ISSUED + "}");
    System.exit(second.await(10, TimeUnit.SECONDS) ? 0 : 2);
  }

  @Test
  void aCallbackThatThrowsOnACancelNoticeIsOneWarningAndTheOthersRun() throws Exception {
    Process process = new ProcessBuilder(java.nio.file.Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-XX:TieredStopAtLevel=1", "-cp", System.getProperty("java.class.path"), CancelNoticeTest.class.getName()).redirectErrorStream(true).start();
    String output = new String(process.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
    assertEquals(0, process.waitFor(), output);
    List<String> warned = output.lines().filter(line -> line.contains("ish: warning: an error nobody was waiting for")).toList();
    assertEquals(1, warned.size(), output);
    org.junit.jupiter.api.Assertions.assertTrue(warned.get(0).contains("first callback"), output);
  }

  @Test
  void aCancelNoticeDeliveredRightAfterTheRequestReachesTheHandler() throws Exception {
    CountDownLatch cancelled = new CountDownLatch(1);
    Session.Route route = (name, arguments, cancel, id) -> {
      cancel.onCancel(cancelled::countDown);
      return new CompletableFuture<JsonNode>();
    };
    Session session = new Session(Map.of("work", route), null, true, List.of());
    try {
      session.notify(NEVER_ISSUED, "work", "{}");
      session.notify(0, "__ish_cancel", "{\"id\":" + NEVER_ISSUED + "}");
      assertTrue(cancelled.await(5, TimeUnit.SECONDS), "the handler's Cancellation was not cancelled by a notice delivered right after its request");
    } finally {
      session.release();
    }
  }

  /**
   * The call can end, and its token be released, while `await` reads it: `await` never answers "not cancelled" in between. The rounds race the
   * release against the read: a round can miss the moment, so this test may pass on an `await` that reads twice, but it never fails on a right one.
   */
  @Test
  void aWaitDuringWhichTheCancelledCallEndsReportsTheCancel() throws Exception {
    for (int round = 0; round < 20000; round++) {
      Cancellation call = new Cancellation();
      call.cancel();
      Cancellation request = new Cancellation(call.tokenId());
      CountDownLatch ready = new CountDownLatch(1);
      CompletableFuture<Boolean> waiter = CompletableFuture.supplyAsync(() -> {
        ready.countDown();
        return request.await(10.0);
      });
      ready.await();
      spin(round % 2000);
      call.release();
      spin(1000);
      request.cancel();
      assertTrue(waiter.get(10, TimeUnit.SECONDS), "round " + round);
      request.release();
    }
  }

  private static void spin(int times) {
    for (int i = 0; i < times; i++) {
      Thread.onSpinWait();
    }
  }

  /** Rust's notifying thread is never held by a user callback: a slow on-cancel callback does not delay the next request reaching its handler. */
  @Test
  void aSlowOnCancelCallbackDoesNotDelayAnotherRequest() throws Exception {
    CountDownLatch registered = new CountDownLatch(1);
    CountDownLatch release = new CountDownLatch(1);
    CountDownLatch other = new CountDownLatch(1);
    Session.Route slow = (name, arguments, cancel, id) -> {
      cancel.onCancel(() -> {
        try {
          release.await(10, TimeUnit.SECONDS);
        } catch (InterruptedException interrupted) {
          Thread.currentThread().interrupt();
        }
      });
      registered.countDown();
      return new CompletableFuture<JsonNode>();
    };
    Session.Route quick = (name, arguments, cancel, id) -> {
      other.countDown();
      return new CompletableFuture<JsonNode>();
    };
    Session session = new Session(Map.of("slow", slow, "quick", quick), null, true, List.of());
    try {
      session.notify(NEVER_ISSUED, "slow", "{}");
      assertTrue(registered.await(5, TimeUnit.SECONDS));
      // Rust's notifying thread: the cancel notice, then the next request.
      CompletableFuture.runAsync(() -> {
        session.notify(0, "__ish_cancel", "{\"id\":" + NEVER_ISSUED + "}");
        session.notify(NEVER_ISSUED + 1, "quick", "{}");
      });
      assertTrue(other.await(2, TimeUnit.SECONDS), "the next request waited for a slow on-cancel callback on Rust's notifying thread");
    } finally {
      release.countDown();
      session.release();
    }
  }

  /** A slow close function does not hold Rust's notifying thread either. */
  @Test
  void aSlowCloseFunctionDoesNotHoldTheNotifyingThread() throws Exception {
    CountDownLatch release = new CountDownLatch(1);
    CountDownLatch closing = new CountDownLatch(1);
    Session.Route close = Routes.storageClose(() -> {
      closing.countDown();
      try {
        release.await(10, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
    });
    Session session = new Session(Map.of("__ish_storage_close", close), null, true, List.of("closed"));
    try {
      CompletableFuture<Void> notified = CompletableFuture.runAsync(() -> session.notify(NEVER_ISSUED, "__ish_storage_close", "{}"));
      notified.get(2, TimeUnit.SECONDS);
      assertTrue(closing.await(5, TimeUnit.SECONDS), "the close function never ran");
    } finally {
      release.countDown();
    }
  }
}

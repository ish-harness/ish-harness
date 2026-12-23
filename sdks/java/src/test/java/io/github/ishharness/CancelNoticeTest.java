package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.Test;

/** A `__ish_cancel` notice delivered right after the request it names reaches the handler: the request is registered on the notifying thread, not by its worker. */
class CancelNoticeTest {
  @Test
  void aCancelNoticeDeliveredRightAfterTheRequestReachesTheHandler() throws Exception {
    CountDownLatch cancelled = new CountDownLatch(1);
    Session.Route route = (name, arguments, cancel, id) -> {
      cancel.onCancel(cancelled::countDown);
      return new CompletableFuture<JsonNode>();
    };
    Session session = new Session(Map.of("work", route), null, true, List.of());
    try {
      session.notify(7, "work", "{}");
      session.notify(0, "__ish_cancel", "{\"id\":7}");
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
      Cancellation request = new Cancellation(call.tokenId(), false);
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
      session.notify(7, "slow", "{}");
      assertTrue(registered.await(5, TimeUnit.SECONDS));
      // Rust's notifying thread: the cancel notice, then the next request.
      CompletableFuture.runAsync(() -> {
        session.notify(0, "__ish_cancel", "{\"id\":7}");
        session.notify(8, "quick", "{}");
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
    Session session = new Session(Map.of(), null, true, List.of("closed"));
    session.onClosed(() -> {
      closing.countDown();
      try {
        release.await(10, TimeUnit.SECONDS);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
      }
    });
    try {
      CompletableFuture<Void> notified = CompletableFuture.runAsync(() -> session.notify(0, "closed", "{}"));
      notified.get(2, TimeUnit.SECONDS);
      assertTrue(closing.await(5, TimeUnit.SECONDS), "the close function never ran");
    } finally {
      release.countDown();
    }
  }
}

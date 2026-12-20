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
}

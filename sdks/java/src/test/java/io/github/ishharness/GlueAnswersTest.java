package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.ishharness.errors.AsyncHandlerInSyncCallError;
import io.github.ishharness.errors.CancelledError;
import io.github.ishharness.errors.InvalidArgumentDetails;
import io.github.ishharness.errors.InvalidArgumentError;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.types.*;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.Test;

/** What a caller sees is what Rust answered: the glue replaces no error. */
class GlueAnswersTest {
  /** A class over a handle whose making fails with an error of the SDK, as a command to Rust about the handle would. */
  static final class Refused {
    static final InvalidArgumentError ERROR = new InvalidArgumentError("Rust refuses this handle", new InvalidArgumentDetails());

    static Refused borrow(String handle) {
      throw ERROR;
    }
  }

  @Test
  void whatMakingABorrowedHandleRaisesIsRaisedAsItIs() {
    assertSame(Refused.ERROR, assertThrows(IshError.class, () -> Wire.borrow(Refused.class).apply(Wire.str("handle"))));
  }

  @Test
  void aFailedAsyncPullFailsWithTheErrorItself() throws Exception {
    Agent agent = new Agent().withModelHandler((request, chunks) -> new ModelResponse().withContent("done"));
    Cancellation cancel = new Cancellation();
    cancel.cancel();
    try (var stream = agent.stream("go")) {
      CompletableFuture<Throwable> failed = new CompletableFuture<>();
      stream.nextAsync(new AgentStreamAdvanceRequest().withCancellation(cancel)).whenComplete((event, error) -> failed.complete(error));
      assertInstanceOf(CancelledError.class, failed.get(30, TimeUnit.SECONDS));
    }
  }

  /** A blocking call whose tool answered a future and was refused: the request's own token id and the thread that serves it. */
  private record Refusal(long token, Thread serving, CompletableFuture<String> later) {
    void end() throws InterruptedException {
      later.complete("late");
      serving.join(10_000);
      assertFalse(serving.isAlive(), "the request ended with the work");
    }
  }

  private static Refusal refused() throws Exception {
    var later = new CompletableFuture<String>();
    var told = new java.util.concurrent.CountDownLatch(1);
    var kept = new java.util.concurrent.atomic.AtomicReference<Cancellation>();
    var serving = new java.util.concurrent.atomic.AtomicReference<Thread>();
    Tool tool = new Tool("echo", "Echo", "", (arguments, cancel) -> {
      kept.set(cancel);
      serving.set(Thread.currentThread());
      cancel.onCancel(told::countDown);
      return later;
    });
    Agent agent = new Agent().withTools(java.util.List.of(tool)).withToolErrors("raise").withModelHandler((request, sink) ->
        new ModelResponse().withToolCalls(java.util.List.of(new ToolCall().withId("call_1").withName("echo")
            .withArguments(new com.fasterxml.jackson.databind.ObjectMapper().createObjectNode()))));
    var error = assertThrows(AsyncHandlerInSyncCallError.class, () -> agent.run("x"));
    assertEquals("async_handler_in_sync_call", error.getCode());
    assertTrue(told.await(10, TimeUnit.SECONDS) && kept.get().isCancelled(), "the work is told that its request is over");
    return new Refusal(kept.get().tokenId(), serving.get(), later);
  }

  /** Releasing a token id answers 0 when the id was still held and 1 when it was released already: asked of this request's own id. */
  @Test
  void aToolThatAnswersAFutureInABlockingCallIsRefusedAndKeepsItsCancellationUntilItEnds() throws Exception {
    Refusal running = refused();
    assertTrue(running.serving().isAlive(), "the request waits for the work");
    assertEquals(0, Ish.library().tokenRelease(running.token()), "the request's token is held while the work runs");
    running.end();
    Refusal ended = refused();
    ended.end();
    assertEquals(1, Ish.library().tokenRelease(ended.token()), "and released once it ended");
  }
}

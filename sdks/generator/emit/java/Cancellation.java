package io.github.ishharness;

import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

/** The cancellation primitive of the Java SDK: a call (and every handler of it) observes it; cancelling it cancels the call. The SDK never interrupts a thread. */
public final class Cancellation {
  private final CompletableFuture<Void> signal = new CompletableFuture<>();

  /** A cancellation nobody has fired. */
  public Cancellation() {}

  /** Fires the cancellation. Idempotent. */
  public void cancel() {
    signal.complete(null);
  }

  /** Whether the cancellation fired. */
  public boolean isCancelled() {
    return signal.isDone();
  }

  /** Runs `action` when the cancellation fires (at once when it already has). */
  public void onCancel(Runnable action) {
    signal.thenRun(action);
  }

  /** Waits until the cancellation fires or `timeout` seconds pass (no timeout when null); whether it fired. */
  public boolean wait(Double timeout) {
    Optional.ofNullable(timeout).map(seconds -> signal.copy().completeOnTimeout(null, (long) (seconds * 1000), TimeUnit.MILLISECONDS)).orElse(signal).join();
    return signal.isDone();
  }
}

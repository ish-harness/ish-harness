package io.github.ishharness;

import java.util.concurrent.CancellationException;
import java.util.concurrent.atomic.AtomicBoolean;

/** Cooperative cancellation signal supplied to asynchronous subagent callbacks. */
public final class SubagentCancellationToken {
  private final AtomicBoolean cancelled = new AtomicBoolean();

  /** Returns whether cancellation has been requested. */
  public boolean isCancelled() {
    return cancelled.get();
  }

  /** Throws when cancellation has been requested. */
  public void throwIfCancelled() {
    if (isCancelled()) throw new CancellationException("Subagent execution was cancelled");
  }

  boolean cancel() {
    return cancelled.compareAndSet(false, true);
  }
}

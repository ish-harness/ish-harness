package io.github.ishharness;

import java.util.concurrent.CancellationException;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicBoolean;

/** Cooperative cancellation signal for a durable host-callback workflow step. */
public final class WorkflowStepCancellationToken {
  private final AtomicBoolean cancelled = new AtomicBoolean();
  private final CopyOnWriteArrayList<Runnable> listeners = new CopyOnWriteArrayList<>();

  public boolean isCancelled() {
    return cancelled.get();
  }

  public void cancel() {
    if (!cancelled.compareAndSet(false, true)) return;
    for (Runnable listener : listeners) listener.run();
    listeners.clear();
  }

  public void throwIfCancelled() {
    if (isCancelled()) throw new CancellationException("Durable workflow step was cancelled");
  }

  AutoCloseable onCancel(Runnable listener) {
    if (isCancelled()) {
      listener.run();
      return () -> {};
    }
    listeners.add(listener);
    if (isCancelled() && listeners.remove(listener)) listener.run();
    return () -> listeners.remove(listener);
  }
}

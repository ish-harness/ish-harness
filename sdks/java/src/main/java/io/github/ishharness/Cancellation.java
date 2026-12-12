// Hand-written kernel code (with Kernel.java, size capped by check_generated.py): the public cancellation request.
package io.github.ishharness;

import java.util.concurrent.CopyOnWriteArrayList;

/** A cancellation request a caller can fire from any thread; a run given it is cancelled in Rust. */
public final class Cancellation {
  private final CopyOnWriteArrayList<Runnable> hooks = new CopyOnWriteArrayList<>();
  private volatile boolean cancelled;

  public boolean isCancelled() {
    return cancelled;
  }

  public void cancel() {
    cancelled = true;
    hooks.forEach(Runnable::run);
  }

  Runnable register(Runnable hook) {
    hooks.add(hook);
    if (cancelled) hook.run();
    return () -> hooks.remove(hook);
  }
}

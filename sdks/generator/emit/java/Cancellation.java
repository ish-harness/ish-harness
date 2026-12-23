package io.github.ishharness;

import java.lang.ref.Cleaner;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.internal.Kernel;
import io.github.ishharness.internal.Native;
import java.util.ArrayList;
import java.util.List;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

/**
 * The cancellation primitive of the Java SDK: a call (and every handler of it) observes it; cancelling it cancels the call. It owns one Rust token:
 * `cancel()` cancels that token and `isCancelled()` reads the state Rust holds, so a handler that polls sees a cancel delivered while it runs. A call
 * given the Cancellation runs under that token. The SDK never interrupts a thread.
 */
public final class Cancellation {
  private static final Cleaner CLEANER = Cleaner.create();

  private final CompletableFuture<Void> signal = new CompletableFuture<>();
  private final List<Runnable> listeners = new ArrayList<>();
  private boolean fired;
  private Native lib;
  private long id;
  private Cleaner.Cleanable cleanable;
  private long parent;
  private boolean blocking;

  /** A cancellation nobody has fired. */
  public Cancellation() {}

  /** The cancellation a handler receives: its own token (fired by the notice of its request) and the token of its call. */
  Cancellation(long parent, boolean blocking) {
    this.parent = parent;
    this.blocking = blocking;
  }

  /** Whether the call this handler's request belongs to is blocking. */
  boolean blocking() {
    return blocking;
  }

  /** The id of the Rust token, created on first use. */
  synchronized long tokenId() {
    if (id == 0) {
      lib = Kernel.load();
      id = lib.tokenCreate();
      cleanable = CLEANER.register(this, new Release(lib, id));
    }
    return id;
  }

  /** Releases the Rust token now (the cancellation is then not cancelled). */
  synchronized void release() {
    Optional.ofNullable(cleanable).ifPresent(Cleaner.Cleanable::clean);
  }

  /** Fires the cancellation. Idempotent. */
  public void cancel() {
    long token = tokenId();
    List<Runnable> toRun;
    synchronized (this) {
      lib.tokenCancel(token);
      if (fired) {
        return;
      }
      fired = true;
      toRun = List.copyOf(listeners);
      listeners.clear();
    }
    signal.complete(null);
    for (Runnable action : toRun) {
      action.run();
    }
  }

  /** Whether the cancellation fired: Rust's token state, read through the native call. */
  public boolean isCancelled() {
    long token = tokenId();
    return lib.tokenIsCancelled(token) || (parent != 0 && lib.tokenIsCancelled(parent));
  }

  /** Runs `action` when the cancellation fires (at once when it already has); returns an unsubscribe handle. */
  public Runnable onCancel(Runnable action) {
    boolean already;
    synchronized (this) {
      already = fired || isCancelled();
      if (!already) {
        listeners.add(action);
      }
    }
    if (already) {
      action.run();
      return () -> {};
    }
    return () -> {
      synchronized (this) {
        listeners.remove(action);
      }
    };
  }

  /**
   * Waits until the cancellation fires or `timeout` seconds pass (no timeout: the longest wait); whether it fired. Rust decides how long the wait
   * lasts (`ish_ffi_union_variant("WaitTimeout", ..)`): a negative or non-finite timeout is its invalid_argument error and a timeout beyond the
   * longest delay a host timer accepts waits that long.
   */
  public boolean %%WAIT%%(Double timeout) {
    long limit = Wire.waitMilliseconds(timeout);
    if (isCancelled()) {
      return true; // read once: the call may end meanwhile
    }
    signal.copy().completeOnTimeout(null, limit, TimeUnit.MILLISECONDS).join();
    return isCancelled();
  }

  /** Waits until the cancellation fires (the longest wait); whether it fired. The same as `%%WAIT%%(null)`. */
  public boolean %%WAIT%%() {
    return %%WAIT%%(null);
  }

  /** Releases a token once, whoever asks first (the owner or the cleaner). */
  private static final class Release implements Runnable {
    private final Native lib;
    private final long id;

    Release(Native lib, long id) {
      this.lib = lib;
      this.id = id;
    }

    @Override
    public void run() {
      lib.tokenRelease(id);
    }
  }
}

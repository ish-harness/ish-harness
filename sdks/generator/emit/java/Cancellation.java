package io.github.ishharness;

import java.lang.ref.Cleaner;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.internal.Kernel;
import io.github.ishharness.internal.Native;
import java.util.HashMap;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Optional;

/**
 * The cancellation primitive of the Java SDK: a call (and every handler of it) observes it; cancelling it cancels the call. It owns one Rust token:
 * `cancel()` cancels that token and `isCancelled()` reads the state Rust holds, so a handler that polls sees a cancel delivered while it runs. A call
 * given the Cancellation runs under that token. The SDK never interrupts a thread.
 */
public final class Cancellation {
  private static final Cleaner CLEANER = Cleaner.create();

  private final Map<Long, Runnable> listeners = new HashMap<>();
  private long subscriptions;
  private Native lib;
  private long id;
  private final long parent;

  private Cleaner.Cleanable cleanable;

  /** A cancellation nobody has fired. */
  public Cancellation() { this(0); }

  /** The cancellation a handler receives: its own token (fired by the notice of its request) and the token of its call. */
  Cancellation(long parent) {
    this.parent = parent;
    if (parent != 0) tokenId();
  }

  /** The id of the Rust token, created on first use. */
  synchronized long tokenId() {
    if (id == 0) {
      lib = Kernel.load();
      id = Wire.readEnvelope(lib.unionVariant("ChildToken", Long.toUnsignedString(parent))).path("id").longValue();
      subscriptions = Wire.readEnvelope(lib.unionVariant("HostListeners", "{\"action\":\"new\",\"token\":" + Long.toUnsignedString(id) + "}")).path("id").longValue();
      cleanable = CLEANER.register(this, new Release(lib, id, subscriptions));
    }
    return id;
  }

  /** Releases the Rust token now, its cell included (the cancellation is then not cancelled). */
  synchronized void release() {
    Optional.ofNullable(cleanable).ifPresent(Cleaner.Cleanable::clean);
  }

  /** Releases the id of the Rust token at the end of a request: whoever keeps the Cancellation still reads and cancels it. */
  synchronized void releaseId() {
    Optional.of(id).filter(minted -> minted != 0).ifPresent(minted -> lib.tokenRelease(minted));
  }

  private JsonNode command(String action, Long subscription) {
    ObjectNode request = Wire.object().put("action", action).put("id", subscriptions);
    if (subscription != null) request.put("subscription", subscription);
    try {
      return Wire.readEnvelope(lib.unionVariant("HostListeners", Wire.text(request)));
    } finally {
      java.lang.ref.Reference.reachabilityFence(this);
    }
  }

  /** Fires the cancellation. Idempotent. */
  public void cancel() { fire(Runnable::run); }

  /** Cancels the token and gives each callback registered on it to `run`. */
  void fire(java.util.function.Consumer<Runnable> run) {
    tokenId();
    List<Runnable> fired = new ArrayList<>();
    synchronized (this) {
      for (JsonNode key : command("cancel", null).path("subscriptions")) {
        fired.add(listeners.remove(key.longValue()));
      }
    }
    fired.forEach(run);
  }

  /** Whether the cancellation fired: Rust's token state. */
  public boolean isCancelled() {
    long token = tokenId();
    try {
      return lib.tokenIsCancelled(token);
    } finally {
      java.lang.ref.Reference.reachabilityFence(this);
    }
  }

  /** Runs `action` when the cancellation fires (at once when it already has); returns an unsubscribe handle. */
  public Runnable onCancel(Runnable action) {
    tokenId();
    Long key;
    synchronized (this) {
      JsonNode id = command("add", null).path("subscription");
      key = id.isNull() ? null : id.longValue();
      if (key != null) listeners.put(key, action);
    }
    if (key == null) { action.run(); return () -> {}; }
    return () -> {
      synchronized (this) {
        command("remove", key);
        listeners.remove(key);
      }
    };
  }

  /** Waits until cancellation or the Rust-validated timeout elapses. */
  public boolean %%WAIT%%(Double timeout) {
    long limit = Wire.readEnvelope(Kernel.load().unionVariant("WaitTimeout", Wire.text(Wire.real(timeout)))).path("milliseconds").longValue();
    tokenId();
    ObjectNode request = Wire.object().put("action", "wait").put("id", subscriptions).put("milliseconds", limit);
    try {
      return Wire.readEnvelope(lib.unionVariant("HostListeners", Wire.text(request))).booleanValue();
    } finally {
      java.lang.ref.Reference.reachabilityFence(this);
    }
  }

  /** Waits until the cancellation fires (the longest wait); whether it fired. The same as `%%WAIT%%(null)`. */
  public boolean %%WAIT%%() {
    return %%WAIT%%(null);
  }

  /** Releases a token once, whoever asks first (the owner or the cleaner). */
  private static final class Release implements Runnable {
    private final Native lib;
    private final long id;
    private final long subscriptions;

    Release(Native lib, long id, long subscriptions) {
      this.lib = lib;
      this.id = id;
      this.subscriptions = subscriptions;
    }

    @Override
    public void run() {
      io.github.ishharness.internal.Errors.unheard(() -> {
        Wire.readEnvelope(lib.unionVariant("HostListeners", "{\"action\":\"dispose\",\"id\":" + Long.toUnsignedString(subscriptions) + "}"));
        lib.tokenRelease(id);
      });
    }
  }
}

package io.github.ishharness;

import java.lang.ref.Cleaner;
import java.util.concurrent.atomic.AtomicBoolean;

/** The handle of a class: released by `close` (when owned) or, as the finalizer, when the class is garbage collected. */
final class HandleCell {
  private static final Cleaner CLEANER = Cleaner.create();

  private final %%CLIENT%% client;
  private final String id;
  private final boolean owned;
  private final String label;
  private final String subject;
  private final AtomicBoolean closed = new AtomicBoolean();

  HandleCell(%%CLIENT%% client, String id, boolean owned, String label) {
    this(client, id, owned, label, "handle");
  }

  /** A handle whose closed state Rust words by its own subject (a stream is `stream_closed`, not `handle_closed`). */
  HandleCell(%%CLIENT%% client, String id, boolean owned, String label, String subject) {
    this.subject = subject;
    this.client = client;
    this.id = id;
    this.owned = owned;
    this.label = label;
    if (owned) {
      CLEANER.register(this, new Release(client, id, closed));
    }
  }

  /** Whether the handle was closed. */
  boolean isClosed() {
    return closed.get();
  }

  /** The handle id; a closed handle fails with Rust's `handle_closed` error. */
  String id() {
    if (closed.get()) {
      throw client.require(subject, "closed", label);
    }
    return id;
  }

  /** Releases the handle when this class owns it. Idempotent. */
  void close() {
    if (!closed.getAndSet(true) && owned) {
      client.closeHandle(id);
    }
  }

  /** The finalizer: releases the handle once, best effort, never raising. */
  private static final class Release implements Runnable {
    private final %%CLIENT%% client;
    private final String id;
    private final AtomicBoolean closed;

    Release(%%CLIENT%% client, String id, AtomicBoolean closed) {
      this.client = client;
      this.id = id;
      this.closed = closed;
    }

    @Override
    public void run() {
      if (closed.getAndSet(true)) {
        return;
      }
      try {
        client.closeHandle(id);
      } catch (RuntimeException ignored) {
        // a finalizer never raises
      }
    }
  }
}

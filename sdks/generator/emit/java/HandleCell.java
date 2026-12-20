package io.github.ishharness;

import io.github.ishharness.errors.IshError;
import java.lang.ref.Cleaner;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Supplier;

/** The handle of a class: made by Rust on the first call that needs it (the class's members are the creator's request), released by `close` or, as the finalizer, when the class is garbage collected. */
final class HandleCell {
  private static final Cleaner CLEANER = Cleaner.create();

  private final Supplier<String> creator;
  private final String label;
  private final String subject;
  private final AtomicReference<String> id = new AtomicReference<>();
  private final AtomicBoolean closed = new AtomicBoolean();
  private boolean borrowed;

  /** A handle `creator` makes on first use. */
  HandleCell(Supplier<String> creator, String label) {
    this(creator, label, "handle");
  }

  /** A handle whose closed state Rust words by its own subject (a stream is `stream_closed`, not `handle_closed`). */
  HandleCell(Supplier<String> creator, String label, String subject) {
    this.creator = creator;
    this.label = label;
    this.subject = subject;
  }

  /** A cell over a handle Rust already made (the answer of the call that returns it); `close` releases it. */
  static HandleCell of(String handle, String label) {
    return of(handle, label, "handle");
  }

  /** A cell over a handle another object owns: closing it or dropping it never releases the handle. */
  static HandleCell borrowed(String handle, String label) {
    HandleCell cell = new HandleCell(() -> handle, label, "handle");
    cell.id.set(handle);
    cell.borrowed = true;
    return cell;
  }

  /** A cell over a handle Rust already made, whose closed state Rust words by `subject`. */
  static HandleCell of(String handle, String label, String subject) {
    HandleCell cell = new HandleCell(() -> handle, label, subject);
    cell.id();
    return cell;
  }

  /** Whether the handle was closed. */
  boolean isClosed() {
    return closed.get();
  }

  /** Whether Rust made the handle yet. */
  boolean isCreated() {
    return id.get() != null;
  }

  /** The handle id, made on first use; a closed handle fails with Rust's `handle_closed` error. */
  synchronized String id() {
    if (closed.get()) {
      throw Ish.require(subject, "closed", label);
    }
    if (id.get() == null) {
      id.set(creator.get());
      CLEANER.register(this, new Release(id, closed));
    }
    return id.get();
  }

  /** Releases the handle if Rust made it. Idempotent. */
  void close() {
    String made = id.get();
    if (!borrowed && !closed.getAndSet(true) && made != null) {
      Ish.closeHandle(made);
    }
  }

  /** The finalizer: releases the handle once, best effort, never raising. */
  private static final class Release implements Runnable {
    private final AtomicReference<String> id;
    private final AtomicBoolean closed;

    Release(AtomicReference<String> id, AtomicBoolean closed) {
      this.id = id;
      this.closed = closed;
    }

    @Override
    public void run() {
      if (closed.getAndSet(true)) {
        return;
      }
      try {
        Ish.closeHandle(id.get());
      } catch (RuntimeException ignored) {
        // a finalizer never raises
      }
    }
  }
}

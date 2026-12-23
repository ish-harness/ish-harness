package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.lang.ref.Cleaner;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;

/** The handle of a class: Rust made it when the class was constructed (the class's members are the creator's request); closed by `close` or, as the finalizer, told to Rust as no longer referred to (`handle.release`) when the class is garbage collected. */
final class HandleCell implements AutoCloseable {
  private static final Cleaner CLEANER = Cleaner.create();

  private final String label;
  private final String subject;
  private final AtomicReference<String> id = new AtomicReference<>();
  private final AtomicBoolean closed = new AtomicBoolean();
  private final boolean borrowed;

  private HandleCell(String handle, String label, String subject, boolean borrowed) {
    this.label = label;
    this.subject = subject;
    this.borrowed = borrowed;
    this.id.set(handle);
    if (!borrowed) {
      CLEANER.register(this, new Release(id, closed));
    }
  }

  /** A cell over a handle Rust already made (the creator's answer, or the answer of the call that returns it); `close` releases it. */
  static HandleCell of(String handle, String label) {
    return of(handle, label, "handle");
  }

  /** A cell over a handle another object owns: closing it or dropping it never releases the handle. */
  static HandleCell borrowed(String handle, String label) {
    return new HandleCell(handle, label, "handle", true);
  }

  /** A cell over a handle Rust already made, whose closed state Rust words by `subject` (a stream is `stream_closed`, not `handle_closed`). */
  static HandleCell of(String handle, String label, String subject) {
    return new HandleCell(handle, label, subject, false);
  }

  /** Whether the handle was closed. */
  boolean isClosed() {
    return closed.get();
  }

  /** The handle id; a closed handle fails with Rust's `handle_closed` error. */
  String id() {
    if (closed.get()) {
      throw Ish.require(subject, "closed", label);
    }
    return id.get();
  }

  private volatile JsonNode answer;

  /** What Rust answered to the close; null before it. */
  JsonNode closeAnswer() {
    return answer;
  }

  /** Releases the handle if Rust made it. Idempotent. */
  @Override
  public void close() {
    String made = id.get();
    if (!borrowed && !closed.getAndSet(true) && made != null) {
      answer = Ish.closeHandle(made);
    }
  }

  /** Tells Rust the SDK no longer refers to the handle, as the finalizer does. The cell is closed from then on. */
  void release() {
    if (!borrowed) {
      new Release(id, closed).run();
    }
  }

  /** The finalizer: tells Rust the SDK no longer refers to the handle, once, best effort, never raising. */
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
        Ish.releaseHandle(id.get());
      } catch (RuntimeException ignored) {
        // a finalizer never raises
      }
    }
  }
}

package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Wire;

/** Runs the completion entry points of the native library. */
final class Calls {
  private Calls() {}

  /** Runs a completion entry point to its end: the session serves its host requests until Rust's `__ish_done` notice delivers the envelope. The call runs under the token of `cancel`. */
  static JsonNode run(String entry, JsonNode payload, Session session, Cancellation cancel, int mask) {
    try {
      start(entry, payload, session, cancel, mask);
      return Wire.readEnvelope(Ish.library(), session.done.join());
    } catch (IshError error) {
      session.release();
      session.withCause(error);
      throw error;
    }
  }

  /** Starts a completion entry point on a Rust thread and returns at once; the caller waits on the session's completion future. A blocking call (not the async form) is marked so Rust serves its handlers one at a time. */
  static void start(String entry, JsonNode payload, Session session, Cancellation cancel, int mask) {
    long token = cancel == null ? 0 : cancel.tokenId();
    session.callToken(token);
    try {
      Ish.library().spawn(entry, Wire.text(payload), session, session.key, token, 0, mask | session.blockingMask());
    } catch (RuntimeException error) {
      // Rust never notifies a call it did not start: the session ends here.
      session.release();
      throw error;
    }
  }

  /** Closes an object nobody gets, because the call that made it failed after all (null: it made none). The error of that call is the one raised. */
  static void discard(AutoCloseable made) {
    try (made) {
      // closed on the way out
    } catch (Exception ignored) {
      // the caller raises its own error
    }
  }

  /** Opens a retained session: the entry point returns the opened object at once and the session lives until its closed notice. */
  static JsonNode open(String entry, JsonNode payload, Session session) {
    try {
      return Wire.readEnvelope(Ish.library().open(entry, Wire.text(payload), session.key, 0));
    } catch (IshError error) {
      session.release();
      throw error;
    }
  }
}

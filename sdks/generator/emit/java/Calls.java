package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Kernel;
import io.github.ishharness.internal.Wire;
import java.util.Arrays;
import java.util.Map;

/** Runs the completion entry points of the native library. */
final class Calls {
  private Calls() {}

  /** Runs a completion entry point to its end: the session serves its host requests until Rust's `__ish_done` notice delivers the envelope. The call runs under the token of `cancel`. */
  static JsonNode run(String entry, JsonNode payload, Session session, Cancellation cancel, int mask) {
    return run(entry, Wire.text(payload), session, cancel, mask);
  }

  /** The completion envelope of `operation`, as Rust writes it, with `registration` when it names the functions served. */
  static String envelope(String operation, JsonNode request, Map<String, Object> registration) {
    var input = Wire.fromPlain(Arrays.asList(operation, Wire.text(request), registration));
    return Wire.readEnvelope(Kernel.load().unionVariant("CallEnvelope", Wire.text(input))).path("text").asText();
  }

  static JsonNode run(String entry, String payload, Session session, Cancellation cancel, int mask) {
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
  static void start(String entry, String payload, Session session, Cancellation cancel, int mask) {
    long token = cancel == null ? 0 : cancel.tokenId();
    session.callToken(token);
    try {
      Ish.library().spawn(entry, payload, session, session.key, token, 0, session.callMask(mask));
    } catch (RuntimeException error) {
      // Rust never notifies a call it did not start: the session ends here.
      session.release();
      throw error;
    }
  }

  /** Opens a retained session: the entry point returns the opened object at once and the session lives until its closed notice. */
  static JsonNode open(String entry, JsonNode payload, Session session) {
    try {
      JsonNode data = Wire.readEnvelope(Ish.library().open(entry, Wire.text(payload), session.key, 0));
      Wire.readEnvelope(Ish.library().unionVariant("OpenedHandle", Wire.text(data))); // an answer without a handle retains nothing
      return data;
    } catch (IshError error) {
      session.release();
      throw error;
    }
  }
}

package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.concurrent.CompletableFuture;

/** Runs the completion entry points of the native library. */
final class Calls {
  private Calls() {}

  /** Runs a completion entry point to its end: the session serves its host requests until Rust's `__ish_done` notice delivers the envelope. The call runs under the token of `cancel`. */
  static JsonNode run(%%CLIENT%% client, String entry, JsonNode payload, Session session, Cancellation cancel, int mask) {
    try {
      start(client, entry, payload, session, cancel, mask);
      return Json.readEnvelope(client.library(), session.done.join());
    } catch (IshException error) {
      session.release();
      session.withCause(error);
      throw error;
    }
  }

  /** Starts a completion entry point on a Rust thread and returns at once; the caller waits on `session.done`. A blocking call (not the async form) is marked so Rust serves its handlers one at a time. */
  static void start(%%CLIENT%% client, String entry, JsonNode payload, Session session, Cancellation cancel, int mask) {
    long token = cancel == null ? 0 : cancel.tokenId();
    session.callToken(token);
    client.library().spawn(entry, Json.text(payload), session, token, 0, mask | session.blockingMask());
  }

  /** Opens a retained session: the entry point returns the opened object at once and the session lives until its closed notice. */
  static JsonNode open(%%CLIENT%% client, String entry, JsonNode payload, Session session) {
    try {
      return Json.readEnvelope(client.library().open(entry, Json.text(payload), session.key, 0));
    } catch (IshException error) {
      session.release();
      throw error;
    }
  }
}

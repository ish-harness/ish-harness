package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.concurrent.CompletableFuture;

/** Runs the completion entry points of the native library. */
final class Calls {
  private Calls() {}

  /** Runs a completion entry point to its end: the session serves its host requests until Rust's `__ish_done` notice delivers the envelope. */
  static JsonNode run(IshClient client, String entry, JsonNode payload, Session session, CompletableFuture<Void> cancel, int mask) {
    try (NativeToken token = new NativeToken(client.library(), cancel, session)) {
      client.library().spawn(entry, Json.text(payload), session, token.id, 0, mask);
      return Json.open(session.done.join());
    } catch (IshException error) {
      session.release();
      throw session.withCause(error);
    }
  }

  /** Starts a completion entry point on a Rust thread and returns at once; the caller waits on `session.done`. */
  static NativeToken start(IshClient client, String entry, JsonNode payload, Session session, CompletableFuture<Void> cancel, int mask) {
    NativeToken token = new NativeToken(client.library(), cancel, session);
    client.library().spawn(entry, Json.text(payload), session, token.id, 0, mask);
    return token;
  }

  /** Opens a retained session: the entry point returns the opened object at once and the session lives until its closed notice. */
  static JsonNode open(IshClient client, String entry, JsonNode payload, Session session) {
    try {
      return Json.open(client.library().open(entry, Json.text(payload), session.key, 0));
    } catch (IshException error) {
      session.release();
      throw error;
    }
  }
}

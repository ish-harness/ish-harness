package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.internal.HostErrors;
import io.github.ishharness.internal.Native;
import io.github.ishharness.internal.Wire;
import java.util.Map;

/** The chunk sink of a host model: partial text of the answer, streamed to Rust before the handler returns the final value. */
public final class ModelChunks {
  private final Native lib;
  private final long id;

  ModelChunks(Native lib, long id) {
    this.lib = lib;
    this.id = id;
  }

  /** Sends one partial text of the answer; the handler's result is the final value. A chunk Rust refuses raises its `chunk_refused` error (Rust names the reason from the status). */
  public void send(String text) {
    int status = lib.callbackChunk(id, text);
    if (!Wire.hostAccepted("chunk", status)) {
      Map<String, JsonNode> refused = Map.of("status", Wire.integer((long) status));
      throw HostErrors.raise("chunk_refused", refused, null);
    }
  }
}

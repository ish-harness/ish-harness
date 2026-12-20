package io.github.ishharness;

import io.github.ishharness.internal.Native;

/** The chunk sink of a host model: partial text of the answer, streamed to Rust before the handler returns the final value. */
public final class ModelChunks {
  private final Native lib;
  private final long id;

  ModelChunks(Native lib, long id) {
    this.lib = lib;
    this.id = id;
  }

  /** Sends one partial text of the answer; the handler's result is the final value. */
  public void send(String text) {
    lib.callbackChunk(id, text);
  }
}

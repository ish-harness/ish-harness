package io.github.ishharness;

import io.github.ishharness.internal.HostErrors;
import io.github.ishharness.internal.Native;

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
    HostErrors.checkStatus("chunk", lib.callbackChunk(id, text));
  }
}

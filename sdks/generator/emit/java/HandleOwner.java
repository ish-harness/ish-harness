package io.github.ishharness.internal;

/** An object that owns a Rust handle: what a member of another value passes to Rust is the handle's id. */
public interface HandleOwner {
  /** The handle id; the object makes its handle first when it has none. */
  String handleId();
}

package io.github.ishharness;

import java.util.Optional;
import java.util.concurrent.CompletableFuture;

/** The cancellation primitive of a call bridged to a native token for the length of the call. */
final class NativeToken implements AutoCloseable {
  /** The id of the native token. */
  final long id;

  private final Native lib;

  NativeToken(Native lib, CompletableFuture<Void> cancel, Session session) {
    this.lib = lib;
    this.id = lib.tokenCreate();
    Optional.ofNullable(cancel).ifPresent(primitive -> primitive.whenComplete((value, error) -> fire(session)));
  }

  private void fire(Session session) {
    lib.tokenCancel(id);
    session.cancelAll();
  }

  @Override
  public void close() {
    lib.tokenRelease(id);
  }
}

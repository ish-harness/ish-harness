package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertDoesNotThrow;

import org.junit.jupiter.api.Test;

class StorageCloseTest {
  static class CloseFailure extends RuntimeException {
    CloseFailure() { super("disk close failed"); }

    @Override public String toString() { throw new IllegalStateException("unreadable text"); }
  }

  @Test
  void reportsTheMessageWhenTheCloseHookFails() {
    assertDoesNotThrow(() -> Routes.storageClosed(() -> { throw new CloseFailure(); }));
  }
}

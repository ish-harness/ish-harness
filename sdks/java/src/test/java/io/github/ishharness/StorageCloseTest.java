package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import io.github.ishharness.errors.IshError;
import org.junit.jupiter.api.Test;

class StorageCloseTest {
  static class CloseFailure extends RuntimeException {
    CloseFailure() { super("disk close failed"); }

    @Override public String toString() { throw new IllegalStateException("unreadable text"); }
  }

  @Test
  void theCallerOfCloseGetsTheMessageWhenTheCloseHookFails() {
    var store = new Persistence(new PersistenceOptions().withStorage(request -> null).withStorageClose(() -> { throw new CloseFailure(); }));
    var error = assertThrows(IshError.class, store::close);
    assertEquals("disk close failed", error.getMessage());
    store.close();
  }
}

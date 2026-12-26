package io.github.ishharness;

import org.junit.jupiter.api.Test;

class CreatorSelectionTest {
  @Test
  void storageCreatorIgnoresFilePath() {
    try (Persistence store = new Persistence(new PersistenceOptions()
        .withPath("missing-directory/ignored.db").withCapacity(8)
        .withStorage(request -> null))) {
      // Closing releases the retained storage function.
    }
  }
}

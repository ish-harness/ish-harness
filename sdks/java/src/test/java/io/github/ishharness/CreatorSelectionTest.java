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

  @Test
  void creatorMemberOfClosedSandbox() {
    try (Sandbox sandbox = new Sandbox(new SandboxOptions().withRootDir(System.getProperty("java.io.tmpdir")))) {
      org.junit.jupiter.api.Assertions.assertNotNull(sandbox.getRootDir());
      sandbox.close();
      var error = org.junit.jupiter.api.Assertions.assertThrows(
          io.github.ishharness.errors.IshError.class, sandbox::getRootDir);
      org.junit.jupiter.api.Assertions.assertEquals("handle_closed", error.getCode());
    }
  }
}

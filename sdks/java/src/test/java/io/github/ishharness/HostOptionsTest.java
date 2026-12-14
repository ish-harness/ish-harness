package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import java.util.Map;
import org.junit.jupiter.api.Test;

class HostOptionsTest {
  @Test
  void anOptionAPrimitiveDoesNotTakeIsRefusedByRust() {
    var error = assertThrows(InvalidArgumentException.class,
        () -> new IshClient.HostSubagent("n", "d", (IshClient.HostSubagentHandler) (task, context, token) -> "x", Map.of("bogus", 1)));
    assertEquals("unknown option 'bogus'; options are [requires_approval, return_direct]", error.getMessage());
  }
}

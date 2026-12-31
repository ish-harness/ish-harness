package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;

import io.github.ishharness.errors.IshError;
import java.util.Map;
import java.util.Optional;
import org.junit.jupiter.api.Test;

class CustomCodeTest {
  @Test
  void aConstructedErrorKeepsTheCodeItWasGiven() {
    IshError error = new IshError("boom", Optional.of("custom_code"), Map.of());
    assertEquals("custom_code", error.getCode());
    assertEquals("boom", error.getMessage());
  }
}

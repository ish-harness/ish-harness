package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Wire;
import org.junit.jupiter.api.Test;

class CauseTest {
  @Test
  void theCauseOfAFailureEnvelopeIsTheErrorsCause() {
    IshError error = assertThrows(IshError.class, () -> Wire.readEnvelope("{\"ok\":false,\"error\":\"no\",\"code\":\"decode_failed\",\"details\":{},\"cause\":\"why it failed\"}"));
    assertEquals("why it failed", error.getCause().getMessage());
  }
}

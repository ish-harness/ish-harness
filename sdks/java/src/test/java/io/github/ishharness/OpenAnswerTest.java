package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Wire;
import org.junit.jupiter.api.Test;

/** The answer of an open call stays raw in the handle cell: a member is decoded when it is read. */
class OpenAnswerTest {
  @Test
  void aBadMemberIsDecodeFailedWhenItIsReadAndTheObjectCloses() throws Exception {
    var constructor = Fleet.class.getDeclaredConstructor(HandleCell.class);
    constructor.setAccessible(true);
    Fleet fleet = constructor.newInstance(HandleCell.answered("cycle_detector_unknown", "Fleet", Wire.object().put("warnings", 5)));
    IshError error = assertThrows(IshError.class, fleet::warnings);
    assertEquals("decode_failed", error.getCode());
    fleet.close();
  }
}

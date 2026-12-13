package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import org.junit.jupiter.api.Test;

/** A newer libish_core may add response members and enum values; typed responses must still decode. Hand-written test. */
class ForwardCompatibilityTest {
  @Test
  void responsesIgnoreNewMembersAndDecodeNewEnumValuesAsUnknown() throws Exception {
    var node = IshJson.parse("{\"status\":\"rerouted\",\"result\":{\"a\":1},\"added_in_a_newer_rust\":[1,2]}");
    A2aMessageSendResponse response = IshClient.decode(node, A2aMessageSendResponse.class);
    assertEquals(A2aMessageSendResponseStatus.UNKNOWN_VALUE, response.status());
    assertEquals(java.util.Map.of("a", 1), response.result());
    assertEquals(A2aMessageSendResponseStatus.DISPATCHED, IshClient.decode(IshJson.parse("{\"status\":\"dispatched\"}"), A2aMessageSendResponse.class).status());
    assertNull(A2aMessageSendResponseStatus.UNKNOWN_VALUE.value());
  }

  @Test
  void requestsStayStrict() {
    assertThrows(IllegalArgumentException.class, () -> IshJson.MAPPER.convertValue(java.util.Map.of("handle", "h", "surprise", 1), A2aHistoryRequest.class));
    assertThrows(IllegalArgumentException.class, () -> PersistenceOpenConnectorRequestMode.fromValue("no-such-mode"));
  }
}

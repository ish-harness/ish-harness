package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import org.junit.jupiter.api.Test;

/** A newer libish_core may add response members and enum values; typed responses must still decode. Hand-written test. */
class ForwardCompatibilityTest {
  @Test
  void responsesIgnoreNewMembersAndCarryNewEnumValuesAsTheirString() throws Exception {
    var node = IshJson.parse("{\"status\":\"rerouted\",\"result\":{\"a\":1},\"added_in_a_newer_rust\":[1,2]}");
    A2aMessageSendResponse response = IshClient.decode(node, A2aMessageSendResponse.class);
    assertEquals("rerouted", response.status().value());
    assertEquals(java.util.Map.of("a", 1), response.result());
    assertEquals(A2aMessageSendResponseStatus.DISPATCHED, IshClient.decode(IshJson.parse("{\"status\":\"dispatched\"}"), A2aMessageSendResponse.class).status());
  }

  @Test
  void requestsRefuseUnknownMembersAndLeaveEnumValuesToRust() {
    assertThrows(IllegalArgumentException.class, () -> IshJson.MAPPER.convertValue(java.util.Map.of("handle", "h", "surprise", 1), A2aHistoryRequest.class));
    // A request value the SDK does not know is carried to Rust, which validates it.
    assertEquals("no-such-mode", PersistenceOpenConnectorRequestMode.fromValue("no-such-mode").value());
    assertSame(PersistenceOpenConnectorRequestMode.values()[0], PersistenceOpenConnectorRequestMode.fromValue(PersistenceOpenConnectorRequestMode.values()[0].value()));
  }
}

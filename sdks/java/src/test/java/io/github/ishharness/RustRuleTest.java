package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.HostErrors;
import io.github.ishharness.internal.Wire;
import java.lang.reflect.InvocationTargetException;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** What Rust decides and Java only passes on: a tool call's arguments and the cause of an error answer. */
class RustRuleTest {
  @Test
  void toolArgumentsAreReadByRustsRule() {
    assertEquals(0, Wire.asObjectNode(null).size());
    assertEquals(0, Wire.asObjectNode(NullNode.getInstance()).size());
    assertEquals(1, Wire.asObjectNode(Wire.object().put("a", 1)).path("a").intValue());
    ArrayNode list = Wire.object().putArray("list").add(1);
    assertEquals("invalid_argument", assertThrows(IshError.class, () -> Wire.asObjectNode(list)).getCode());
  }

  @Test
  void aHostErrorWithoutAMessageIsNamedByRust() {
    try (var flow = new Workflow("w", null)) {
      var error = assertThrows(IshError.class, () -> flow.runStep("s", "k", (arguments, cancellation) -> { throw new UnsupportedOperationException(); }));
      assertTrue(error.getMessage().contains("UnsupportedOperationException"), error.getMessage());
    }
  }

  @Test
  void aNameNoRouteServesIsRefusedByRust() throws Exception {
    var session = new Session(Map.of(), null, true, List.of());
    try {
      var route = Session.class.getDeclaredMethod("route", String.class);
      route.setAccessible(true);
      var refused = assertThrows(InvocationTargetException.class, () -> route.invoke(session, "missing"));
      assertTrue(refused.getCause() instanceof IshError);
    } finally {
      session.release();
    }
  }

  @Test
  void aNullCauseIsNoCause() {
    var error = assertThrows(IshError.class, () -> Wire.readEnvelope("{\"ok\":false,\"error\":\"x\",\"code\":\"invalid_argument\",\"cause\":null}"));
    assertNull(error.getCause());
  }

  @Test
  void aPrimitiveWithNoExecutorIsForwardedToRust() {
    Tool tool = new Tool("lookup", "Look up", "").withOperation("context.get").withBasePayload(Map.of("key", "k")).withArgumentsField("args");
    Agents.Host host = new Agents.Host(List.of(tool), null, null, null, null, null, null, null, null, null, null);
    Agents.Composed composed = Agents.compose(Wire.object().put("user_prompt", "go"), List.of(host));
    JsonNode sent = composed.request().path("tools").get(0);
    assertEquals("lookup", sent.path("name").asText());
    assertEquals("context.get", sent.path("operation").asText());
    assertEquals("args", sent.path("arguments_field").asText());
    assertEquals("k", sent.path("base_payload").path("key").asText());
    assertFalse(composed.routes().containsKey("lookup"));
  }

  @Test
  void onceTheLibraryIsLoadedRustWordsItsOwnFailureToAnswer() {
    Wire.asObjectNode(NullNode.getInstance());
    IshError error = HostErrors.raise("native_null", Map.of(), null);
    assertEquals("native_null", error.getCode());
    assertEquals("native call returned NULL", error.getMessage());
  }
}

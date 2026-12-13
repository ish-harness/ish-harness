package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Library loading, typed handles, facades, the error envelope and the registries. Hand-written test. */
class SmokeTest {
  @Test
  void loadsLibraryAndChecksAbiMajor() {
    try (IshClient client = new IshClient()) {
      assertEquals(NativeLib.ABI_MAJOR, client.abiVersion() >> 16);
    }
    assertThrows(RuntimeException.class, () -> new NativeLib("/nonexistent/libish_core.dylib"));
  }

  @Test
  void typedHandleRoundTrip() {
    try (IshClient client = new IshClient()) {
      ContextHandle handle = client.contextCreateHandle();
      assertFalse(handle.id().isEmpty());
      handle.set(ContextSetRequest.builder().key("k").value(Map.of("a", 1)).build());
      Object value = handle.get(ContextGetRequest.builder().key("k").build()).entry().value();
      assertEquals(Map.of("a", 1), value);
      handle.close();
      handle.close(); // idempotent: Rust is asked once
      IshException error = assertThrows(IshException.class,
          () -> client.contextGet(ContextGetRequest.builder().handle(handle.id()).key("k").build()));
      assertFalse(error.getMessage().isEmpty());
    }
  }

  @Test
  void facadeOwnsAndReleasesItsHandle() {
    try (IshClient client = new IshClient()) {
      String id;
      try (PersistenceStore persistence = new PersistenceStore(client);
          ContextStore context = new ContextStore(client, ContextCreateRequest.builder().namespace("tenant").build(), persistence)) {
        id = context.handle();
        assertEquals(1L, context.set(ContextSetRequest.builder().key("k").value("v").build()));
        assertTrue(context.has(ContextHasRequest.builder().key("k").build()), "facade filled the handle member");
      }
      String closed = id;
      assertThrows(IshException.class, () -> client.contextList(ContextListRequest.builder().handle(closed).build()));
    }
  }

  @Test
  void errorEnvelopeBecomesIshException() {
    try (IshClient client = new IshClient()) {
      IshException error = assertThrows(IshException.class, () -> client.invoke("no.such.operation"));
      assertFalse(error.getMessage().isEmpty());
      assertFalse(IshJson.parse(error.responseJson()).get("ok").booleanValue());
      // Rust codes an unknown operation invalid_argument; the message is Rust's text verbatim.
      assertInstanceOf(InvalidArgumentException.class, error);
      assertEquals("invalid_argument", error.code());
      assertEquals(IshJson.parse(error.responseJson()).get("error").asText(), error.getMessage());
      // A coded failure: Rust refuses a delegation deeper than its limit and says so in `code` and `details`.
      IshException refused = assertThrows(IshException.class, () -> client.invoke(OpNames.AGENT_RUN, Map.of(
          "user_prompt", "x",
          "model", Map.of("provider", "openai_chat", "name", "m", "base_url", "http://127.0.0.1:9", "api_key", "k"),
          "delegation", Map.of("chain", List.of("a", "b"), "depth", 9, "max_depth", 1))));
      assertNotNull(refused.code(), refused.responseJson());
      assertNotNull(refused.details(), refused.responseJson());
    }
  }

  @Test
  void everyOperationIsTyped() {
    try (IshClient client = new IshClient()) {
      AbiSchemaResponse catalog = client.abiSchema();
      assertNotNull(catalog.operations());
      // Rust-internal operations have no public method and are excluded from Registry (operation_exposure.json).
      java.util.Set<String> internal = new java.util.HashSet<>();
      try {
        java.nio.file.Path dir = java.nio.file.Path.of("").toAbsolutePath();
        while (dir != null && !java.nio.file.Files.exists(dir.resolve("sdks/conformance/operation_exposure.json"))) dir = dir.getParent();
        assertNotNull(dir, "sdks/conformance/operation_exposure.json not found above the working directory");
        IshJson.MAPPER.readTree(dir.resolve("sdks/conformance/operation_exposure.json").toFile()).get("rust_internal").fieldNames().forEachRemaining(internal::add);
      } catch (java.io.IOException error) {
        throw new IllegalStateException(error);
      }
      int exposedCount = OpNames.ALL.size() - internal.size();
      assertEquals(exposedCount, Registry.REQUEST_TYPES.size());
      assertEquals(exposedCount, Registry.RESPONSE_TYPES.size());
      assertTrue(!catalog.operations().isEmpty() && catalog.operations().size() <= OpNames.ALL.size());
      for (String op : OpNames.ALL) {
        String name = camel(op);
        if (internal.contains(op)) {
          assertFalse(Registry.REQUEST_TYPES.containsKey(op), op + " is rust_internal but is in REQUEST_TYPES");
          assertFalse(Registry.RESPONSE_TYPES.containsKey(op), op + " is rust_internal but is in RESPONSE_TYPES");
          for (var method : IshClient.class.getMethods()) assertFalse(method.getName().equals(name), op + " is rust_internal but has a public method");
          continue;
        }
        boolean found = false;
        for (var method : IshClient.class.getMethods())
          // an operation dispatched to host handlers (ish_ffi_call_with_handlers) also takes the handler table
          found |= method.getName().equals(name) && method.getParameterCount() > 0 && method.getParameterTypes()[0] == Registry.REQUEST_TYPES.get(op)
              && (method.getParameterCount() == 1 || method.getParameterCount() == 2 && method.getParameterTypes()[1] == HostHandlers.class);
        assertTrue(found, "no typed method for " + op);
      }
    }
  }

  private static String camel(String op) {
    StringBuilder out = new StringBuilder();
    for (String part : op.split("[._\\-\\s]+")) {
      if (part.isEmpty()) continue;
      out.append(out.length() == 0 ? part : Character.toUpperCase(part.charAt(0)) + part.substring(1));
    }
    return out.toString();
  }

  @Test
  void unsetOptionalsAreNeverSent() {
    assertEquals("{\"mode\":\"Memory\"}", IshJson.text(PersistenceCreateRequest.builder().mode(PersistenceCreateRequestMode.MEMORY).build()));
    assertEquals("{}", IshJson.text(PersistenceCreateRequest.builder().build()));
    // A required member is always sent, as null when unset (a required string defaults to "").
    assertTrue(IshJson.text(ContextSetRequest.builder().build()).contains("\"value\":null"));
    assertTrue(IshJson.text(ContextGetRequest.builder().build()).contains("\"key\":\"\""));
  }

  @Test
  void closedSchemasRejectUnknownMembersAndOpenOnesKeepThem() throws Exception {
    assertThrows(Exception.class, () -> IshJson.MAPPER.readValue("{\"handle\":\"h\",\"key\":\"k\",\"nope\":1}", ContextGetRequest.class));
    A2aClearResponse open = IshJson.MAPPER.readValue("{\"cleared\":true,\"later\":\"field\"}", A2aClearResponse.class);
    assertTrue(open.cleared());
    assertEquals("field", open.extra().get("later"));
    assertEquals("{\"cleared\":true,\"later\":\"field\"}", IshJson.text(open), "an unnamed member survives a round trip");
  }

  @Test
  void disposedClientRefusesCalls() {
    IshClient client = new IshClient();
    client.close();
    assertThrows(IllegalStateException.class, () -> client.invoke(OpNames.ID_GENERATE));
  }

  @Test
  void rawInvokeAndTypedMethodsAgree() {
    try (IshClient client = new IshClient()) {
      JsonNode raw = client.invoke(OpNames.ID_GENERATE);
      assertTrue(raw.isObject() && raw.has("id"));
      assertFalse(client.idGenerate().id().isEmpty());
    }
  }
}

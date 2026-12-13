// J.java is TEST-HARNESS GLUE (see README, Java target): builds a generated request record from key/value pairs and turns a
// generated response record back into the JsonNode the runner reads. It decides nothing.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.LinkedHashMap;
import java.util.Map;

final class J {
  static final com.fasterxml.jackson.databind.ObjectMapper JSON = new com.fasterxml.jackson.databind.ObjectMapper()
      .disable(com.fasterxml.jackson.databind.DeserializationFeature.ACCEPT_FLOAT_AS_INT);

  private J() {}

  /** The SDK reports every failure as io.github.ishharness.IshException, so there is nothing to translate. */
  static <T> T translate(java.util.function.Supplier<T> call) {
    return call.get();
  }

  /** The generated request record of type, from alternating names and values; null values stay unset. */
  static <T> T req(Class<T> type, Object... pairs) {
    Map<String, Object> values = new LinkedHashMap<>();
    for (int i = 0; i < pairs.length; i += 2) if (pairs[i + 1] != null) values.put((String) pairs[i], pairs[i + 1]);
    return J.JSON.convertValue(values, type);
  }

  /** Parses JSON text; an empty string is an empty object. */
  static JsonNode parse(String text) {
    try {
      return JSON.readTree(text.isEmpty() ? "{}" : text);
    } catch (com.fasterxml.jackson.core.JsonProcessingException error) {
      throw new IllegalStateException(error);
    }
  }

  static JsonNode node(Object value) {
    return J.JSON.valueToTree(value);
  }

  /** Same as node, null stays null. */
  static JsonNode nodeOrNull(Object value) {
    return value == null ? null : node(value);
  }
}

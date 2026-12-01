package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** Typed access to the shared Rust crypto utilities. */
public final class Crypto {
  private static final ObjectMapper JSON = new ObjectMapper();

  private Crypto() {}

  public static String sha256(IshClient client, String text) {
    Objects.requireNonNull(client, "client");
    Objects.requireNonNull(text, "text");
    return client
        .invoke("crypto.sha256", JSON.valueToTree(Map.of("text", text)))
        .path("sha256")
        .asText();
  }

  public static JsonNode info(IshClient client) {
    Objects.requireNonNull(client, "client");
    return client.invoke("crypto.info", JSON.createObjectNode());
  }
}

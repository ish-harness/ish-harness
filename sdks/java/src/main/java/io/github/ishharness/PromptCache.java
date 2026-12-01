package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** Creates provider request text blocks with Rust-owned cache metadata. */
public final class PromptCache {
  private static final ObjectMapper JSON = new ObjectMapper();

  private PromptCache() {}

  public static JsonNode markCacheableText(IshClient client, String content) {
    Objects.requireNonNull(client, "client");
    return client
        .invoke("model.cacheable_text", JSON.valueToTree(Map.of("content", content)))
        .path("block");
  }
}

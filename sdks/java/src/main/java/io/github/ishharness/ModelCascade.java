package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Objects;

/** Ordered provider fallback executed by the shared Rust model cascade. */
public final class ModelCascade {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final ArrayNode providers = JSON.createArrayNode();

  public ModelCascade(List<JsonNode> providers) {
    Objects.requireNonNull(providers, "providers");
    for (JsonNode provider : providers) {
      Objects.requireNonNull(provider, "provider");
      this.providers.add(provider.deepCopy());
    }
    try (IshClient client = IshClient.load()) {
      ObjectNode request = JSON.createObjectNode();
      request.set("providers", this.providers.deepCopy());
      JsonNode normalized = client.invoke("model.cascade.normalize", request);
      this.providers.removeAll();
      normalized.path("providers").forEach(item -> this.providers.add(item.deepCopy()));
    } catch (RuntimeException error) {
      throw new IllegalArgumentException(error.getMessage(), error);
    }
  }

  public ModelCascade(JsonNode... providers) {
    this(List.of(providers));
  }

  /** Create a cascade from typed provider settings. */
  public static ModelCascade fromOptions(List<ModelProviderOptions> providers) {
    Objects.requireNonNull(providers, "providers");
    return new ModelCascade(
        providers.stream()
            .map(provider -> (JsonNode) Objects.requireNonNull(provider, "provider").toJson())
            .toList());
  }

  public ObjectNode toJson() {
    ObjectNode model = JSON.createObjectNode();
    model.set("providers", this.providers.deepCopy());
    return model;
  }
}

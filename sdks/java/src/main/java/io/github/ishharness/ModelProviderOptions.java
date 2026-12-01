package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Objects;

/** Typed provider configuration consumed by the shared Rust model cascade. */
public final class ModelProviderOptions {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final ObjectNode value = JSON.createObjectNode();

  public ModelProviderOptions(String model) {
    value.put("model", Objects.requireNonNull(model, "model"));
  }

  public ModelProviderOptions(String provider, String model) {
    value.put("provider", Objects.requireNonNull(provider, "provider"));
    value.put("model", Objects.requireNonNull(model, "model"));
  }

  public ModelProviderOptions baseUrl(String url) {
    value.put("base_url", Objects.requireNonNull(url, "url"));
    return this;
  }

  public ModelProviderOptions apiKey(String key) {
    value.put("api_key", Objects.requireNonNull(key, "key"));
    return this;
  }

  public ModelProviderOptions temperature(double temperature) {
    value.put("temperature", finite(temperature, "temperature"));
    return this;
  }

  public ModelProviderOptions timeout(double seconds) {
    value.put("timeout", seconds);
    return this;
  }

  public ModelProviderOptions retryAttempts(int attempts) {
    value.put("retry_attempts", attempts);
    return this;
  }

  public ModelProviderOptions maxOutputTokens(int maximum) {
    value.put("max_output_tokens", maximum);
    return this;
  }

  public ModelProviderOptions reasoningEffort(String effort) {
    value.put("reasoning_effort", Objects.requireNonNull(effort, "effort"));
    return this;
  }

  public ModelProviderOptions store(boolean enabled) {
    value.put("store", enabled);
    return this;
  }

  public ModelProviderOptions extraHeaders(JsonNode headers) {
    return putObject("extra_headers", headers);
  }

  public ModelProviderOptions extraBody(JsonNode body) {
    return putObject("extra_body", body);
  }

  public ModelProviderOptions streamOptionsIncludeUsage(boolean enabled) {
    value.put("stream_options_include_usage", enabled);
    return this;
  }

  public ModelProviderOptions anthropicPromptCaching(boolean enabled) {
    value.put("anthropic_prompt_caching", enabled);
    return this;
  }

  public ModelProviderOptions promptCostPerMillionTokens(double rate) {
    return putRate("prompt_cost_per_million_tokens", rate);
  }

  public ModelProviderOptions completionCostPerMillionTokens(double rate) {
    return putRate("completion_cost_per_million_tokens", rate);
  }

  public ModelProviderOptions cachedPromptCostPerMillionTokens(double rate) {
    return putRate("cached_prompt_cost_per_million_tokens", rate);
  }

  public ModelProviderOptions cacheWriteCostPerMillionTokens(double rate) {
    return putRate("cache_write_cost_per_million_tokens", rate);
  }

  public ModelProviderOptions costRateProvenance(JsonNode provenance) {
    return putObject("cost_rate_provenance", provenance);
  }

  public ObjectNode toJson() {
    return value.deepCopy();
  }

  private ModelProviderOptions putObject(String name, JsonNode item) {
    Objects.requireNonNull(item, name);
    if (!item.isObject()) throw new IllegalArgumentException(name + " must be a JSON object");
    value.set(name, item.deepCopy());
    return this;
  }

  private ModelProviderOptions putRate(String name, double rate) {
    value.put(name, rate);
    return this;
  }

  private static double finite(double number, String name) {
    if (!Double.isFinite(number)) throw new IllegalArgumentException(name + " must be finite");
    return number;
  }
}

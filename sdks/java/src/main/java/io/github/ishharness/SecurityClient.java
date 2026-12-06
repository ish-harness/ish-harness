package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.List;
import java.util.Map;

/** Stateless Rust-owned sanitization and network-domain operations. */
public final class SecurityClient {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;

  public SecurityClient(IshClient client) {
    this.client = client;
  }

  public String sanitize(String payload, boolean maskSecrets, boolean maskPii) {
    return call(
            "security.sanitize",
            Map.of("payload", payload, "mask_secrets", maskSecrets, "mask_pii", maskPii))
        .path("sanitized")
        .asText();
  }

  public String sanitize(String payload) {
    return call("security.sanitize", Map.of("payload", payload)).path("sanitized").asText();
  }

  public boolean checkDomain(String url, List<String> allowedDomains, boolean defaultAllow) {
    return call(
            "security.check_domain",
            Map.of("url", url, "allowed_domains", allowedDomains, "default_allow", defaultAllow))
        .path("allowed")
        .asBoolean();
  }

  public boolean checkDomain(String url) {
    return call("security.check_domain", Map.of("url", url)).path("allowed").asBoolean();
  }

  private JsonNode call(String operation, Object payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }
}

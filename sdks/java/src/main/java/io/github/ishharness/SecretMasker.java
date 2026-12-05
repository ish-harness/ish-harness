package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-owned portable secret masking, capability references, and nested unmasking. */
public final class SecretMasker implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private boolean closed;

  public record Options(String sessionId, String tenantId, Double defaultTtlSecs) {
    public Options() {
      this(null, null, null);
    }

    public Options(String sessionId, String tenantId) {
      this(sessionId, tenantId, null);
    }

    public Options(String sessionId, String tenantId, double defaultTtlSecs) {
      this(sessionId, tenantId, Double.valueOf(defaultTtlSecs));
    }
  }

  public record CapabilityOptions(
      String provenance,
      String callingPrincipal,
      List<String> allowedTargets,
      List<String> allowedArgumentPaths,
      Double ttlSecs) {
    public CapabilityOptions {
      if (allowedTargets != null) allowedTargets = List.copyOf(allowedTargets);
      if (allowedArgumentPaths != null) allowedArgumentPaths = List.copyOf(allowedArgumentPaths);
    }

    public CapabilityOptions() {
      this(null, null, null, null, null);
    }
  }

  public record UnmaskOptions(
      String principal,
      String targetTool,
      String argumentPath,
      String policyHandle,
      Boolean failClosed) {

    public UnmaskOptions() {
      this(null, null, null, null, null);
    }
  }

  public SecretMasker(IshClient client, List<String> knownSecrets, Options options) {
    this.client = Objects.requireNonNull(client, "client");
    Options config = options == null ? new Options() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    if (knownSecrets != null) args.put("known_secrets", knownSecrets);
    if (config.sessionId() != null) args.put("session_id", config.sessionId());
    if (config.tenantId() != null) args.put("tenant_id", config.tenantId());
    if (config.defaultTtlSecs() != null) {
      args.put("default_ttl_secs", config.defaultTtlSecs());
    }
    this.handle = invoke("security.masker.create", args).path("handle").asText();
  }

  public SecretMasker(IshClient client, List<String> knownSecrets) {
    this(client, knownSecrets, new Options());
  }

  public SecretMasker(IshClient client) {
    this(client, List.of());
  }

  public String handle() {
    return handle;
  }

  public String sessionId() {
    return info().path("session_id").asText();
  }

  public String tenantId() {
    return info().path("tenant_id").asText();
  }

  public double defaultTtlSecs() {
    return info().path("default_ttl_secs").asDouble();
  }

  public boolean hasToken(String token) {
    return invoke("security.masker.has", Map.of("handle", handle, "token", token))
        .path("has_token")
        .asBoolean();
  }

  public boolean isValidToken(String token) {
    return invoke("security.masker.valid", Map.of("handle", handle, "token", token))
        .path("valid")
        .asBoolean();
  }

  public String register(String secret, String provenance) {
    return invoke(
            "security.masker.register",
            Map.of("handle", handle, "secret", secret, "provenance", provenance))
        .path("reference")
        .asText();
  }

  public String register(String secret) {
    return register(secret, "system");
  }

  public String registerCapability(String secret, CapabilityOptions options) {
    CapabilityOptions config = options == null ? new CapabilityOptions() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("secret", secret);
    if (config.provenance() != null) args.put("provenance", config.provenance());
    if (config.callingPrincipal() != null) args.put("calling_principal", config.callingPrincipal());
    if (config.allowedTargets() != null) args.put("allowed_targets", config.allowedTargets());
    if (config.allowedArgumentPaths() != null) args.put("allowed_argument_paths", config.allowedArgumentPaths());
    if (config.ttlSecs() != null) args.put("ttl_secs", config.ttlSecs());
    return invoke("security.masker.register_capability", args).path("reference").asText();
  }

  public String registerCapability(String secret) {
    return registerCapability(secret, new CapabilityOptions());
  }

  public String mask(String text, String provenance) {
    return invoke(
            "security.masker.mask",
            Map.of("handle", handle, "text", text, "provenance", provenance))
        .path("text")
        .asText();
  }

  public String mask(String text) {
    return mask(text, "unknown");
  }

  public String unmask(String text, UnmaskOptions options) {
    UnmaskOptions config = options == null ? new UnmaskOptions() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("text", text);
    if (config.principal() != null) args.put("principal", config.principal());
    if (config.targetTool() != null) args.put("target_tool", config.targetTool());
    if (config.policyHandle() != null) args.put("policy_handle", config.policyHandle());
    return invoke("security.masker.unmask", args).path("text").asText();
  }

  public String unmask(String text) {
    return unmask(text, new UnmaskOptions());
  }

  public String resolveSecretReference(
      String token, String principal, String targetTool, String argumentPath, String policyHandle) {
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("token", token);
    if (principal != null) args.put("principal", principal);
    if (targetTool != null) args.put("target_tool", targetTool);
    if (argumentPath != null) args.put("argument_path", argumentPath);
    if (policyHandle != null) args.put("policy_handle", policyHandle);
    return invoke("security.masker.resolve", args).path("secret").asText();
  }

  public String resolveSecretReference(String token) {
    return invoke("security.masker.resolve", Map.of("handle", handle, "token", token))
        .path("secret")
        .asText();
  }

  public JsonNode unmaskNested(JsonNode value, UnmaskOptions options) {
    UnmaskOptions config = options == null ? new UnmaskOptions() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("value", value);
    if (config.principal() != null) args.put("principal", config.principal());
    if (config.targetTool() != null) args.put("target_tool", config.targetTool());
    if (config.argumentPath() != null) args.put("argument_path", config.argumentPath());
    if (config.failClosed() != null) args.put("fail_closed", config.failClosed());
    if (config.policyHandle() != null) args.put("policy_handle", config.policyHandle());
    return invoke("security.masker.unmask_nested", args);
  }

  public boolean revoke(String token) {
    return invoke("security.masker.revoke", Map.of("handle", handle, "token", token))
        .path("revoked")
        .asBoolean();
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }

  private JsonNode info() {
    return invoke("security.masker.info", Map.of("handle", handle));
  }

  private JsonNode invoke(String operation, Object payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }


}

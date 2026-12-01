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

  public record Options(String sessionId, String tenantId, double defaultTtlSecs) {
    public Options() {
      this(null, null, 3600.0);
    }

    public Options(String sessionId, String tenantId) {
      this(sessionId, tenantId, 3600.0);
    }
  }

  public record CapabilityOptions(
      String provenance,
      String callingPrincipal,
      List<String> allowedTargets,
      List<String> allowedArgumentPaths,
      Double ttlSecs) {
    public CapabilityOptions {
      provenance = provenance == null ? "system" : provenance;
      callingPrincipal = callingPrincipal == null ? "*" : callingPrincipal;
      allowedTargets = allowedTargets == null ? List.of("*") : List.copyOf(allowedTargets);
      allowedArgumentPaths =
          allowedArgumentPaths == null ? List.of("*") : List.copyOf(allowedArgumentPaths);
    }

    public CapabilityOptions() {
      this("system", "*", null, null, null);
    }
  }

  public record UnmaskOptions(
      String principal,
      String targetTool,
      String argumentPath,
      String policyHandle,
      boolean failClosed) {
    public UnmaskOptions {
      principal = principal == null ? "agent" : principal;
      targetTool = targetTool == null ? "*" : targetTool;
      argumentPath = argumentPath == null ? "" : argumentPath;
    }

    public UnmaskOptions() {
      this("agent", "*", "", null, false);
    }
  }

  public SecretMasker(IshClient client, List<String> knownSecrets, Options options) {
    this.client = Objects.requireNonNull(client, "client");
    Options config = options == null ? new Options() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("known_secrets", knownSecrets == null ? List.of() : knownSecrets);
    args.put("session_id", config.sessionId());
    args.put("tenant_id", config.tenantId());
    // The public options value retains its historical default for source
    // compatibility, but leave the ABI field unset so Rust applies the
    // canonical TTL. Explicit overrides still cross the boundary.
    if (config.defaultTtlSecs() != 3600.0) {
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
    ensureOpen();
    return invoke("security.masker.has", Map.of("handle", handle, "token", token))
        .path("has_token")
        .asBoolean();
  }

  public boolean isValidToken(String token) {
    ensureOpen();
    return invoke("security.masker.valid", Map.of("handle", handle, "token", token))
        .path("valid")
        .asBoolean();
  }

  public String register(String secret, String provenance) {
    ensureOpen();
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
    ensureOpen();
    CapabilityOptions config = options == null ? new CapabilityOptions() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("secret", secret);
    args.put("provenance", config.provenance());
    args.put("calling_principal", config.callingPrincipal());
    args.put("allowed_targets", config.allowedTargets());
    args.put("allowed_argument_paths", config.allowedArgumentPaths());
    args.put("ttl_secs", config.ttlSecs());
    return invoke("security.masker.register_capability", args).path("reference").asText();
  }

  public String registerCapability(String secret) {
    return registerCapability(secret, new CapabilityOptions());
  }

  public String mask(String text, String provenance) {
    ensureOpen();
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
    ensureOpen();
    UnmaskOptions config = options == null ? new UnmaskOptions() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("text", text);
    args.put("principal", config.principal());
    args.put("target_tool", config.targetTool());
    if (config.policyHandle() != null) args.put("policy_handle", config.policyHandle());
    return invoke("security.masker.unmask", args).path("text").asText();
  }

  public String unmask(String text) {
    return unmask(text, new UnmaskOptions());
  }

  public String resolveSecretReference(
      String token, String principal, String targetTool, String argumentPath, String policyHandle) {
    ensureOpen();
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("token", token);
    args.put("principal", principal == null ? "agent" : principal);
    args.put("target_tool", targetTool == null ? "*" : targetTool);
    args.put("argument_path", argumentPath == null ? "*" : argumentPath);
    if (policyHandle != null) args.put("policy_handle", policyHandle);
    return invoke("security.masker.resolve", args).path("secret").asText();
  }

  public String resolveSecretReference(String token) {
    return resolveSecretReference(token, "agent", "*", "*", null);
  }

  public JsonNode unmaskNested(JsonNode value, UnmaskOptions options) {
    ensureOpen();
    UnmaskOptions config = options == null ? new UnmaskOptions() : options;
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("handle", handle);
    args.put("value", value);
    args.put("principal", config.principal());
    args.put("target_tool", config.targetTool());
    args.put("argument_path", config.argumentPath());
    args.put("fail_closed", config.failClosed());
    if (config.policyHandle() != null) args.put("policy_handle", config.policyHandle());
    return invoke("security.masker.unmask_nested", args);
  }

  public boolean revoke(String token) {
    ensureOpen();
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
    ensureOpen();
    return invoke("security.masker.info", Map.of("handle", handle));
  }

  private JsonNode invoke(String operation, Object payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  private void ensureOpen() {
    if (closed) throw new IllegalStateException("SecretMasker is closed");
  }
}

// Security.java is TEST-HARNESS GLUE, not SDK code. Positional adapters over the generated PermissionsManager and
// DataPlanePolicy facades and the generated SecurityMaskerHandle, with the constructor shapes the upstream runner uses.
// Each member builds the generated request record (J.req) and returns what the runner reads; none of them decides anything.
// The one piece of host logic is the policy engine: Rust calls it back through the PolicyDecision callback.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.List;
import java.util.Map;

final class PermissionsManager implements AutoCloseable {
  record Rule(List<String> paths, List<String> operations, String mode) {}

  private final io.github.ishharness.PermissionsManager facade;

  PermissionsManager(IshClient client) {
    facade = new io.github.ishharness.PermissionsManager(client);
  }

  PermissionsManager(IshClient client, List<Rule> rules, String defaultMode) {
    facade = new io.github.ishharness.PermissionsManager(
        client, J.req(PermissionsCreateRequest.class, "rules", rules.isEmpty() ? null : rules, "default_mode", defaultMode));
  }

  String handle() {
    return facade.handle();
  }

  JsonNode explain(String operation, String path) {
    return J.node(facade.explain(J.req(PermissionsCheckRequest.class, "operation", operation, "path", path)));
  }

  boolean check(String operation, String path) {
    return facade.check(J.req(PermissionsCheckRequest.class, "operation", operation, "path", path));
  }

  Boolean checkFileTool(String tool, String path) {
    return facade.checkFileTool(J.req(PermissionsCheckFileToolRequest.class, "tool_name", tool, "path", path));
  }

  JsonNode explainFileTool(String tool, String path) {
    return J.nodeOrNull(facade.explainFileTool(J.req(PermissionsExplainFileToolRequest.class, "tool_name", tool, "path", path)));
  }

  @Override
  public void close() {
    facade.close();
  }
}

final class DataPlanePolicy implements AutoCloseable {
  record Rule(String agentPattern, String sourceToolPattern, String targetToolPattern, String mode) {}

  /** The host policy engine Rust calls back; the answer is the engine's own value. */
  @FunctionalInterface
  interface Engine {
    Object evaluate(JsonNode request) throws Exception;
  }

  private final io.github.ishharness.DataPlanePolicy engine;

  DataPlanePolicy(IshClient client) {
    engine = new io.github.ishharness.DataPlanePolicy(client);
  }

  DataPlanePolicy(IshClient client, Engine engine) {
    this.engine = new io.github.ishharness.DataPlanePolicy(client).withEngine(engine::evaluate);
  }

  DataPlanePolicy(IshClient client, List<Rule> rules, String defaultMode, Boolean maskSecrets, Boolean maskPii, List<List<String>> patterns) {
    List<Map<String, String>> wire = rules == null || rules.isEmpty() ? null : rules.stream().map(r -> Map.of(
        "agent_pattern", r.agentPattern(), "source_tool_pattern", r.sourceToolPattern(), "target_tool_pattern", r.targetToolPattern(), "mode", r.mode())).toList();
    engine = new io.github.ishharness.DataPlanePolicy(client, J.req(DataPolicyCreateRequest.class, "rules", wire, "default_mode", defaultMode,
        "mask_secrets", maskSecrets, "mask_pii", maskPii, "custom_patterns", patterns == null || patterns.isEmpty() ? null : patterns));
  }

  String handle() {
    return engine.handle();
  }

  boolean check(String agent, String source, String target) {
    return engine.check(J.req(DataPolicyCheckRequest.class, "agent_name", agent, "source_tool", source, "target_tool", target));
  }

  String sanitize(String payload) {
    return engine.sanitize(J.req(DataPolicySanitizeRequest.class, "payload", payload));
  }

  @Override
  public void close() {
    engine.close();
  }
}

final class SecretMasker implements AutoCloseable {
  record Options(String sessionId, String tenantId, double defaultTtlSecs) {}

  private final IshClient client;
  private final String handle;

  SecretMasker(IshClient client, List<String> knownSecrets) {
    this(client, knownSecrets, null);
  }

  SecretMasker(IshClient client, List<String> knownSecrets, Options options) {
    this.client = client;
    handle = client.securityMaskerCreate(J.req(SecurityMaskerCreateRequest.class, "known_secrets",
        knownSecrets.isEmpty() ? null : knownSecrets, "session_id", options == null ? null : options.sessionId(),
        "tenant_id", options == null ? null : options.tenantId(), "default_ttl_secs", options == null ? null : options.defaultTtlSecs())).handle();
  }

  String handle() {
    return handle;
  }

  String register(String secret, String provenance) {
    return client.securityMaskerRegister(J.req(SecurityMaskerRegisterRequest.class, "handle", handle, "secret", secret, "provenance", provenance)).reference();
  }

  boolean hasToken(String token) {
    return client.securityMaskerHas(J.req(SecurityMaskerHasRequest.class, "handle", handle, "token", token)).hasToken();
  }

  boolean isValidToken(String token) {
    return client.securityMaskerValid(J.req(SecurityMaskerValidRequest.class, "handle", handle, "token", token)).valid();
  }

  String resolveSecretReference(String token) {
    return client.securityMaskerResolve(J.req(SecurityMaskerResolveRequest.class, "handle", handle, "token", token)).secret();
  }

  String sessionId() {
    return client.securityMaskerInfo(J.req(SecurityMaskerInfoRequest.class, "handle", handle)).sessionId();
  }

  String tenantId() {
    return client.securityMaskerInfo(J.req(SecurityMaskerInfoRequest.class, "handle", handle)).tenantId();
  }

  double defaultTtlSecs() {
    return client.securityMaskerInfo(J.req(SecurityMaskerInfoRequest.class, "handle", handle)).defaultTtlSecs();
  }

  @Override
  public void close() {
    client.invoke("handle.close", Map.of("handle", handle));
  }
}

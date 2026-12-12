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
    facade = new io.github.ishharness.PermissionsManager(client.ops());
  }

  PermissionsManager(IshClient client, List<Rule> rules, String defaultMode) {
    facade = new io.github.ishharness.PermissionsManager(
        client.ops(), J.req(PermissionsCreateRequest.class, "rules", rules.isEmpty() ? null : rules, "default_mode", defaultMode));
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

  private final DataPlanePolicyEngine engine;

  DataPlanePolicy(IshClient client) {
    engine = new DataPlanePolicyEngine(client);
  }

  DataPlanePolicy(IshClient client, Engine engine) {
    this.engine = new DataPlanePolicyEngine(client, engine::evaluate);
  }

  DataPlanePolicy(IshClient client, List<Rule> rules, String defaultMode, Boolean maskSecrets, Boolean maskPii, List<List<String>> patterns) {
    List<Map<String, String>> wire = rules == null || rules.isEmpty() ? null : rules.stream().map(r -> Map.of(
        "agent_pattern", r.agentPattern(), "source_tool_pattern", r.sourceToolPattern(), "target_tool_pattern", r.targetToolPattern(), "mode", r.mode())).toList();
    engine = new DataPlanePolicyEngine(client, J.req(DataPolicyCreateRequest.class, "rules", wire, "default_mode", defaultMode,
        "mask_secrets", maskSecrets, "mask_pii", maskPii, "custom_patterns", patterns == null || patterns.isEmpty() ? null : patterns), null);
  }

  /** The SDK binding of the Rust handle and the host engine, which the SDK's runWithPolicy takes. */
  DataPlanePolicyEngine engine() {
    return engine;
  }

  String handle() {
    return engine.handle();
  }

  boolean check(String agent, String source, String target) {
    return engine.check(agent, source, target);
  }

  String sanitize(String payload) {
    return engine.sanitize(payload);
  }

  @Override
  public void close() {
    engine.close();
  }
}

final class SecretMasker implements AutoCloseable {
  record Options(String sessionId, String tenantId, double defaultTtlSecs) {}

  private final SecurityMaskerHandle handle;

  SecretMasker(IshClient client, List<String> knownSecrets) {
    this(client, knownSecrets, null);
  }

  SecretMasker(IshClient client, List<String> knownSecrets, Options options) {
    handle = client.ops().securityMaskerCreateHandle(J.req(SecurityMaskerCreateRequest.class, "known_secrets",
        knownSecrets.isEmpty() ? null : knownSecrets, "session_id", options == null ? null : options.sessionId(),
        "tenant_id", options == null ? null : options.tenantId(), "default_ttl_secs", options == null ? null : options.defaultTtlSecs()));
  }

  String handle() {
    return handle.id();
  }

  String register(String secret, String provenance) {
    return handle.register(J.req(SecurityMaskerRegisterRequest.class, "secret", secret, "provenance", provenance)).reference();
  }

  boolean hasToken(String token) {
    return handle.has(J.req(SecurityMaskerHasRequest.class, "token", token)).hasToken();
  }

  boolean isValidToken(String token) {
    return handle.valid(J.req(SecurityMaskerValidRequest.class, "token", token)).valid();
  }

  String resolveSecretReference(String token) {
    return handle.resolve(J.req(SecurityMaskerResolveRequest.class, "token", token)).secret();
  }

  String sessionId() {
    return handle.info().sessionId();
  }

  String tenantId() {
    return handle.info().tenantId();
  }

  double defaultTtlSecs() {
    return handle.info().defaultTtlSecs();
  }

  @Override
  public void close() {
    handle.close();
  }
}

// Tools.java is TEST-HARNESS GLUE, not SDK code. Adapters over the generated Sandbox facade and the generated typed
// operations for the stateless helpers (web, network policy, environment fingerprint, context offload). Each member builds
// the generated request record (J.req) and returns what the runner reads; none of them decides anything.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.*;
import java.util.Base64;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;

final class Sandbox implements AutoCloseable {
  record ProcessOptions(Long timeoutMs, Long cpuTimeSeconds, Long memoryBytes, Boolean processSandbox, Boolean kernelIsolation, Boolean network) {}

  record ProcessExecution(String stdout, String stderr, Integer exitCode, boolean timedOut, String isolationBackend) {}

  record WasiResult(int exitCode, boolean timedOut, boolean outputTruncated, byte[] stdout, byte[] stderr) {}

  private final IshClient client;
  private final io.github.ishharness.Sandbox facade;
  private final String backend;

  Sandbox(IshClient client, String rootDir) {
    this.client = client;
    SandboxCreateResponse created = J.translate(() -> client.ops().sandboxCreate(J.req(SandboxCreateRequest.class, "root_dir", rootDir)));
    backend = created.kernelIsolationBackend();
    facade = io.github.ishharness.Sandbox.fromHandle(client.ops(), created.handle());
  }

  String kernelIsolationBackend() {
    return backend;
  }

  String readFile(String path) {
    return readFile(path, null, null);
  }

  String readFile(String path, Integer offset) {
    return readFile(path, offset, null);
  }

  String readFileWithLimit(String path, Integer limit) {
    return readFile(path, null, limit);
  }

  String readFile(String path, Integer offset, Integer limit) {
    return J.translate(() -> facade.readFile(J.req(SandboxReadFileRequest.class, "path", path, "offset", offset, "limit", limit)));
  }

  String writeFile(String path, String content) {
    return J.translate(() -> facade.writeFile(J.req(SandboxWriteFileRequest.class, "path", path, "content", content)));
  }

  String editFile(String path, String target, String replacement) {
    return J.translate(() -> facade.editFile(J.req(SandboxEditFileRequest.class, "path", path, "target", target, "replacement", replacement)));
  }

  String delete(String path) {
    return delete(path, null);
  }

  String delete(String path, Boolean recursive) {
    return J.translate(() -> facade.delete(J.req(SandboxDeleteRequest.class, "path", path, "recursive", recursive)));
  }

  String list(String path) {
    return J.translate(() -> facade.list(J.req(SandboxLsRequest.class, "path", path)));
  }

  String glob(String pattern, String path) {
    return J.translate(() -> facade.glob(J.req(SandboxGlobRequest.class, "pattern", pattern, "path", path)));
  }

  String grep(String query, String path) {
    return J.translate(() -> facade.grep(J.req(SandboxGrepRequest.class, "query", query, "path", path)));
  }

  List<JsonNode> agentTools() {
    return EventBus.list(J.translate(() -> J.node(client.ops().sandboxTools(J.req(SandboxToolsRequest.class)))).path("tools"));
  }

  ProcessExecution executeProcess(String command, long timeoutMs, Long cpuTimeSeconds, Long memoryBytes) {
    return executeProcess(command, new ProcessOptions(timeoutMs, cpuTimeSeconds, memoryBytes, null, null, null));
  }

  ProcessExecution executeProcess(String command, ProcessOptions options) {
    SandboxProcessExecuteResponse result = J.translate(() -> facade.executeProcess(J.req(SandboxProcessExecuteRequest.class, "command", command,
        "timeout_ms", options.timeoutMs(), "cpu_time_seconds", options.cpuTimeSeconds(), "memory_bytes", options.memoryBytes(),
        "process_sandbox", options.processSandbox(), "kernel_isolation", options.kernelIsolation(), "network", options.network())));
    JsonNode json = J.node(result);
    return new ProcessExecution(result.stdout(), result.stderr(), json.hasNonNull("exit_code") ? json.path("exit_code").asInt() : null, result.timedOut(),
        json.hasNonNull("isolation_backend") ? json.path("isolation_backend").asText() : null);
  }

  WasiResult runWasiModule(byte[] module) {
    JsonNode result = J.translate(() -> J.node(facade.runWasiModule(J.req(SandboxWasmExecuteRequest.class, "module_b64", Base64.getEncoder().encodeToString(module)))));
    return new WasiResult(result.path("exit_code").asInt(), result.path("timed_out").asBoolean(), result.path("output_truncated").asBoolean(),
        Base64.getDecoder().decode(result.path("stdout_b64").asText()), Base64.getDecoder().decode(result.path("stderr_b64").asText()));
  }

  @Override
  public void close() {
    facade.close();
  }
}

final class WebTools {
  private WebTools() {}

  static String fetchPage(IshClient client, String url, Integer maxChars) {
    return J.translate(() -> client.ops().webFetchPage(J.req(WebFetchPageRequest.class, "url", url, "max_chars", maxChars)).output());
  }

  static List<JsonNode> agentTools(IshClient client) {
    return EventBus.list(J.translate(() -> J.node(client.ops().webTools(J.req(WebToolsRequest.class)))).path("tools"));
  }
}

final class SecurityClient {
  private final IshClient client;

  SecurityClient(IshClient client) {
    this.client = client;
  }

  boolean checkDomain(String url, List<String> allowedDomains, boolean defaultAllow) {
    return J.translate(() -> J.node(client.ops().securityCheckDomain(J.req(SecurityCheckDomainRequest.class,
        "url", url, "allowed_domains", allowedDomains, "default_allow", defaultAllow)))).path("allowed").asBoolean();
  }
}

final class NativeUtilities {
  private NativeUtilities() {}

  record EnvironmentFingerprint(Map<String, String> fileHashes, double timestamp) {}

  record Drift(String expected, String current) {}

  static EnvironmentFingerprint captureEnvironmentFingerprint(IshClient client, String baseDir, Long maxFiles) {
    JsonNode result = J.translate(() -> J.node(client.ops().envFingerprint(J.req(EnvFingerprintRequest.class, "base_dir", baseDir, "max_files", maxFiles))));
    Map<String, String> hashes = new LinkedHashMap<>();
    result.path("file_hashes").fields().forEachRemaining(entry -> hashes.put(entry.getKey(), entry.getValue().asText()));
    return new EnvironmentFingerprint(hashes, result.path("timestamp").asDouble());
  }

  static Map<String, Drift> verifyEnvironmentIntegrity(IshClient client, Map<String, String> fileHashes, String baseDir) {
    JsonNode result = J.translate(() -> J.node(client.ops().envVerify(J.req(EnvVerifyRequest.class, "file_hashes", fileHashes, "base_dir", baseDir))));
    Map<String, Drift> drift = new LinkedHashMap<>();
    result.path("drift").fields().forEachRemaining(entry -> drift.put(entry.getKey(), new Drift(entry.getValue().get(0).asText(), entry.getValue().get(1).asText())));
    return drift;
  }
}

final class ContextOffloader {
  private ContextOffloader() {}

  static Optional<String> offload(IshClient client, String output, Integer maxBytes, String directory, String entityName, String spanId, Integer previewChars) {
    return Optional.ofNullable(J.translate(() -> client.ops().contextOffloadOutput(J.req(ContextOffloadOutputRequest.class, "output", output,
        "max_bytes", maxBytes, "directory", directory, "entity_name", entityName, "span_id", spanId, "preview_chars", previewChars)).offloaded()));
  }
}

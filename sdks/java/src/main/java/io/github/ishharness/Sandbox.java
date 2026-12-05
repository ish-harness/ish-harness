package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.Base64;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Rust-backed filesystem sandbox, capability assessment, and WASI execution. */
public final class Sandbox implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final IshClient client;
  private final String handle;
  private final String kernelIsolationBackend;
  private boolean closed;

  public record WasiResult(
      int exitCode, boolean timedOut, boolean outputTruncated, byte[] stdout, byte[] stderr) {}

  public record ProcessExecution(
      String stdout, String stderr, Integer exitCode, boolean timedOut, String isolationBackend) {}

  public Sandbox(IshClient client, String rootDir) {
    this(client, Map.of("root_dir", rootDir));
  }

  private Sandbox(IshClient client, Map<String, ?> options) {
    this.client = Objects.requireNonNull(client, "client");
    JsonNode created = invoke("sandbox.create", options);
    this.handle = created.path("handle").asText();
    this.kernelIsolationBackend =
        created.path("kernel_isolation_backend").isTextual()
            ? created.path("kernel_isolation_backend").asText()
            : null;
  }

  public Sandbox(IshClient client) {
    this(client, Map.of());
  }

  public String handle() {
    return handle;
  }

  public String kernelIsolationBackend() {
    return kernelIsolationBackend;
  }

  public String readFile(String path, int offset, int limit) {
    return output(
        "sandbox.read_file",
        Map.of("handle", handle, "path", path, "offset", offset, "limit", limit));
  }

  /** Evaluate a safe deterministic expression through the shared Rust evaluator. */
  public String evaluateExpression(String code) {
    return invoke("sandbox.eval_expression", Map.of("code", code)).path("output").asText();
  }
  public JsonNode processOptions(JsonNode options) { return invoke("sandbox.process.options", options); }
  public String formatProcessOutput(JsonNode options) { return invoke("sandbox.process.format", options).path("text").asText(); }

  public String readFile(String path) {
    return output("sandbox.read_file", Map.of("handle", handle, "path", path));
  }

  public String readFile(String path, int offset) {
    return output(
        "sandbox.read_file", Map.of("handle", handle, "path", path, "offset", offset));
  }

  public String readFileWithLimit(String path, int limit) {
    return output("sandbox.read_file", Map.of("handle", handle, "path", path, "limit", limit));
  }

  public String writeFile(String path, String content) {
    return output("sandbox.write_file", Map.of("handle", handle, "path", path, "content", content));
  }

  public String editFile(String path, String target, String replacement) {
    return output(
        "sandbox.edit_file",
        Map.of("handle", handle, "path", path, "target", target, "replacement", replacement));
  }

  public String delete(String path, boolean recursive) {
    return output("sandbox.delete", Map.of("handle", handle, "path", path, "recursive", recursive));
  }

  public String delete(String path) {
    return output("sandbox.delete", Map.of("handle", handle, "path", path));
  }

  public String list(String path) {
    return output("sandbox.ls", Map.of("handle", handle, "path", path));
  }

  public String list() {
    return output("sandbox.ls", Map.of("handle", handle));
  }

  public String glob(String pattern, String path) {
    return output("sandbox.glob", Map.of("handle", handle, "pattern", pattern, "path", path));
  }

  public String glob() {
    return output("sandbox.glob", Map.of("handle", handle));
  }

  public String glob(String pattern) {
    return output("sandbox.glob", Map.of("handle", handle, "pattern", pattern));
  }

  public String globInPath(String path) {
    return output("sandbox.glob", Map.of("handle", handle, "path", path));
  }

  public String grep(String query, String path, boolean caseSensitive) {
    return output(
        "sandbox.grep",
        Map.of("handle", handle, "query", query, "path", path, "case_sensitive", caseSensitive));
  }

  public String grep(String query) {
    return output("sandbox.grep", Map.of("handle", handle, "query", query));
  }

  public String grep(String query, String path) {
    return output("sandbox.grep", Map.of("handle", handle, "query", query, "path", path));
  }

  public String grep(String query, boolean caseSensitive) {
    return output(
        "sandbox.grep", Map.of("handle", handle, "query", query, "case_sensitive", caseSensitive));
  }

  /** Returns Rust-generated filesystem tool descriptors bound to this sandbox. */
  public List<JsonNode> agentTools() {
    JsonNode descriptors = invoke("sandbox.tools", JSON.createObjectNode()).path("tools");
    java.util.ArrayList<JsonNode> tools = new java.util.ArrayList<>();
    for (JsonNode descriptor : descriptors) {
      ObjectNode tool = descriptor.deepCopy();
      ObjectNode basePayload =
          tool.has("base_payload") && tool.get("base_payload").isObject()
              ? ((ObjectNode) tool.get("base_payload")).deepCopy()
              : JSON.createObjectNode();
      basePayload.put("handle", handle);
      tool.set("base_payload", basePayload);
      tools.add(tool);
    }
    return List.copyOf(tools);
  }

  public ProcessExecution executeProcess(
      String command, long timeoutMs, Long cpuTimeSeconds, Long memoryBytes) {
    return executeProcessWithTimeout(command, timeoutMs, cpuTimeSeconds, memoryBytes);
  }

  private ProcessExecution executeProcessWithTimeout(
      String command, Long timeoutMs, Long cpuTimeSeconds, Long memoryBytes) {
    java.util.LinkedHashMap<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("handle", handle);
    request.put("command", command);
    putTimeout(request, timeoutMs);
    if (cpuTimeSeconds != null) request.put("cpu_time_seconds", cpuTimeSeconds);
    if (memoryBytes != null) request.put("memory_bytes", memoryBytes);
    JsonNode result = invoke("sandbox.process.execute", request);
    return new ProcessExecution(
        result.path("stdout").asText(),
        result.path("stderr").asText(),
        result.path("exit_code").isNull() ? null : result.path("exit_code").asInt(),
        result.path("timed_out").asBoolean(),
        result.path("isolation_backend").isTextual()
            ? result.path("isolation_backend").asText()
            : null);
  }

  public ProcessExecution executeKernelProcess(
      String command, long timeoutMs, Long cpuTimeSeconds, Long memoryBytes, boolean network) {
    return executeKernelProcessRequest(command, timeoutMs, cpuTimeSeconds, memoryBytes, network, null);
  }

  public ProcessExecution executeKernelProcess(
      String command,
      long timeoutMs,
      Long cpuTimeSeconds,
      Long memoryBytes,
      boolean network,
      boolean processSandbox) {
    return executeKernelProcessRequest(
        command, timeoutMs, cpuTimeSeconds, memoryBytes, network, processSandbox);
  }

  private ProcessExecution executeKernelProcessRequest(
      String command,
      long timeoutMs,
      Long cpuTimeSeconds,
      Long memoryBytes,
      Boolean network,
      Boolean processSandbox) {
    java.util.LinkedHashMap<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("handle", handle);
    request.put("command", command);
    request.put("timeout_ms", timeoutMs);
    request.put("kernel_isolation", true);
    if (network != null) request.put("network", network);
    if (processSandbox != null) request.put("process_sandbox", processSandbox);
    if (cpuTimeSeconds != null) request.put("cpu_time_seconds", cpuTimeSeconds);
    if (memoryBytes != null) request.put("memory_bytes", memoryBytes);
    JsonNode result = invoke("sandbox.process.execute", request);
    return new ProcessExecution(
        result.path("stdout").asText(),
        result.path("stderr").asText(),
        result.path("exit_code").isNull() ? null : result.path("exit_code").asInt(),
        result.path("timed_out").asBoolean(),
        result.path("isolation_backend").isTextual()
            ? result.path("isolation_backend").asText()
            : null);
  }

  public ProcessExecution executeProcessSandbox(
      String command, long timeoutMs, Long cpuTimeSeconds, Long memoryBytes) {
    return executeProcessSandboxWithTimeout(command, timeoutMs, cpuTimeSeconds, memoryBytes);
  }

  private ProcessExecution executeProcessSandboxWithTimeout(
      String command, Long timeoutMs, Long cpuTimeSeconds, Long memoryBytes) {
    java.util.LinkedHashMap<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("handle", handle);
    request.put("command", command);
    putTimeout(request, timeoutMs);
    request.put("process_sandbox", true);
    if (cpuTimeSeconds != null) request.put("cpu_time_seconds", cpuTimeSeconds);
    if (memoryBytes != null) request.put("memory_bytes", memoryBytes);
    JsonNode result = invoke("sandbox.process.execute", request);
    return new ProcessExecution(
        result.path("stdout").asText(),
        result.path("stderr").asText(),
        result.path("exit_code").isNull() ? null : result.path("exit_code").asInt(),
        result.path("timed_out").asBoolean(),
        result.path("isolation_backend").isTextual()
            ? result.path("isolation_backend").asText()
            : null);
  }

  public ProcessExecution executeProcessSandbox(String command) {
    return executeProcessSandboxWithTimeout(command, null, null, null);
  }

  public ProcessExecution executeProcess(String command) {
    return executeProcessWithTimeout(command, null, null, null);
  }

  static void putTimeout(Map<String, Object> request, Long timeoutMs) {
    if (timeoutMs != null) request.put("timeout_ms", timeoutMs);
  }

  public JsonNode assessProfile(JsonNode profile, JsonNode capabilities) {
    return invoke("sandbox.assess", Map.of("profile", profile, "capabilities", capabilities));
  }

  public WasiResult runWasiModule(
      byte[] module,
      JsonNode profile,
      List<String> args,
      Map<String, String> env,
      byte[] stdin,
      Long fuelLimit) {
    java.util.LinkedHashMap<String, Object> request = new java.util.LinkedHashMap<>();
    if (profile != null) request.put("profile", profile);
    request.put("module_b64", Base64.getEncoder().encodeToString(module));
    if (args != null) request.put("args", args);
    if (env != null) request.put("env", env);
    if (stdin != null) request.put("stdin_b64", Base64.getEncoder().encodeToString(stdin));
    if (fuelLimit != null) request.put("fuel_limit", fuelLimit);
    JsonNode result = invoke("sandbox.wasm.execute", request);
    return new WasiResult(
        result.path("exit_code").asInt(),
        result.path("timed_out").asBoolean(),
        result.path("output_truncated").asBoolean(),
        Base64.getDecoder().decode(result.path("stdout_b64").asText()),
        Base64.getDecoder().decode(result.path("stderr_b64").asText()));
  }

  public WasiResult runWasiModule(byte[] module) {
    return runWasiModule(module, null, null, null, null, null);
  }

  private String output(String op, Map<String, ?> payload) {
    return invoke(op, payload).path("output").asText();
  }

  private JsonNode invoke(String operation, Object payload) {
    return client.invoke(operation, JSON.valueToTree(payload));
  }

  @Override
  public void close() {
    if (closed) return;
    invoke("handle.close", Map.of("handle", handle));
    closed = true;
  }


}

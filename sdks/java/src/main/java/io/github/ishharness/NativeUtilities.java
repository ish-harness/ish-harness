package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.time.Instant;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Portable utility calls backed by shared Rust implementations. */
public final class NativeUtilities {
  private static final ObjectMapper JSON = new ObjectMapper();

  private NativeUtilities() {}

  public record EnvironmentFingerprint(Map<String, String> fileHashes, double timestamp) {}

  public record FileDrift(String expected, String current) {}

  public record OtlpSpanOptions(
      String traceId,
      String spanId,
      String parentSpanId,
      String serviceName,
      String mode,
      String entityType,
      String entityName,
      Double durationMs,
      String error,
      JsonNode attributes,
      Long nowNs) {
    public OtlpSpanOptions(
        String traceId,
        String spanId,
        String parentSpanId,
        String serviceName,
        String mode,
        String entityType,
        String entityName,
        Double durationMs,
        String error,
        JsonNode attributes,
        long nowNs) {
      this(
          traceId,
          spanId,
          parentSpanId,
          serviceName,
          mode,
          entityType,
          entityName,
          durationMs,
          error,
          attributes,
          Long.valueOf(nowNs));
    }

    public OtlpSpanOptions(String traceId, String spanId) {
      this(
          traceId,
          spanId,
          null,
          null,
          null,
          null,
          null,
          null,
          null,
          null,
          null);
    }
  }

  public static EnvironmentFingerprint captureEnvironmentFingerprint(
      IshClient client, String baseDir, Long maxFiles) {
    Objects.requireNonNull(client, "client");
    Map<String, Object> request = new LinkedHashMap<>();
    if (baseDir != null) request.put("base_dir", baseDir);
    if (maxFiles != null) request.put("max_files", maxFiles);
    JsonNode result = client.invoke("env.fingerprint", JSON.valueToTree(request));
    Map<String, String> hashes = new LinkedHashMap<>();
    result
        .path("file_hashes")
        .fields()
        .forEachRemaining(entry -> hashes.put(entry.getKey(), entry.getValue().asText()));
    return new EnvironmentFingerprint(
        Map.copyOf(hashes), result.path("timestamp").asDouble());
  }

  public static EnvironmentFingerprint captureEnvironmentFingerprint(IshClient client) {
    return captureEnvironmentFingerprint(client, null, null);
  }

  public static Map<String, FileDrift> verifyEnvironmentIntegrity(
      IshClient client, Map<String, String> fileHashes, String baseDir) {
    Objects.requireNonNull(client, "client");
    Objects.requireNonNull(fileHashes, "fileHashes");
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("file_hashes", fileHashes);
    if (baseDir != null) args.put("base_dir", baseDir);
    JsonNode result = client.invoke("env.verify", JSON.valueToTree(args));
    Map<String, FileDrift> drift = new LinkedHashMap<>();
    result
        .path("drift")
        .fields()
        .forEachRemaining(
            entry ->
                drift.put(
                    entry.getKey(),
                    new FileDrift(
                        entry.getValue().path(0).asText(), entry.getValue().path(1).asText())));
    return Map.copyOf(drift);
  }

  public static Map<String, FileDrift> verifyEnvironmentIntegrity(
      IshClient client, EnvironmentFingerprint fingerprint) {
    return verifyEnvironmentIntegrity(client, fingerprint.fileHashes(), null);
  }

  public static boolean acceptsSecretPath(
      IshClient client, List<String> secretInputPaths, JsonNode schema, String path) {
    Objects.requireNonNull(client, "client");
    Map<String, Object> args = new LinkedHashMap<>();
    if (secretInputPaths != null) args.put("secret_input_paths", secretInputPaths);
    if (schema != null) args.put("schema", schema);
    args.put("path", path);
    return client
        .invoke("tool.accepts_secret_path", JSON.valueToTree(args))
        .path("accepted")
        .asBoolean();
  }

  public static JsonNode parseTraceContext(
      IshClient client, String traceparent, String tracestate) {
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("traceparent", traceparent);
    if (tracestate != null) args.put("tracestate", tracestate);
    return client.invoke("trace.context.parse", JSON.valueToTree(args));
  }

  public static JsonNode parseTraceContext(IshClient client, String traceparent) {
    return parseTraceContext(client, traceparent, null);
  }

  public static String formatTraceparent(
      IshClient client, String traceId, String parentId, String traceFlags) {
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("trace_id", traceId);
    args.put("parent_id", parentId);
    if (traceFlags != null) args.put("trace_flags", traceFlags);
    return client.invoke("trace.context.format", JSON.valueToTree(args)).path("traceparent").asText();
  }

  public static String formatTraceparent(IshClient client, String traceId, String parentId) {
    return client
        .invoke(
            "trace.context.format",
            JSON.valueToTree(Map.of("trace_id", traceId, "parent_id", parentId)))
        .path("traceparent")
        .asText();
  }

  public static JsonNode deriveChildTraceContext(
      IshClient client, String traceparent, String childSpanId, String tracestate) {
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("traceparent", traceparent);
    args.put("child_span_id", childSpanId);
    if (tracestate != null) args.put("tracestate", tracestate);
    return client.invoke("trace.context.child", JSON.valueToTree(args));
  }

  public static JsonNode deriveChildTraceContext(
      IshClient client, String traceparent, String childSpanId) {
    return deriveChildTraceContext(client, traceparent, childSpanId, null);
  }

  public static JsonNode projectOtelValue(IshClient client, JsonNode value, String mode) {
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("value", value);
    if (mode != null) args.put("mode", mode);
    return client.invoke("otel.project", JSON.valueToTree(args)).path("projected");
  }

  public static JsonNode buildOtlpSpan(IshClient client, OtlpSpanOptions options) {
    Objects.requireNonNull(options, "options");
    Map<String, Object> args = new LinkedHashMap<>();
    if (options.serviceName() != null) args.put("service_name", options.serviceName());
    if (options.mode() != null) args.put("mode", options.mode());
    args.put("trace_id", options.traceId());
    args.put("span_id", options.spanId());
    if (options.parentSpanId() != null) args.put("parent_span_id", options.parentSpanId());
    if (options.entityType() != null) args.put("entity_type", options.entityType());
    if (options.entityName() != null) args.put("entity_name", options.entityName());
    if (options.durationMs() != null) args.put("duration_ms", options.durationMs());
    if (options.error() != null) args.put("error", options.error());
    if (options.attributes() != null) args.put("attributes", options.attributes());
    if (options.nowNs() != null) args.put("now_ns", options.nowNs());
    return client.invoke("otel.build_span", JSON.valueToTree(args));
  }

  public static String generateId(IshClient client, String prefix, int hexChars) {
    return client
        .invoke("id.generate", JSON.valueToTree(Map.of("prefix", prefix, "hex_chars", hexChars)))
        .path("id")
        .asText();
  }

  public static String generateId(IshClient client) {
    return client.invoke("id.generate", JSON.valueToTree(Map.of())).path("id").asText();
  }

  public static boolean modelSupportsTemperature(IshClient client, String model) {
    return client
        .invoke("model.supports_temperature", JSON.valueToTree(Map.of("model", model)))
        .path("supported")
        .asBoolean();
  }
}

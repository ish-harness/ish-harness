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
      long nowNs) {
    public OtlpSpanOptions(String traceId, String spanId) {
      this(
          traceId,
          spanId,
          null,
          "ish-agent",
          "digest",
          "tool",
          "op",
          null,
          null,
          JSON.createObjectNode(),
          1_700_000_000_000_000_000L);
    }
  }

  public static EnvironmentFingerprint captureEnvironmentFingerprint(
      IshClient client, String baseDir, Long maxFiles) {
    Objects.requireNonNull(client, "client");
    Map<String, Object> request = new LinkedHashMap<>();
    if (baseDir != null) request.put("base_dir", baseDir);
    if (maxFiles != null) request.put("max_files", maxFiles);
    JsonNode result;
    try {
      result = client.invoke("env.fingerprint", JSON.valueToTree(request));
    } catch (IshClient.IshException error) {
      if (maxFiles != null &&
          (error.getMessage().contains("max_files must be a non-negative integer") ||
              error.getMessage().contains("max_files exceeds the cross-SDK safe integer range"))) {
        throw new IllegalArgumentException(error.getMessage(), error);
      }
      throw error;
    }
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
    JsonNode result =
        client.invoke(
            "env.verify",
            JSON.valueToTree(
                Map.of("base_dir", baseDir == null ? "." : baseDir, "file_hashes", fileHashes)));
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
    args.put("secret_input_paths", secretInputPaths == null ? List.of() : secretInputPaths);
    args.put("schema", schema);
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
    args.put("tracestate", tracestate);
    return client.invoke("trace.context.parse", JSON.valueToTree(args));
  }

  public static JsonNode parseTraceContext(IshClient client, String traceparent) {
    return parseTraceContext(client, traceparent, null);
  }

  public static String formatTraceparent(
      IshClient client, String traceId, String parentId, String traceFlags) {
    return client
        .invoke(
            "trace.context.format",
            JSON.valueToTree(
                Map.of("trace_id", traceId, "parent_id", parentId, "trace_flags", traceFlags)))
        .path("traceparent")
        .asText();
  }

  public static String formatTraceparent(IshClient client, String traceId, String parentId) {
    return formatTraceparent(client, traceId, parentId, "01");
  }

  public static JsonNode deriveChildTraceContext(
      IshClient client, String traceparent, String childSpanId, String tracestate) {
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("traceparent", traceparent);
    args.put("child_span_id", childSpanId);
    args.put("tracestate", tracestate);
    return client.invoke("trace.context.child", JSON.valueToTree(args));
  }

  public static JsonNode deriveChildTraceContext(
      IshClient client, String traceparent, String childSpanId) {
    return deriveChildTraceContext(client, traceparent, childSpanId, null);
  }

  public static JsonNode projectOtelValue(IshClient client, JsonNode value, String mode) {
    return client
        .invoke("otel.project", JSON.valueToTree(Map.of("value", value, "mode", mode)))
        .path("projected");
  }

  public static JsonNode buildOtlpSpan(IshClient client, OtlpSpanOptions options) {
    Objects.requireNonNull(options, "options");
    Map<String, Object> args = new LinkedHashMap<>();
    args.put("service_name", options.serviceName());
    args.put("mode", options.mode());
    args.put("trace_id", options.traceId());
    args.put("span_id", options.spanId());
    args.put("parent_span_id", options.parentSpanId());
    args.put("entity_type", options.entityType());
    args.put("entity_name", options.entityName());
    args.put("duration_ms", options.durationMs());
    args.put("error", options.error());
    args.put("attributes", options.attributes());
    args.put("now_ns", options.nowNs());
    return client.invoke("otel.build_span", JSON.valueToTree(args));
  }

  public static String generateId(IshClient client, String prefix, int hexChars) {
    return client
        .invoke("id.generate", JSON.valueToTree(Map.of("prefix", prefix, "hex_chars", hexChars)))
        .path("id")
        .asText();
  }

  public static String generateId(IshClient client) {
    return generateId(client, "", 32);
  }

  public static boolean modelSupportsTemperature(IshClient client, String model) {
    return client
        .invoke("model.supports_temperature", JSON.valueToTree(Map.of("model", model)))
        .path("supported")
        .asBoolean();
  }
}

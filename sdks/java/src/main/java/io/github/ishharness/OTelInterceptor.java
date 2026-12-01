package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Thin lifecycle adapter for the Rust-owned OTLP exporter. */
public class OTelInterceptor implements AutoCloseable {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record Options(
      String endpoint, String serviceName, Map<String, String> headers,
      String traceExportData, boolean exportToMemory, boolean disabled, Duration exportTimeout) {
    public Options {
      headers = headers == null ? null : Map.copyOf(headers);
    }
    public Options(String endpoint, String serviceName, Map<String, String> headers,
        String traceExportData, boolean exportToMemory, boolean disabled) {
      this(endpoint, serviceName, headers, traceExportData, exportToMemory, disabled, null);
    }
    public Options() { this(null, null, null, null, false, false, null); }
  }

  protected final IshClient client;
  protected final Options options;
  private final String handle;
  private boolean closed;

  public OTelInterceptor(IshClient client) { this(client, new Options(), false); }
  public OTelInterceptor(IshClient client, Options options) { this(client, options, false); }
  public OTelInterceptor(IshClient client, Options options, String preset, String apiKey, String secretKey) {
    this(client, options, false, preset, apiKey, secretKey);
  }
  protected OTelInterceptor(IshClient client, Options options, boolean genai) {
    this(client, options, genai, null, null, null);
  }
  protected OTelInterceptor(IshClient client, Options options, boolean genai,
      String preset, String apiKey, String secretKey) {
    this.client = Objects.requireNonNull(client, "client");
    this.options = Objects.requireNonNull(options, "options");
    Map<String, Object> request = new LinkedHashMap<>();
    request.put("preset", preset);
    request.put("endpoint", options.endpoint());
    request.put("headers", options.headers());
    request.put("api_key", apiKey);
    request.put("secret_key", secretKey);
    request.put("service_name", options.serviceName());
    request.put("trace_export_data", options.traceExportData());
    request.put("export_to_memory", options.exportToMemory() ? true : null);
    request.put("disabled", options.disabled() ? true : null);
    Duration exportTimeout = options.exportTimeout();
    request.put(
        "export_timeout",
        exportTimeout == null || exportTimeout.isNegative() || exportTimeout.isZero()
            ? null
            : exportTimeout.getSeconds() + exportTimeout.getNano() / 1_000_000_000.0);
    request.put("genai", genai ? true : null);
    this.handle = client.invoke("otel.exporter.create", JSON.valueToTree(request)).path("handle").asText();
  }

  public JsonNode onLifecycle(JsonNode request) {
    if (closed) return null;
    try {
      client.invoke("otel.exporter.on_lifecycle", JSON.valueToTree(Map.of("handle", handle, "request", request)));
    } catch (Throwable ignored) { /* Export errors never affect the run. */ }
    return null;
  }

  public List<JsonNode> exportedSpans() {
    var rows = client.invoke("otel.exporter.spans", JSON.valueToTree(Map.of("handle", handle))).path("spans");
    java.util.ArrayList<JsonNode> result = new java.util.ArrayList<>();
    rows.forEach(span -> result.add(span.deepCopy()));
    return List.copyOf(result);
  }

  @Override public void close() {
    if (closed) return;
    try { client.invoke("handle.close", JSON.valueToTree(Map.of("handle", handle))); }
    catch (Throwable ignored) { }
    closed = true;
  }
}

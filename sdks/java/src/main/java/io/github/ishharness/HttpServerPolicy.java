package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.util.Map;
import java.util.Objects;

/** Rust-owned bind-address and HTTP request security policy. */
public final class HttpServerPolicy {
  private static final ObjectMapper JSON = new ObjectMapper();

  public record RequestValidation(boolean allowed, int status, String error) {}

  public record RoutePlan(
      String action,
      String prompt,
      boolean ndjson,
      String topic,
      String snapshotId,
      boolean approved,
      JsonNode feedback,
      String path) {}

  private final IshClient client;

  public HttpServerPolicy(IshClient client) {
    this.client = Objects.requireNonNull(client, "client");
  }

  public void validateBind(String host, boolean hasAuthToken) {
    validateBindOptions(host, hasAuthToken, null);
  }

  double validateBindOptions(String host, boolean hasAuthToken, Double requestTimeoutSeconds) {
    Map<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("host", Objects.requireNonNull(host, "host"));
    request.put("has_auth_token", hasAuthToken);
    request.put("request_timeout_seconds", requestTimeoutSeconds);
    return client.invoke("server.validate_bind", JSON.valueToTree(request))
        .path("request_timeout_seconds").asDouble();
  }

  public void validateBind() {
    client.invoke("server.validate_bind", JSON.valueToTree(Map.of()));
  }

  public RequestValidation validateRequest(
      String authorization,
      String authToken,
      long contentLength,
      long maxBodyBytes,
      String transferEncoding,
      boolean hasContentLength) {
    Map<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("authorization", Objects.requireNonNull(authorization, "authorization"));
    request.put("auth_token", authToken);
    request.put("content_length", contentLength);
    request.put("max_body_bytes", maxBodyBytes);
    request.put("transfer_encoding", Objects.requireNonNull(transferEncoding, "transferEncoding"));
    request.put("has_content_length", hasContentLength);
    JsonNode result = client.invoke("server.validate_request", JSON.valueToTree(request));
    return new RequestValidation(
        result.path("allowed").asBoolean(),
        result.path("status").asInt(),
        result.hasNonNull("error") ? result.path("error").asText() : null);
  }

  public RequestValidation validateRequest(
      String authorization, String authToken, long contentLength, long maxBodyBytes) {
    Map<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("authorization", Objects.requireNonNull(authorization, "authorization"));
    request.put("auth_token", authToken);
    request.put("content_length", contentLength);
    request.put("max_body_bytes", maxBodyBytes);
    JsonNode result = client.invoke("server.validate_request", JSON.valueToTree(request));
    return new RequestValidation(
        result.path("allowed").asBoolean(),
        result.path("status").asInt(),
        result.hasNonNull("error") ? result.path("error").asText() : null);
  }

  public RequestValidation validateRequest() {
    JsonNode result = client.invoke("server.validate_request", JSON.valueToTree(Map.of()));
    return new RequestValidation(
        result.path("allowed").asBoolean(),
        result.path("status").asInt(),
        result.hasNonNull("error") ? result.path("error").asText() : null);
  }

  public RoutePlan planRoute(String method, String target, String body, String accept) {
    Map<String, Object> request = new java.util.LinkedHashMap<>();
    request.put("method", Objects.requireNonNull(method, "method"));
    request.put("target", Objects.requireNonNull(target, "target"));
    if (body != null) request.put("body", body);
    if (accept != null) request.put("accept", accept);
    JsonNode result = client.invoke("server.route", JSON.valueToTree(request));
    return new RoutePlan(
        result.path("action").asText(),
        result.hasNonNull("prompt") ? result.path("prompt").asText() : null,
        result.path("ndjson").asBoolean(),
        result.hasNonNull("topic") ? result.path("topic").asText() : null,
        result.hasNonNull("snapshot_id") ? result.path("snapshot_id").asText() : null,
        result.path("approved").asBoolean(),
        result.get("feedback"),
        result.hasNonNull("path") ? result.path("path").asText() : null);
  }

  public RoutePlan planRoute(String method, String target) {
    return planRoute(method, target, null, null);
  }
}

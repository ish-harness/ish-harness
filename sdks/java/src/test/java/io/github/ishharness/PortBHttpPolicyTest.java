package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.util.Map;
import org.junit.jupiter.api.Test;

/**
 * Ported from the old IshClientTest HTTP server tests: the operation-level assertions of every Rust-visible decision the old server
 * delegated to Rust (bind validation, request authorization and framing, route planning, response plans, stream records and
 * webhook validation). The live socket server is tested in PortAgentHttpServerTest.
 */
class PortBHttpPolicyTest {
  @Test
  void httpServerPolicyUsesSharedRustBindAndRequestChecks() {
    try (var ish = IshClient.load()) {
      var policy = new HttpServerPolicy(ish.ops());
      assertEquals(15.0, policy.validateBind().requestTimeoutSeconds());
      assertEquals(0.1, policy.validateBind(ServerValidateBindRequest.builder().requestTimeoutSeconds(-5.0).build()).requestTimeoutSeconds());
      assertEquals(0.1, policy.validateBind(ServerValidateBindRequest.builder().requestTimeoutSeconds(0.05).build()).requestTimeoutSeconds());
      assertEquals(1.25, policy.validateBind(ServerValidateBindRequest.builder().requestTimeoutSeconds(1.25).build()).requestTimeoutSeconds());
      policy.validateBind(ServerValidateBindRequest.builder().host("0.0.0.0").hasAuthToken(true).build());
      assertThrows(IshException.class,
          () -> policy.validateBind(ServerValidateBindRequest.builder().host("0.0.0.0").hasAuthToken(false).build()));

      var ok = policy.validateRequest(ServerValidateRequestRequest.builder().authorization("Bearer secret").authToken("secret")
          .hasContentLength(true).contentLength(10L).maxBodyBytes(10L).build());
      assertEquals(true, ok.allowed());
      assertEquals(200L, ok.status());
      assertNull(ok.error());
      var unauthorized = policy.validateRequest(ServerValidateRequestRequest.builder().authorization("Bearer wrong").authToken("secret")
          .hasContentLength(true).contentLength(1L).maxBodyBytes(10L).build());
      assertEquals(false, unauthorized.allowed());
      assertEquals(401L, unauthorized.status());
      assertEquals("Unauthorized", unauthorized.error());
      var tooLarge = policy.validateRequest(ServerValidateRequestRequest.builder().authorization("")
          .hasContentLength(true).contentLength(11L).maxBodyBytes(10L).build());
      assertEquals(false, tooLarge.allowed());
      assertEquals(413L, tooLarge.status());
      assertEquals("Request body too large", tooLarge.error());

      var stream = policy.planRoute(ServerRouteRequest.builder().method("GET").target("/stream?prompt=hello+world&format=ndjson").build());
      assertEquals(ServerRouteResponseAction.STREAM, stream.action());
      assertEquals("hello world", stream.prompt());
      assertEquals(true, stream.ndjson());
      var resume = policy.planRoute(ServerRouteRequest.builder().method("POST").target("/resume/snap").body("{\"approved\":false}").accept("").build());
      assertEquals(ServerRouteResponseAction.APPROVAL_RESUME, resume.action());
      assertEquals("snap", resume.snapshotId());
      assertEquals(false, resume.approved());
      assertNull(resume.prompt());
    }
  }

  @Test
  void agentHttpServerRustRouteSecurityAndHealthPolicy() {
    try (var ish = IshClient.load()) {
      var policy = new HttpServerPolicy(ish.ops());
      // Without the bearer token the request is refused with 401 (the server answered 401 to /health).
      var denied = policy.validateRequest(ServerValidateRequestRequest.builder().authToken("server-secret")
          .hasContentLength(false).maxBodyBytes(1_048_576L).build());
      assertEquals(false, denied.allowed());
      assertEquals(401L, denied.status());
      var granted = policy.validateRequest(ServerValidateRequestRequest.builder().authToken("server-secret").authorization("Bearer server-secret")
          .hasContentLength(false).maxBodyBytes(1_048_576L).build());
      assertEquals(true, granted.allowed());
      assertEquals(ServerRouteResponseAction.HEALTH, policy.planRoute(ServerRouteRequest.builder().method("GET").target("/health").build()).action());
      var health = policy.responsePlan(ServerResponsePlanRequest.builder().outcome(ServerResponsePlanRequestOutcome.HEALTH).build());
      assertEquals(200L, health.status());
      assertEquals("{\"status\":\"ok\"}", health.body());
      var run = policy.planRoute(ServerRouteRequest.builder().method("POST").target("/run").body("{\"prompt\":\"hello\"}").build());
      assertEquals(ServerRouteResponseAction.RUN, run.action());
      assertEquals("hello", run.prompt());
      var query = policy.planRoute(ServerRouteRequest.builder().method("POST").target("/run?prompt=test").build());
      assertEquals(ServerRouteResponseAction.RUN, query.action());
      var body = policy.jsonBody(ServerJsonBodyRequest.builder().data(Map.of("content", "received:hello")).build());
      assertEquals("{\"content\":\"received:hello\"}", body.body());
    }
  }

  @Test
  void agentHttpServerPropagatesRustWebhookValidationFailure() {
    try (var ish = IshClient.load()) {
      var policy = new HttpServerPolicy(ish.ops());
      var error = assertThrows(IshException.class,
          () -> policy.notifyWebhook(ServerNotifyWebhookRequest.builder().url("   ").timeoutSeconds(1.0)
              .action(Map.of("name", "protected_tool")).build()));
      assertTrue(error.getMessage().contains("server.notify_webhook URL is invalid"), error.getMessage());
      // The server turns such a failure into a 500 plan.
      var plan = policy.responsePlan(ServerResponsePlanRequest.builder().outcome(ServerResponsePlanRequestOutcome.SERVER_ERROR).build());
      assertEquals(500L, plan.status());
    }
  }

  @Test
  void agentHttpServerStreamFramesAreSharedRustSseRecords() {
    try (var ish = IshClient.load()) {
      var policy = new HttpServerPolicy(ish.ops());
      var plan = policy.streamPlan(ServerStreamPlanRequest.builder().format(ServerStreamPlanRequestFormat.SSE).build());
      assertEquals(200L, plan.status());
      assertEquals(ServerStreamPlanResponseContentType.TEXT_EVENT_STREAM, plan.contentType());
      assertEquals("no-cache", plan.cacheControl());
      String delta = policy.streamRecord(ServerStreamRecordRequest.builder().format(ServerStreamRecordRequestFormat.SSE)
          .data(Map.of("type", "delta", "text", "first")).build());
      assertTrue(delta.contains("data: {\"text\":\"first\",\"type\":\"delta\"}"), delta);
      String error = policy.streamRecord(ServerStreamRecordRequest.builder().format(ServerStreamRecordRequestFormat.SSE)
          .eventType("error").data(Map.of("error", "stream callback failed")).build());
      assertTrue(error.contains("event: error"), error);
      assertTrue(error.contains("stream callback failed"), error);
    }
  }

  @Test
  void agentHttpServerRustPlansTimeoutAndBodyLimitResponses() {
    try (var ish = IshClient.load()) {
      var policy = new HttpServerPolicy(ish.ops());
      var timeout = policy.responsePlan(ServerResponsePlanRequest.builder().outcome(ServerResponsePlanRequestOutcome.TIMEOUT).build());
      assertEquals(408L, timeout.status());
      assertEquals("Request Timeout", timeout.reasonPhrase());
      assertEquals("{\"error\":\"Request timed out\"}", timeout.body());
      var large = policy.responsePlan(ServerResponsePlanRequest.builder().outcome(ServerResponsePlanRequestOutcome.REQUEST_TOO_LARGE).build());
      assertEquals(413L, large.status());
      assertEquals("Payload Too Large", large.reasonPhrase());
      assertEquals("{\"error\":\"Request body too large\"}", large.body());
    }
  }

  @Test
  void agentHttpServerUsesRustPolicyForTransferFraming() {
    try (var ish = IshClient.load()) {
      var policy = new HttpServerPolicy(ish.ops());
      var chunked = policy.validateRequest(ServerValidateRequestRequest.builder().transferEncoding("chunked").maxBodyBytes(1_048_576L).build());
      assertEquals(true, chunked.allowed());
      assertEquals(200L, chunked.status());
      var gzip = policy.validateRequest(ServerValidateRequestRequest.builder().transferEncoding("gzip, chunked").maxBodyBytes(1_048_576L).build());
      assertEquals(false, gzip.allowed());
      assertEquals(400L, gzip.status());
      var both = policy.validateRequest(ServerValidateRequestRequest.builder().transferEncoding("chunked")
          .hasContentLength(true).contentLength(0L).maxBodyBytes(1_048_576L).build());
      assertEquals(false, both.allowed());
      assertEquals(400L, both.status());
    }
  }
}

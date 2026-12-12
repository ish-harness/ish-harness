package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Ported from the old IshClientTest: event bus, mailboxes, MCP client protocol, cycle detector, A2A router and the
 * OTel GenAI exporter. All behaviour asserted here is Rust's. */
class PortAEventsTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private static void deleteTree(Path directory) throws Exception {
    try (var paths = Files.list(directory)) {
      paths.forEach(path -> {
        try {
          Files.deleteIfExists(path);
        } catch (Exception ignored) {
        }
      });
    }
    Files.deleteIfExists(directory);
  }

  // ------------------------------------------------------------------------------------------------ event bus

  @Test
  void eventBusPublishesRustProjectedPayloadWithoutHostCallbackDispatch() {
    try (IshClient ish = IshClient.load()) {
      Ops ops = ish.ops();
      assertThrows(IshException.class, () -> ops.eventsCreate(EventsCreateRequest.builder().diagnosticCapacity(0L).build()));
      try (EventsHandle events = ops.eventsCreateHandle()) {
        EventsPublishResponse published = events.publish(EventsPublishRequest.builder().topic("payload.string").payload("123").build());
        assertEquals("\"123\"", published.event().payload());
        assertEquals("payload.string", published.event().topic());
      }
    }
  }

  @Test
  void eventBusDefaultsAreResolvedByRustWhenSdkOptionsAreOmitted() {
    try (IshClient ish = IshClient.load(); EventsHandle events = ish.ops().eventsCreateHandle()) {
      String subscription = events.subscribe().subscription();
      EventsPublishResponse published = events.publish(EventsPublishRequest.builder().topic("defaults.check").payload("payload").build());
      assertEquals("system", published.event().source());
      EventsPollResponse polled = ish.ops().eventsPoll(EventsPollRequest.builder().subscription(subscription).build());
      assertEquals("\"payload\"", polled.messages().get(0));
    }
  }

  @Test
  void eventInboxSupportsRustTimestampBoundary() {
    try (IshClient ish = IshClient.load(); EventsHandle events = ish.ops().eventsCreateHandle()) {
      EventsPublishResponse published = events.publish(EventsPublishRequest.builder().topic("inbox.reviewer").payload("hello").build());
      double timestamp = published.event().timestamp();
      assertEquals(1, events.inbox(EventsInboxRequest.builder().agent("reviewer").sinceTimestamp(timestamp - 0.001).build()).events().size());
      assertEquals(0, events.inbox(EventsInboxRequest.builder().agent("reviewer").sinceTimestamp(timestamp).build()).events().size());
    }
  }

  // -------------------------------------------------------------------------------------------------- mailboxes

  @Test
  void boundedMailboxTelemetryTagsAreMappedByRust() {
    try (IshClient ish = IshClient.load()) {
      EventsMailboxTelemetryTagsResponseTags known = ish.ops().eventsMailboxTelemetryTags(
          EventsMailboxTelemetryTagsRequest.builder().messageClass("WorkflowStateTransitions").status("success").build()).tags();
      assertEquals("workflow", known.eventClass());
      assertEquals("success", known.status());
      EventsMailboxTelemetryTagsResponseTags unknown = ish.ops().eventsMailboxTelemetryTags(
          EventsMailboxTelemetryTagsRequest.builder().messageClass("unrecognized").status("unrecognized").build()).tags();
      assertEquals("telemetry", unknown.eventClass());
      assertEquals("unknown", unknown.status());
    }
  }

  @Test
  void mailboxesEnforceAggregateTenantBacklogQuotaInRust() throws Exception {
    String tenantId = "java-quota-" + java.util.UUID.randomUUID();
    EventsMailboxCreateRequest.Builder options = EventsMailboxCreateRequest.builder().maxQueueMessages(10L).maxQueueBytes(100L)
        .maxMessageBytes(100L).maxTenantBacklogBytes(5L).overflowPolicy(EventsMailboxCreateRequestOverflowPolicy.REJECT);
    try (IshClient ish = IshClient.load();
        EventsMailboxHandle first = ish.ops().eventsMailboxCreateHandle(options.tenantId(tenantId).build());
        EventsMailboxHandle second = ish.ops().eventsMailboxCreateHandle(options.tenantId(tenantId).build());
        EventsMailboxHandle isolated = ish.ops().eventsMailboxCreateHandle(options.tenantId(null).build())) {
      first.send(EventsMailboxSendRequest.builder().topic("a").payload("123").build());
      assertThrows(IshException.class, () -> second.send(EventsMailboxSendRequest.builder().topic("b").payload("456").build()));
      assertEquals("123", first.pop().message().payload());
      assertEquals(1L, second.send(EventsMailboxSendRequest.builder().topic("b").payload("456").build()).sequence());
      assertEquals(1L, isolated.send(EventsMailboxSendRequest.builder().topic("c").payload("456").build()).sequence());
    }
    Path directory = Files.createTempDirectory("ish-java-tenant-quota-");
    String durableTenant = tenantId + "-durable";
    try (IshClient ish = IshClient.load();
        EventsDurableMailboxHandle first = ish.ops().eventsDurableMailboxOpenHandle(EventsDurableMailboxOpenRequest.builder()
            .path(directory.resolve("first.sqlite").toString()).maxQueueMessages(10L).maxQueueBytes(100L).maxMessageBytes(100L)
            .maxTenantBacklogBytes(5L).tenantId(durableTenant).build());
        EventsDurableMailboxHandle second = ish.ops().eventsDurableMailboxOpenHandle(EventsDurableMailboxOpenRequest.builder()
            .path(directory.resolve("second.sqlite").toString()).maxQueueMessages(10L).maxQueueBytes(100L).maxMessageBytes(100L)
            .maxTenantBacklogBytes(5L).tenantId(durableTenant).build())) {
      first.send(EventsDurableMailboxSendRequest.builder().topic("a").payload("123").build());
      assertThrows(IshException.class, () -> second.send(EventsDurableMailboxSendRequest.builder().topic("b").payload("456").build()));
      assertEquals("123", String.valueOf(first.pop().message().get("payload")));
      assertNotNull(second.send(EventsDurableMailboxSendRequest.builder().topic("b").payload("456").build()));
      assertEquals(1L, second.stats().len());
    } finally {
      deleteTree(directory);
    }
  }

  @Test
  void mailboxOptionsOverrideIndependentlyAndA2aHistoryStartsEmpty() throws Exception {
    Path directory = Files.createTempDirectory("ish-java-mailbox-options-");
    try (IshClient ish = IshClient.load()) {
      try (EventsMailboxHandle bounded = ish.ops().eventsMailboxCreateHandle(EventsMailboxCreateRequest.builder()
          .maxQueueMessages(1L).overflowPolicy(EventsMailboxCreateRequestOverflowPolicy.REJECT).build())) {
        bounded.send(EventsMailboxSendRequest.builder().topic("topic").payload("first").build());
        assertThrows(IshException.class, () -> bounded.send(EventsMailboxSendRequest.builder().topic("topic").payload("second").build()));
      }
      try (EventsDurableMailboxHandle durable = ish.ops().eventsDurableMailboxOpenHandle(EventsDurableMailboxOpenRequest.builder()
          .path(directory.resolve("durable.sqlite").toString()).maxQueueMessages(1L).build())) {
        durable.send(EventsDurableMailboxSendRequest.builder().topic("topic").payload("first").build());
        assertEquals(1L, durable.stats().len());
      }
      try (A2aHandle a2a = ish.ops().a2aCreateHandle()) {
        assertEquals(0, a2a.history().messages().size());
      }
    } finally {
      deleteTree(directory);
    }
  }

  // ------------------------------------------------------------------------------------------ MCP, cycle, OTel

  @Test
  void mcpProtocolDefersOptionalMetadataAndResponseValidationToRust() {
    try (IshClient ish = IshClient.load()) {
      Ops ops = ish.ops();
      var params = MAPPER.createObjectNode();
      var rawRequest = MAPPER.createObjectNode().put("id", 7).put("method", "initialize");
      rawRequest.set("params", params);
      McpClientRequestResponse typed = ops.mcpClientRequest(McpClientRequestRequest.builder().id(7).method("initialize").params(Map.of()).build());
      assertEquals(ish.invoke("mcp.client.request", rawRequest), MAPPER.valueToTree(typed));
      assertEquals("initialize", typed.method());
      assertEquals("2.0", typed.jsonrpc());

      Map<String, Object> explicit = ops.mcpClientRequest(McpClientRequestRequest.builder().id(7).method("initialize")
          .params(Map.of()).protocolVersion("2025-11-25").clientName("sdk-test").clientVersion("1.2.3").build()).params();
      assertEquals("2025-11-25", explicit.get("protocolVersion"));
      assertEquals("sdk-test", ((Map<?, ?>) explicit.get("clientInfo")).get("name"));
      assertEquals("1.2.3", ((Map<?, ?>) explicit.get("clientInfo")).get("version"));

      Map<String, Object> response = Map.of("jsonrpc", "2.0", "id", 7, "result", "ok");
      assertEquals("ok", ops.mcpClientResult(McpClientResultRequest.builder().response(response).build()).asText());
      assertEquals("ok", ops.mcpClientResult(McpClientResultRequest.builder().response(response).expectedId(7).build()).asText());
      assertThrows(IshException.class, () -> ops.mcpClientResult(McpClientResultRequest.builder().response(response).expectedId(MAPPER.nullNode()).build()));
      assertFalse(ops.mcpClientCatalogContinue(McpClientCatalogContinueRequest.builder().pagesReturned(1L).seenCursors(List.of()).build()).continue_());
      assertTrue(ops.mcpClientCatalogContinue(McpClientCatalogContinueRequest.builder().nextCursor("next").pagesReturned(1L).seenCursors(List.of()).build()).continue_());
      assertThrows(IshException.class, () -> ops.mcpClientCatalogContinue(
          McpClientCatalogContinueRequest.builder().nextCursor("seen").pagesReturned(1L).seenCursors(List.of("seen")).build()));
    }
  }

  @Test
  void cycleDetectorUsesRustDefaultsAndExplicitOverrides() {
    try (IshClient ish = IshClient.load();
        CycleDetectorHandle defaults = ish.ops().cycleDetectorCreateHandle();
        CycleDetectorHandle sameDefaults = ish.ops().cycleDetectorCreateHandle();
        CycleDetectorHandle faster = ish.ops().cycleDetectorCreateHandle(CycleDetectorCreateRequest.builder().maxRepeatedCalls(2L).windowSize(10L).build())) {
      for (int i = 0; i < 4; i++) {
        var expected = MAPPER.valueToTree(sameDefaults.beforeTool(CycleDetectorBeforeToolRequest.builder().toolName("lookup").payload(Map.of("q", "same")).build()));
        var actual = MAPPER.valueToTree(defaults.beforeTool(CycleDetectorBeforeToolRequest.builder().toolName("lookup").payload(Map.of("q", "same")).build()));
        assertEquals(expected.path("cycle"), actual.path("cycle"));
        assertEquals(expected.path("message"), actual.path("message"));
        if (i < 2) {
          var warned = MAPPER.valueToTree(faster.beforeTool(CycleDetectorBeforeToolRequest.builder().toolName("lookup").payload(Map.of("q", "same")).action("warn").build()));
          assertEquals(i == 1, warned.path("cycle").asBoolean(), warned.toString());
          assertTrue(warned.path("message").asText().startsWith("Warning:"), warned.toString());
        }
      }
    }
  }

  @Test
  void genAiInterceptorPresetUsesRustLifecycleSpanBuilder() throws Exception {
    try (IshClient ish = IshClient.load()) {
      Ops ops = ish.ops();
      OtelExporterHandle exporter = ops.otelExporterCreateHandle(OtelExporterCreateRequest.builder()
          .serviceName("java-otel-test").traceExportData("full").exportToMemory(true).preset("langfuse")
          .apiKey("public").secretKey("secret").genai(true).build());
      // otel.resolve_exporter is Rust-internal: the generated SDK has no public method for it, only the generic invoke.
      OtelResolveExporterResponse resolved = MAPPER.treeToValue(ops.invoke(OpNames.OTEL_RESOLVE_EXPORTER,
          OtelResolveExporterRequest.builder().preset("langfuse").apiKey("public").secretKey("secret").build()), OtelResolveExporterResponse.class);
      assertEquals("http://localhost:3000/api/public/otel/v1/traces", resolved.endpoint());
      assertEquals("Basic cHVibGljOnNlY3JldA==", resolved.headers().get("Authorization"));
      JsonNode context = MAPPER.readTree("""
          {"trace_id":"0123456789abcdef0123456789abcdef","span_id":"0123456789abcdef",
           "parent_span_id":null,"entity_type":"model","entity_name":"model-x",
           "input_payload":[{"role":"user","content":"hello"}],"output_payload":{"content":"world"},
           "error":null,"duration_ms":2.0,"metadata":{"prompt_tokens":4,"completion_tokens":2}}
          """);
      Map<String, Object> lifecycle = Map.of("event", "after_model", "context", MAPPER.convertValue(context, Map.class));
      exporter.onLifecycle(OtelExporterOnLifecycleRequest.builder().request(lifecycle).build());
      List<Object> spans = exporter.spans().spans();
      assertEquals(1, spans.size());
      JsonNode attrs = MAPPER.valueToTree(spans.get(0)).path("attributes");
      assertTrue(java.util.stream.StreamSupport.stream(attrs.spliterator(), false).anyMatch(
          a -> a.path("key").asText().equals("gen_ai.system") && a.path("value").path("stringValue").asText().equals("ish")), attrs.toString());
      assertTrue(java.util.stream.StreamSupport.stream(attrs.spliterator(), false).anyMatch(
          a -> a.path("key").asText().equals("gen_ai.usage.prompt_tokens") && a.path("value").path("intValue").asText().equals("4")), attrs.toString());
      exporter.close();
      exporter.close();
      IshException error = assertThrows(IshException.class, () -> ops.otelExporterOnLifecycle(
          OtelExporterOnLifecycleRequest.builder().handle(exporter.id()).request(Map.of("event", "after_model")).build()));
      assertTrue(error.getMessage().contains("Invalid OTel exporter handle"), error.getMessage());
    }
  }
}

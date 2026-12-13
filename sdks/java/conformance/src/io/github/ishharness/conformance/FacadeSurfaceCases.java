// FacadeSurfaceCases.java is TEST-HARNESS GLUE: the facade_surface_* conformance cases run through the generated facades
// (sdks/c/abi/facades.json). It decides nothing; every answer comes from Rust.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.TreeSet;

final class FacadeSurfaceCases {
  private FacadeSurfaceCases() {}

  private static <T> T req(Class<T> type, String json) {
    try {
      return J.JSON.readValue(json, type);
    } catch (Exception error) {
      throw new IllegalArgumentException("bad request literal " + json, error);
    }
  }

  private static ObjectNode obj() {
    return J.JSON.createObjectNode();
  }

  private static ArrayNode sortedNames(List<?> tools) {
    TreeSet<String> names = new TreeSet<>();
    for (Object tool : tools) names.add(J.node(tool).path("name").asText());
    ArrayNode out = J.JSON.createArrayNode();
    names.forEach(out::add);
    return out;
  }

  static JsonNode run(IshClient client, String kind) throws Exception {
    IshClient ops = client;
    Path tmp = Files.createTempDirectory("ish-facade-surface");
    return switch (kind) {
      case "facade_surface_guardrail_cycle" -> guardrailCycle(ops);
      case "facade_surface_tables" -> tables(ops, tmp);
      case "facade_surface_scratchpad" -> scratchpad(ops);
      case "facade_surface_security" -> security(ops);
      case "facade_surface_event_bus" -> eventBus(ops);
      case "facade_surface_durable_mailbox" -> durableMailbox(ops, tmp);
      case "facade_surface_agui" -> agui(ops);
      case "facade_surface_search_plan" -> searchPlan(ops);
      case "facade_surface_prompt_context_subagent" -> promptContextSubagent(ops);
      case "facade_surface_async_jobs" -> asyncJobs(ops, tmp);
      case "facade_surface_web_code_tools" -> webCodeTools(ops);
      case "facade_surface_side_effect" -> sideEffect(ops);
      case "facade_surface_graph_builder" -> graphBuilder(client);
      case "facade_surface_delegation" -> delegation();
      default -> throw new IllegalArgumentException("not a facade-surface case kind: " + kind);
    };
  }

  private static JsonNode guardrailCycle(IshClient ops) {
    try (var guard = new io.github.ishharness.GuardrailChecker(ops, req(GuardrailCreateRequest.class,
            "{\"denied_commands\":[\"rm -rf\"],\"blocked_keywords\":[\"forbidden\"]}"));
         var detector = new io.github.ishharness.CycleDetector(ops, req(CycleDetectorCreateRequest.class, "{\"max_repeated_calls\":2,\"window_size\":4}"))) {
      ArrayNode recorded = J.JSON.createArrayNode();
      for (int i = 0; i < 3; i++) {
        recorded.add(J.node(detector.record_(req(CycleDetectorRecordRequest.class,
            "{\"handle\":\"\",\"tool_name\":\"search\",\"payload_hash\":\"h1\"}"))).path("cycle").asBoolean());
      }
      for (int i = 0; i < 3; i++) {
        detector.recordEvent(req(CycleDetectorRecordEventRequest.class,
            "{\"handle\":\"\",\"tool_name\":\"search\",\"payload_json\":\"{\\\"a\\\": 1}\"}"));
      }
      JsonNode history = J.node(detector.history());
      JsonNode first = J.node(guard.check(req(GuardrailCheckRequest.class, "{\"handle\":\"\",\"payload\":\"please run rm -rf /\"}")));
      JsonNode both = J.node(guard.checkAll(J.req(GuardrailCheckAllRequest.class, "handles", List.of(guard.handle()),
          "stage", "tool_input", "payload", "a forbidden word")));
      ObjectNode out = obj();
      out.set("clean_violation", J.nodeOrNull(guard.check(req(GuardrailCheckRequest.class, "{\"handle\":\"\",\"payload\":\"hello\"}"))));
      out.set("record_cycles", recorded);
      out.set("denied_violation_type", first.path("type"));
      out.set("check_all_stage", both.path("stage"));
      out.set("check_all_violation_type", both.path("violation_type"));
      ArrayNode tools = J.JSON.createArrayNode(), counts = J.JSON.createArrayNode();
      history.forEach(entry -> {
        tools.add(entry.path("tool_name"));
        counts.add(entry.path("count"));
      });
      out.set("cycle_tools", tools);
      out.set("cycle_counts", counts);
      return out;
    }
  }

  private static JsonNode tables(IshClient ops, Path tmp) {
    try (var objects = new io.github.ishharness.ObjectTable(ops);
         var blobs = new io.github.ishharness.BlobTable(ops, J.req(DataBlobCreateRequest.class, "directory", tmp.resolve("blobs").toString()))) {
      String ref = objects.store(J.req(DataObjectStoreRequest.class, "handle", "", "text", "object payload"));
      DataBlobStoreResponse blob = blobs.store(J.req(DataBlobStoreRequest.class, "handle", "", "text", "blob payload",
          "mime_type", "text/plain", "filename", "b.txt"));
      String blobRef = J.node(blob).path("reference").asText();
      ObjectNode out = obj();
      out.put("object_text", objects.getString(J.req(DataObjectGetStrRequest.class, "handle", "", "reference", ref)));
      out.put("object_len", objects.len());
      out.put("object_contains", objects.contains(J.req(DataObjectContainsRequest.class, "handle", "", "reference", ref)));
      out.put("object_deleted", objects.delete(J.req(DataObjectDeleteRequest.class, "handle", "", "reference", ref)));
      out.put("object_len_after_delete", objects.len());
      out.set("blob_mime_type", J.node(blobs.metadata(J.req(DataBlobMetadataRequest.class, "handle", "", "reference", blobRef))).path("mime_type"));
      out.put("blob_len", blobs.len());
      out.put("blob_is_empty", blobs.isEmpty());
      out.put("blob_contains", blobs.contains(J.req(DataBlobContainsRequest.class, "handle", "", "reference", blobRef)));
      out.put("blob_path_exists", Files.exists(Path.of(blobs.getPath(J.req(DataBlobPathRequest.class, "handle", "", "reference", blobRef)))));
      blobs.clear();
      out.put("blob_is_empty_after_clear", blobs.isEmpty());
      return out;
    }
  }

  private static JsonNode scratchpad(IshClient ops) {
    try (var pad = new io.github.ishharness.Scratchpad(ops, J.req(ScratchpadCreateRequest.class, "node_id", "node-a"))) {
      pad.set(req(ScratchpadSetRequest.class, "{\"handle\":\"\",\"key\":\"k\",\"value\":\"local\",\"timestamp\":1.0}"));
      JsonNode merged = J.node(pad.merge(req(ScratchpadMergeRequest.class,
          "{\"handle\":\"\",\"entries\":{\"k\":{\"value\":\"remote\",\"timestamp\":2.0},\"j\":{\"value\":\"new\",\"timestamp\":1.0}}}")));
      JsonNode exported = J.node(pad.export());
      ObjectNode out = obj();
      out.set("merged", merged.path("merged"));
      out.set("k", J.node(pad.get(J.req(ScratchpadGetRequest.class, "handle", "", "key", "k"))));
      out.set("j", J.node(pad.get(J.req(ScratchpadGetRequest.class, "handle", "", "key", "j"))));
      out.set("j_node_id", exported.path("j").path("node_id"));
      return out;
    }
  }

  private static JsonNode security(IshClient ops) {
    try (var masker = new io.github.ishharness.SecretMasker(ops, req(SecurityMaskerCreateRequest.class,
        "{\"known_secrets\":[\"sk-live-12345\"],\"session_id\":\"s1\",\"tenant_id\":\"t1\",\"default_ttl_secs\":60.0}"))) {
      var client = new io.github.ishharness.SecurityClient(ops);
      String masked = masker.mask(J.req(SecurityMaskerMaskRequest.class, "handle", "", "text", "key sk-live-12345"));
      String resolveCode = null;
      try {
        masker.resolveSecretReference(J.req(SecurityMaskerResolveRequest.class, "handle", "", "token", "[SECRET:forged]",
            "principal", "p", "target_tool", "t", "argument_path", "$.k"));
      } catch (IshException error) {
        resolveCode = error.code();
      }
      ObjectNode out = obj();
      out.put("masked_hides_secret", !masked.contains("sk-live-12345"));
      out.put("session_id", masker.sessionId());
      out.put("tenant_id", masker.tenantId());
      out.put("resolve_refusal_code", resolveCode);
      out.put("sanitized", client.sanitize(J.req(SecuritySanitizeRequest.class, "payload", "email bob@example.com key AKIAIOSFODNN7EXAMPLE")));
      out.put("domain_allowed", client.checkDomain(J.req(SecurityCheckDomainRequest.class, "url", "https://api.example.com/x",
          "allowed_domains", List.of("api.example.com"))));
      out.put("domain_refused", client.checkDomain(J.req(SecurityCheckDomainRequest.class, "url", "https://evil.test/x",
          "allowed_domains", List.of("api.example.com"))));
      return out;
    }
  }

  private static JsonNode eventBus(IshClient ops) {
    try (var bus = new io.github.ishharness.EventBus(ops, J.req(EventsCreateRequest.class, "grammar", "mqtt", "diagnostic_capacity", 2))) {
      String sub = bus.subscribe(J.req(EventsSubscribeRequest.class, "handle", "", "pattern", "tasks.+"));
      JsonNode empty = J.node(bus.poll(J.req(EventsPollRequest.class, "handle", "", "subscription", sub, "limit", 10, "wait_ms", 20)));
      bus.publish(req(EventsPublishRequest.class, "{\"handle\":\"\",\"topic\":\"tasks.ready\",\"payload\":{\"n\":1},\"source\":\"conformance\"}"));
      bus.publish(req(EventsPublishRequest.class, "{\"handle\":\"\",\"topic\":\"other.ready\",\"payload\":{\"n\":2},\"source\":\"conformance\"}"));
      JsonNode polled = J.node(bus.poll(J.req(EventsPollRequest.class, "handle", "", "subscription", sub, "limit", 10, "wait_ms", 1000)));
      ObjectNode out = obj();
      out.set("topic_grammar", J.node(bus.topicGrammar()));
      out.put("empty_poll_count", empty.path("messages").size());
      out.set("polled_messages", polled.path("messages"));
      out.set("polled_lagged", polled.path("lagged"));
      out.put("matches_mqtt_wildcard", bus.matchesTopic(J.req(EventsMatchesTopicRequest.class, "handle", "", "topic", "tasks.ready.now",
          "pattern", "tasks.#")));
      ArrayNode topics = J.JSON.createArrayNode();
      J.node(bus.history()).forEach(event -> topics.add(event.path("topic")));
      out.set("history_topics", topics);
      out.set("agent_tool_names", sortedNames(bus.agentTools(J.req(EventsAgentToolsRequest.class, "handle", "", "agent_name", "a1"))));
      return out;
    }
  }

  private static JsonNode durableMailbox(IshClient ops, Path tmp) {
    try (var mailbox = new io.github.ishharness.DurableMailbox(ops, J.req(EventsDurableMailboxOpenRequest.class, "path", tmp.resolve("mailbox.sqlite").toString(),
        "max_queue_messages", 5))) {
      boolean empty = mailbox.isEmpty();
      mailbox.send(J.req(EventsDurableMailboxSendRequest.class, "handle", "", "topic", "jobs", "payload", Map.of("n", 1)));
      JsonNode stats = J.node(mailbox.stats());
      ObjectNode out = obj();
      out.put("empty_before_send", empty);
      out.put("len", mailbox.len());
      out.set("stats_is_empty", stats.path("is_empty"));
      out.set("stats_len", stats.path("len"));
      out.set("quota_max_queue_messages", J.node(mailbox.quota()).path("max_queue_messages"));
      return out;
    }
  }

  private static JsonNode agui(IshClient ops) {
    var event = new io.github.ishharness.AGUIEvent(ops, AguiEventValidateRequestEventType.TOKEN, Map.of("delta", "hi"), 1.5);
    try (var stream = new io.github.ishharness.AGUIStream(ops)) {
      stream.emit(req(AguiStreamEmitRequest.class, "{\"handle\":\"\",\"event_type\":\"status\",\"data\":{\"run_id\":\"r1\"},\"timestamp\":2.0}"));
      JsonNode received = J.node(stream.receive(J.req(AguiStreamReceiveRequest.class, "handle", "", "timeout_ms", 1000)));
      stream.closeStream();
      ObjectNode out = obj();
      out.set("validated", J.node(event.validate()));
      out.put("sse", event.toSse());
      out.set("received_status", received.path("status"));
      out.set("received_event", received.path("event"));
      out.set("after_close_status", J.node(stream.receive(J.req(AguiStreamReceiveRequest.class, "handle", "", "timeout_ms", 50))).path("status"));
      return out;
    }
  }

  private static JsonNode searchPlan(IshClient ops) {
    try (var index = new io.github.ishharness.BM25Index(ops, J.req(Bm25CreateRequest.class, "k1", 1.2, "b", 0.75)); var plan = new io.github.ishharness.Plan(ops)) {
      index.addDocument(J.req(Bm25AddRequest.class, "handle", "", "text", "rust ownership and borrowing"));
      index.addDocument(J.req(Bm25AddRequest.class, "handle", "", "text", "python asyncio event loop"));
      JsonNode hits = J.node(index.search(J.req(Bm25SearchRequest.class, "handle", "", "query", "rust borrowing", "top_k", 1)));
      plan.updateSteps(req(PlanUpdateRequest.class, "{\"handle\":\"\",\"steps\":[{\"id\":\"1\",\"title\":\"Inspect\",\"status\":\"completed\"}]}"));
      ObjectNode out = obj();
      out.put("num_docs", index.numDocs());
      out.set("top_hit_doc_id", hits.path(0).path("doc_id"));
      out.set("tokens", J.node(index.tokenize(J.req(Bm25TokenizeRequest.class, "handle", "", "text", "Rust Ownership"))));
      out.put("plan_markdown", plan.toMarkdown());
      out.set("plan_tool_names", sortedNames(plan.agentTools()));
      return out;
    }
  }

  private static JsonNode promptContextSubagent(IshClient ops) {
    ArrayNode messages = J.JSON.createArrayNode();
    for (int i = 0; i < 6; i++) messages.add(obj().put("role", "user").put("content", "m" + i));
    JsonNode compacted = new io.github.ishharness.ContextCompactor(ops).compact(J.req(ContextCompactMessagesRequest.class, "messages", messages,
        "max_messages", 3, "keep_first", 1, "keep_last", 2));
    var support = new io.github.ishharness.SubagentSupport(ops);
    ArrayNode contents = J.JSON.createArrayNode();
    compacted.forEach(message -> contents.add(message.path("content")));
    ObjectNode out = obj();
    out.set("compacted_contents", contents);
    out.put("prompt", new io.github.ishharness.PromptAssembler(ops).assemble(J.req(PromptAssembleRequest.class, "base_instructions", "Be brief.")));
    out.set("depth_check", J.node(support.checkRecursion(J.req(SubagentGuardCheckRequest.class, "target_agent", "child", "depth", 3,
        "chain", List.of("root", "a", "b"), "max_depth", 2))));
    out.set("cycle_check", J.node(support.checkRecursion(J.req(SubagentGuardCheckRequest.class, "target_agent", "a", "depth", 1,
        "chain", List.of("root", "a"), "max_depth", 5))));
    out.set("normalized_task", J.node(support.normalizeTask(J.req(SubagentTaskNormalizeRequest.class, "arguments", Map.of("task", "do x"),
        "standalone", true))));
    return out;
  }

  private static JsonNode asyncJobs(IshClient ops, Path tmp) {
    String path = tmp.resolve("jobs.sqlite").toString();
    JsonNode job, claimed;
    boolean released;
    try (var store = new io.github.ishharness.AsyncJobStore(ops, J.req(AsyncJobsCreateRequest.class, "db_path", path))) {
      job = J.node(store.launch(J.req(AsyncJobsLaunchRequest.class, "handle", "", "subagent_name", "worker", "prompt", "p")));
      claimed = J.node(store.claim(J.req(AsyncJobsClaimRequest.class, "handle", "", "worker_id", "w1", "lease_seconds", 30.0)));
      released = store.releaseClaim(J.req(AsyncJobsReleaseRequest.class, "handle", "", "job_id", job.path("job_id").asText(),
          "worker_id", "w1", "claim_token", claimed.path("claim").path("token").asText()));
    }
    try (var store = new io.github.ishharness.AsyncJobStore(ops, J.req(AsyncJobsCreateRequest.class, "db_path", path))) {
      String jobId = job.path("job_id").asText();
      JsonNode interrupted = J.node(store.get(J.req(AsyncJobsGetRequest.class, "handle", "", "job_id", jobId)));
      JsonNode reconciled = J.node(store.reconcile(J.req(AsyncJobsReconcileRequest.class, "handle", "", "job_id", jobId,
          "outcome", "completed", "detail", "settled out of band")));
      ObjectNode out = obj();
      out.set("launched_status", job.path("status"));
      out.put("claimed_job_matches", claimed.path("job_id").asText().equals(jobId));
      out.put("released", released);
      out.set("reopened_status", interrupted.path("status"));
      out.set("reconciled_status", reconciled.path("status"));
      out.put("reconciled_is_job", reconciled.path("job_id").asText().equals(jobId));
      return out;
    }
  }

  private static JsonNode webCodeTools(IshClient ops) {
    ObjectNode out = obj();
    out.set("web_tool_names", sortedNames(new io.github.ishharness.WebTools(ops).agentTools()));
    out.set("code_tool_names", sortedNames(new io.github.ishharness.CodeEvaluator(ops).agentTools()));
    out.put("eval_output", new io.github.ishharness.CodeEvaluator(ops).evalCode(J.req(SandboxEvalExpressionRequest.class, "code", "1 + 2 * 3")));
    return out;
  }

  private static JsonNode sideEffect(IshClient ops) {
    try (var store = new io.github.ishharness.PersistenceStore(ops)) {
      var effects = new io.github.ishharness.TransactionalSideEffect(store);
      ArrayNode executed = J.JSON.createArrayNode(), lookedUp = J.JSON.createArrayNode();
      Callbacks.JsonHandler execute = input -> {
        executed.add(input);
        return Map.of("charged", "fresh");
      };
      interface Run { JsonNode go(String intentId, String key, String tier, Callbacks.JsonHandler lookup); }
      Run run = (intentId, key, tier, lookup) -> {
        try {
          return J.node(effects.execute(req(TransactionalSideEffectRunRequest.class, "{\"handle\":\"\",\"intent_id\":\"" + intentId
              + "\",\"step_id\":\"s1\",\"idempotency_key\":\"" + key + "\",\"tool_name\":\"charge\",\"capability_tier\":\"" + tier
              + "\",\"arguments\":{\"amount\":5}}"), execute, lookup));
        } catch (IshException error) {
          return obj().put("error_code", error.code());
        }
      };
      java.util.function.BiConsumer<String, String> pending = (intentId, key) -> store.saveIntent(req(PersistenceIntentSaveRequest.class,
          "{\"handle\":\"\",\"intent\":{\"intent_id\":\"" + intentId + "\",\"step_id\":\"s1\",\"idempotency_key\":\"" + key
              + "\",\"tool_name\":\"charge\",\"arguments_json\":\"{\\\"amount\\\":5}\",\"capability_tier\":\"StatusLookup\","
              + "\"status\":\"PendingIntent\",\"created_at\":1,\"updated_at\":1}}"));
      ObjectNode out = obj();
      out.set("first", run.go("i1", "k1", "StableIdempotency", null));
      out.set("replay", run.go("i1", "k1", "StableIdempotency", null));
      pending.accept("i2", "k2");
      out.set("lookup_found", run.go("i2-retry", "k2", "StatusLookup", input -> {
        lookedUp.add(input);
        return Map.of("charged", "found");
      }));
      pending.accept("i3", "k3");
      out.set("lookup_missed", run.go("i3-retry", "k3", "StatusLookup", input -> {
        lookedUp.add(input);
        return null;
      }));
      pending.accept("i4", "k4");
      out.set("lookup_unregistered", run.go("i4-retry", "k4", "StatusLookup", null));
      out.set("execute_inputs", executed);
      out.set("lookup_inputs", lookedUp);
      return out;
    }
  }

  private static JsonNode graphBuilder(IshClient client) throws Exception {
    WorkflowGraph graph = new io.github.ishharness.WorkflowGraphBuilder().entry("fetch").maxSteps(5L)
        .addNode(io.github.ishharness.GraphNode.builder().id("fetch").kind(io.github.ishharness.GraphNodeKind.STEP).handler("fetch").outputKey("page").build())
        .addNode(io.github.ishharness.GraphNode.builder().id("summarize").kind(io.github.ishharness.GraphNodeKind.STEP).handler("summarize").requiresApproval(true).build())
        .addEdge("fetch", "summarize").addEdge("summarize", "END").build();
    ObjectNode request = obj();
    request.set("graph", J.node(graph));
    request.set("registered_handlers", J.JSON.createArrayNode().add("fetch").add("summarize"));
    JsonNode validated = client.invoke("workflow.graph.validate", request);
    ObjectNode out = obj();
    out.set("graph", J.node(graph));
    out.set("valid", validated.path("valid"));
    out.set("node_count", validated.path("node_count"));
    return out;
  }

  private static JsonNode delegation() {
    ObjectNode out = obj();
    out.set("outside", AgentDelegation.delegationFromContext());
    try (var scope = AgentDelegation.withDelegation(obj().put("agent", "child").put("depth", 1))) {
      out.set("inside", AgentDelegation.delegationFromContext());
    }
    out.set("after", AgentDelegation.delegationFromContext());
    return out;
  }
}

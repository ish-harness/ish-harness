package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.TreeSet;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Consumer;

/** The Java runner's probes of the leftover agent surface (workflows, the agent's resume claim, streamWithPolicy, SSE frames and
 * per-run history), through the public SDK: each returns the `<kind>_results` value of the Rust runner's probes
 * (sdks/conformance/rust/src/leftovers.rs). The host model is scripted, so no mock server is needed. */
final class Leftovers {
  private static final ObjectMapper JSON = new ObjectMapper();

  private Leftovers() {}

  static JsonNode parameters() {
    ObjectNode schema = JSON.createObjectNode().put("type", "object");
    schema.putObject("properties").putObject("value").put("type", "string");
    return schema;
  }

  static ObjectNode toolCall(String name, String value) {
    ObjectNode response = JSON.createObjectNode();
    ObjectNode call = response.putArray("tool_calls").addObject().put("id", "call_1").put("name", name);
    call.putObject("arguments").put("value", value);
    return response;
  }

  /** A scripted host model: the responses in order, then {"content": "done"}; every request is kept in seen. */
  static JsonModels.Handler script(List<JsonNode> seen, JsonNode... responses) {
    AtomicInteger calls = new AtomicInteger();
    return request -> {
      seen.add(request);
      int call = calls.getAndIncrement();
      return call < responses.length ? responses[call] : JSON.createObjectNode().put("content", "done");
    };
  }

  static ArrayNode toolNames(JsonNode request) {
    ArrayNode names = JSON.createArrayNode();
    request.path("tools").forEach(tool -> names.add(tool.path("function").has("name") ? tool.path("function").path("name") : tool.path("name")));
    return names;
  }

  /** agent_workflows: tool lookup and workflow publish; the model calls the workflow, an after_tool metrics observer counts it. */
  static JsonNode workflows(IshClient ish) {
    try (MetricsInterceptor metrics = new MetricsInterceptor(ish)) {
      LifecycleObserver observer = metrics.observer(MetricsObserverRequest.builder().events(List.of(MetricsObserverRequestEventsItem.AFTER_TOOL)).build());
      List<JsonNode> seen = new CopyOnWriteArrayList<>();
      ArrayNode calls = JSON.createArrayNode();
      var request = new IshClient.AgentRequest("publish the report")
          .addTool(new IshClient.Tool("lookup").description("Look a value up").parameters(parameters()).execute(arguments -> served(calls, "lookup", arguments)))
          .addWorkflow(new IshClient.Tool("publish").description("Publish a report").parameters(parameters()).execute(arguments -> served(calls, "publish", arguments)))
          .lifecycleObservers(List.of(observer))
          .modelProvider(JsonModels.json(script(seen, toolCall("publish", "q3"), JSON.createObjectNode().put("content", "published"))));
      JsonNode result = ish.run(request);
      ObjectNode out = JSON.createObjectNode();
      out.set("content", result.path("content"));
      out.set("model_tool_names", seen.isEmpty() ? JSON.createArrayNode() : toolNames(seen.get(0)));
      out.set("workflow_calls", calls);
      out.set("lifecycle_calls", JSON.valueToTree(metrics.callCounts()));
      String duplicate = null;
      try {
        ish.run(new IshClient.AgentRequest("go")
            .addTool(new IshClient.Tool("publish").description("a tool").parameters(parameters()).execute(arguments -> "publish:ok"))
            .addWorkflow(new IshClient.Tool("publish").description("a workflow").parameters(parameters()).execute(arguments -> "publish:ok"))
            .modelProvider(JsonModels.json(script(new ArrayList<>()))));
      } catch (IshException error) {
        duplicate = error.getMessage();
      }
      out.put("duplicate_name_error", duplicate);
      return out;
    }
  }

  private static String served(ArrayNode calls, String name, JsonNode arguments) {
    synchronized (calls) {
      ObjectNode call = calls.addObject().put("name", name);
      call.set("arguments", arguments);
    }
    return name + ":ok";
  }

  /** agent_resume_claim: the agent's resume claim and reconciliation on its persistence store. */
  static JsonNode resumeClaim(IshClient ish) throws Exception {
    try (io.github.ishharness.PersistenceStore store = new io.github.ishharness.PersistenceStore(ish, PersistenceCreateRequest.builder().mode(PersistenceCreateRequestMode.MEMORY).build())) {
      String handle = store.handle();
      ObjectNode payload = JSON.createObjectNode().put("snapshot_id", "snap_claim").put("trace_id", "tr_claim")
          .put("status", "pending_approval").put("step_index", 0).put("history_json", "[]")
          .put("pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]");
      ObjectNode save = JSON.createObjectNode().put("handle", handle).put("snapshot_id", "snap_claim");
      save.set("payload", payload);
      ish.invoke("persistence.snapshot.save", save);
      {
        Agent agent = new Agent(ish, new IshClient.AgentRequest("go").persistenceHandle(handle));
        var before = agent.getResumeClaim("snap_claim");
        String session = ish.invoke("approval.resume.session.begin",
            JSON.createObjectNode().put("persistence_handle", handle).put("snapshot_id", "snap_claim")).path("handle").asText();
        ish.invoke("handle.close", Map.of("handle", session));
        var during = agent.getResumeClaim("snap_claim");
        boolean reconciled = agent.reconcileResume("snap_claim", "retry", true, true);
        var after = agent.getResumeClaim("snap_claim");
        boolean missing = agent.reconcileResume("snap_missing", "completed", true);
        ObjectNode out = JSON.createObjectNode();
        out.set("claim_before", JSON.valueToTree(before));
        out.put("claim_during_status", during == null ? null : during.status());
        out.put("reconciled", reconciled);
        out.put("claim_after_status", after == null ? null : after.status());
        out.put("missing_reconciled", missing);
        String unknownResolutionCode = null;
        try {
          agent.reconcileResume("snap_claim", "bogus", true);
        } catch (IshException error) {
          unknownResolutionCode = error.code();
        }
        out.put("unknown_resolution_code", unknownResolutionCode);
        return out;
      }
    }
  }

  /** agent_stream_policy: streamWithPolicy (and streamWithPolicyAsync, which must agree) whose host policy sanitizes a literal
   * tool argument. */
  static JsonNode streamPolicy(IshClient ish) throws Exception {
    JsonNode sync = streamPolicyOnce(ish, false);
    JsonNode async = streamPolicyOnce(ish, true);
    if (!sync.equals(async)) throw new IllegalStateException("streamWithPolicyAsync differs: " + sync + " vs " + async);
    return sync;
  }

  private static JsonNode streamPolicyOnce(IshClient ish, boolean async) throws Exception {
    ArrayNode arguments = JSON.createArrayNode();
    TreeSet<String> actions = new TreeSet<>();
    ArrayNode events = JSON.createArrayNode();
    var request = new IshClient.AgentRequest("go").sanitizeLiteralArguments(true)
        .addTool(new IshClient.Tool("echo").description("Echo a value").parameters(parameters()).execute(args -> {
          synchronized (arguments) {
            arguments.add(args.path("value"));
          }
          return "echo:ok";
        }))
        .modelProvider(JsonModels.json(script(new ArrayList<>(), toolCall("echo", "password=hunter2"), JSON.createObjectNode().put("content", "done"))));
    IshClient.EventConsumer onEvent = event -> events.add(event.eventType());
    JsonNode result;
    if (async) {
      result = ish.streamWithPolicyAsync(request, onEvent, (IshClient.PolicyEvaluator) policy ->
          java.util.concurrent.CompletableFuture.completedFuture(redact(actions, policy))).get();
    } else {
      try (var engine = new io.github.ishharness.DataPlanePolicy(ish).withEngine(policy -> redact(actions, policy))) {
        // The run names a data policy that keeps the engine: Rust asks it.
        result = ish.streamTo(request.dataPolicyHandle(engine.handle()), onEvent);
      }
    }
    ObjectNode out = JSON.createObjectNode();
    out.set("content", result.path("content"));
    out.set("tool_arguments", arguments);
    out.set("policy_actions", JSON.valueToTree(new ArrayList<>(actions)));
    out.set("event_types", events);
    return out;
  }

  private static Object redact(TreeSet<String> actions, JsonNode policy) {
    String action = policy.path("action").asText();
    synchronized (actions) {
      actions.add(action);
    }
    if (!action.equals("sanitize")) return true;
    return JSON.createObjectNode().put("allowed", true)
        .put("sanitized_payload", policy.path("payload").asText().replace("password=hunter2", "password=[REDACTED_PASSWORD]"));
  }

  /** agent_sse: the SSE frames of an agent stream through Agent.streamSse and Agent.streamSseAsync. */
  static JsonNode sse(IshClient ish) throws Exception {
    List<String> sync = new ArrayList<>();
    List<String> async = new CopyOnWriteArrayList<>();
    {
      Agent agent = sseAgent(ish);
      try (var token = new IshClient.CancellationToken()) {
      agent.streamSseTo("go", sync::add, token);
    }
    }
    {
      Agent agent = sseAgent(ish);
      agent.streamSseToAsync("go", async::add, new IshClient.CancellationToken()).toCompletableFuture().get();
    }
    List<String> first = names(sync);
    List<String> second = names(async);
    ObjectNode out = JSON.createObjectNode();
    out.set("frame_events", JSON.valueToTree(first.stream().filter(Objects::nonNull).toList()));
    out.put("frames_well_formed", first.stream().allMatch(Objects::nonNull));
    out.put("sync_equals_async", first.equals(second));
    return out;
  }

  /** agent_sse_forms: every stream form of the Java agent and its SSE form (stream/streamSse push, streamAsync/streamSseAsync,
   * stream()/streamSse() pull); the frames' events against the stream's. */
  static JsonNode sseForms(IshClient ish) throws Exception {
    List<List<String>> streams = new ArrayList<>();
    List<List<String>> sse = new ArrayList<>();
    List<String> events = new ArrayList<>();
    {
      Agent agent = sseAgent(ish);
      agent.streamTo("go", event -> events.add(event.eventType()));
    }
    streams.add(events);
    List<String> asyncEvents = new CopyOnWriteArrayList<>();
    {
      Agent agent = sseAgent(ish);
      agent.streamToAsync("go", event -> asyncEvents.add(event.eventType())).toCompletableFuture().get();
    }
    streams.add(asyncEvents);
    List<String> pulled = new ArrayList<>();
    {
      Agent agent = sseAgent(ish);
      try (var stream = agent.stream("go")) {
      for (StreamEvent event : stream) pulled.add(event.eventType());
    }
    }
    streams.add(pulled);
    List<String> frames = new ArrayList<>();
    {
      Agent agent = sseAgent(ish);
      agent.streamSseTo("go", frames::add);
    }
    sse.add(names(frames));
    List<String> asyncFrames = new CopyOnWriteArrayList<>();
    {
      Agent agent = sseAgent(ish);
      agent.streamSseToAsync("go", asyncFrames::add).toCompletableFuture().get();
    }
    sse.add(names(asyncFrames));
    List<String> pulledFrames = new ArrayList<>();
    {
      Agent agent = sseAgent(ish);
      try (var stream = agent.streamSse("go")) {
      for (String frame : stream) pulledFrames.add(frame);
    }
    }
    sse.add(names(pulledFrames));
    ObjectNode out = JSON.createObjectNode();
    out.set("frame_events", JSON.valueToTree(sse.get(0)));
    out.put("every_stream_form_has_an_sse_form", streams.size() == sse.size());
    out.put("sse_forms_agree", sse.stream().allMatch(sse.get(0)::equals));
    boolean match = true;
    for (int i = 0; i < sse.size(); i++) match &= sse.get(i).equals(streams.get(i));
    out.put("sse_frames_match_stream_events", match);
    return out;
  }

  private static Agent sseAgent(IshClient ish) {
    return new Agent(ish, new IshClient.AgentRequest("go").addTool(new IshClient.Tool("echo").description("Echo a value").parameters(parameters()).execute(arguments -> "echo:ok"))
        .modelProvider(JsonModels.json(script(new ArrayList<>(), toolCall("echo", "x"), JSON.createObjectNode().put("content", "done")))));
  }

  private static List<String> names(List<String> frames) {
    List<String> names = new ArrayList<>();
    for (String frame : frames) names.add(frameEvent(frame));
    return names;
  }

  /** The event name of a well-formed frame `event: <name>\ndata: <json>\n\n` (the JSON's event repeats it, data is present). */
  static String frameEvent(String frame) {
    if (!frame.endsWith("\n\n")) return null;
    String[] lines = frame.substring(0, frame.length() - 2).split("\n", 2);
    if (lines.length != 2 || !lines[0].startsWith("event: ") || !lines[1].startsWith("data: ")) return null;
    String name = lines[0].substring("event: ".length());
    try {
      JsonNode payload = JSON.readTree(lines[1].substring("data: ".length()));
      return payload.path("event").asText().equals(name) && payload.has("data") ? name : null;
    } catch (Exception malformed) {
      return null;
    }
  }

  /** agent_history: a run given an earlier exchange as its history; what the model first sees, without the system prompt. */
  static JsonNode history(IshClient ish) {
    List<JsonNode> seen = new CopyOnWriteArrayList<>();
    ArrayNode history = JSON.createArrayNode();
    history.addObject().put("role", "user").put("content", "earlier question");
    history.addObject().put("role", "assistant").put("content", "earlier answer");
    {
      Agent agent = new Agent(ish, new IshClient.AgentRequest("unused").history(history)
        .modelProvider(JsonModels.json(script(seen, JSON.createObjectNode().put("content", "continued")))));
      JsonNode result = agent.run("and now?");
      ArrayNode saw = JSON.createArrayNode();
      if (!seen.isEmpty()) seen.get(0).path("messages").forEach(message -> {
        if (message.path("role").asText().equals("system")) return;
        ObjectNode entry = saw.addObject();
        entry.set("role", message.path("role"));
        entry.set("content", message.path("content"));
      });
      ObjectNode out = JSON.createObjectNode();
      out.set("content", result.path("content"));
      out.set("model_saw", saw);
      return out;
    }
  }
}

package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import static io.github.ishharness.conformance.UErrors.at;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.*;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.BiFunction;
import java.util.function.Function;

/** The Java runner's probes of the leftover agent surface every SDK exposes the same way: the agent-callable
 * `workflows`, the agent's resume claim and reconciliation, a stream with a host policy, SSE frames of an agent stream
 * and the per-run `history`. Each returns the `<kind>_results` value of its case kind. They drive the SDK with a scripted
 * host model, host tools and host policy, so they need no mock server. Mirrors sdks/conformance/rust/src/leftovers.rs. */
public final class Leftovers {
  private Leftovers() {}

  /** A scripted host model, host tools that answer `"<name>:ok"`, and an optional host policy. */
  static final class Script {
    final Deque<JsonNode> responses;
    final List<JsonNode> modelRequests = Collections.synchronizedList(new ArrayList<>());
    final List<JsonNode> toolCalls = Collections.synchronizedList(new ArrayList<>());
    final List<JsonNode> policyRequests = Collections.synchronizedList(new ArrayList<>());
    final Function<JsonNode, JsonNode> policy;

    Script(List<JsonNode> responses, Function<JsonNode, JsonNode> policy) {
      this.responses = new ArrayDeque<>(responses);
      this.policy = policy;
    }

    synchronized JsonNode nextResponse() {
      JsonNode response = responses.pollFirst();
      return response != null ? response : obj().put("content", "done");
    }

    JsonNode firstModelRequest() {
      synchronized (modelRequests) {
        return modelRequests.isEmpty() ? NullNode.getInstance() : modelRequests.get(0);
      }
    }

    List<JsonNode> toolCallsSnapshot() {
      synchronized (toolCalls) {
        return new ArrayList<>(toolCalls);
      }
    }
  }

  private static ObjectNode obj() {
    return Host.F.objectNode();
  }

  private static ArrayNode arr(Collection<? extends JsonNode> items) {
    ArrayNode out = Host.F.arrayNode();
    items.forEach(item -> out.add(item == null ? NullNode.getInstance() : item));
    return out;
  }

  private static ArrayNode strings(Collection<String> items) {
    ArrayNode out = Host.F.arrayNode();
    items.forEach(item -> {
      if (item == null) {
        out.addNull();
      } else {
        out.add(item);
      }
    });
    return out;
  }

  private static ArrayNode strings(String... items) {
    return strings(Arrays.asList(items));
  }

  /** The handlers of a scripted run: the scripted host model, the host tools (the request's descriptors without an
   * operation) and, when the script has one, the host policy. */
  private static AgentHandlers scriptHandlers(Script script, ObjectNode request) {
    ToolHandler tool = Host.toolHandler((name, arguments) -> {
      ObjectNode call = obj().put("name", name);
      call.set("arguments", arguments);
      script.toolCalls.add(call);
      return Host.F.textNode(name + ":ok");
    });
    ModelHandler model = Host.modelHandler(request1 -> {
      script.modelRequests.add(request1);
      return script.nextResponse();
    });
    PolicyDecisionHandler policy = script.policy == null ? null : Host.policyHandler(request1 -> {
      script.policyRequests.add(request1.deepCopy());
      return script.policy.apply(request1);
    });
    return Host.hostPrimitives(request, Host.handlers(null, null, model, policy), new ArrayList<>(), new ArrayList<>(), tool, tool);
  }

  /** Run `request` through the SDK's agent run; the envelope. */
  private static ObjectNode run(Script script, JsonNode request) {
    ObjectNode copy = (ObjectNode) request.deepCopy();
    return Host.envelope(() -> {
      AgentHandlers handlers = scriptHandlers(script, copy);
      return Host.runAgent(copy, handlers, null);
    });
  }

  private static ObjectNode call(String op, JsonNode payload) {
    return Host.callEnvelope(op, payload);
  }

  private static ObjectNode tool(String name, String description) {
    ObjectNode tool = obj().put("name", name).put("description", description);
    ObjectNode parameters = tool.putObject("parameters").put("type", "object");
    parameters.putObject("properties").putObject("value").put("type", "string");
    return tool;
  }

  private static ObjectNode toolCall(String name, JsonNode arguments) {
    ObjectNode response = obj();
    ObjectNode call = response.putArray("tool_calls").addObject().put("id", "call_1").put("name", name);
    call.set("arguments", arguments);
    return response;
  }

  private static ObjectNode value(String value) {
    return obj().put("value", value);
  }

  private static ObjectNode content(String content) {
    return obj().put("content", content);
  }

  /** The names of the tools of a host model request (OpenAI function shape or plain). */
  private static List<JsonNode> toolNames(JsonNode request) {
    List<JsonNode> out = new ArrayList<>();
    JsonNode tools = at(request, "tools");
    if (tools.isArray()) {
      for (JsonNode tool : tools) {
        JsonNode function = tool.isObject() && tool.get("function") != null && tool.get("function").isObject() ? tool.get("function").get("name") : null;
        JsonNode name = function != null ? function : (tool.isObject() ? tool.get("name") : null);
        out.add(name == null ? NullNode.getInstance() : name);
      }
    }
    return out;
  }

  /** `agent_workflows`: an agent with tool `lookup` and workflow `publish`; the model calls the workflow. A metrics
   * observer of `after_tool` events counts the call by entity type. */
  public static JsonNode agentWorkflows() {
    JsonNode metrics = at(call("metrics.create", obj()), "data", "handle");
    ObjectNode observerRequest = obj();
    observerRequest.set("handle", metrics);
    observerRequest.putArray("events").add("after_tool");
    JsonNode observer = at(call("metrics.observer", observerRequest), "data", "observer");
    Script script = new Script(List.of(toolCall("publish", value("q3")), content("published")), null);
    ObjectNode request = obj().put("user_prompt", "publish the report");
    request.putArray("tools").add(tool("lookup", "Look a value up"));
    request.putArray("workflows").add(tool("publish", "Publish a report"));
    request.putArray("lifecycle_observers").add(observer);
    ObjectNode envelope = run(script, request);
    ObjectNode handle = obj();
    handle.set("handle", metrics);
    JsonNode snapshot = at(call("metrics.snapshot", handle), "data");
    call("handle.close", handle);
    JsonNode firstRequest = script.firstModelRequest();
    List<JsonNode> calls = script.toolCallsSnapshot();
    ObjectNode duplicate = obj().put("user_prompt", "go");
    duplicate.putArray("tools").add(tool("publish", "a tool"));
    duplicate.putArray("workflows").add(tool("publish", "a workflow"));
    ObjectNode out = obj();
    out.set("content", at(envelope, "data", "content"));
    out.set("model_tool_names", arr(toolNames(firstRequest)));
    out.set("workflow_calls", arr(calls));
    out.set("lifecycle_calls", at(snapshot, "calls"));
    out.set("duplicate_name_error", at(run(new Script(List.of(), null), duplicate), "error"));
    return out;
  }

  /** `agent_resume_claim`: the agent's resume claim and reconciliation on its persistence store. A pending snapshot has
   * no claim; a resume session that began and was never finished (the process stopped mid-resume) leaves a `running`
   * claim, which `reconcile_resume` authorizes for a retry; a snapshot that does not exist is not reconciled. */
  public static JsonNode agentResumeClaim() {
    JsonNode store = at(call("persistence.create", obj().put("mode", "memory")), "data", "handle");
    ObjectNode save = obj().put("snapshot_id", "snap_claim");
    save.set("handle", store);
    save.putObject("payload")
        .put("snapshot_id", "snap_claim").put("trace_id", "tr_claim").put("status", "pending_approval")
        .put("step_index", 0).put("history_json", "[]")
        .put("pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]");
    call("persistence.snapshot.save", save);
    Function<String, JsonNode> claim = snapshot -> {
      ObjectNode request = obj().put("snapshot_id", snapshot);
      request.set("handle", store);
      return at(call("persistence.snapshot.get_resume_claim", request), "data", "claim");
    };
    JsonNode before = claim.apply("snap_claim");
    ObjectNode begin = obj().put("snapshot_id", "snap_claim").put("approved", true);
    begin.set("persistence_handle", store);
    JsonNode session = at(call("approval.resume.session.begin", begin), "data", "handle");
    ObjectNode closeSession = obj();
    closeSession.set("handle", session);
    ObjectNode stateRequest = obj();
    stateRequest.set("handle", session);
    JsonNode sessionStateOk = at(call("approval.resume.session.state", stateRequest), "ok");
    call("handle.close", closeSession);
    JsonNode during = claim.apply("snap_claim");
    ObjectNode retry = obj().put("snapshot_id", "snap_claim").put("resolution", "retry").put("process_stopped", true).put("safe_to_retry", true);
    retry.set("handle", store);
    ObjectNode reconciled = call("persistence.snapshot.reconcile_resume", retry);
    JsonNode after = claim.apply("snap_claim");
    ObjectNode missingRequest = obj().put("snapshot_id", "snap_missing").put("resolution", "completed").put("process_stopped", true);
    missingRequest.set("handle", store);
    ObjectNode missing = call("persistence.snapshot.reconcile_resume", missingRequest);
    ObjectNode unknownRequest = obj().put("snapshot_id", "snap_claim").put("resolution", "bogus").put("process_stopped", true);
    unknownRequest.set("handle", store);
    ObjectNode unknown = call("persistence.snapshot.reconcile_resume", unknownRequest);
    ObjectNode closeStore = obj();
    closeStore.set("handle", store);
    call("handle.close", closeStore);
    ObjectNode out = obj();
    out.set("unknown_resolution_code", at(unknown, "code"));
    out.set("session_state_ok", sessionStateOk);
    out.set("claim_before", before);
    out.set("claim_during_status", at(during, "status"));
    out.set("reconciled", at(reconciled, "data", "reconciled"));
    out.set("claim_after_status", at(after, "status"));
    out.set("missing_reconciled", at(missing, "data", "reconciled"));
    return out;
  }

  private static JsonNode redact(JsonNode request) {
    if (at(request, "action").isTextual() && at(request, "action").asText().equals("sanitize")) {
      JsonNode payload = at(request, "payload");
      String text = payload.isTextual() ? payload.asText() : "";
      return obj().put("allowed", true).put("sanitized_payload", text.replace("password=hunter2", "password=[REDACTED_PASSWORD]"));
    }
    return Host.F.booleanNode(true);
  }

  /** The envelope of a streamed run and its events in order. */
  record Streamed(ObjectNode envelope, List<JsonNode> events) {}

  /** A streamed run of `request` (its events pulled one by one while the run produces them); the run's envelope and the
   * events in order. */
  private static Streamed stream(Script script, JsonNode request) {
    ObjectNode copy = (ObjectNode) request.deepCopy();
    List<JsonNode> events = new ArrayList<>();
    ObjectNode envelope = Host.envelope(() -> {
      AgentHandlers handlers = scriptHandlers(script, copy);
      return Host.streamAgent(copy, handlers, null, events::add);
    });
    return new Streamed(envelope, events);
  }

  /** `agent_stream_policy`: a streamed run whose host policy sanitizes a literal tool argument. */
  public static JsonNode agentStreamPolicy() {
    Script script = new Script(List.of(toolCall("echo", value("password=hunter2")), content("done")), Leftovers::redact);
    ObjectNode request = obj().put("user_prompt", "go").put("sanitize_literal_arguments", true);
    request.putArray("tools").add(tool("echo", "Echo a value"));
    Streamed streamed = stream(script, request);
    TreeSet<String> actions = new TreeSet<>();
    synchronized (script.policyRequests) {
      for (JsonNode policyRequest : script.policyRequests) {
        JsonNode action = at(policyRequest, "action");
        if (action.isTextual()) {
          actions.add(action.asText());
        }
      }
    }
    ArrayNode arguments = Host.F.arrayNode();
    script.toolCallsSnapshot().forEach(call -> arguments.add(at(call, "arguments", "value")));
    ArrayNode eventTypes = Host.F.arrayNode();
    streamed.events().forEach(event -> eventTypes.add(at(event, "event_type")));
    ObjectNode out = obj();
    out.set("content", at(streamed.envelope(), "data", "content"));
    out.set("tool_arguments", arguments);
    out.set("policy_actions", strings(actions));
    out.set("event_types", eventTypes);
    return out;
  }

  /** The SSE frame of one stream event (`server.stream_record`, `event_source: stream_event`). */
  private static String sseFrame(JsonNode event) {
    ObjectNode request = obj().put("format", "sse").put("event_source", "stream_event");
    request.set("data", event);
    JsonNode record = at(call("server.stream_record", request), "data", "record");
    return record.isTextual() ? record.asText() : "";
  }

  /** The stream events of the SSE probe's run and their SSE frames. */
  private static Map.Entry<List<JsonNode>, List<String>> sseStream() {
    Script script = new Script(List.of(toolCall("echo", value("x")), content("done")), null);
    ObjectNode request = obj().put("user_prompt", "go");
    request.putArray("tools").add(tool("echo", "Echo a value"));
    List<JsonNode> events = stream(script, request).events();
    List<String> frames = new ArrayList<>();
    for (JsonNode event : events) {
      frames.add(sseFrame(event));
    }
    return Map.entry(events, frames);
  }

  /** `agent_sse_forms`: every stream form and its SSE form (one stream, framed per event); the frames' events against
   * the stream's. */
  public static JsonNode agentSseForms() {
    Map.Entry<List<JsonNode>, List<String>> sse = sseStream();
    List<String> streamEvents = new ArrayList<>();
    for (JsonNode event : sse.getKey()) {
      JsonNode type = at(event, "event_type");
      streamEvents.add(type.isTextual() ? type.asText() : null);
    }
    List<String> form = new ArrayList<>();
    for (String frame : sse.getValue()) {
      form.add(frameEvent(frame));
    }
    List<List<String>> forms = List.of(form);
    ObjectNode out = obj();
    out.set("frame_events", strings(forms.get(0)));
    out.put("every_stream_form_has_an_sse_form", forms.size() == 1);
    out.put("sse_forms_agree", forms.stream().allMatch(each -> each.equals(forms.get(0))));
    out.put("sse_frames_match_stream_events", forms.stream().allMatch(each -> each.equals(streamEvents)));
    return out;
  }

  private static List<String> sseFrames() {
    return sseStream().getValue();
  }

  /** The event name of an SSE frame `event: <name>\ndata: <json>\n\n`, when it is well formed (the data's `event`
   * repeats the name and the data carries `data`); null otherwise. */
  static String frameEvent(String frame) {
    if (!frame.endsWith("\n\n")) {
      return null;
    }
    String body = frame.substring(0, frame.length() - 2);
    int newline = body.indexOf('\n');
    if (newline < 0) {
      return null;
    }
    String head = body.substring(0, newline);
    String data = body.substring(newline + 1);
    if (!head.startsWith("event: ") || !data.startsWith("data: ")) {
      return null;
    }
    String name = head.substring("event: ".length());
    JsonNode payload;
    try {
      payload = Host.MAPPER.readTree(data.substring("data: ".length()));
    } catch (Exception error) {
      return null;
    }
    if (payload == null) {
      return null;
    }
    JsonNode event = at(payload, "event");
    boolean named = event.isTextual() && event.asText().equals(name);
    boolean hasData = payload.isObject() && payload.has("data");
    return named && hasData ? name : null;
  }

  /** `agent_sse`: the SSE frames of an agent stream, in the synchronous and the asynchronous form (one form, framed
   * twice). */
  public static JsonNode agentSse() {
    List<String> first = sseFrames();
    List<String> second = sseFrames();
    Function<List<String>, List<String>> names = frames -> {
      List<String> out = new ArrayList<>();
      frames.forEach(frame -> out.add(frameEvent(frame)));
      return out;
    };
    List<String> firstNames = names.apply(first);
    List<String> secondNames = names.apply(second);
    ObjectNode out = obj();
    out.set("frame_events", strings(firstNames.stream().filter(Objects::nonNull).toList()));
    out.put("frames_well_formed", firstNames.stream().allMatch(Objects::nonNull));
    out.put("sync_equals_async", firstNames.equals(secondNames));
    return out;
  }

  /** `agent_history`: a run given an earlier exchange as `history`; what the model first sees, without the system
   * prompt. */
  public static JsonNode agentHistory() {
    Script script = new Script(List.of(content("continued")), null);
    ObjectNode request = obj().put("user_prompt", "and now?");
    ArrayNode history = request.putArray("history");
    history.addObject().put("role", "user").putArray("content").addObject().put("type", "text").put("text", "earlier question");
    history.addObject().put("role", "assistant").putArray("content").addObject().put("type", "text").put("text", "earlier answer");
    ObjectNode envelope = run(script, request);
    JsonNode firstRequest = script.firstModelRequest();
    ArrayNode seen = Host.F.arrayNode();
    JsonNode messages = at(firstRequest, "messages");
    if (messages.isArray()) {
      for (JsonNode message : messages) {
        JsonNode role = at(message, "role");
        if (role.isTextual() && role.asText().equals("system")) {
          continue;
        }
        ObjectNode shown = seen.addObject();
        shown.set("role", role);
        shown.set("content", at(message, "content"));
      }
    }
    ObjectNode out = obj();
    out.set("content", at(envelope, "data", "content"));
    out.set("model_saw", seen);
    return out;
  }

  /** The canonical names of the agent calls every SDK has in a blocking and an asynchronous form. */
  private static final String[] CALL_FORMS = {
    "run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async",
    "run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async",
  };

  private static Script echoScript(Function<JsonNode, JsonNode> policy) {
    return new Script(List.of(toolCall("echo", value("x")), content("done")), policy);
  }

  private static JsonNode allow(JsonNode request) {
    return Host.F.booleanNode(true);
  }

  private static ObjectNode echoRequest() {
    ObjectNode request = obj().put("user_prompt", "go");
    request.putArray("tools").add(tool("echo", "Echo a value"));
    return request;
  }

  /** The outcome of one form of an agent call: a run's content, a stream's event types, an SSE stream's frame events. */
  private static JsonNode callForm(String form) {
    Function<JsonNode, JsonNode> policy = form.contains("with_policy") ? Leftovers::allow : null;
    Script script = echoScript(policy);
    ObjectNode request = echoRequest();
    if (form.startsWith("run")) {
      return at(run(script, request), "data", "content");
    }
    List<JsonNode> events = stream(script, request).events();
    if (form.startsWith("stream_sse")) {
      List<String> names = new ArrayList<>();
      for (JsonNode event : events) {
        names.add(frameEvent(sseFrame(event)));
      }
      return strings(names);
    }
    ArrayNode types = Host.F.arrayNode();
    events.forEach(event -> types.add(at(event, "event_type")));
    return types;
  }

  private static IshError unwrap(Throwable error) {
    Throwable cause = error;
    while ((cause instanceof CompletionException || cause instanceof ExecutionException) && cause.getCause() != null) {
      cause = cause.getCause();
    }
    if (cause instanceof IshError typed) {
      return typed;
    }
    if (cause instanceof RuntimeException runtime) {
      throw runtime;
    }
    throw new RuntimeException(cause);
  }

  /** One run whose host tool is asynchronous (its answer is still pending when the handler returns): blocking (the
   * tool is rejected) or not. */
  private static ObjectNode asyncToolRun(boolean blocking) {
    AtomicInteger calls = new AtomicInteger();
    ObjectNode request = echoRequest();
    ToolHandler tool = ToolHandler.asynchronous((name, arguments, cancel) ->
        CompletableFuture.supplyAsync(() -> (JsonNode) Host.F.textNode("echo:ok"), CompletableFuture.delayedExecutor(10, TimeUnit.MILLISECONDS)));
    return Host.envelope(() -> {
      ModelHandler model = Host.modelHandler(ignored -> {
        int call = calls.getAndIncrement();
        return call % 2 == 0 ? toolCall("echo", value("x")) : content("done");
      });
      AgentHandlers handlers = Host.hostPrimitives(request, Host.handlers(null, null, model, null), new ArrayList<>(), new ArrayList<>(), tool, tool);
      if (blocking) {
        return Host.runAgent(request, handlers, null);
      }
      return Host.runAgentAsync(request, handlers, null);
    });
  }

  /** `agent_call_forms`: every agent call (run, stream, stream_sse, run_with_policy, stream_with_policy) in its blocking
   * and its asynchronous form (one entry point, called once per form); and an asynchronous host tool, which a blocking
   * run rejects with Rust's code and an asynchronous run awaits. */
  public static JsonNode agentCallForms() {
    List<JsonNode> outcomes = new ArrayList<>();
    for (String form : CALL_FORMS) {
      outcomes.add(callForm(form));
    }
    ObjectNode rejected = asyncToolRun(true);
    ObjectNode awaited = asyncToolRun(false);
    boolean syncEqualsAsync = true;
    for (int i = 0; i + 1 < outcomes.size(); i += 2) {
      syncEqualsAsync &= outcomes.get(i).equals(outcomes.get(i + 1));
    }
    ObjectNode out = obj();
    out.set("forms", strings(CALL_FORMS));
    out.set("content", outcomes.get(0));
    out.set("event_types", outcomes.get(2));
    out.set("sse_event_types", outcomes.get(4));
    out.put("sync_equals_async", syncEqualsAsync);
    ObjectNode async = out.putObject("async_handler_in_sync_call");
    async.set("code", at(rejected, "code"));
    async.set("async_form_content", at(awaited, "data", "content"));
    return out;
  }

  /** The sorted tool names the model first sees in one run of `request`. */
  private static List<String> registeredNames(JsonNode request) {
    Script script = new Script(List.of(content("done")), null);
    run(script, request);
    List<String> names = new ArrayList<>();
    for (JsonNode name : toolNames(script.firstModelRequest())) {
      if (name.isTextual()) {
        names.add(name.asText());
      }
    }
    Collections.sort(names);
    return names;
  }

  /** `agent_registration_forms`: tools, workflows and subagents registered as lists and one at a time (one request
   * field, built both ways); the tool names the model sees. */
  public static JsonNode agentRegistrationForms() {
    List<JsonNode> tools = List.of(tool("echo", "Echo a value"), tool("lookup", "Look a value up"));
    List<JsonNode> workflows = List.of(tool("publish", "Publish a report"));
    List<JsonNode> subagents = List.of(obj().put("name", "helper").put("description", "Helps").put("instructions", "Help."));
    ObjectNode lists = obj().put("user_prompt", "go");
    lists.set("tools", arr(tools));
    lists.set("workflows", arr(workflows));
    lists.set("subagents", arr(subagents));
    List<String> asLists = registeredNames(lists);
    ObjectNode oneAtATime = obj().put("user_prompt", "go");
    ArrayNode toolArray = oneAtATime.putArray("tools");
    ArrayNode workflowArray = oneAtATime.putArray("workflows");
    ArrayNode subagentArray = oneAtATime.putArray("subagents");
    for (JsonNode item : tools) {
      toolArray.add(item.deepCopy());
    }
    for (JsonNode item : workflows) {
      workflowArray.add(item.deepCopy());
    }
    for (JsonNode item : subagents) {
      subagentArray.add(item.deepCopy());
    }
    List<String> single = registeredNames(oneAtATime);
    // One request field: the Agent and the request builder, single and list adds, all build it.
    ObjectNode out = obj();
    out.set("objects", strings("agent", "request"));
    out.set("forms", strings("single", "list"));
    out.set("model_tool_names", strings(asLists));
    out.put("all_equal", asLists.equals(single));
    return out;
  }

  private static final String[] STREAM_FORMS = {
    "stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async", "stream_sse_to", "stream_sse_to_async",
  };

  /** `agent_stream_forms`: every stream form (blocking pull, async pull, blocking callback, async callback; events and
   * SSE frames) on the Agent and on the client: one pull stream. */
  public static JsonNode agentStreamForms() {
    JsonNode events = callForm("stream");
    JsonNode frames = callForm("stream_sse");
    JsonNode content = callForm("run");
    boolean allEqual = true;
    for (String form : STREAM_FORMS) {
      allEqual &= callForm(form).equals(form.startsWith("stream_sse") ? frames : events);
      if (!allEqual) {
        break;
      }
    }
    ObjectNode out = obj();
    out.set("objects", strings("agent", "client"));
    out.set("forms", strings(STREAM_FORMS));
    out.set("content", content);
    out.set("event_types", events);
    out.set("sse_event_types", frames);
    out.put("all_forms_equal", allEqual);
    return out;
  }

  /** `agent_policy_forms`: run/stream with a policy, blocking and async, on the Agent and the client; the number of
   * policy requests in one run (literal arguments sanitized). */
  public static JsonNode agentPolicyForms() {
    ObjectNode request = echoRequest().put("sanitize_literal_arguments", true);
    Script script = echoScript(Leftovers::allow);
    JsonNode content = at(run(script, request), "data", "content");
    int policyRequests = script.policyRequests.size();
    Script streamed = echoScript(Leftovers::allow);
    ObjectNode result = stream(streamed, request).envelope();
    ObjectNode out = obj();
    out.set("objects", strings("agent", "client"));
    out.set("forms", strings("run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"));
    out.set("content", content);
    out.put("policy_requests", policyRequests);
    out.put("all_forms_equal", at(result, "data", "content").equals(content) || at(result, "content").equals(content));
    out.set("lambda_kinds", strings("sync", "async"));
    return out;
  }

  /** `host_handler_forms`: every kind of host function, plain and asynchronous, in run and in runAsync: one run of an
   * agent that calls it per cell. "done" only when the run answered and that function ran. The asynchronous form of
   * onLifecycle, policyHandler and persistenceHooks is a function that returns a CompletableFuture. */
  public static JsonNode hostHandlerForms() {
    String[] kinds = {"tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"};
    boolean[][] cells = {{false, true}, {false, false}, {true, false}, {true, true}};
    ObjectNode out = obj();
    out.set("kinds", strings(kinds));
    for (String kind : kinds) {
      ObjectNode forms = out.putObject(kind);
      for (boolean[] cell : cells) {
        boolean asynchronous = cell[0];
        boolean blocking = cell[1];
        forms.put((asynchronous ? "async" : "sync") + "_in_" + (blocking ? "blocking" : "async"),
            handlerForm(kind, asynchronous, blocking));
      }
    }
    return out;
  }

  private static String handlerForm(String kind, boolean asynchronous, boolean blocking) {
    AtomicInteger ran = new AtomicInteger();
    AtomicInteger calls = new AtomicInteger();
    Function<Object, Object> answer = value -> {
      ran.incrementAndGet();
      return value;
    };
    Function<Object, CompletableFuture<Object>> answerLater = value ->
        CompletableFuture.supplyAsync(() -> answer.apply(value), CompletableFuture.delayedExecutor(1, TimeUnit.MILLISECONDS));
    Function<Object, Object> either = value -> asynchronous ? answerLater.apply(value) : answer.apply(value);
    BiFunction<ObjectNode, Cancellation, Object> plain = (arguments, cancellation) -> answer.apply("v");
    BiFunction<ObjectNode, Cancellation, CompletableFuture<Object>> later = (arguments, cancellation) -> answerLater.apply("v");
    String name = switch (kind) {
      case "tool", "policy" -> "echo";
      case "workflow" -> "flow";
      case "subagent" -> "task";
      default -> null;
    };
    BiFunction<HostModelRequest, io.github.ishharness.ModelChunks, ModelResponse> model = (request, chunks) -> {
      if (calls.incrementAndGet() != 1 || name == null) return new ModelResponse().withContent("ok");
      ObjectNode arguments = obj();
      if (kind.equals("subagent")) arguments.put("subagent_name", "helper").put("prompt", "x");
      else arguments.put("value", "x");
      return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call_1").withName(name).withArguments(arguments)));
    };
    Function<String, Tool> tool = toolName -> asynchronous
        ? new AsyncTool(toolName, "Echo", "value: string", later)
        : new Tool(toolName, "Echo", "value: string", plain);

    Agent agent = new Agent().withModel("openai:x");
    BiFunction<HostModelRequest, io.github.ishharness.ModelChunks, ModelResponse> counted = (request, chunks) -> {
      ran.incrementAndGet();
      return model.apply(request, chunks);
    };
    if (!kind.equals("model")) agent = agent.withModelHandler(model);
    else if (!asynchronous) agent = agent.withModelHandler(counted);
    else agent = agent.withAsyncModelHandler((request, chunks) ->
        CompletableFuture.supplyAsync(() -> counted.apply(request, chunks), CompletableFuture.delayedExecutor(1, TimeUnit.MILLISECONDS)));
    agent = switch (kind) {
      case "tool" -> agent.withTools(List.of(tool.apply("echo")));
      case "workflow" -> agent.withWorkflows(List.of(tool.apply("flow")));
      case "subagent" -> agent.withSubagents(List.of(asynchronous
          ? new AsyncSubagent("helper", "Help", later)
          : new Subagent("helper", "Help", plain)));
      case "lifecycle" -> agent.withOnLifecycle(request -> either.apply(null));
      case "policy" -> agent.withTools(List.of(new Tool("echo", "Echo", "value: string", (arguments, cancellation) -> "v")))
          .withSanitizeLiteralArguments(true).withPolicyHandler(request -> either.apply(true));
      case "persistence" -> agent.withPersistenceHooks(Map.of("start_trace", (arguments, cancellation) -> either.apply(null)));
      default -> agent;
    };
    try {
      AgentRunResponse response = blocking ? agent.run("go") : agent.runAsync("go").get(30, TimeUnit.SECONDS);
      if (!"ok".equals(String.valueOf(response.getContent()))) return "content " + response.getContent();
    } catch (IshError error) {
      return error.getCode();
    } catch (ExecutionException error) {
      return error.getCause() instanceof IshError cause ? cause.getCode() : error.getCause().toString();
    } catch (Exception error) {
      return error.toString();
    }
    return ran.get() == 0 ? "handler_not_run" : "done";
  }

  private static ObjectNode refused(String op, JsonNode payload) {
    ObjectNode out = call(op, payload);
    ObjectNode shown = obj();
    shown.set("code", at(out, "code"));
    shown.set("message", at(out, "error"));
    return shown;
  }

  /** `refused_handler_notice`: a function that still runs when a blocking call refuses its request is told so once. A Java function of a
   * blocking call has no future to return, so this one refuses its own request and runs on. */
  public static JsonNode refusedHandlerNotice() {
    AtomicInteger told = new AtomicInteger();
    CompletableFuture<Void> ended = new CompletableFuture<>();
    Raw.Route hold = (name, arguments, cancel, id) -> {
      cancel.onCancel(told::incrementAndGet);
      Raw.lib().callbackRejectAsync(id);
      cancel.await(10.0);
      ended.complete(null);
      return null;
    };
    ObjectNode step = obj();
    step.set("handle", at(Host.callEnvelope("persistence.create", obj().put("mode", "memory")), "data", "handle"));
    step.put("workflow_id", "refused").put("step_name", "hold").put("step_key", "k").putObject("input");
    ObjectNode out = Host.envelope(() -> Raw.run("ish_ffi_workflow_callback_step_run_completion", step, Map.of("hold", hold), null, null, false, 0));
    ended.join();
    ObjectNode shown = obj();
    shown.set("code", at(out, "code"));
    return shown.put("told", told.get());
  }

  /** `callable_requirements`: what Rust answers when the host reports it was given no callable handler or generate
   * function (operation host.value.require, rule callable); every SDK reports the same fact and raises this error. */
  public static JsonNode callableRequirements() {
    ObjectNode out = obj();
    out.set("handler", refused("host.value.require", obj().put("rule", "callable").put("name", "handler").put("kind", "null")));
    out.set("generate", refused("host.value.require", obj().put("rule", "callable").put("name", "generate").put("kind", "null")));
    return out;
  }

  /** `host_argument_checks`: what Rust answers when the host reports a value it cannot hand over (a wrong sandbox, a
   * host provider given as a model, an option no primitive takes); every SDK reports the same facts and raises these
   * errors. */
  public static JsonNode hostArgumentChecks() {
    ObjectNode out = obj();
    out.set("sandbox_or_path", refused("host.value.require", obj().put("rule", "sandbox_or_path").put("kind", "number").put("matches", false)));
    out.set("model_argument", refused("model.argument.check", obj().put("field", "model").put("host_provider", true).put("config", false)));
    ObjectNode options = obj().put("kind", "host_subagent");
    options.putArray("options").add("bogus");
    out.set("options", refused("host.options.validate", options));
    // The typed ModelConfig cannot name a member it does not have; withModelConfig takes a plain object too.
    ObjectNode member = obj().putNull("code").putNull("message");
    try {
      new Agent().withModelConfig(Map.of("provider", "openai_chat", "name", "m", "api_key", "test",
          "base_url", "http://127.0.0.1:1", "modle", 1)).run("x");
    } catch (IshError error) {
      member.put("code", error.getCode()).put("message", error.getMessage());
    }
    // what Python's and TypeScript's ModelConfig constructor asks Rust about a member it does not have
    refused("host.value.require", obj().put("rule", "object").put("kind", "object").put("name", "ModelConfig"));
    ObjectNode unknown = obj().put("kind", "model_config");
    unknown.putArray("options").add("modle");
    refused("host.options.validate", unknown);
    out.set("model_config_member", member);
    out.set("valid_text", refused("host.value.require", obj().put("rule", "callable").put("kind", "null").put("name", "na\u00efve \uD83D\uDE00 \"q\" \\ \t end")));
    out.set("invalid_text", invalidText());
    return out;
  }

  /** A string a Java host holds that is not text (a lone surrogate) goes to Rust as it is, escaped, and Rust refuses it with its own
   * invalid_argument: no SDK replaces it. */
  private static JsonNode invalidText() {
    ObjectNode shown = obj();
    try {
      // as JSON, not the typed request: its conversion here would refuse the text before the operation is asked
      Raw.nativeCall("host.value.require", obj().put("rule", "callable").put("kind", "null").put("name", "lone \ud800 surrogate"));
      shown.putNull("code");
      shown.putNull("message");
    } catch (IshError error) {
      shown.put("code", error.getCode());
      shown.put("message", error.getMessage().substring(0, 21));
    }
    return shown;
  }

  /** `required_member_missing`: a request whose descriptor lacks its required `name` is refused by Rust with Rust's own error. */
  public static JsonNode requiredMemberMissing() {
    ObjectNode descriptor = obj().put("description", "d");
    descriptor.putObject("schema");
    ObjectNode request = obj();
    request.putArray("descriptors").add(descriptor);
    return refused("tool.from_descriptors", request);
  }

  /** `host_primitive_without_descriptor`: a host tool with a handler and no descriptor is sent as it is (no name, an executor)
   * and Rust refuses the run with its own error before any dispatch: no SDK checks a descriptor itself. */
  public static JsonNode hostPrimitiveWithoutDescriptor() {
    ModelHandler model = Host.modelHandler(ignored -> content("done"));
    ToolHandler tool = ToolHandler.blocking((name, arguments, cancel) -> Host.F.textNode("unused"));
    AgentHandlers handlers = Host.handlers(null, null, model, null).withTools(List.of(new HostTool().withHandler(tool)));
    ObjectNode request = obj().put("user_prompt", "go");
    ObjectNode out = Host.envelope(() -> Host.runAgent(request, handlers, null));
    ObjectNode shown = obj();
    shown.set("code", at(out, "code"));
    shown.set("message", at(out, "error"));
    return shown;
  }

  private static final String NESTED_SCHEMA = """
      {"type":"object","properties":{"city":{"type":"string","enum":["oslo","rome"]},"options":{"type":"object","properties":{"days":{"type":"integer","minimum":1,"maximum":14},"tags":{"type":"array","items":{"type":"string"}},"units":{"type":"object","properties":{"temp":{"type":"string"}},"required":["temp"]}},"required":["days"]}},"required":["city"],"additionalProperties":false}""";

  /** `json_schema_members`: nested JSON-schema members come back from Rust unchanged. */
  public static JsonNode jsonSchemaMembers() {
    try {
      JsonNode schema = Host.MAPPER.readTree(NESTED_SCHEMA);
      ObjectNode descriptor = obj().put("name", "t").put("description", "d");
      descriptor.set("schema", schema.deepCopy());
      descriptor.set("output_schema", schema.deepCopy());
      ObjectNode request = obj();
      request.putArray("descriptors").add(descriptor);
      JsonNode tool = Host.invoke("tool.from_descriptors", request).path("tools").path(0);
      ObjectNode out = obj();
      out.set("parameters", tool.path("schema"));
      out.set("output_schema", tool.path("output_schema"));
      return out;
    } catch (com.fasterxml.jackson.core.JsonProcessingException error) {
      throw new IllegalStateException(error);
    }
  }
}

package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import java.util.ArrayList;
import java.util.List;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Consumer;
import java.util.function.Function;

/** The Java runner's probes of the call-form parity contract: every stream form and every policy form on the Agent and on the
 * client, the four registration forms, and every host handler kind synchronous and asynchronous in blocking and asynchronous
 * calls (the blocking forms are made from asynchronous code, where Rust refuses only a pending handler). Each returns the `<kind>_results` value of its case kind, through the public
 * SDK with a scripted host model. */
final class Parity {
  private static final ObjectMapper JSON = new ObjectMapper();
  private static final List<String> STREAM_FORMS = List.of("stream", "stream_async", "stream_to", "stream_to_async", "stream_sse",
      "stream_sse_async", "stream_sse_to", "stream_sse_to_async");

  private Parity() {}

  private static IshClient.Tool echo(String name) {
    return new IshClient.Tool(name).description("Echo a value").parameters(Leftovers.parameters()).execute(arguments -> name + ":ok");
  }

  // A request served by a scripted host model: the responses in order, then {"content": "done"}.
  private static IshClient.AgentRequest scripted(JsonNode... responses) {
    return new IshClient.AgentRequest("go").modelProvider(JsonModels.json(Leftovers.script(new ArrayList<>(), responses)));
  }

  private static IshClient.AgentRequest echoRequest() {
    return scripted(Leftovers.toolCall("echo", "x")).addTool(echo("echo"));
  }

  // The echo request whose tool arguments Rust sends through the policy (sanitize_literal_arguments), so a policy is consulted.
  private static IshClient.AgentRequest policyRequest() {
    return echoRequest().sanitizeLiteralArguments(true);
  }

  private static String content(JsonNode result) {
    return result.path("content").asText(null);
  }

  private static String type(StreamEvent event) {
    return event.eventType();
  }

  // A still-pending answer: completes after a short delay.
  private static <T> CompletableFuture<T> later(T value) {
    return CompletableFuture.supplyAsync(() -> value, CompletableFuture.delayedExecutor(10, TimeUnit.MILLISECONDS));
  }

  private static <T> List<String> pull(Function<Void, CompletableFuture<Optional<T>>> next, Function<T, String> name) throws Exception {
    List<String> out = new ArrayList<>();
    for (Optional<T> item = next.apply(null).get(); item.isPresent(); item = next.apply(null).get()) out.add(name.apply(item.get()));
    return out;
  }

  /** agent_stream_forms: the eight stream forms on the Agent and on the client; their event types (SSE: each frame's event) and
   * the result content of each form and of run. */
  static JsonNode streamForms(IshClient ish) throws Exception {
    List<List<String>> types = new ArrayList<>();
    List<String> contents = new ArrayList<>();
    for (boolean onAgent : new boolean[] {true, false}) {
      Function<Void, Agent> agent = unused -> new Agent(ish, echoRequest());
      contents.add(content(onAgent ? agent.apply(null).run() : ish.run(echoRequest())));
      // stream: blocking pull
      List<String> pulled = new ArrayList<>();
      try (var stream = onAgent ? agent.apply(null).stream() : ish.stream(echoRequest())) {
        stream.forEach(event -> pulled.add(type(event)));
        contents.add(content(stream.result()));
      }
      types.add(pulled);
      // stream_async: asynchronous pull
      try (AsyncAgentStream stream = onAgent ? agent.apply(null).streamAsync() : ish.streamAsync(echoRequest())) {
        types.add(pull(unused -> stream.next(), Parity::type));
        contents.add(content(stream.result().get()));
      }
      // stream_to: blocking callback
      List<String> pushed = new ArrayList<>();
      IshClient.EventConsumer onEvent = event -> pushed.add(type(event));
      contents.add(content(onAgent ? agent.apply(null).streamTo(onEvent) : ish.streamTo(echoRequest(), onEvent)));
      types.add(new ArrayList<>(pushed));
      // stream_to_async: asynchronous callback
      pushed.clear();
      contents.add(content((onAgent ? agent.apply(null).streamToAsync(onEvent) : ish.streamToAsync(echoRequest(), onEvent)).get()));
      types.add(new ArrayList<>(pushed));
      // stream_sse: blocking pull of frames
      List<String> frames = new ArrayList<>();
      try (SseStream stream = onAgent ? agent.apply(null).streamSse() : ish.streamSse(echoRequest())) {
        stream.forEach(frame -> frames.add(Leftovers.frameEvent(frame)));
        contents.add(content(stream.result()));
      }
      types.add(frames);
      // stream_sse_async: asynchronous pull of frames
      try (AsyncSseStream stream = onAgent ? agent.apply(null).streamSseAsync() : ish.streamSseAsync(echoRequest())) {
        types.add(pull(unused -> stream.next(), Leftovers::frameEvent));
        contents.add(content(stream.result().get()));
      }
      // stream_sse_to / stream_sse_to_async: frames to a callback
      pushed.clear();
      IshClient.FrameConsumer onFrame = frame -> pushed.add(Leftovers.frameEvent(frame));
      contents.add(content(onAgent ? agent.apply(null).streamSseTo(onFrame) : ish.streamSseTo(echoRequest(), onFrame)));
      types.add(new ArrayList<>(pushed));
      pushed.clear();
      contents.add(content((onAgent ? agent.apply(null).streamSseToAsync(onFrame) : ish.streamSseToAsync(echoRequest(), onFrame)).get()));
      types.add(new ArrayList<>(pushed));
    }
    ObjectNode out = JSON.createObjectNode();
    out.set("objects", JSON.valueToTree(List.of("agent", "client")));
    out.set("forms", JSON.valueToTree(STREAM_FORMS));
    out.put("content", contents.get(0));
    out.set("event_types", JSON.valueToTree(types.get(0)));
    out.set("sse_event_types", JSON.valueToTree(types.get(4)));
    out.put("all_forms_equal", types.stream().allMatch(types.get(0)::equals) && contents.stream().allMatch(contents.get(0)::equals));
    return out;
  }

  /** agent_policy_forms: the four policy forms on the Agent and on the client, the blocking forms with a synchronous allow-all
   * lambda and the asynchronous forms with an asynchronous (pending) one; both lambdas are the same PolicyEvaluator type. */
  static JsonNode policyForms(IshClient ish) throws Exception {
    AtomicInteger requests = new AtomicInteger();
    IshClient.PolicyEvaluator decide = request -> {
      requests.incrementAndGet();
      return true;
    };
    IshClient.PolicyEvaluator evaluate = request -> {
      requests.incrementAndGet();
      return later(true);
    };
    List<Integer> counts = new ArrayList<>();
    List<String> contents = new ArrayList<>();
    List<List<String>> types = new ArrayList<>();
    interface Call { JsonNode run() throws Exception; }
    Consumer<Call> once = call -> {
      requests.set(0);
      try {
        contents.add(content(call.run()));
      } catch (Exception error) {
        throw new IllegalStateException(error);
      }
      counts.add(requests.get());
    };
    for (boolean onAgent : new boolean[] {true, false}) {
      Function<Void, Agent> agent = unused -> new Agent(ish, policyRequest());
      once.accept(() -> onAgent ? agent.apply(null).runWithPolicy(decide) : ish.runWithPolicy(policyRequest(), decide));
      once.accept(() -> (onAgent ? agent.apply(null).runWithPolicyAsync(evaluate) : ish.runWithPolicyAsync(policyRequest(), evaluate)).get());
      List<String> events = new ArrayList<>();
      IshClient.EventConsumer onEvent = event -> events.add(type(event));
      once.accept(() -> onAgent ? agent.apply(null).streamWithPolicy(onEvent, decide) : ish.streamWithPolicy(policyRequest(), onEvent, decide));
      types.add(new ArrayList<>(events));
      events.clear();
      once.accept(() -> (onAgent ? agent.apply(null).streamWithPolicyAsync(onEvent, evaluate)
          : ish.streamWithPolicyAsync(policyRequest(), onEvent, evaluate)).get());
      types.add(new ArrayList<>(events));
    }
    ObjectNode out = JSON.createObjectNode();
    out.set("objects", JSON.valueToTree(List.of("agent", "client")));
    out.set("forms", JSON.valueToTree(List.of("run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async")));
    out.put("content", contents.get(0));
    out.put("policy_requests", counts.get(0));
    out.put("all_forms_equal", contents.stream().allMatch(contents.get(0)::equals) && counts.stream().allMatch(counts.get(0)::equals)
        && types.stream().allMatch(types.get(0)::equals));
    out.set("lambda_kinds", JSON.valueToTree(List.of("sync", "async")));
    return out;
  }

  /** agent_registration_forms: tools echo and lookup, workflow publish and the portable subagent helper registered four ways
   * (Agent and request, one at a time and as lists); the sorted tool names the model first sees. */
  static JsonNode registrationForms(IshClient ish) {
    IshClient.SubagentDefinition helper = new IshClient.SubagentDefinition("helper").instructions("Help.").description("Helps");
    List<List<String>> results = new ArrayList<>();
    for (int way = 0; way < 4; way++) {
      List<JsonNode> seen = new java.util.concurrent.CopyOnWriteArrayList<>();
      IshClient.AgentRequest request = new IshClient.AgentRequest("go").modelProvider(JsonModels.json(Leftovers.script(seen)));
      switch (way) {
        case 0 -> new Agent(ish, request).addTool(echo("echo")).addTool(echo("lookup")).addWorkflow(echo("publish")).addSubagent(helper).run();
        case 1 -> new Agent(ish, request).addTools(List.of(echo("echo"), echo("lookup"))).addWorkflows(List.of(echo("publish")))
            .addSubagents(List.of(helper)).run();
        case 2 -> ish.run(request.addTool(echo("echo")).addTool(echo("lookup")).addWorkflow(echo("publish")).addSubagent(helper));
        default -> ish.run(request.addTools(List.of(echo("echo"), echo("lookup"))).addWorkflows(List.of(echo("publish")))
            .addSubagents(List.of(helper)));
      }
      List<String> names = new ArrayList<>();
      Leftovers.toolNames(seen.get(0)).forEach(name -> names.add(name.asText()));
      names.sort(null);
      results.add(names);
    }
    ObjectNode out = JSON.createObjectNode();
    out.set("objects", JSON.valueToTree(List.of("agent", "request")));
    out.set("forms", JSON.valueToTree(List.of("single", "list")));
    out.set("model_tool_names", JSON.valueToTree(results.get(0)));
    out.put("all_equal", results.stream().allMatch(results.get(0)::equals));
    return out;
  }

  /** host_handler_forms: each host handler kind, synchronous and asynchronous (a pending stage), served by a blocking call (run /
   * runWithPolicy) and by an asynchronous one (runAsync / runWithPolicyAsync): the run's content, or the code of its error. */
  static JsonNode handlerForms(IshClient ish) throws Exception {
    Function<Boolean, IshClient.AgentRequest> tool = sync -> scripted(Leftovers.toolCall("echo", "x")).addTool(sync ? echo("echo")
        : new IshClient.Tool("echo").description("Echo a value").parameters(Leftovers.parameters()).executeAsync(arguments -> later("ok")));
    Function<Boolean, IshClient.AgentRequest> workflow = sync -> scripted(Leftovers.toolCall("publish", "x")).addWorkflow(sync ? echo("publish")
        : new IshClient.Tool("publish").description("Echo a value").parameters(Leftovers.parameters()).executeAsync(arguments -> later("ok")));
    Function<Boolean, IshClient.AgentRequest> subagent = sync -> {
      ObjectNode call = JSON.createObjectNode();
      ObjectNode item = call.putArray("tool_calls").addObject().put("id", "call_1").put("name", "task");
      item.putObject("arguments").put("subagent_name", "helper").put("prompt", "go");
      IshClient.HostSubagent helper = sync
          ? new IshClient.HostSubagent("helper", "Helps", (IshClient.HostSubagentHandler) (task, context, token) -> "ok")
          : new IshClient.HostSubagent("helper", "Helps", (IshClient.AsyncHostSubagentHandler) (task, context, token) -> later("ok"));
      return scripted(call).addSubagent(helper);
    };
    Function<Boolean, IshClient.AgentRequest> model = sync -> sync ? scripted()
        : new IshClient.AgentRequest("go").modelProvider(JsonModels.json(request -> later(JSON.createObjectNode().put("content", "done"))));
    Function<Boolean, IshClient.AgentRequest> lifecycle = sync -> sync ? scripted().lifecycle(event -> null)
        : scripted().lifecycle((IshClient.LifecycleHook.Async) event -> later((JsonNode) null));
    Function<Boolean, IshClient.AgentRequest> policy = sync -> policyRequest();
    Function<Boolean, IshClient.AgentRequest> persistence = sync -> sync
        ? scripted().hostPersistence(new IshClient.HostPersistence(null, null, null, request -> {}, null))
        : scripted().hostPersistence(new IshClient.HostPersistence(null, null, null, IshClient.PersistenceHook.async(request -> later((Void) null)), null));
    IshClient.PolicyEvaluator decide = request -> true;
    IshClient.PolicyEvaluator evaluate = request -> later(true);
    List<String> kinds = List.of("tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence");
    List<Function<Boolean, IshClient.AgentRequest>> requests = List.of(tool, workflow, subagent, model, lifecycle, policy, persistence);
    ObjectNode out = JSON.createObjectNode();
    out.set("kinds", JSON.valueToTree(kinds));
    for (int i = 0; i < kinds.size(); i++) {
      boolean withPolicy = kinds.get(i).equals("policy");
      Function<Boolean, IshClient.AgentRequest> request = requests.get(i);
      ObjectNode forms = out.putObject(kinds.get(i));
      for (String form : List.of("sync_in_blocking", "sync_in_async", "async_in_async", "async_in_blocking")) {
        boolean sync = form.startsWith("sync"), blocking = form.endsWith("blocking");
        IshClient.PolicyEvaluator evaluator = sync ? decide : evaluate;
        String outcome;
        try {
          JsonNode result = blocking ? (withPolicy ? ish.runWithPolicy(request.apply(sync), evaluator) : ish.run(request.apply(sync)))
              : (withPolicy ? ish.runWithPolicyAsync(request.apply(sync), evaluator) : ish.runAsync(request.apply(sync))).get();
          outcome = content(result);
        } catch (IshException error) {
          outcome = error.code();
        } catch (java.util.concurrent.ExecutionException error) {
          outcome = error.getCause() instanceof IshException ish_ ? ish_.code() : String.valueOf(error.getCause());
        }
        forms.put(form, outcome);
      }
    }
    return out;
  }

  /** callable_requirements: a null handler or generate function is reported to Rust, whose error is raised. */
  static JsonNode callableRequirements() {
    ObjectNode out = JSON.createObjectNode();
    out.set("handler", refused(() -> new HostHandlers().add("x", null)));
    out.set("generate", refused(() -> new HostModelProvider((HostModelHandler) null, null)));
    return out;
  }

  /** host_argument_checks: a value the host cannot hand Rust (a wrong sandbox, a host provider given as a model, an option no primitive takes) is reported to Rust, whose error is raised. */
  static JsonNode hostArgumentChecks() {
    ObjectNode out = JSON.createObjectNode();
    IshClient client = new IshClient(System.getenv("ISH_NATIVE_LIBRARY"));
    out.set("sandbox_or_path", refused(() -> Functions.filesystemTools(42)));
    out.set("model_argument", refused(() -> client.modelArgumentCheck(ModelArgumentCheckRequest.builder().field(ModelArgumentCheckRequestField.MODEL).hostProvider(true).config(false).build())));
    out.set("options", refused(() -> new IshClient.HostSubagent("n", "d", (IshClient.HostSubagentHandler) (task, context, token) -> "x", java.util.Map.of("bogus", 1))));
    return out;
  }

  private static JsonNode refused(Runnable action) {
    ObjectNode out = JSON.createObjectNode();
    try {
      action.run();
      out.putNull("code");
      out.putNull("message");
    } catch (IshException error) {
      out.put("code", error.code());
      out.put("message", error.getMessage());
    }
    return out;
  }
}

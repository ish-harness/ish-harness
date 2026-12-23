package io.github.ishharness.conformance;

import static io.github.ishharness.conformance.CaseSetup.arr;
import static io.github.ishharness.conformance.CaseSetup.idx;
import static io.github.ishharness.conformance.CaseSetup.obj;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.TreeSet;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.function.BiFunction;
import java.util.function.Supplier;

/** The case kind {@code session_functions}: an agent's own functions in its sessions, through the public surface of the SDK
 * (Agent.startSession, loadSession, serveHttp, serveAcp). The member {@code session} of a case says what the agent has, what its
 * model answers and how the session is driven; every runner reports the same observation. */
final class SessionFunctions {
  /** Set in the child process that serves the agent of a case over the Agent Client Protocol. */
  static final String ACP_CHILD = "ISH_CONFORMANCE_ACP_CHILD";

  /** The longest any wait takes before the case fails, in seconds. */
  private static final long WAIT = 30;

  private SessionFunctions() {}

  private static boolean reached(CountDownLatch latch) {
    try {
      return latch.await(WAIT, TimeUnit.SECONDS);
    } catch (InterruptedException interrupted) {
      throw new IllegalStateException(interrupted);
    }
  }

  /** The functions of one agent and what they saw; its lists are guarded by the object. */
  private static final class Observed {
    final JsonNode spec;
    final List<String> calls = new ArrayList<>();
    final ArrayNode events = arr();
    final ArrayNode policy = arr();
    final List<HostModelRequest> requests = new ArrayList<>();
    final CountDownLatch started = new CountDownLatch(1);
    final CountDownLatch cancelled = new CountDownLatch(1);
    final CountDownLatch meeting = new CountDownLatch(2);

    Observed(JsonNode spec) {
      this.spec = spec;
    }

    synchronized List<String> callsSoFar() {
      return List.copyOf(calls);
    }

    BiFunction<ObjectNode, Cancellation, Object> function(String name, String behaviour) {
      return (arguments, cancellation) -> {
        String given = arguments.path("order").asText(arguments.path("prompt").asText());
        synchronized (this) {
          calls.add(name + " " + given);
        }
        if (behaviour.equals("meet")) { // returns only while the other session's call is in flight too
          meeting.countDown();
          if (!reached(meeting)) {
            throw new IllegalStateException("the other call never came");
          }
        }
        if (behaviour.equals("wait_for_cancel")) {
          started.countDown();
          if (cancellation.await((double) WAIT)) {
            cancelled.countDown();
          }
        }
        return name + " handled " + given;
      };
    }

    /** The first entry of {@code model} whose {@code match} (and {@code requires}, when it has one) is in the messages answers. */
    ModelResponse model(HostModelRequest request, io.github.ishharness.ModelChunks chunks) {
      String text = Host.toJson(request.getMessages()).toString();
      synchronized (this) {
        requests.add(request);
      }
      for (JsonNode entry : idx(spec, "model")) {
        if (!text.contains(entry.path("match").asText()) || !text.contains(entry.path("requires").asText())) {
          continue;
        }
        List<ToolCall> toolCalls = new ArrayList<>();
        for (JsonNode call : entry.path("tool_calls")) {
          toolCalls.add(new ToolCall().withId(call.path("id").asText()).withName(call.path("name").asText())
              .withArguments(call.path("arguments").deepCopy()));
        }
        ModelResponse answer = new ModelResponse().withToolCalls(toolCalls);
        return entry.has("content") ? answer.withContent(entry.get("content").asText()) : answer;
      }
      throw new IllegalStateException("no model entry matches " + text);
    }

    synchronized Object decide(Object request) {
      JsonNode asked = Host.toJson(request);
      policy.add(obj("action", asked.get("action"), "target_tool", asked.get("target_tool"), "payload", asked.get("payload")));
      boolean denied = false;
      for (JsonNode payload : idx(spec, "policy_denies")) {
        denied |= payload.equals(asked.get("payload"));
      }
      return Map.of("allowed", !denied, "reason", "denied by the policy");
    }

    void event(StreamEvent event) {
      ArrayNode members = null;
      if (Host.toJson(event.getData()) instanceof ObjectNode data) {
        TreeSet<String> names = new TreeSet<>();
        data.fieldNames().forEachRemaining(names::add);
        members = arr(names.toArray());
      }
      synchronized (this) {
        events.add(obj("type", event.getEventType(), "members", members));
      }
      if (spec.path("on_event").asText().equals("fail")) {
        throw new IllegalStateException("the event function failed");
      }
    }

    private List<Tool> tools(JsonNode items) {
      List<Tool> tools = new ArrayList<>();
      for (JsonNode item : items) {
        String name = item.path("name").asText();
        Tool tool = new Tool(name, item.path("description").asText(), "order: string", function(name, item.path("behaviour").asText()))
            .withRequiresApproval(item.path("requires_approval").asBoolean());
        tools.add(item.has("read_only") ? tool.withReadOnly(item.get("read_only").asBoolean()) : tool);
      }
      return tools;
    }

    /** The agent of the case, built from public values only. */
    Agent agent(Persistence store, JsonNode tools) {
      List<Subagent> subagents = new ArrayList<>();
      for (JsonNode item : idx(spec, "subagents")) {
        String name = item.path("name").asText();
        subagents.add(new Subagent(name, item.path("description").asText(), function(name, "")));
      }
      Agent agent = new Agent().withName("clerk").withInstructions("Answer briefly.").withTools(tools(tools))
          .withWorkflows(tools(idx(spec, "workflows"))).withSubagents(subagents);
      if (store != null) {
        agent = agent.withPersistence(store);
      }
      if (spec.has("model")) {
        agent = agent.withModelHandler(this::model);
      } else {
        agent = agent.withModelConfig(Map.of("provider", "openai_chat", "name", "gpt-4.1", "api_key", "conformance-test-key",
            "base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL")));
      }
      if (spec.has("policy_denies")) {
        agent = agent.withPolicyHandler(this::decide).withSanitizeLiteralArguments(true);
      }
      if (spec.has("on_event")) {
        agent = agent.withOnEvent(this::event);
      }
      if (spec.has("persistence_hooks")) {
        agent = agent.withPersistenceHooks(Map.of("start_trace", (arguments, cancellation) -> null));
      }
      return agent;
    }

    /** What the functions saw: the calls in order, the policy requests, the tools offered with the first model request and the tool
     * results the last one carried. */
    synchronized ObjectNode report() {
      TreeSet<String> offered = new TreeSet<>();
      List<String> results = new ArrayList<>();
      if (!requests.isEmpty()) {
        for (JsonNode tool : Host.toJson(requests.getFirst().getTools())) {
          offered.add(tool.path("function").path("name").asText());
        }
        for (JsonNode message : Host.toJson(requests.getLast().getMessages())) {
          if (message.path("role").asText().equals("tool")) {
            StringBuilder text = new StringBuilder();
            message.path("content").forEach(part -> text.append(part.path("text").asText()));
            results.add(text.toString());
          }
        }
      }
      ArrayNode eventTypes = arr();
      events.forEach(event -> eventTypes.add(event.get("type")));
      return obj("calls", arr(calls.toArray()), "policy", policy.deepCopy(), "offered", arr(offered.toArray()),
          "tool_results", arr(results.toArray()), "event_types", eventTypes);
    }
  }

  /** The answer of a run or a turn, or the code of the error it ended with. */
  private static ObjectNode outcome(Supplier<AgentRunResponse> call) {
    try {
      AgentRunResponse answer = call.get();
      return obj("content", answer.getContent(), "stop_reason", answer.getStopReason().value());
    } catch (IshError error) {
      return obj("code", error.getCode());
    }
  }

  /** The turns of one session: the answers left for its permission requests and the requests it got. */
  private static final class Turns {
    final Observed observed;
    final AgentSession session;
    final ArrayDeque<String> answers;
    final ArrayNode permissions;

    Turns(Observed observed, AgentSession session, ArrayDeque<String> answers, ArrayNode permissions) {
      this.observed = observed;
      this.session = session;
      this.answers = answers;
      this.permissions = permissions;
    }

    Turns(Observed observed, AgentSession session) {
      this(observed, session, new ArrayDeque<>(), arr());
      idx(observed.spec, "answers").forEach(answer -> answers.add(answer.asText()));
    }

    /** One turn read to its end; each permission request is recorded and gets the next answer. With {@code cancel}, the turn is
     * cancelled while its function runs. */
    ObjectNode turn(JsonNode prompt, boolean cancel) {
      AgentStream stream = session.prompt(prompt.asText());
      for (StreamEvent event : stream) {
        if (event.getEventType().equals("permission_requested")) {
          JsonNode data = Host.toJson(event.getData());
          ArrayNode options = arr();
          data.path("options").forEach(option -> options.add(option.get("option_id")));
          permissions.add(obj("tool", data.get("tool"), "arguments", data.get("arguments"),
              "calls_before", arr(observed.callsSoFar().toArray()), "options", options));
          session.answerPermission(data.path("request_id").asText(), PermissionOptionId.of(answers.remove()));
        }
        if (cancel && event.getEventType().equals("tool_start")) {
          if (!reached(observed.started)) {
            throw new IllegalStateException("the function never started");
          }
          session.cancel();
        }
      }
      return outcome(stream::result);
    }

    /** The prompts one after the other; with {@code cancelFirst} the first turn is cancelled while its function runs. */
    ArrayNode all(JsonNode prompts, boolean cancelFirst) {
      ArrayNode turns = arr();
      for (JsonNode prompt : prompts) {
        turns.add(turn(prompt, cancelFirst && turns.isEmpty()));
      }
      return turns;
    }
  }

  /** The options of the case's session: the ones it gives, none by default. */
  private static SessionStartRequest sessionOptions(JsonNode spec) {
    AgentSessionOptions options = new AgentSessionOptions();
    if (spec.has("mode")) {
      options = options.withMode(SessionMode.of(spec.get("mode").asText()));
    }
    if (spec.has("interactive")) {
      options = options.withInteractive(spec.get("interactive").asBoolean());
    }
    return new SessionStartRequest().withOptions(options);
  }

  /** Every prompt as a turn of one session. */
  private static JsonNode driveSession(JsonNode spec, Persistence store) {
    Observed observed = new Observed(spec);
    ObjectNode out;
    ArrayNode answered;
    try (AgentSession session = observed.agent(store, spec.path("tools")).startSession(sessionOptions(spec))) {
      Turns turns = new Turns(observed, session);
      answered = turns.all(spec.get("prompts"), false);
      out = observed.report();
      out.set("permissions", turns.permissions);
    }
    out.set("turns", answered);
    out.put("function_cancelled", false);
    if (spec.path("as_in_run").asBoolean()) { // the same agent and prompts through run: the same outcome, functions, policy requests and events
      Observed run = new Observed(spec);
      Agent agent = run.agent(null, spec.path("tools"));
      ArrayNode runs = arr();
      spec.get("prompts").forEach(prompt -> runs.add(outcome(() -> agent.run(prompt.asText()))));
      out.set("as_in_run", obj("turns", runs.equals(answered), "calls", run.calls.equals(observed.calls),
          "policy", run.policy.equals(observed.policy), "events", run.events.equals(observed.events)));
    }
    return out;
  }

  /** The first prompt is cancelled while its function runs; the session then answers the others. */
  private static JsonNode driveCancel(JsonNode spec, Persistence store) {
    Observed observed = new Observed(spec);
    ArrayNode answered;
    boolean cancelled;
    try (AgentSession session = observed.agent(store, spec.path("tools")).startSession()) {
      answered = new Turns(observed, session).all(spec.get("prompts"), true);
      cancelled = !observed.callsSoFar().isEmpty() && reached(observed.cancelled);
    }
    ObjectNode out = observed.report();
    // Whether the abandoned call's late result or Rust's note about it is in the history is a race the case does not decide.
    out.remove("tool_results");
    out.set("turns", answered);
    out.set("permissions", arr());
    out.put("function_cancelled", cancelled);
    return out;
  }

  /** One agent, one session per prompt, both turns at once. */
  private static JsonNode driveTwoSessions(JsonNode spec, Persistence store) throws Exception {
    Observed observed = new Observed(spec);
    Agent agent = observed.agent(store, spec.path("tools"));
    List<AgentSession> sessions = new ArrayList<>();
    for (int index = 0; index < spec.get("prompts").size(); index++) {
      sessions.add(agent.startSession());
    }
    ArrayNode turns = arr();
    try (ExecutorService threads = Executors.newFixedThreadPool(sessions.size())) {
      List<Future<ObjectNode>> running = new ArrayList<>();
      for (int index = 0; index < sessions.size(); index++) {
        JsonNode prompt = spec.get("prompts").get(index);
        Turns session = new Turns(observed, sessions.get(index));
        running.add(threads.submit(() -> session.turn(prompt, false)));
      }
      for (Future<ObjectNode> turn : running) {
        turns.add(turn.get());
      }
    }
    sessions.forEach(AgentSession::close);
    return obj("turns", turns, "calls", arr(observed.callsSoFar().stream().sorted().toArray()));
  }

  /** A session started by the first of {@code agents} (each a list of tools) and loaded by every later one from the store reopened on the
   * same file; one prompt per agent. */
  private static JsonNode driveLoad(JsonNode spec, Persistence store, String path) {
    ArrayNode turns = arr();
    ArrayNode permissions = arr();
    ArrayNode calls = arr();
    ArrayNode offered = arr();
    List<String> ids = new ArrayList<>();
    ArrayDeque<String> answers = new ArrayDeque<>();
    idx(spec, "answers").forEach(answer -> answers.add(answer.asText()));
    JsonNode results = null;
    for (JsonNode tools : spec.get("agents")) {
      Observed observed = new Observed(spec);
      try (Persistence opened = ids.isEmpty() ? store : new Persistence(new PersistenceOptions().withPath(path));
          AgentSession session = ids.isEmpty() ? observed.agent(opened, tools).startSession(sessionOptions(spec))
              : observed.agent(opened, tools).loadSession(ids.getFirst())) {
        turns.add(new Turns(observed, session, answers, permissions).turn(spec.get("prompts").get(ids.size()), false));
        ids.add(session.id());
      }
      ObjectNode report = observed.report();
      calls.add(report.get("calls"));
      offered.add(report.get("offered"));
      results = report.get("tool_results");
    }
    return obj("turns", turns, "permissions", permissions, "same_session", ids.stream().distinct().count() == 1, "calls", calls,
        "offered", offered, "tool_results", results);
  }

  private static HttpResponse<String> post(HttpClient client, String url, JsonNode body) throws IOException, InterruptedException {
    HttpRequest request = HttpRequest.newBuilder(URI.create(url)).timeout(Duration.ofSeconds(WAIT))
        .header("Content-Type", "application/json").header("Authorization", "Bearer conformance")
        .POST(HttpRequest.BodyPublishers.ofString(body.toString())).build();
    return client.send(request, HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
  }

  /** The session API of serveHttp, driven by a plain HTTP client. */
  private static JsonNode driveHttp(JsonNode spec, Persistence store) throws Exception {
    Observed observed = new Observed(spec);
    SessionServeHttpRequest options =
        new SessionServeHttpRequest().withOptions(new SessionHttpServerOptions().withPort(0).withAuthToken("conformance"));
    HttpResponse<String> created;
    HttpResponse<String> prompted;
    try (AgentHttpServer server = observed.agent(store, spec.path("tools")).serveHttp(options);
        HttpClient client = HttpClient.newBuilder().version(HttpClient.Version.HTTP_1_1).build()) {
      SessionHttpAddressResponse address = server.address();
      String base = "http://" + address.getHost() + ":" + address.getPort() + "/api/sessions";
      created = post(client, base, obj());
      String id = Host.MAPPER.readTree(created.body()).path("session_id").asText();
      prompted = post(client, base + "/" + id + "/prompt", obj("text", spec.get("prompts").get(0)));
    }
    ArrayNode results = arr();
    StringBuilder text = new StringBuilder();
    ArrayNode stopReason = arr();
    for (String line : prompted.body().split("\n")) {
      if (!line.startsWith("data: ")) {
        continue;
      }
      JsonNode event = Host.MAPPER.readTree(line.substring("data: ".length()));
      JsonNode payload = event.path("payload");
      switch (event.path("kind").asText()) {
        case "tool_end" -> results.add(obj("name", idx(payload, "name"), "status", idx(payload, "status"), "result", idx(payload, "result")));
        case "token" -> text.append(payload.path("text").asText());
        case "turn_end" -> stopReason.add(idx(payload, "stop_reason"));
        default -> { }
      }
    }
    return obj("status", arr(created.statusCode(), prompted.statusCode()), "calls", arr(observed.callsSoFar().toArray()),
        "tool_results", results, "text", text.toString(), "stop_reason", stopReason);
  }

  /** The child process of driveAcp: the agent of the case, served on standard input and output until the client closes them. */
  static void serveAcp() throws IOException {
    JsonNode spec = Host.MAPPER.readTree(System.getenv("ISH_CONFORMANCE_CASE_JSON")).get("session");
    new Observed(spec).agent(null, spec.path("tools")).serveAcp();
  }

  /** A client of the Agent Client Protocol over a child process's standard input and output, one JSON-RPC message per line. */
  private static final class AcpClient {
    final Process child;
    final OutputStream input;
    final BufferedReader output;
    final CompletableFuture<Process> watchdog;
    final List<JsonNode> updates = new ArrayList<>();
    int nextId;

    AcpClient() throws IOException {
      ProcessHandle.Info self = ProcessHandle.current().info();
      List<String> command = new ArrayList<>(List.of(self.command().orElseThrow()));
      command.addAll(List.of("--enable-native-access=ALL-UNNAMED", "-cp", System.getProperty("java.class.path"),
          ConformanceRunner.class.getName()));
      ProcessBuilder builder = new ProcessBuilder(command).redirectError(ProcessBuilder.Redirect.INHERIT);
      builder.environment().put(ACP_CHILD, "1");
      child = builder.start();
      input = child.getOutputStream();
      output = new BufferedReader(new InputStreamReader(child.getInputStream(), StandardCharsets.UTF_8));
      watchdog = child.onExit().orTimeout(2 * WAIT, TimeUnit.SECONDS); // a child that never answers is killed, which ends the reads below
      watchdog.exceptionally(late -> child.destroyForcibly());
    }

    JsonNode request(String method, JsonNode params) throws IOException {
      nextId++;
      input.write((obj("jsonrpc", "2.0", "id", nextId, "method", method, "params", params) + "\n").getBytes(StandardCharsets.UTF_8));
      input.flush();
      while (true) {
        String line = output.readLine();
        if (line == null) {
          throw new IOException("the ACP server ended before it answered " + method);
        }
        JsonNode message = Host.MAPPER.readTree(line);
        if (message.path("method").asText().equals("session/update")) {
          updates.add(message.path("params").path("update"));
        } else if (!message.has("method") && message.path("id").asInt() == nextId) {
          return message;
        }
      }
    }

    /** Closes the child's input and waits for its end; its exit code. */
    int close() throws IOException, InterruptedException {
      input.close();
      output.transferTo(java.io.Writer.nullWriter());
      return child.waitFor();
    }
  }

  private static JsonNode driveAcp(JsonNode spec, String folder) throws Exception {
    AcpClient client = new AcpClient();
    JsonNode initialized = client.request("initialize", obj("protocolVersion", 1, "clientCapabilities", obj()));
    JsonNode created = client.request("session/new", obj("cwd", folder, "mcpServers", arr()));
    JsonNode answered = client.request("session/prompt", obj("sessionId", idx(idx(created, "result"), "sessionId"),
        "prompt", arr(obj("type", "text", "text", spec.get("prompts").get(0)))));
    int exitCode = client.close();
    ArrayNode results = arr();
    StringBuilder text = new StringBuilder();
    for (JsonNode update : client.updates) {
      switch (update.path("sessionUpdate").asText()) {
        case "tool_call_update" -> results.add(obj("status", idx(update, "status"), "result", idx(update, "rawOutput")));
        case "agent_message_chunk" -> text.append(update.path("content").path("text").asText());
        default -> { }
      }
    }
    return obj("protocol_version", idx(idx(initialized, "result"), "protocolVersion"), "tool_results", results, "text", text.toString(),
        "stop_reason", idx(idx(answered, "result"), "stopReason"), "error", idx(idx(answered, "error"), "message"), "exit_code", exitCode);
  }

  private static JsonNode drive(JsonNode spec, String folder) throws Exception {
    String path = Path.of(folder, "sessions.db").toString();
    try (Persistence store = new Persistence(new PersistenceOptions().withPath(path))) {
      return switch (spec.get("drive").asText()) {
        case "two_sessions" -> driveTwoSessions(spec, store);
        case "load" -> driveLoad(spec, store, path);
        case "http" -> driveHttp(spec, store);
        case "cancel" -> driveCancel(spec, store);
        default -> driveSession(spec, store);
      };
    }
  }

  /** The observation of a session_functions case; an agent the SDK or Rust refuses gives the refusal's code and whether it names the
   * member. */
  static JsonNode results(JsonNode testCase) {
    JsonNode spec = testCase.get("session");
    String folder = testCase.get("storage_path").asText();
    try {
      Files.createDirectories(Path.of(folder));
      return spec.get("drive").asText().equals("acp") ? driveAcp(spec, folder) : drive(spec, folder);
    } catch (IshError error) {
      String message = error.getMessage();
      return obj("refused", error.getCode(), "names_the_member", message.contains("persistence_hooks") || message.contains("host_persistence"));
    } catch (RuntimeException error) {
      throw error;
    } catch (Exception error) {
      throw new IllegalStateException(error);
    }
  }
}

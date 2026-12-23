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
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.function.BiFunction;
import java.util.function.Function;
import java.util.function.Supplier;
import java.util.stream.Stream;

/** The case kind {@code session_functions}: an agent's own functions in its sessions, through the public surface of the SDK
 * (Agent.startSession, loadSession, serveHttp, serveAcp). The member {@code session} of a case says what the agent has, what its
 * model answers and how the session is driven; every runner reports the same observation. */
final class SessionFunctions {
  /** Set in the child process that serves the agent of a case over the Agent Client Protocol. */
  static final String ACP_CHILD = "ISH_CONFORMANCE_ACP_CHILD";

  /** The longest any wait takes before the case fails, in seconds. */
  private static final long WAIT = 30;

  /** What a function of the case does; {@code answer} when it names none. */
  private static final List<String> BEHAVIOURS = List.of("answer", "meet", "wait_for_cancel", "throw", "call_session");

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
    final ArrayNode sessionCalls = arr();
    /** The session the function of {@code call_session} calls. */
    volatile AgentSession session;
    /** What stands for the case's {@code secret} wherever the model can see it. */
    volatile String token = "";
    final CountDownLatch started = new CountDownLatch(1);
    final CountDownLatch cancelled = new CountDownLatch(1);
    final CountDownLatch meeting = new CountDownLatch(2);

    Observed(JsonNode spec) {
      this.spec = spec;
    }

    synchronized List<String> callsSoFar() {
      return List.copyOf(calls);
    }

    BiFunction<ObjectNode, Cancellation, Object> function(JsonNode item) {
      String name = item.path("name").asText();
      String behaviour = item.path("behaviour").asText("answer");
      if (!BEHAVIOURS.contains(behaviour)) {
        throw new IllegalArgumentException("unknown behaviour '" + behaviour + "' of '" + name + "'");
      }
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
        if (behaviour.equals("throw")) {
          throw new IllegalStateException(name + " failed on " + given);
        }
        if (behaviour.equals("call_session")) {
          for (JsonNode call : item.path("session_calls")) {
            ObjectNode answer = callSession(session, call);
            synchronized (this) {
              sessionCalls.add(answer);
            }
          }
        }
        return item.path("result").asText(name + " handled " + given);
      };
    }

    /** The first entry of {@code model} whose {@code match} (and {@code requires}, when it has one) is in the messages answers; an
     * argument {@code $secret} is the token of the case's secret. */
    ModelResponse model(HostModelRequest request, io.github.ishharness.ModelChunks chunks) {
      String text = Host.toJson(request.getMessages()).toString();
      synchronized (this) {
        requests.add(request);
      }
      for (JsonNode entry : idx(spec, "model")) {
        if (!text.contains(entry.path("match").asText()) || !text.contains(entry.path("requires").asText())) {
          continue;
        }
        if (entry.has("throw")) {
          throw new IllegalStateException(entry.get("throw").asText());
        }
        List<ToolCall> toolCalls = new ArrayList<>();
        for (JsonNode call : entry.path("tool_calls")) {
          toolCalls.add(new ToolCall().withId(call.path("id").asText()).withName(call.path("name").asText())
              .withArguments(given(call.path("arguments"))));
        }
        ModelResponse answer = new ModelResponse().withToolCalls(toolCalls);
        return entry.has("content") ? answer.withContent(entry.get("content").asText()) : answer;
      }
      throw new IllegalStateException("no model entry matches " + text);
    }

    private ObjectNode given(JsonNode arguments) {
      ObjectNode given = arguments.deepCopy();
      arguments.properties().forEach(argument -> {
        if (argument.getValue().asText().equals("$secret")) {
          given.put(argument.getKey(), token);
        }
      });
      return given;
    }

    /** The messages of each model request. */
    synchronized List<String> history() {
      return requests.stream().map(request -> Host.toJson(request.getMessages()).toString()).toList();
    }

    synchronized Object decide(Object request) {
      JsonNode asked = Host.toJson(request);
      policy.add(obj("action", asked.get("action"), "target_tool", asked.get("target_tool"), "payload", asked.get("payload")));
      if (spec.has("policy_throws")) {
        throw new IllegalStateException(spec.get("policy_throws").asText());
      }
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
        Tool tool = new Tool(name, item.path("description").asText(), "order: string", function(item))
            .withRequiresApproval(item.path("requires_approval").asBoolean());
        if (item.has("read_only")) {
          tool = tool.withReadOnly(item.get("read_only").asBoolean());
        }
        if (item.has("mutates")) {
          tool = tool.withMutates(item.get("mutates").asBoolean());
        }
        if (item.has("secret_inputs")) {
          List<String> paths = new ArrayList<>();
          item.get("secret_inputs").forEach(path -> paths.add(path.asText()));
          tool = tool.withSecretInputs(paths);
        }
        if (item.has("max_result_chars")) {
          tool = tool.withMaxResultChars(item.get("max_result_chars").asLong());
        }
        tools.add(tool);
      }
      return tools;
    }

    /** The agent of the case, built from public values only. */
    Agent agent(Persistence store, JsonNode tools) {
      List<Subagent> subagents = new ArrayList<>();
      for (JsonNode item : idx(spec, "subagents")) {
        String name = item.path("name").asText();
        subagents.add(new Subagent(name, item.path("description").asText(), function(item)));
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
      if (spec.has("policy_denies") || spec.has("policy_throws")) {
        agent = agent.withPolicyHandler(this::decide).withSanitizeLiteralArguments(true);
      }
      if (spec.has("on_event")) {
        agent = agent.withOnEvent(this::event);
      }
      if (spec.has("max_tool_result_chars")) {
        agent = agent.withMaxToolResultChars(spec.get("max_tool_result_chars").asLong());
      }
      if (spec.has("operation_tools")) { // tools Rust runs itself, as descriptors
        List<Object> descriptors = new ArrayList<>();
        spec.get("operation_tools").forEach(descriptors::add);
        agent = agent.withContextTools(descriptors);
      }
      if (spec.has("persistence_hooks")) {
        agent = agent.withPersistenceHooks(Map.of("start_trace", (arguments, cancellation) -> null));
      }
      return agent;
    }

    /** The tool results of its own turn (after the last user message) each model request carried. */
    synchronized List<List<String>> resultsRead() {
      List<List<String>> read = new ArrayList<>();
      for (HostModelRequest request : requests) {
        List<String> results = new ArrayList<>();
        for (JsonNode message : Host.toJson(request.getMessages())) {
          switch (message.path("role").asText()) {
            case "user" -> results.clear();
            case "tool" -> results.add(messageText(message));
            default -> { }
          }
        }
        read.add(results);
      }
      return read;
    }

    private static String messageText(JsonNode message) {
      StringBuilder text = new StringBuilder();
      message.path("content").forEach(part -> text.append(part.path("text").asText()));
      return text.toString();
    }

    /** What the functions saw: the calls in order, the policy requests, the tools offered with the first model request, the tool
     * results the last one carried, and what the session answered a function that called it. */
    synchronized ObjectNode report() {
      TreeSet<String> offered = new TreeSet<>();
      List<String> results = new ArrayList<>();
      if (!requests.isEmpty()) {
        for (JsonNode tool : Host.toJson(requests.getFirst().getTools())) {
          offered.add(tool.path("function").path("name").asText());
        }
        for (JsonNode message : Host.toJson(requests.getLast().getMessages())) {
          if (message.path("role").asText().equals("tool")) {
            results.add(messageText(message));
          }
        }
      }
      ArrayNode eventTypes = arr();
      events.forEach(event -> eventTypes.add(event.get("type")));
      return obj("calls", arr(calls.toArray()), "policy", policy.deepCopy(), "offered", arr(offered.toArray()),
          "tool_results", arr(results.toArray()), "event_types", eventTypes,
          "session_calls", sessionCalls.deepCopy());
    }
  }

  /** What the session answers one call of a function that runs in its turn: a value, or the code of the error. */
  private static ObjectNode callSession(AgentSession session, JsonNode call) {
    try {
      switch (call.path("call").asText()) {
        case "config" -> {
          ArrayNode options = arr();
          session.config().forEach(option -> options.add(obj("key", option.getKey(), "value", Host.toJson(option.getValue()))));
          return obj("config", options);
        }
        case "set_mode" -> {
          return obj("mode", session.setMode(SessionMode.of(call.path("mode").asText())).value());
        }
        case "prompt" -> {
          session.prompt(call.path("text").asText());
          return obj("prompt", "started");
        }
        default -> throw new IllegalArgumentException("unknown session call '" + call.path("call").asText() + "'");
      }
    } catch (IshError error) {
      return obj("code", error.getCode());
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

    /** One turn read to its end; each permission request is recorded and gets the next answer. {@code stop}, when
     * not null, is called while its function runs. */
    ObjectNode turn(JsonNode prompt, Runnable stop) {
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
        if (stop != null && event.getEventType().equals("tool_start")) {
          if (!reached(observed.started)) {
            throw new IllegalStateException("the function never started");
          }
          stop.run();
        }
      }
      return outcome(stream::result);
    }

    /** The prompts one after the other. */
    ArrayNode all(JsonNode prompts) {
      ArrayNode turns = arr();
      for (JsonNode prompt : prompts) {
        turns.add(turn(prompt, null));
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
      observed.session = session;
      if (spec.path("drop_agent").asBoolean()) { // the session alone keeps the agent's functions
        System.gc();
      }
      Turns turns = new Turns(observed, session);
      answered = turns.all(spec.get("prompts"));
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
          "policy", run.policy.equals(observed.policy), "events", run.events.equals(observed.events),
          "tool_results", run.resultsRead().equals(observed.resultsRead())));
    }
    return out;
  }

  /** The first turn is stopped while its function runs, by a cancel or a close of the session (the drive's name); then the other prompts. */
  private static JsonNode driveStopped(JsonNode spec, Persistence store) {
    Observed observed = new Observed(spec);
    ArrayNode answered = arr();
    AgentSession session = observed.agent(store, spec.path("tools")).startSession();
    boolean closes = spec.get("drive").asText().equals("close");
    Runnable stop = closes ? session::close : session::cancel;
    Turns turns = new Turns(observed, session);
    for (JsonNode prompt : spec.get("prompts")) {
      try {
        answered.add(turns.turn(prompt, answered.isEmpty() ? stop : null));
      } catch (IshError error) {
        answered.add(obj("code", error.getCode()));
      }
    }
    boolean cancelled = !observed.callsSoFar().isEmpty() && reached(observed.cancelled);
    if (!closes) {
      session.close();
    }
    ObjectNode out = observed.report();
    out.set("turns", answered);
    out.set("permissions", arr());
    out.put("function_cancelled", cancelled);
    return out;
  }

  /** One turn whose model gives the function the token of the case's {@code secret}: the calls the function got, and the places that show the
   * secret or its token: the events of the turn, its permission requests, the log of the session, the file of the store and the model's
   * history. */
  private static JsonNode driveSecret(JsonNode spec, String folder) throws IOException {
    Observed observed = new Observed(spec);
    List<String> events = new ArrayList<>();
    List<String> questions = new ArrayList<>();
    List<String> log = new ArrayList<>();
    ArrayDeque<String> answers = new ArrayDeque<>();
    idx(spec, "answers").forEach(answer -> answers.add(answer.asText()));
    Path path = Path.of(folder, "sessions.db");
    ObjectNode answered;
    try (Persistence store = new Persistence(new PersistenceOptions().withPath(path.toString()));
        SecretMasker masker = new SecretMasker(new SecretMaskerOptions())) {
      observed.token = masker.register(spec.get("secret").asText());
      Agent agent = observed.agent(store, spec.path("tools")).withSecretMasker(masker);
      try (AgentSession session = agent.startSession(sessionOptions(spec))) {
        AgentStream stream = session.prompt(spec.get("prompts").get(0).asText());
        for (StreamEvent event : stream) {
          JsonNode data = Host.toJson(event.getData());
          boolean asked = event.getEventType().equals("permission_requested");
          (asked ? questions : events).add(data.toString());
          if (asked) {
            session.answerPermission(data.path("request_id").asText(), PermissionOptionId.of(answers.remove()));
          }
        }
        answered = outcome(stream::result);
        try (SessionEventStream stored = session.events()) {
          for (CoreEvent entry : stored) {
            log.add(entry.getPayload().toString());
            if (entry.getKind().value().equals("turn_end")) {
              break;
            }
          }
        }
      }
    }
    Map<String, List<String>> places = new TreeMap<>(Map.of("events", events, "file", List.of(Files.readString(path, StandardCharsets.ISO_8859_1)),
        "history", observed.history(), "log", log, "questions", questions));
    Function<String, ArrayNode> shown = text -> arr(places.entrySet().stream()
        .filter(place -> place.getValue().stream().anyMatch(item -> item.contains(text))).map(Map.Entry::getKey).toArray());
    return obj("turn", answered, "calls", arr(observed.callsSoFar().toArray()), "secret_in", shown.apply(spec.get("secret").asText()),
        "token_in", shown.apply(observed.token));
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
        running.add(threads.submit(() -> session.turn(prompt, null)));
      }
      for (Future<ObjectNode> turn : running) {
        turns.add(turn.get());
      }
    }
    sessions.forEach(AgentSession::close);
    return obj("turns", turns, "calls", arr(observed.callsSoFar().stream().sorted().toArray()));
  }

  /** A session started by the first of {@code agents} (each a list of tools) and loaded by every later one, each with a store
   * of its own on the same file; one prompt per agent. */
  private static JsonNode driveLoad(JsonNode spec, String path) {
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
      try (Persistence store = new Persistence(new PersistenceOptions().withPath(path));
          AgentSession session = ids.isEmpty() ? observed.agent(store, tools).startSession(sessionOptions(spec))
              : observed.agent(store, tools).loadSession(ids.getFirst())) {
        turns.add(new Turns(observed, session, answers, permissions).turn(spec.get("prompts").get(ids.size()), null));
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

  /** The folder of the case's sandbox, with its {@code files}. */
  private static Path writeFiles(JsonNode spec, String folder) throws IOException {
    Path root = Path.of(folder, "work");
    for (Map.Entry<String, JsonNode> file : spec.get("files").properties()) {
      Path path = root.resolve(file.getKey());
      Files.createDirectories(path.getParent());
      Files.writeString(path, file.getValue().asText());
    }
    return root;
  }

  /** The text of each of the case's {@code files} now, null for one that is gone. */
  private static ObjectNode readFiles(JsonNode spec, Path root) throws IOException {
    ObjectNode files = obj();
    for (Map.Entry<String, JsonNode> file : spec.get("files").properties()) {
      Path path = root.resolve(file.getKey());
      files.put(file.getKey(), Files.exists(path) ? Files.readString(path) : null);
    }
    return files;
  }

  private static void removeTree(Path folder) throws IOException {
    List<Path> paths;
    try (Stream<Path> found = Files.walk(folder)) {
      paths = found.sorted(Comparator.reverseOrder()).toList();
    }
    for (Path path : paths) {
      Files.delete(path);
    }
  }

  /** A session started in the folder {@code cwd}, which is then removed; each of {@code loads} loads it, with a {@code cwd} or none, and
   * prompts it or is refused. */
  private static JsonNode driveMovedFolder(JsonNode spec, String folder) throws IOException {
    Observed observed = new Observed(spec);
    Path root = writeFiles(spec, folder);
    String startedIn = spec.get("cwd").asText();
    ArrayNode loads = arr();
    try (Persistence store = new Persistence(new PersistenceOptions().withPath(Path.of(folder, "sessions.db").toString()));
        Sandbox sandbox = new Sandbox(new SandboxOptions().withRootDir(root.toString()))) {
      Agent agent = observed.agent(store, spec.path("tools")).withSandbox(sandbox);
      String started;
      try (AgentSession first = agent.startSession(new SessionStartRequest().withOptions(new AgentSessionOptions().withCwd(startedIn)))) {
        started = first.id();
      }
      removeTree(root.resolve(startedIn));
      for (JsonNode load : spec.get("loads")) {
        AgentSession loaded;
        try {
          loaded = load.has("cwd") ? agent.loadSession(started, new SessionLoadRequest().withCwd(load.get("cwd").asText()))
              : agent.loadSession(started);
        } catch (IshError error) {
          boolean saysWhy = error.getMessage().startsWith(load.get("refusal").asText())
              && error.getMessage().endsWith(load.path("advice").asText());
          loads.add(obj("refused", error.getCode(), "says_why", saysWhy));
          continue;
        }
        try (AgentSession session = loaded) {
          ObjectNode answered = new Turns(observed, session).turn(load.get("prompt"), null);
          loads.add(obj("same_session", session.id().equals(started), "turn", answered, "files", readFiles(spec, root)));
        }
      }
    }
    return obj("loads", loads, "folder_came_back", Files.exists(root.resolve(startedIn)), "model_requests", observed.requests.size());
  }

  /** An agent with a sandbox that holds {@code files}; for each of {@code cwds} a session with that folder and the prompt, or the refusal of
   * its start. */
  private static JsonNode driveFolders(JsonNode spec, String folder) throws IOException {
    Observed observed = new Observed(spec);
    Path root = writeFiles(spec, folder);
    ArrayNode sessions = arr();
    try (Persistence store = new Persistence(new PersistenceOptions().withPath(Path.of(folder, "sessions.db").toString()));
        Sandbox sandbox = new Sandbox(new SandboxOptions().withRootDir(root.toString()))) {
      Agent agent = observed.agent(store, spec.path("tools")).withSandbox(sandbox);
      for (JsonNode item : spec.get("cwds")) {
        String cwd = item.asText();
        AgentSession started;
        try {
          started = agent.startSession(new SessionStartRequest().withOptions(new AgentSessionOptions().withCwd(cwd)));
        } catch (IshError error) {
          sessions.add(obj("refused", error.getCode(), "names_the_cwd", error.getMessage().startsWith("cwd '" + cwd + "' ")));
          continue;
        }
        try (AgentSession session = started) {
          sessions.add(new Turns(observed, session).turn(spec.get("prompts").get(0), null));
        }
      }
    }
    return obj("sessions", sessions, "files", readFiles(spec, root), "model_requests", observed.requests.size(), "tool_results",
        observed.report().get("tool_results"));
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

  private interface Drive {
    JsonNode run(JsonNode spec, Persistence store) throws Exception;
  }

  private static JsonNode drive(JsonNode spec, String folder) throws Exception {
    String path = Path.of(folder, "sessions.db").toString();
    String name = spec.path("drive").asText();
    Drive drive;
    switch (name) {
      case "acp" -> {
        return driveAcp(spec, folder);
      }
      case "load" -> {
        return driveLoad(spec, path);
      }
      case "folders" -> {
        return driveFolders(spec, folder);
      }
      case "secret" -> {
        return driveSecret(spec, folder);
      }
      case "moved_folder" -> {
        return driveMovedFolder(spec, folder);
      }
      case "session" -> drive = SessionFunctions::driveSession;
      case "cancel", "close" -> drive = SessionFunctions::driveStopped;
      case "two_sessions" -> drive = SessionFunctions::driveTwoSessions;
      case "http" -> drive = SessionFunctions::driveHttp;
      default -> throw new IllegalArgumentException("unknown drive '" + name + "'");
    }
    try (Persistence store = new Persistence(new PersistenceOptions().withPath(path))) {
      return drive.run(spec, store);
    }
  }

  /** The observation of a session_functions case; an agent the SDK or Rust refuses gives the refusal's code and whether its message begins
   * with the name of the case's {@code refused_member}. */
  static JsonNode results(JsonNode testCase) {
    JsonNode spec = testCase.get("session");
    String folder = testCase.get("storage_path").asText();
    try {
      Files.createDirectories(Path.of(folder));
      return drive(spec, folder);
    } catch (IshError error) {
      boolean named = spec.has("refused_member") && error.getMessage().startsWith(spec.get("refused_member").asText() + ": ");
      return obj("refused", error.getCode(), "names_the_member", named);
    } catch (RuntimeException error) {
      throw error;
    } catch (Exception error) {
      throw new IllegalStateException(error);
    }
  }
}

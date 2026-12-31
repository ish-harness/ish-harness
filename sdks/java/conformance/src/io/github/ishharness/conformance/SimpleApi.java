package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.IOException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.BiFunction;

/** The simple API (0.2.0): the base run of a case with an `agent_definition`, and one `<kind>_results` object per new case
 * kind, through the public SDK surface (the case descriptions in cases.json say what each observes). Probe runs that must not
 * reach the mock provider (its call count is asserted) use a host model function. Mirrors the Python runner's simple-API
 * probes. */
final class SimpleApi {
  private SimpleApi() {}

  private static final String TRACEPARENT = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

  /** What the base run's stream observed, for the stream kinds. */
  private static final Map<String, Object> STREAMED = new HashMap<>();
  private static JsonNode noClientResults;

  private static ObjectNode obj() {
    return Host.F.objectNode();
  }

  private static String storage(JsonNode testCase) {
    JsonNode path = testCase.get("storage_path");
    if (path != null && path.isTextual() && !path.asText().isEmpty()) {
      return path.asText();
    }
    String env = System.getenv("ISH_CONFORMANCE_STORAGE_DIR");
    return env == null ? "" : env;
  }

  /** `$case:storage_path` in a definition member is the case's temporary directory. */
  private static JsonNode substitute(JsonNode value, JsonNode testCase) {
    if (value == null) {
      return null;
    }
    if (value.isTextual()) {
      return Host.F.textNode(value.asText().replace("$case:storage_path", storage(testCase)));
    }
    if (value.isArray()) {
      ArrayNode out = Host.F.arrayNode();
      value.forEach(item -> out.add(substitute(item, testCase)));
      return out;
    }
    if (value.isObject()) {
      ObjectNode out = obj();
      value.fields().forEachRemaining(entry -> out.set(entry.getKey(), substitute(entry.getValue(), testCase)));
      return out;
    }
    return value;
  }

  private static String errorType(IshError error) {
    return error.getClass() == IshError.class ? "IshError" : error.type();
  }

  private static ObjectNode code(Runnable action) {
    ObjectNode out = obj();
    try {
      action.run();
      out.putNull("code");
      out.putNull("error_type");
    } catch (IshError error) {
      out.put("code", error.getCode());
      out.put("error_type", errorType(error));
    }
    return out;
  }

  /** A definition's tool entry: a `Tool` (an `AsyncTool` when `is_async`) whose function returns the entry's `result`. */
  private static Tool toolOf(JsonNode entry, AtomicInteger calls) {
    Object result = Host.MAPPER.convertValue(entry.path("result"), Object.class);
    String name = entry.path("name").asText();
    String description = entry.path("description").asText("");
    String parameters = entry.path("parameters").asText("");
    if (entry.path("is_async").asBoolean(false)) {
      return new AsyncTool(name, description, parameters, (arguments, cancellation) -> {
        calls.incrementAndGet();
        return CompletableFuture.completedFuture(result);
      });
    }
    return new Tool(name, description, parameters, (arguments, cancellation) -> {
      calls.incrementAndGet();
      return result;
    });
  }

  /** The case's `skills` as SKILL.md files under `<storage_path>/skills/<name>/`. */
  private static void writeSkills(JsonNode testCase) {
    JsonNode skills = testCase.get("skills");
    if (skills == null || !skills.isObject()) {
      return;
    }
    for (Iterator<Map.Entry<String, JsonNode>> it = skills.fields(); it.hasNext();) {
      Map.Entry<String, JsonNode> skill = it.next();
      Path directory = Path.of(storage(testCase), "skills", skill.getKey());
      try {
        Files.createDirectories(directory);
        Files.writeString(directory.resolve("SKILL.md"), "---\nname: " + skill.getKey() + "\ndescription: "
            + skill.getValue().path("description").asText("") + "\n---\n" + skill.getValue().path("body").asText(""), StandardCharsets.UTF_8);
      } catch (IOException error) {
        throw new IllegalStateException(error);
      }
    }
  }

  /** Sets one member of the definition (its wire name) through the Agent's own `with<Member>` setter. */
  static Agent member(Agent agent, String key, JsonNode value) {
    StringBuilder camel = new StringBuilder("with");
    boolean upper = true;
    for (char ch : key.toCharArray()) {
      if (ch == '_') {
        upper = true;
      } else {
        camel.append(upper ? Character.toUpperCase(ch) : ch);
        upper = false;
      }
    }
    List<Method> setters = Arrays.stream(Agent.class.getMethods())
        .filter(method -> method.getName().equals(camel.toString()) && method.getParameterCount() == 1).toList();
    if (setters.isEmpty()) {
      throw new IllegalStateException("Agent has no member " + key);
    }
    Method chosen = setters.stream().filter(method -> fits(method.getParameterTypes()[0], value)).findFirst().orElse(setters.get(0));
    Class<?> type = chosen.getParameterTypes()[0];
    // a type of the SDK is read by its own codec (its wire names); a plain value by Jackson
    Object argument = type.getPackageName().startsWith("io.github.ishharness") ? Host.typed(type, value) : Host.MAPPER.convertValue(value, type);
    try {
      return (Agent) chosen.invoke(agent, argument);
    } catch (ReflectiveOperationException error) {
      throw new IllegalStateException(error);
    }
  }

  private static boolean fits(Class<?> type, JsonNode value) {
    if (value.isTextual()) {
      return type == String.class;
    }
    if (value.isIntegralNumber()) {
      return type == Long.class;
    }
    if (value.isNumber()) {
      return type == Double.class;
    }
    if (value.isBoolean()) {
      return type == Boolean.class;
    }
    if (value.isArray()) {
      return List.class.isAssignableFrom(type);
    }
    return type == Object.class;
  }

  /** The `Agent` of the case's `agent_definition`: tools become `Tool`s, a `context` member a `Context` (held), the rest
   * the Agent's own members. `configure` adds the probe's own members (a host model function, skills...). */
  private static Agent agentOf(JsonNode testCase, JsonNode modelConfig, AtomicInteger calls, List<Context> held,
      java.util.function.UnaryOperator<Agent> configure) {
    JsonNode definition = substitute(testCase.path("agent_definition"), testCase);
    Agent agent = new Agent();
    for (Iterator<Map.Entry<String, JsonNode>> it = definition.fields(); it.hasNext();) {
      Map.Entry<String, JsonNode> entry = it.next();
      switch (entry.getKey()) {
        case "tools" -> {
          List<Tool> tools = new ArrayList<>();
          entry.getValue().forEach(tool -> tools.add(toolOf(tool, calls)));
          agent = agent.withTools(tools);
        }
        case "context" -> {
          Context context = new Context(new ContextOptions());
          for (Iterator<Map.Entry<String, JsonNode>> set = entry.getValue().path("set").fields(); set.hasNext();) {
            Map.Entry<String, JsonNode> value = set.next();
            context.set(value.getKey(), Host.MAPPER.convertValue(value.getValue(), Object.class));
          }
          held.add(context);
          agent = agent.withContext(context);
        }
        default -> agent = member(agent, entry.getKey(), entry.getValue());
      }
    }
    if (configure == null) {
      if (modelConfig != null && !modelConfig.isNull()) {
        agent = modelConfig.isTextual() ? agent.withModel(modelConfig.asText()) : agent.withModelConfig(modelConfig);
      }
      return agent;
    }
    return configure.apply(agent);
  }

  private static String promptOf(JsonNode testCase) {
    JsonNode prompt = testCase.get("user_prompt");
    return prompt != null && prompt.isTextual() ? prompt.asText() : "Return the expected response.";
  }

  /** A host model function: the first call answers a call of `tool` (when given), every later one the text `ok`; it records
   * each request's messages and offered tool names. */
  private static final class Scripted implements BiFunction<HostModelRequest, io.github.ishharness.ModelChunks, ModelResponse> {
    final String tool;
    final List<JsonNode> messages = new ArrayList<>();
    final List<List<String>> tools = new ArrayList<>();

    Scripted(String tool) {
      this.tool = tool;
    }

    @Override
    public synchronized ModelResponse apply(HostModelRequest request, io.github.ishharness.ModelChunks chunks) {
      messages.add(Host.toJson(request.getMessages() == null ? List.of() : request.getMessages()));
      List<String> names = new ArrayList<>();
      for (Object item : request.getTools() == null ? List.of() : request.getTools()) {
        names.add(toolName(Host.toJson(item)));
      }
      tools.add(names);
      if (tool != null && messages.size() == 1) {
        ObjectNode arguments = obj().put("city", "x");
        return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call_1").withName(tool).withArguments(arguments)));
      }
      return new ModelResponse().withContent("ok");
    }
  }

  private static String toolName(JsonNode item) {
    if (item != null && item.isObject()) {
      JsonNode function = item.get("function");
      JsonNode name = function != null && function.isObject() ? function.get("name") : item.get("name");
      return name == null || name.isNull() ? null : name.asText();
    }
    return null;
  }

  private static java.util.function.UnaryOperator<Agent> hosted(Scripted model) {
    return agent -> agent.withModelHandler(model);
  }

  // ---- the base run ----------------------------------------------------------------------------------------------------

  /** Whether the case's base run is the simple API's `Agent(agent_definition).run(user_prompt)`. */
  static boolean hasDefinition(JsonNode testCase) {
    JsonNode definition = testCase.get("agent_definition");
    return definition != null && definition.isObject();
  }

  /** `Agent(agent_definition).run(user_prompt)` against the mock model; the response as JSON. The stream probes stream over
   * a host model function (the mock answers a streamed request with other content). */
  static JsonNode baseRun(JsonNode testCase, JsonNode modelConfig) {
    writeSkills(testCase);
    List<Context> held = new ArrayList<>();
    AgentRunResponse response;
    try {
      response = agentOf(testCase, modelConfig, new AtomicInteger(), held, null).run(promptOf(testCase));
    } finally {
      // The case's own reference to a context it holds ends with the call; the agent only borrowed it.
      for (Context context : held) {
        context.close();
      }
    }
    STREAMED.put("base_response", response);
    return Host.toJson(response);
  }

  // ---- the kinds -------------------------------------------------------------------------------------------------------

  private static JsonNode noClient(JsonNode testCase) {
    String traceparent = testCase.hasNonNull("traceparent") ? testCase.get("traceparent").asText() : TRACEPARENT;
    TraceParent parsed = Trace.parse(traceparent).getTraceparent();
    String formatted = Trace.format(new TraceParentFields().withTraceId(parsed.getTraceId()).withParentId(parsed.getParentId())
        .withTraceFlags(parsed.getTraceFlags()));
    String sanitized = Security.sanitize("mail me at ann@example.com", new SecuritySanitizeRequest().withMaskPii(true));
    ArrayNode clientNames = Host.F.arrayNode();
    for (String name : List.of("Client", "ClientOptions", "IshClient", "IshClientOptions")) {
      try {
        Class.forName("io.github.ishharness." + name);
        clientNames.add(name);
      } catch (ClassNotFoundException absent) {
        // not exported
      }
    }
    ObjectNode out = obj();
    out.put("trace_id", parsed.getTraceId());
    out.put("parent_id", parsed.getParentId());
    out.put("formatted_equals_input", traceparent.equals(formatted));
    out.put("email_masked", !sanitized.contains("ann@example.com"));
    out.set("client_names_exported", clientNames);
    out.put("client_closed_in_error_codes", errorCodes().contains("client_closed"));
    return out;
  }

  /** The error codes the SDK maps to a typed error (the catalogue the SDK carries). */
  private static Set<String> errorCodes() {
    Set<String> codes = new TreeSet<>();
    for (java.lang.reflect.Field field : io.github.ishharness.internal.Errors.class.getDeclaredFields()) {
      if (Map.class.isAssignableFrom(field.getType()) && java.lang.reflect.Modifier.isStatic(field.getModifiers())) {
        try {
          field.setAccessible(true);
          for (Object key : ((Map<?, ?>) field.get(null)).keySet()) {
            codes.add(String.valueOf(key));
          }
        } catch (ReflectiveOperationException | RuntimeException unreadable) {
          // a field the runner cannot read
        }
      }
    }
    return codes;
  }

  private static List<String[]> traceRows() {
    String path = System.getenv("ISH_ABI_TRACE_FILE");
    List<String[]> rows = new ArrayList<>();
    if (path == null || !Files.exists(Path.of(path))) {
      return rows;
    }
    try {
      for (String line : Files.readAllLines(Path.of(path), StandardCharsets.UTF_8)) {
        int tab = line.indexOf('\t');
        rows.add(tab < 0 ? new String[] {line, ""} : new String[] {line.substring(0, tab), line.substring(tab + 1)});
      }
    } catch (IOException error) {
      return rows;
    }
    return rows;
  }

  /** The agent.run requests Rust received since row `from` of the trace. */
  private static List<String> runRequestsSince(int from) {
    List<String> out = new ArrayList<>();
    List<String[]> rows = traceRows();
    for (String[] row : rows.subList(Math.min(from, rows.size()), rows.size())) {
      if (row[0].equals("agent.run")) {
        out.add(row[1]);
      }
    }
    return out;
  }

  /** `agent_run_forms`: the public `Agent.run(prompt, options)` and the request form below it (the runner's own agent.run
   * request object with the same members). The Java SDK's composition is private, so the bytes compared are the agent.run
   * requests Rust received for the two runs, read from Rust's trace. */
  private static JsonNode agentRunForms(JsonNode testCase) {
    JsonNode runOptions = testCase.path("run_options");
    Scripted publicModel = new Scripted(null);
    Scripted formModel = new Scripted(null);
    Agent agent = agentOf(testCase, null, new AtomicInteger(), new ArrayList<>(), hosted(publicModel));
    AgentRunRequest options = runOptions.isObject() ? Host.typed(AgentRunRequest.class, runOptions) : null;
    int before = traceRows().size();
    AgentRunResponse publicRun = agent.run(promptOf(testCase), options);
    List<String> publicRequests = runRequestsSince(before);
    ObjectNode request = obj();
    JsonNode definition = testCase.path("agent_definition");
    definition.fields().forEachRemaining(entry -> {
      if (!entry.getKey().equals("tools")) {
        request.set(entry.getKey(), entry.getValue());
      }
    });
    if (runOptions.isObject()) {
      request.setAll((ObjectNode) runOptions);
    }
    request.put("user_prompt", promptOf(testCase));
    List<HostTool> tools = new ArrayList<>();
    for (JsonNode entry : definition.path("tools")) {
      ObjectNode descriptor = obj().put("name", entry.path("name").asText()).put("description", entry.path("description").asText(""))
          .put("parameters", entry.path("parameters").asText(""));
      JsonNode result = entry.path("result");
      tools.add(new HostTool().withDescriptor(descriptor).withHandler(ToolHandler.blocking((name, arguments, cancel) -> result)));
    }
    ModelHandler model = ModelHandler.blocking((modelRequest, chunks, cancel) -> formModel.apply(modelRequest, null));
    AgentHandlers handlers = new AgentHandlers().withModel(model).withTools(tools);
    before = traceRows().size();
    JsonNode form = Host.runAgent(request, handlers, null);
    List<String> formRequests = runRequestsSince(before);
    ObjectNode out = obj();
    out.put("requests_equal_bytes", !publicRequests.isEmpty() && publicRequests.equals(formRequests));
    out.put("content_equal", java.util.Objects.equals(publicRun.getContent(), form.path("content").asText(null)));
    out.put("provider_messages_equal", publicModel.messages.equals(formModel.messages));
    return out;
  }

  /** The same definition streamed (over a host model answering as the mock does) against the base run's response. */
  private static JsonNode agentStreamDefinition(JsonNode testCase) {
    AgentStream stream = agentOf(testCase, null, new AtomicInteger(), new ArrayList<>(), hosted(new Scripted(null))).stream(promptOf(testCase));
    List<String> events = new ArrayList<>();
    for (StreamEvent event : stream) {
      events.add(event.getEventType());
    }
    AgentRunResponse response = stream.result();
    stream.close();
    AgentRunResponse ran = (AgentRunResponse) STREAMED.get("base_response");
    ObjectNode out = obj();
    out.set("event_types", Host.MAPPER.valueToTree(events));
    out.put("result_content", response.getContent());
    out.put("result_equals_run", ran != null && java.util.Objects.equals(response.getContent(), ran.getContent())
        && java.util.Objects.equals(response.getToolCallsCount(), ran.getToolCallsCount()));
    return out;
  }

  private static String firstToolName(JsonNode testCase) {
    JsonNode name = testCase.path("agent_definition").path("tools").path(0).get("name");
    return name == null ? null : name.asText();
  }

  private static JsonNode asyncToolBlockingRun(JsonNode testCase) {
    String tool = firstToolName(testCase);
    AtomicInteger blockingCalls = new AtomicInteger();
    AtomicInteger asyncCalls = new AtomicInteger();
    Agent blocking = agentOf(testCase, null, blockingCalls, new ArrayList<>(), hosted(new Scripted(tool)));
    ObjectNode refused = code(() -> blocking.run(promptOf(testCase)));
    Agent asynchronous = agentOf(testCase, null, asyncCalls, new ArrayList<>(), hosted(new Scripted(tool)));
    AgentRunResponse response = asynchronous.runAsync(promptOf(testCase)).join();
    ObjectNode out = obj();
    ObjectNode blockingOut = out.putObject("blocking");
    blockingOut.setAll(refused);
    blockingOut.put("invoked", blockingCalls.get() > 0);
    out.putObject("asynchronous").put("content", response.getContent()).put("invoked", asyncCalls.get() > 0);
    return out;
  }

  /** A plain `Tool` whose function answers with a future. */
  private static JsonNode functionAnswersLater(JsonNode testCase) {
    java.util.function.Function<Scripted, Agent> agent = model -> new Agent().withName("assistant").withModelHandler(model).withTools(List.of(
        new Tool("get_weather", "Current weather for a city.", "city: string", (arguments, cancellation) -> java.util.concurrent.CompletableFuture.supplyAsync(() -> "Sunny in x"))));
    ObjectNode out = obj();
    out.set("blocking", code(() -> agent.apply(new Scripted("get_weather")).run(promptOf(testCase))));
    Scripted model = new Scripted("get_weather");
    AgentRunResponse response = agent.apply(model).runAsync(promptOf(testCase)).join();
    out.putObject("asynchronous").put("content", response.getContent())
        .put("model_saw_result", model.messages.get(model.messages.size() - 1).toString().contains("Sunny in x"));
    return out;
  }

  private static JsonNode agentBorrowsContext(JsonNode testCase) {
    List<Context> held = new ArrayList<>();
    Scripted model = new Scripted(null);
    Agent agent = agentOf(testCase, null, new AtomicInteger(), held, hosted(model));
    Context context = held.get(0);
    agent.run(promptOf(testCase));
    boolean offered = !model.tools.isEmpty() && !model.tools.get(0).isEmpty();
    String system = "";
    if (!model.messages.isEmpty()) {
      for (JsonNode message : model.messages.get(0)) {
        if ("system".equals(message.path("role").asText())) {
          StringBuilder joined = new StringBuilder();
          for (JsonNode part : message.path("content")) {
            if ("text".equals(part.path("type").asText())) {
              joined.append(part.path("text").asText(""));
            }
          }
          system = joined.toString();
          break;
        }
      }
    }
    boolean usable;
    JsonNode value = Host.F.nullNode();
    try {
      ContextEntry entry = context.get("plan");
      usable = true;
      if (entry != null) {
        value = Host.toJson(entry).path("value");
      }
    } catch (IshError error) {
      usable = false;
    }
    ObjectNode out = obj();
    out.put("host_value_visible_to_run", system.contains("plan"));
    out.put("context_tool_names_offered", offered);
    out.put("context_usable_after_run", usable);
    out.set("context_value_after_run", value);
    out.put("context_closed_by_run", !usable);
    context.close(); // the case's own reference is dropped at the end of the call
    return out;
  }

  /** There is no operation that counts the live handles of a kind, so the handle counts are not observable from a host
   * (left null); the rest is observed through the public surface. */
  private static JsonNode agentSkillPaths(JsonNode testCase) {
    writeSkills(testCase);
    Skills skills = new Skills();
    skills.register("host-skill", "---\nname: host-skill\ndescription: host\n---\nbody");
    Scripted first = new Scripted(null);
    Scripted second = new Scripted(null);
    agentOf(testCase, null, new AtomicInteger(), new ArrayList<>(), hosted(first)).run(promptOf(testCase));
    agentOf(testCase, null, new AtomicInteger(), new ArrayList<>(), hosted(second)).run(promptOf(testCase));
    boolean released;
    try {
      skills.list();
      released = false;
    } catch (IshError error) {
      released = true;
    }
    ObjectNode out = obj();
    out.put("second_run_builds_fresh_catalog", !second.tools.isEmpty()
        && second.tools.get(0).containsAll(List.of("activate_skill", "read_skill", "search_skills")));
    out.put("host_skills_object_released_by_run", released);
    skills.close();
    return out;
  }

  private static JsonNode toolSkillCatalog(JsonNode testCase) {
    List<Skills> catalogs = List.of(new Skills(), new Skills());
    for (Skills catalog : catalogs) {
      catalog.register("deploy", "---\nname: deploy\ndescription: d\n---\nbody");
    }
    catalogs.get(1).activate("deploy");
    List<String> names = List.of("shut", "open");
    List<Tool> tools = new ArrayList<>();
    for (int i = 0; i < names.size(); i++) {
      tools.add(new Tool(names.get(i), names.get(i), "city: string", (arguments, cancel) -> "x")
          .withRequiresSkill("deploy").withSkills(catalogs.get(i)));
    }
    Scripted model = new Scripted(null);
    new Agent().withTools(tools).withModelHandler(model).run(promptOf(testCase));
    catalogs.forEach(Skills::close);
    ObjectNode out = obj();
    out.put("shut_offered", model.tools.get(0).contains("shut"));
    out.put("open_offered", model.tools.get(0).contains("open"));
    return out;
  }

  private static JsonNode evalSuiteStore(JsonNode testCase) {
    try (Persistence store = new Persistence(new PersistenceOptions().withMode(WalMode.of("memory")))) {
      List<EvalArtifactCase> cases = List.of(new EvalArtifactCase().withId("only")
          .withObserved(Map.of("content", "one")).withExpected(Map.of("expected_output_contains", "one")));
      EvalSuiteResponse suite = Evaluation.buildSuite(cases, new EvalSuiteRequest().withPersistence(store).withRunId("suite-1"));
      EvalArtifact stored = Evaluation.loadRun("suite-1", new EvalRunGetRequest().withPersistence(store));
      ObjectNode out = obj();
      ArrayNode built = out.putArray("suite_case_ids");
      suite.getCases().forEach(result -> built.add(result.getId()));
      ArrayNode loaded = out.putArray("stored_case_ids");
      stored.getCases().forEach(result -> loaded.add(result.getId()));
      return out;
    }
  }

  private static Sandbox sandboxOf(JsonNode testCase) {
    String root = storage(testCase);
    return root.isEmpty() ? new Sandbox(new SandboxOptions()) : new Sandbox(new SandboxOptions().withRootDir(root));
  }

  /** `facade_required_positional`. ObjectTable.store takes no positional text in the Java SDK (its text and data members are
   * both optional), so the text goes in the options. */
  private static JsonNode facadeRequiredPositional(JsonNode testCase) {
    Sandbox sandbox = sandboxOf(testCase);
    String written = sandbox.writeFile("notes.txt", "hello");
    String read = sandbox.readFile("notes.txt");
    ObjectTable table = new ObjectTable(new ObjectTableOptions());
    String reference = table.store("large tool output");
    SecretMasker masker = new SecretMasker(new SecretMaskerOptions());
    masker.register("sk-live-123");
    Mailbox mailbox = new Mailbox(new MailboxOptions());
    Long sent = mailbox.send("jobs", Map.of("id", 1));
    DataPolicy policy = new DataPolicy(new DataPolicyOptions());
    DataPolicyEngineCheckResponse allowed = policy.check("fetch_page", "send_email");
    ObjectNode out = obj();
    out.put("write_file_ok", written != null);
    out.put("read_file", read);
    out.put("stored_text_round_trips", "large tool output".equals(table.text(reference)));
    out.put("mask_hides_secret", !masker.mask("key is sk-live-123").contains("sk-live-123"));
    out.put("mailbox_send_ok", sent != null);
    out.set("data_policy_check", Host.toJson(allowed));
    // The objects are dropped at the end of the call (Rust's scope end releases each handle).
    sandbox.close();
    table.close();
    masker.close();
    mailbox.close();
    policy.close();
    return out;
  }

  private static String typeName(Object value) {
    if (value == null) {
      return "none";
    }
    if (value instanceof Boolean) {
      return "boolean";
    }
    if (value instanceof String) {
      return "string";
    }
    if (value instanceof Number) {
      return "number";
    }
    if (value instanceof List) {
      return "list";
    }
    return value.getClass().getSimpleName();
  }

  private static JsonNode facadeBareResult(JsonNode testCase) {
    Sandbox sandbox = sandboxOf(testCase);
    sandbox.writeFile("notes.txt", "hello");
    BlobTable blobs = new BlobTable(new BlobTableOptions());
    JsonNode stored = Host.toJson(blobs.store("report body"));
    blobs.close();
    ArrayNode members = Host.F.arrayNode();
    new TreeSet<String>(iterableKeys(stored)).stream().filter(key -> !key.equals("extra")).forEach(members::add);
    ObjectNode out = obj();
    out.put("read_file", typeName(sandbox.readFile("notes.txt")));
    SecretMasker masker = new SecretMasker(new SecretMaskerOptions());
    out.put("mask", typeName(masker.mask("abc")));
    masker.close();
    Mailbox mailbox = new Mailbox(new MailboxOptions());
    out.put("mailbox_pop_empty", typeName(mailbox.pop()));
    mailbox.close();
    out.set("blob_store_members", members);
    sandbox.close();
    return out;
  }

  private static List<String> iterableKeys(JsonNode node) {
    List<String> keys = new ArrayList<>();
    node.fieldNames().forEachRemaining(keys::add);
    return keys;
  }

  /** The operation family (`events.mailbox` or `events.durable_mailbox`) Rust received for `action`, read from Rust's trace. */
  private static String mailboxFamily(Runnable action) {
    int before = traceRows().size();
    action.run();
    List<String[]> rows = traceRows();
    for (String[] row : rows.subList(Math.min(before, rows.size()), rows.size())) {
      if (row[0].startsWith("events.durable_mailbox.")) {
        return "events.durable_mailbox";
      }
      if (row[0].startsWith("events.mailbox.")) {
        return "events.mailbox";
      }
    }
    return null;
  }

  private static JsonNode payloadOf(MailboxMessage message) {
    if (message == null) {
      return Host.F.nullNode();
    }
    String payload = message.getPayload();
    try {
      return payload == null ? Host.F.nullNode() : Host.MAPPER.readTree(payload);
    } catch (IOException error) {
      return Host.F.textNode(payload);
    }
  }

  /** The codes of a store's warnings. */
  private static ArrayNode warningCodes(List<Warning> warnings) {
    ArrayNode codes = Host.MAPPER.createArrayNode();
    if (warnings != null) {
      warnings.forEach(warning -> codes.add(warning.getCode()));
    }
    return codes;
  }

  /** `store_warnings`: the codes warnings() answers on each class that opens a store file, for a file ish made private and
   * for one it could not (a link, whose target ish leaves as it is). */
  private static JsonNode storeWarnings(JsonNode testCase) {
    String folder = storage(testCase);
    ObjectNode out = obj();
    try (Persistence store = new Persistence(new PersistenceOptions().withPath(Path.of(folder, "private.db").toString()))) {
      out.set("persistence_private", warningCodes(store.warnings()));
    }
    try (Persistence store = new Persistence(new PersistenceOptions().withPath(Path.of(folder, "persistence.db").toString()))) {
      store.warnings().forEach(read -> read.withCode("")); // what is read is the caller's own: the next read is whole
      out.set("persistence_read_again", warningCodes(store.warnings()));
      out.set("persistence", warningCodes(store.warnings()));
    }
    try (Mailbox mailbox = new Mailbox(new MailboxOptions().withPath(Path.of(folder, "mailbox.db").toString()))) {
      out.set("mailbox", warningCodes(mailbox.warnings()));
    }
    try (ControlPlaneServer server = new ControlPlaneServer(new ControlPlaneServerOptions().withPort(0L).withWorkspace(folder)
        .withDatabasePath("control.sqlite3").withAdminApiKey("conformance-admin-key-0123456789abcdef"))) {
      out.set("control_plane", warningCodes(server.warnings()));
    }
    return out;
  }

  private static JsonNode mailboxPath(JsonNode testCase) {
    Path directory = Path.of(storage(testCase));
    try {
      Files.createDirectories(directory);
    } catch (IOException error) {
      throw new IllegalStateException(error);
    }
    String path = directory.resolve("mailbox.db").toString();
    Mailbox memory = new Mailbox(new MailboxOptions());
    String withoutPath = mailboxFamily(() -> memory.send("jobs", Map.of("id", 1)));
    memory.close();
    Mailbox memoryAgain = new Mailbox(new MailboxOptions());
    boolean survived = memoryAgain.pop() != null;
    memoryAgain.close();
    Mailbox durable = new Mailbox(new MailboxOptions().withPath(path));
    String withPath = mailboxFamily(() -> durable.send("jobs", Map.of("id", 2)));
    durable.send("jobs", Map.of("id", 3));
    durable.close();
    Mailbox reopened = new Mailbox(new MailboxOptions().withPath(path));
    MailboxMessage first = reopened.pop();
    MailboxMessage second = reopened.pop();
    MailboxMessage third = reopened.pop();
    reopened.close();
    ObjectNode out = obj();
    out.put("memory_survives_close", survived);
    out.set("durable_first_payload", payloadOf(first));
    out.set("durable_second_payload", payloadOf(second));
    out.put("durable_third_is_empty", third == null);
    out.put("operations_without_path", withoutPath);
    out.put("operations_with_path", withPath);
    return out;
  }

  private static JsonNode sideEffectIdempotency(JsonNode testCase) {
    Persistence persistence = new Persistence(new PersistenceOptions().withMode(WalMode.of("memory")));
    SideEffect effect = new SideEffect(persistence);
    AtomicInteger calls = new AtomicInteger();
    BiFunction<ObjectNode, Cancellation, Object> send = (arguments, cancellation) -> {
      calls.incrementAndGet();
      return Map.of("sent", true);
    };
    Object first = effect.execute("intent-1", "step-1", "send_email", SideEffectCapabilityTier.STABLE_IDEMPOTENCY, send);
    Object again = effect.execute("intent-1", "step-1", "send_email", SideEffectCapabilityTier.STABLE_IDEMPOTENCY, send);
    Object nextStep = effect.execute("intent-1", "step-2", "send_email", SideEffectCapabilityTier.STABLE_IDEMPOTENCY, send);
    JsonNode stored = Host.invoke("persistence.intent.get", obj().put("handle", io.github.ishharness.internal.Handled.id(persistence)).put("intent_id", "intent-1"));
    JsonNode intent = stored.has("intent") ? stored.get("intent") : stored;
    persistence.close();
    ObjectNode out = obj();
    out.set("first", Host.MAPPER.valueToTree(first));
    out.set("again", Host.MAPPER.valueToTree(again));
    out.set("next_step", Host.MAPPER.valueToTree(nextStep));
    out.put("function_calls", calls.get());
    out.set("derived_key", intent.isObject() ? intent.path("idempotency_key") : Host.F.nullNode());
    return out;
  }

  private static JsonNode workflowRunGraph(JsonNode testCase) {
    List<String> called = java.util.Collections.synchronizedList(new ArrayList<>());
    java.util.function.Function<String, BiFunction<ObjectNode, Cancellation, Object>> step = name -> (state, cancellation) -> {
      called.add(name);
      return Map.of("city", "Oslo", "days", 3);
    };
    Graph graph = new Graph(new GraphOptions().withEntry("plan"));
    graph.addNode("plan", step.apply("plan"));
    graph.addNode("book", step.apply("book"));
    graph.addEdge("plan", "book");
    graph.addEdge("book", "END");
    Boolean valid = graph.validate().getValid();
    JsonNode response;
    try (Workflow trip = new Workflow("trip-1", new WorkflowOptions())) {
      response = Host.toJson(trip.runGraph(graph, Map.of("city", "Oslo")));
    }
    graph.close();
    ObjectNode unknownNodeError = Host.F.objectNode();
    try {
      Graph unknown = new Graph(new GraphOptions().withEntry("plan"));
      unknown.addNode("plan", step.apply("plan"));
      unknown.addEdge("plan", "missing");
      try {
        unknown.validate();
      } catch (IshError ignored) {
        // Rust's runner ignores the validation outcome and still runs the graph.
      }
      try (Workflow trip = new Workflow("trip-2", new WorkflowOptions()); Graph kept = unknown) {
        trip.runGraph(unknown, Map.of("city", "Oslo"));
      }
    } catch (IshError error) {
      unknownNodeError.put("code", error.getCode());
      unknownNodeError.put("names_node", error.getMessage().contains("missing"));
    }
    boolean parameterIsGraph = Arrays.stream(Workflow.class.getMethods()).filter(method -> method.getName().equals("runGraph"))
        .allMatch(method -> method.getParameterCount() > 0 && method.getParameterTypes()[0] == Graph.class);
    ObjectNode out = obj();
    out.put("valid", valid);
    ArrayNode nodes = out.putArray("nodes_called");
    called.stream().limit(2).forEach(nodes::add);
    out.set("final_state", response.isObject() ? response.path("state") : Host.F.nullNode());
    out.put("run_graph_parameter_is_graph", parameterIsGraph);
    out.put("validate_graph_on_workflow", Arrays.stream(Workflow.class.getMethods()).anyMatch(method -> method.getName().equals("validateGraph")));
    out.put("build_is_public", Arrays.stream(Graph.class.getMethods()).anyMatch(method -> method.getName().equals("build")));
    out.set("unknown_node_error", unknownNodeError);
    return out;
  }

  /** A stream of the definition over a host model that calls the definition's tool and then answers `ok` (so more than one
   * event precedes `done`), and a second one closed after its first event. */
  private static JsonNode streamResultEarly(JsonNode testCase) {
    String tool = firstToolName(testCase);
    AgentStream stream = agentOf(testCase, null, new AtomicInteger(), new ArrayList<>(), hosted(new Scripted(tool))).stream(promptOf(testCase));
    ObjectNode before = code(stream::result);
    stream.next();
    ObjectNode afterFirst = code(stream::result);
    for (StreamEvent ignored : stream) {
      // drain to the end
    }
    AgentRunResponse done = stream.result();
    AgentRunResponse second = stream.result();
    stream.close();
    AgentStream closing = agentOf(testCase, null, new AtomicInteger(), new ArrayList<>(), hosted(new Scripted(tool))).stream(promptOf(testCase));
    closing.next();
    closing.close();
    ObjectNode out = obj();
    out.set("before_first_pull", before);
    out.set("after_first_event", afterFirst);
    out.putObject("after_done").put("content", done.getContent());
    out.put("second_call_equal", Host.toJson(done).equals(Host.toJson(second)));
    out.set("closed_early", code(closing::result));
    return out;
  }

  private static final List<String> HOST_MEMBERS = List.of("cancellation", "engine", "fallback", "status_lookup", "model_handler",
      "async_model_handler", "draft_model_handler", "on_event", "on_lifecycle", "on_tool_stage", "policy_handler", "persistence_hooks");

  private static JsonNode sandboxCallOfAHostTool(JsonNode testCase) {
    String secret = "correct-horse-battery";
    String line = "found " + secret + " " + "word ".repeat(30) + "\n";
    List<String> shown = java.util.Collections.synchronizedList(new ArrayList<>());
    try (Sandbox sandbox = sandboxOf(testCase);
        SecretMasker masker = new SecretMasker(new SecretMaskerOptions().withKnownSecrets(List.of(secret)))) {
      sandbox.writeFile("log.txt", line.repeat(100));
      Tool look = new Tool("look", "Look.", "city: string", (arguments, cancellation) -> {
        shown.add(sandbox.grep("found"));
        return "looked";
      });
      Agent agent = new Agent().withTools(List.of(look)).withModelHandler(new Scripted("look")).withSecretMasker(masker);
      String content = agent.run(promptOf(testCase)).getContent();
      // the answer names the file with all of the output
      String named = Arrays.stream(shown.get(0).split("[\\s\"'`\\[\\](),;]+")).map(word -> word.replaceAll("\\.+$", ""))
          .filter(word -> word.endsWith(".out")).findFirst().orElseThrow();
      String stored = Files.readString(Path.of(named), StandardCharsets.UTF_8);
      String masked = "found " + "*".repeat(secret.length()) + " word";
      ObjectNode out = obj();
      out.put("content", content);
      out.put("secret_stored", stored.contains(secret));
      out.put("masked_lines", stored.split(java.util.regex.Pattern.quote(masked), -1).length - 1);
      return out;
    } catch (IOException error) {
      throw new IllegalStateException(error);
    }
  }

  private static JsonNode optionalFunctionOption(JsonNode testCase) {
    int before = traceRows().size();
    Agent agent = agentOf(testCase, null, new AtomicInteger(), new ArrayList<>(), hosted(new Scripted(null)));
    String without = agent.run(promptOf(testCase)).getContent();
    String uncancelled = agent.run(promptOf(testCase), new AgentRunRequest().withCancellation(new Cancellation())).getContent();
    Cancellation cancelled = new Cancellation();
    cancelled.cancel();
    AgentRunResponse withCancelled = agent.run(promptOf(testCase), new AgentRunRequest().withCancellation(cancelled));
    List<Object> invoked = java.util.Collections.synchronizedList(new ArrayList<>());
    DataPolicy policy = new DataPolicy(new DataPolicyOptions());
    policy.check("fetch_page", "send_email", new DataPolicyEngineCheckRequest().withEngine((request, cancellation) -> {
      invoked.add(request);
      return Map.of("allowed", true);
    }));
    policy.close();
    Set<String> sent = new TreeSet<>();
    List<String[]> rows = traceRows();
    for (String[] row : rows.subList(Math.min(before, rows.size()), rows.size())) {
      if (!List.of("agent.run", "agent.request.compose", "data_policy.engine.check").contains(row[0])) {
        continue;
      }
      JsonNode request;
      try {
        request = Host.MAPPER.readTree(row[1]);
      } catch (IOException error) {
        continue;
      }
      JsonNode members = request != null && request.has("request") ? request.get("request") : request;
      if (members != null && members.isObject()) {
        for (String key : HOST_MEMBERS) {
          if (members.has(key)) {
            sent.add(key);
          }
        }
      }
    }
    ObjectNode out = obj();
    out.putObject("without_options").put("content", without);
    out.putObject("with_uncancelled").put("content", uncancelled);
    out.putObject("with_cancelled").put("stop_reason", withCancelled.getStopReason().value());
    out.put("function_option_invoked", !invoked.isEmpty());
    ArrayNode members = out.putArray("host_members_sent_to_rust");
    sent.forEach(members::add);
    return out;
  }

  private static ObjectNode firstUse(Runnable action) {
    ObjectNode out = obj();
    try {
      action.run();
      out.putNull("code");
      out.putNull("message");
    } catch (IshError error) {
      out.put("code", error.getCode());
      out.put("message", error.getMessage());
    }
    return out;
  }

  private static JsonNode names(String member, ObjectNode error) {
    String message = error.path("message").asText("");
    return Host.F.textNode(message.contains(member) ? member : message);
  }

  private static JsonNode functionLessHostValues(JsonNode testCase) {
    String prompt = promptOf(testCase);
    Scripted model = new Scripted("minify");
    Tool minify = new Tool("minify", "Minify.", "city: string", null).withOperation("schema.minify")
        .withBasePayload(Map.of("schema", Map.of("type", "object", "title", "T")));
    new Agent().withTools(List.of(minify)).withModelHandler(model).run(prompt);
    Tool bare = new Tool("bare", "Bare.", "city: string", null);
    ObjectNode out = obj();
    for (JsonNode message : model.messages.get(1)) {
      if ("tool".equals(message.path("role").asText())) {
        out.set("operation_result", message.get("content"));
      }
    }
    out.set("tool", firstUse(() -> new Agent().withTools(List.of(bare)).withModelHandler(new Scripted(null)).run(prompt)));
    out.set("workflow", firstUse(() -> new Agent().withWorkflows(List.of(bare)).withModelHandler(new Scripted(null)).run(prompt)));
    out.set("subagent", firstUse(() -> new Agent().withSubagents(List.of(new Subagent("helper", "Helps.", null))).withModelHandler(new Scripted(null)).run(prompt)));
    try (McpServer server = new McpServer(new McpServerOptions().withServerName("s").withServerVersion("1"))) {
      out.set("mcp_server", firstUse(() -> server.handle(obj().put("jsonrpc", "2.0").put("id", 1).put("method", "tools/list"), List.of(bare))));
    }
    return out;
  }

  private static JsonNode firstUseError(JsonNode testCase) {
    Path directory = Path.of(storage(testCase));
    Path notADirectory = directory.resolve("not-a-directory");
    try {
      Files.createDirectories(directory);
      Files.writeString(notADirectory, "a regular file", StandardCharsets.UTF_8);
    } catch (IOException error) {
      throw new IllegalStateException(error);
    }
    DocumentIndex[] index = new DocumentIndex[1];
    ObjectNode indexError = firstUse(() -> index[0] = new DocumentIndex("", new DocumentIndexOptions()));
    Sandbox[] sandbox = new Sandbox[1];
    ObjectNode sandboxError = firstUse(() -> sandbox[0] = new Sandbox(new SandboxOptions().withRootDir(notADirectory.toString())));
    Agent agent = new Agent().withModel("openai:gpt-4o").withModelConfig(Map.of("provider", "openai_chat", "name", "gpt-4o"));
    ObjectNode agentError = firstUse(agent::validate);
    ObjectNode out = obj();
    ObjectNode documentIndex = out.putObject("document_index").put("constructed", indexError.get("code").isNull());
    documentIndex.set("code", indexError.get("code"));
    documentIndex.set("message_names", names("source", indexError));
    ObjectNode sandboxOut = out.putObject("sandbox").put("constructed", sandboxError.get("code").isNull());
    sandboxOut.set("code", sandboxError.get("code"));
    sandboxOut.set("message_names", names("root_dir", sandboxError));
    ObjectNode agentOut = out.putObject("agent_validate");
    agentOut.set("code", agentError.get("code"));
    agentOut.set("message_names", names("model_config", agentError));
    return out;
  }

  /** "A filled member is never shown": every case of filled_members.json (the only input; nothing per type here). The sample is decoded as the
   * type through the SDK's codec, then every printed and serialised form Java offers is produced (toString and Jackson's own serialisation,
   * which runs the type's caller-facing encoder); none may hold a sentinel, and no public member of the class may name a filled key. */
  private static JsonNode filledMembers(JsonNode testCase) {
    String path = System.getenv("ISH_CONFORMANCE_FILLED_MEMBERS");
    if (path == null || path.isEmpty()) {
      throw new IllegalStateException("ISH_CONFORMANCE_FILLED_MEMBERS names the filled_members.json data file");
    }
    JsonNode cases;
    try {
      cases = new com.fasterxml.jackson.databind.ObjectMapper().readTree(Files.readString(Path.of(path))).path("cases");
    } catch (IOException error) {
      throw new IllegalStateException(error);
    }
    ArrayNode failures = Host.F.arrayNode();
    for (JsonNode entry : cases) {
      String name = entry.path("type").asText();
      Class<?> type;
      try {
        type = Class.forName("io.github.ishharness.types." + name);
      } catch (ClassNotFoundException error) {
        failures.add(name + " has no Java type");
        continue;
      }
      Object decoded = Dispatch.typed(type, entry.path("sample"));
      Map<String, String> forms = new java.util.LinkedHashMap<>();
      forms.put("toString()", String.valueOf(decoded));
      try {
        forms.put("Jackson serialisation", new com.fasterxml.jackson.databind.ObjectMapper().writeValueAsString(decoded));
      } catch (com.fasterxml.jackson.core.JsonProcessingException error) {
        forms.put("Jackson serialisation", String.valueOf(error.getMessage()));
      }
      List<String> members = new ArrayList<>();
      for (Method method : type.getMethods()) {
        members.add(method.getName());
      }
      for (java.lang.reflect.Field field : type.getFields()) {
        members.add(field.getName());
      }
      for (int index = 0; index < entry.path("filled").size(); index++) {
        String key = entry.path("filled").get(index).asText();
        String sentinel = entry.path("sentinels").get(index).asText();
        for (Map.Entry<String, String> form : forms.entrySet()) {
          if (form.getValue().contains(sentinel)) {
            failures.add(name + "." + key + " is shown in " + form.getKey());
          }
        }
        StringBuilder camel = new StringBuilder();
        for (String part : key.split("_")) {
          camel.append(Character.toUpperCase(part.charAt(0))).append(part.substring(1));
        }
        String lower = camel.substring(0, 1).toLowerCase() + camel.substring(1);
        for (String member : members) {
          if (member.equals(lower) || member.equals("get" + camel) || member.equals("with" + camel) || member.equals(key)) {
            failures.add(name + "." + key + " is shown in public members");
            break;
          }
        }
      }
    }
    return obj().put("cases_run", cases.size()).set("failures", failures);
  }

  private static final Map<String, java.util.function.Function<JsonNode, JsonNode>> KINDS = Map.ofEntries(
      Map.entry("stream_result_early", SimpleApi::streamResultEarly),
      Map.entry("agent_run_forms", SimpleApi::agentRunForms),
      Map.entry("agent_run_options", Coverage020::runOptions),
      Map.entry("agent_run_host_overrides", Coverage020::agentRunHostOverrides),
      Map.entry("fleet_registered_order", Coverage020::fleetRegisteredOrder),
      Map.entry("fleet_drains_to_completed", Coverage020::fleetDrain),
      Map.entry("host_subagent_usage", Coverage021::hostSubagentUsage),
      Map.entry("fleet_job_usage", Coverage021::fleetJobUsage),
      Map.entry("stream_attempts", Coverage021::streamAttempts),
      Map.entry("chunk_refused", Coverage021::chunkRefused),
      Map.entry("pinned_close", Coverage021::pinnedClose),
      Map.entry("sandbox_backend", SandboxCases::backend),
      Map.entry("sandbox_backend_sessions", SandboxCases::backendSessions),
      Map.entry("sandbox_container_options", SandboxCases::containerOptions),
      Map.entry("wasi_module_bytes", Coverage020::wasi),
      Map.entry("agent_stream_definition", SimpleApi::agentStreamDefinition),
      Map.entry("async_tool_blocking_run", SimpleApi::asyncToolBlockingRun),
      Map.entry("function_answers_later", SimpleApi::functionAnswersLater),
      Map.entry("agent_borrows_context", SimpleApi::agentBorrowsContext),
      Map.entry("agent_skill_paths", SimpleApi::agentSkillPaths),
      Map.entry("tool_skill_catalog", SimpleApi::toolSkillCatalog),
      Map.entry("eval_suite_store", SimpleApi::evalSuiteStore),
      Map.entry("facade_required_positional", SimpleApi::facadeRequiredPositional),
      Map.entry("facade_bare_result", SimpleApi::facadeBareResult),
      Map.entry("mailbox_path", SimpleApi::mailboxPath),
      Map.entry("store_warnings", SimpleApi::storeWarnings),
      Map.entry("public_surface", PublicSurface::run),
      Map.entry("public_runs", PublicRuns::run),
      Map.entry("side_effect_idempotency", SimpleApi::sideEffectIdempotency),
      Map.entry("workflow_run_graph", SimpleApi::workflowRunGraph),
      Map.entry("optional_function_option", SimpleApi::optionalFunctionOption),
      Map.entry("sandbox_call_of_a_host_tool", SimpleApi::sandboxCallOfAHostTool),
      Map.entry("function_less_host_values", SimpleApi::functionLessHostValues),
      Map.entry("first_use_error", SimpleApi::firstUseError),
      Map.entry("filled_members", SimpleApi::filledMembers));

  /** no_client runs its scenario as the first calls of the process, before anything else touches the SDK. */
  static void beforeBaseRun(JsonNode testCase) {
    if (!"no_client".equals(testCase.path("kind").asText())) {
      return;
    }
    try {
      noClientResults = noClient(testCase);
    } catch (IshError error) {
      noClientResults = obj().put("error", error.getMessage()).put("code", error.getCode());
    }
  }

  /** `<kind>_results` and the probe's object for a simple-API case kind, null for any other kind. A probe failure is reported
   * as `{"error", "code"}` so the comparison shows it. */
  static Map.Entry<String, JsonNode> kindResults(JsonNode testCase) {
    String kind = testCase.path("kind").asText();
    if (kind.equals("no_client")) {
      return Map.entry("no_client_results", noClientResults == null ? Host.F.nullNode() : noClientResults);
    }
    java.util.function.Function<JsonNode, JsonNode> probe = KINDS.get(kind);
    if (probe == null) {
      return null;
    }
    try {
      return Map.entry(kind + "_results", probe.apply(testCase));
    } catch (IshError error) {
      return Map.entry(kind + "_results", obj().put("error", error.getMessage()).put("code", error.getCode()));
    }
  }
}

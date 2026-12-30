package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.Agent;
import io.github.ishharness.AgentRunResponse;
import io.github.ishharness.Fleet;
import io.github.ishharness.FleetOptions;
import io.github.ishharness.Persistence;
import io.github.ishharness.PersistenceOptions;
import io.github.ishharness.Sandbox;
import io.github.ishharness.SandboxOptions;
import io.github.ishharness.Subagent;
import io.github.ishharness.Tool;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.*;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;

final class Coverage020 {
  private static Agent make(Persistence persistence, List<String> seen, List<String> calls) {
    return new Agent().withName("assistant").withPersistence(persistence)
        .withTools(List.of(new Tool("echo", "Execute an approved action.", "value: string", (args, cancel) -> {
          String value = args.path("value").asText();
          calls.add(value);
          return value;
        }).withRequiresApproval(true)))
        .withModelHandler((request, chunks) -> {
          if (seen.isEmpty()) {
            for (ChatMessage m : request.getMessages()) {
              if (!"system".equals(m.getRole())) seen.add(m.getRole() + ":" + (m.getContent() == null ? "" : m.getContent().stream().filter(p -> p instanceof TextPart).map(p -> ((TextPart) p).getText()).collect(java.util.stream.Collectors.joining())));
            }
          }
          if (request.getMessages().stream().anyMatch(m -> "tool".equals(m.getRole())))
            return new ModelResponse().withContent("done");
          return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call-1").withName("echo")
              .withArguments(com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode().put("value", "approved"))));
        });
  }

  static JsonNode runOptions(JsonNode tc) {
    try { return runOptionsWithFiles(tc); } catch (java.io.IOException e) { throw new java.io.UncheckedIOException(e); }
  }

  private static JsonNode runOptionsWithFiles(JsonNode tc) throws java.io.IOException {
    Path dir = Files.createTempDirectory("ish-run-options-");
    List<String> seen = new ArrayList<>(), calls = new ArrayList<>();
    try (Persistence first = new Persistence(new PersistenceOptions().withPath(dir.resolve("first.db").toString()));
         Persistence second = new Persistence(new PersistenceOptions().withPath(dir.resolve("second.db").toString()))) {
      AgentRunRequest options = Host.typed(AgentRunRequest.class, tc.path("run_options")).withResumeCheckpoint((Boolean)null);
      AgentRunResponse result = make(first, seen, calls).run(tc.path("user_prompt").asText(), options);
      boolean rejected = false;
      try {
        make(second, new ArrayList<>(), new ArrayList<>()).run(tc.path("user_prompt").asText(),
            Host.typed(AgentRunRequest.class, tc.path("run_options")).withResumeCheckpoint(true));
      } catch (IshError e) {
        rejected = e.getMessage().contains("has no checkpoint to resume");
      }
      return Host.toJson(Map.of("content", result.getContent(), "tool_calls", calls.size(), "tool_arguments", calls,
          "provider_messages", seen, "trace_id", result.getTraceId(), "resume_without_checkpoint_rejected", rejected));
    } finally {
      try (var files = Files.list(dir)) {
        for (Path file : files.toList()) Files.deleteIfExists(file);
      }
      Files.deleteIfExists(dir);
    }
  }

  private static Fleet fleet() {
    return new Fleet(List.of(new Subagent("researcher", "Researches a topic.",
        (args, cancel) -> "Notes on " + args.path("prompt").asText())), new FleetOptions());
  }

  private static Map<String,Object> form(AsyncFleetDrainResponse d, List<AsyncJob> jobs) {
    return Map.of("idle", d.getIdle(), "running", d.getRunning(), "statuses", jobs.stream().map(AsyncJob::getStatus).toList(),
        "results", jobs.stream().map(AsyncJob::getResult).toList());
  }

  static JsonNode fleetDrain(JsonNode tc) {
    String prompt = tc.path("user_prompt").asText();
    try (Fleet blocking = fleet(); Fleet asynchronous = fleet()) {
      blocking.launch("researcher", prompt);
      var b = form(blocking.drain(), blocking.list());
      asynchronous.launchAsync("researcher", prompt).join();
      var d = asynchronous.drainAsync().join();
      var a = form(d, asynchronous.listAsync().join());
      return Host.toJson(Map.of("blocking", b, "asynchronous", a));
    }
  }

  /** A run that gives only some host members is served exactly the members Rust chose, member by member: the run's own where it gave one, the agent's for every other member. */
  static JsonNode agentRunHostMembersMerge(JsonNode tc) {
    List<List<String>> offered = new ArrayList<>();
    List<String> called = new ArrayList<>();
    int[] events = {0, 0};
    java.util.function.Function<String, Tool> toolNamed = name ->
        new Tool(name, "The " + name + " tool.", "value: string", (args, cancel) -> {
          called.add(name);
          return name;
        });
    Agent agent = new Agent().withName("assistant").withTools(List.of(toolNamed.apply("agent_tool"))).withOnEvent(event -> events[0]++)
        .withModelHandler((request, chunks) -> {
          List<String> names = new ArrayList<>();
          for (Object item : request.getTools()) {
            JsonNode json = Host.toJson(item);
            JsonNode function = json.path("function");
            names.add((function.isMissingNode() ? json.path("name") : function.path("name")).asText());
          }
          offered.add(names);
          if (request.getMessages().stream().anyMatch(m -> "tool".equals(m.getRole())) || names.isEmpty())
            return new ModelResponse().withContent("done");
          return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call-1").withName(names.get(0))
              .withArguments(com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode().put("value", "x"))));
        });
    String prompt = tc.path("user_prompt").asText();
    java.util.function.Function<AgentRunResponse, Map<String, Object>> observed = response -> {
      Map<String, Object> seen = new java.util.LinkedHashMap<>();
      seen.put("content", response.getContent());
      seen.put("tools_offered", new ArrayList<>(offered));
      seen.put("tools_called", new ArrayList<>(called));
      seen.put("agent_events_seen", events[0] > 0);
      seen.put("run_events_seen", events[1] > 0);
      offered.clear();
      called.clear();
      events[0] = 0;
      events[1] = 0;
      return seen;
    };
    Map<String, Object> toolsOnly = observed.apply(agent.run(prompt, new AgentRunRequest().withTools(List.of(toolNamed.apply("run_tool")))));
    Map<String, Object> eventsOnly = observed.apply(agent.run(prompt, new AgentRunRequest().withOnEvent(event -> events[1]++)));
    return Host.toJson(Map.of("tools_only", toolsOnly, "events_only", eventsOnly));
  }

  /** A host member (`tools`) given to one run replaces the agent's for that run only; the next run is the agent's again. */
  static JsonNode agentRunHostOverrides(JsonNode tc) {
    if ("members_merge".equals(tc.path("scenario").asText())) return agentRunHostMembersMerge(tc);
    List<List<String>> offered = new ArrayList<>();
    List<String> called = new ArrayList<>();
    java.util.function.Function<String, Tool> toolNamed = name ->
        new Tool(name, "The " + name + " tool.", "value: string", (args, cancel) -> {
          called.add(name);
          return name;
        });
    Agent agent = new Agent().withName("assistant").withTools(List.of(toolNamed.apply("agent_tool")))
        .withModelHandler((request, chunks) -> {
          List<String> names = new ArrayList<>();
          for (Object item : request.getTools()) {
            JsonNode json = Host.toJson(item);
            JsonNode function = json.path("function");
            names.add((function.isMissingNode() ? json.path("name") : function.path("name")).asText());
          }
          offered.add(names);
          if (request.getMessages().stream().anyMatch(m -> "tool".equals(m.getRole())) || names.isEmpty())
            return new ModelResponse().withContent("done");
          return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call-1").withName(names.get(0))
              .withArguments(com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode().put("value", "x"))));
        });
    String prompt = tc.path("user_prompt").asText();
    AgentRunResponse over = agent.run(prompt, new AgentRunRequest().withTools(List.of(toolNamed.apply("run_tool"))));
    List<List<String>> overOffered = new ArrayList<>(offered);
    List<String> overCalled = new ArrayList<>(called);
    offered.clear();
    called.clear();
    AgentRunResponse plain = agent.run(prompt);
    return Host.toJson(Map.of("content", over.getContent(), "tools_offered", overOffered, "tools_called", overCalled,
        "next_run", Map.of("content", plain.getContent(), "tools_offered", offered, "tools_called", called)));
  }

  /** A Fleet registers its subagents in the caller's order: the names Rust keeps, read after one more is registered. */
  static JsonNode fleetRegisteredOrder(JsonNode tc) {
    List<Subagent> subagents = new ArrayList<>();
    for (String name : List.of("zeta", "alpha", "mid")) subagents.add(new Subagent(name, "The " + name + " subagent.", (args, cancel) -> "done"));
    try (Fleet fleet = new Fleet(subagents, new FleetOptions().withDbPath("").withSqliteSynchronous(""))) {
      JsonNode registered = Host.invoke("async_fleet.register_subagent",
          com.fasterxml.jackson.databind.node.JsonNodeFactory.instance.objectNode().put("handle", io.github.ishharness.internal.Handled.id(fleet)).put("name", "extra"));
      return Host.toJson(Map.of("subagents", registered.path("subagents"), "registered", registered.path("registered")));
    }
  }

  static JsonNode wasi(JsonNode tc) {
    try (Sandbox sandbox = new Sandbox(new SandboxOptions())) {
      var profile = Map.of("required_isolation", "runtime", "limits",
          Map.of("wall_time_ms", 1000, "memory_bytes", 131072, "output_bytes", 64));
      var r = sandbox.runWasiModule(HexFormat.of().parseHex(tc.path("module_hex").asText()),
          new SandboxWasmExecuteRequest().withProfile(profile).withFuelLimit(100000));
      return Host.toJson(Map.of("exit_code", r.getExitCode(), "timed_out", r.getTimedOut(),
          "output_truncated", r.getOutputTruncated(), "stdout_hex", HexFormat.of().formatHex(r.getStdout()),
          "stderr_hex", HexFormat.of().formatHex(r.getStderr())));
    }
  }
}

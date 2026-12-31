package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.Map;
import java.util.TreeSet;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.function.Function;

/** The case kind `public_runs`: each entry of the case's `runs` through the SDK's public classes, in a workspace of its own. */
final class PublicRuns {
  private PublicRuns() {}

  static JsonNode run(JsonNode testCase) {
    ObjectNode results = Host.F.objectNode();
    for (JsonNode entry : testCase.path("runs")) {
      String key = entry.path("key").asText();
      try {
        results.set(key, runOne(entry, Path.of(System.getenv("ISH_CONFORMANCE_STORAGE_DIR"), key)));
      } catch (IOException error) {
        throw new UncheckedIOException(error);
      }
    }
    return results;
  }

  /** `$workspace`, `$mock` and `$mcp_server` (the command line of the fixture server) in every string of the value. */
  private static JsonNode substitute(JsonNode value, Path root) {
    if (value.isTextual()) {
      return Host.F.textNode(value.asText().replace("$workspace", root.toString()).replace("$mock", System.getenv("ISH_CONFORMANCE_MOCK_URL"))
          .replace("$mcp_server", System.getenv("ISH_CONFORMANCE_MCP_SERVER_LINE")));
    }
    if (value.isArray()) {
      ArrayNode out = Host.F.arrayNode();
      value.forEach(item -> out.add(substitute(item, root)));
      return out;
    }
    if (value.isObject()) {
      ObjectNode out = Host.F.objectNode();
      value.fields().forEachRemaining(member -> out.set(member.getKey(), substitute(member.getValue(), root)));
      return out;
    }
    return value;
  }

  /** `path` is dotted; a step into a list is an index, `*` is the whole answer. A missing member is null. */
  private static JsonNode member(JsonNode value, String path) {
    if (path.equals("*")) {
      return value;
    }
    JsonNode found = value;
    for (String step : path.split("\\.")) {
      found = found.isArray() ? found.path(Integer.parseInt(step)) : found.path(step);
    }
    return found.isMissingNode() ? Host.F.nullNode() : found;
  }

  /** The answers of a tool with `answers`: the argument of that name. `after` maps such an argument to the one whose call has to end
   *  first, so the calls end only when they run together, in the order it gives. */
  private static Function<JsonNode, String> answering(String argument, JsonNode after) {
    ConcurrentHashMap<String, CountDownLatch> ended = new ConcurrentHashMap<>();
    return arguments -> {
      String name = arguments.path(argument).asText();
      boolean together = true;
      if (after.has(name)) {
        try {
          together = ended.computeIfAbsent(after.get(name).asText(), other -> new CountDownLatch(1)).await(30, TimeUnit.SECONDS);
        } catch (InterruptedException interrupted) {
          Thread.currentThread().interrupt();
          together = false;
        }
      }
      ended.computeIfAbsent(name, other -> new CountDownLatch(1)).countDown();
      return together ? name : name + " ran alone";
    };
  }

  private static Tool toolOf(JsonNode entry) {
    String result = entry.path("result").asText();
    Function<JsonNode, String> answers = entry.has("answers") ? answering(entry.get("answers").asText(), entry.path("after")) : arguments -> result;
    Tool tool = new Tool(entry.path("name").asText(), entry.path("description").asText(), entry.path("parameters").asText(),
        (arguments, cancellation) -> answers.apply(Host.toJson(arguments)));
    if (entry.has("max_result_chars")) {
      tool = tool.withMaxResultChars(entry.get("max_result_chars").asLong());
    }
    if (entry.has("mutates")) {
      tool = tool.withMutates(entry.get("mutates").asBoolean());
    }
    return entry.has("read_only") ? tool.withReadOnly(entry.get("read_only").asBoolean()) : tool;
  }

  private static Sandbox sandboxOf(JsonNode members) {
    SandboxOptions options = new SandboxOptions();
    for (Map.Entry<String, JsonNode> member : members.properties()) {
      options = switch (member.getKey()) {
        case "root_dir" -> options.withRootDir(member.getValue().asText());
        case "read_only" -> options.withReadOnly(member.getValue().asBoolean());
        case "isolated" -> options.withIsolated(member.getValue().asBoolean());
        default -> throw new IllegalStateException("the runner does not build the sandbox member " + member.getKey());
      };
    }
    return new Sandbox(options);
  }

  /** The MCP clients of the agent's `mcp_clients`, each started from its command line. */
  private static List<McpClient> clientsOf(JsonNode members) {
    List<McpClient> clients = new ArrayList<>();
    for (JsonNode client : members.path("mcp_clients")) {
      if (client.size() != 1 || !client.has("command")) {
        throw new IllegalStateException("the runner builds an MCP client from its command only");
      }
      clients.add(new McpClient(new McpClientOptions().withCommand(client.get("command").asText())));
    }
    return clients;
  }

  private static Agent agentOf(JsonNode members, Sandbox sandbox, List<McpClient> clients) {
    Agent agent = sandbox == null ? new Agent() : new Agent().withSandbox(sandbox);
    for (Map.Entry<String, JsonNode> member : members.properties()) {
      if (member.getKey().equals("tools")) {
        List<Tool> tools = new ArrayList<>();
        member.getValue().forEach(tool -> tools.add(toolOf(tool)));
        agent = agent.withTools(tools);
      } else if (member.getKey().equals("subagent_definitions")) {
        List<SubagentDefinition> definitions = new ArrayList<>();
        member.getValue().forEach(item -> definitions.add(Host.typed(SubagentDefinition.class, item)));
        agent = agent.withSubagentDefinitions(definitions);
      } else if (member.getKey().equals("mcp_clients")) {
        agent = agent.withMcpClients(clients);
      } else {
        agent = SimpleApi.member(agent, member.getKey(), member.getValue());
      }
    }
    return agent;
  }

  private static JsonNode runOne(JsonNode entry, Path root) throws IOException {
    Files.createDirectories(root);
    for (Map.Entry<String, JsonNode> file : entry.path("files").properties()) {
      Files.writeString(root.resolve(file.getKey()), file.getValue().asText());
    }
    for (Map.Entry<String, JsonNode> file : entry.path("binary_files").properties()) {
      Files.write(root.resolve(file.getKey()), Base64.getDecoder().decode(file.getValue().asText()));
    }
    ObjectNode found = Host.F.objectNode();
    try (Sandbox sandbox = entry.has("sandbox") ? sandboxOf(substitute(entry.get("sandbox"), root)) : null) {
      JsonNode members = substitute(entry.path("agent"), root);
      List<McpClient> clients = clientsOf(members);
      try {
        JsonNode answer = answer(entry, agentOf(members, sandbox, clients), members, root);
        entry.path("fields").forEach(path -> found.set(path.asText(), member(answer, path.asText())));
      } finally {
        clients.forEach(McpClient::close);
      }
    } catch (IshError error) {
      JsonNode details = Host.detailsNode(error);
      found.removeAll();
      found.put("code", error.getCode());
      entry.path("error_fields").forEach(path -> found.set(path.asText(), member(details, path.asText())));
    }
    if (entry.has("file")) {
      Path file = root.resolve(entry.get("file").asText());
      found.put("file", Files.exists(file) ? Files.readString(file) : null);
    }
    return found;
  }

  /** A session of the agent with these prompts, and its trajectory, written to the path too. The steps are compared without their times;
   *  `timed` tells that every step had one. */
  private static JsonNode sessionTrajectory(Agent agent, JsonNode prompts, Path path) throws IOException {
    ObjectNode out = Host.F.objectNode();
    try (AgentSession session = agent.startSession()) {
      ArrayNode contents = out.putArray("contents");
      ArrayNode kinds = out.putArray("kinds");
      ArrayNode typed = out.putArray("typed");
      for (JsonNode prompt : prompts) {
        try (AgentStream stream = session.prompt(prompt.asText())) {
          for (StreamEvent event : stream) {
            String kind = event.getEventType();
            JsonNode payload = Host.toJson(event.getData());
            if (kind.equals("subagent")) typed.add(Host.toJson(Host.typed(SubagentEnded.class, payload)));
            if (kind.equals("compaction")) {
              typed.add(Host.F.objectNode().put("archive_id", Host.typed(CompactionEnded.class, payload).getArchiveId()));
            }
            if (kinds.isEmpty() || !kinds.get(kinds.size() - 1).asText().equals(kind)) kinds.add(kind);
          }
          contents.add(stream.result().getContent());
        }
      }
      // read from text, like the file: Jackson tells an int node from a long node by how the value was made
      JsonNode trajectory = Host.MAPPER.readTree(Host.MAPPER.writeValueAsString(
          Host.toJson(session.trajectory(new SessionTrajectoryRequest().withPath(path.toString())))));
      out.put("written", Host.MAPPER.readTree(Files.readString(path)).equals(trajectory));
      out.put("same_session", trajectory.path("session_id").asText().equals(session.id()));
      boolean timed = true;
      for (JsonNode step : trajectory.path("steps")) {
        timed &= step.path("timestamp").isTextual();
        ((ObjectNode) step).remove("timestamp");
      }
      out.put("timed", timed);
      // the session's id is its own in every run
      out.set("trajectory", Host.MAPPER.readTree(
          Host.MAPPER.writeValueAsString(trajectory).replace(trajectory.path("session_id").asText(), "$session")));
    }
    return out;
  }

  private static JsonNode answer(JsonNode entry, Agent agent, JsonNode members, Path root) throws IOException {
    String prompt = entry.path("prompt").asText();
    AgentRunRequest options = Host.typed(AgentRunRequest.class, entry.has("options") ? entry.get("options") : Host.F.objectNode());
    String call = entry.path("call").asText("run");
    switch (call) {
      case "run":
        return Host.toJson(agent.run(prompt, options));
      case "configuration":
        return Host.toJson(agent.configuration());
      case "stream": {
        List<String> types = new ArrayList<>();
        entry.path("events").forEach(type -> types.add(type.asText()));
        ArrayNode kept = Host.F.arrayNode();
        try (AgentStream stream = agent.stream(prompt, options)) {
          for (StreamEvent event : stream) {
            if (types.contains(event.getEventType())) {
              TreeSet<String> keys = new TreeSet<>();
              Host.toJson(event.getData()).fieldNames().forEachRemaining(keys::add);
              kept.add(Host.F.objectNode().put("event_type", event.getEventType()).set("data_keys", Host.toJson(List.copyOf(keys))));
            }
          }
          ObjectNode out = Host.F.objectNode();
          out.set("events", kept);
          out.set("result", Host.toJson(stream.result()));
          return out;
        }
      }
      case "trajectory": {
        Path path = root.resolve("trajectory.json");
        JsonNode trajectory = Host.toJson(Trace.trajectory(agent.run(prompt, options),
            new TraceTrajectoryRequest().withModel(members.path("model_config").path("name").asText()).withPath(path.toString())));
        // both read from text: Jackson tells an int node from a long node by how the value was made
        boolean written = Host.MAPPER.readTree(Files.readString(path)).equals(Host.MAPPER.readTree(Host.MAPPER.writeValueAsString(trajectory)));
        ObjectNode out = Host.F.objectNode();
        out.set("trajectory", trajectory);
        return out.put("written", written);
      }
      case "run_async":
        // The functions of a blocking run are called one at a time, those of this one together.
        return Host.toJson(agent.runAsync(prompt, options).join());
      case "session_trajectory":
        return sessionTrajectory(agent, entry.path("prompts"), root.resolve("out").resolve("trajectory.json"));
      default:
        throw new IllegalStateException("unknown call " + call);
    }
  }
}

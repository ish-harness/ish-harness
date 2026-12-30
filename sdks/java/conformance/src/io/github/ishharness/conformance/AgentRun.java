package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import io.github.ishharness.types.*;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.function.BiFunction;

/** The agent a runner request goes through (host/Host.rs `agent_of`, `agent_request`): the handlers become the agent's host values
 * and builder methods, what the JSON request holds stays the per-run request, and the run is `Agent.run` / `runAsync` / `stream`. */
final class AgentRun {
  private AgentRun() {}

  private static final List<String> VALUES = List.of("tools", "workflows", "subagents", "user_prompt", "blob_table_handle",
      "object_table_handle", "persistence_handle", "data_policy_handle", "secret_masker_handle", "skill_catalog_handle", "context_handle",
      "memory_handle", "sandbox_handle", "plan_handle", "event_bus_handle", "mcp_client_handles");

  private static String text(JsonNode node, String key) {
    return node.hasNonNull(key) ? node.get(key).asText() : null;
  }

  /** A handle is text: the typed request cannot hold anything else. */
  private static String handle(JsonNode node, String key) {
    if (node.hasNonNull(key) && !node.get(key).isTextual()) {
      throw new Host.InvokeError(key + " is not text", "decode_failed", null, null);
    }
    return text(node, key);
  }

  private static Boolean flag(JsonNode node, String key) {
    return node.hasNonNull(key) ? node.get(key).asBoolean() : null;
  }

  private static List<String> strings(JsonNode node, String key) {
    if (!node.hasNonNull(key)) {
      return null;
    }
    List<String> out = new ArrayList<>();
    node.get(key).forEach(item -> out.add(item.asText()));
    return out;
  }

  private static JsonNode member(JsonNode node, String key) {
    return node.hasNonNull(key) ? node.get(key) : null;
  }

  private static BiFunction<ObjectNode, Cancellation, Object> function(String name, Raw.Handler handler) {
    if (handler == null) {
      return null;
    }
    return (arguments, cancel) -> {
      try {
        Object value = handler.invoke(name, arguments, cancel, 0);
        return value instanceof CompletableFuture<?> future ? future.get() : value;
      } catch (RuntimeException error) {
        throw error;
      } catch (Exception error) {
        throw new RuntimeException(error);
      }
    };
  }

  private static BiFunction<ObjectNode, Cancellation, CompletableFuture<Object>> asyncFunction(String name, Raw.Handler handler) {
    return (arguments, cancel) -> {
      try {
        Object value = handler.invoke(name, arguments, cancel, 0);
        return value instanceof CompletableFuture<?> future ? future.thenApply(item -> (Object) item) : CompletableFuture.completedFuture(value);
      } catch (Exception error) {
        return CompletableFuture.failedFuture(error);
      }
    };
  }

  /** The tool of a descriptor, served by `handler` (none: a tool Rust runs itself). */
  static Tool tool(String name, JsonNode descriptor, Raw.Handler handler) {
    JsonNode d = descriptor == null || descriptor.isNull() ? Host.F.objectNode() : descriptor;
    String description = d.hasNonNull("description") ? d.get("description").asText() : "";
    String parameters = d.hasNonNull("parameters") && d.get("parameters").isTextual() ? d.get("parameters").asText() : "";
    Tool built = handler != null && handler.asynchronous
        ? new AsyncTool(name, description, parameters, asyncFunction(name, handler))
        : new Tool(name, description, parameters, function(name, handler));
    if (d.hasNonNull("operation")) built.withOperation(d.get("operation").asText());
    if (d.hasNonNull("schema")) built.withSchema(d.get("schema"));
    else if (d.hasNonNull("parameters") && !d.get("parameters").isTextual()) built.withSchema(d.get("parameters"));
    if (d.hasNonNull("base_payload")) built.withBasePayload(d.get("base_payload"));
    if (d.hasNonNull("arguments_field")) built.withArgumentsField(d.get("arguments_field").asText());
    if (flag(d, "requires_approval") != null) built.withRequiresApproval(flag(d, "requires_approval"));
    if (d.hasNonNull("secret_inputs")) built.withSecretInputs(strings(d, "secret_inputs"));
    if (flag(d, "raw_handles") != null) built.withRawHandles(flag(d, "raw_handles"));
    if (flag(d, "exposed_to_model") != null) built.withExposedToModel(flag(d, "exposed_to_model"));
    if (flag(d, "read_only") != null) built.withReadOnly(flag(d, "read_only"));
    if (flag(d, "return_direct") != null) built.withReturnDirect(flag(d, "return_direct"));
    if (flag(d, "parallel_safe") != null) built.withParallelSafe(flag(d, "parallel_safe"));
    if (flag(d, "mutates") != null) built.withMutates(flag(d, "mutates"));
    if (flag(d, "staged") != null) built.withStaged(flag(d, "staged"));
    if (flag(d, "unfoldable") != null) built.withUnfoldable(flag(d, "unfoldable"));
    if (d.hasNonNull("unfold_strategy")) built.withUnfoldStrategy(d.get("unfold_strategy").asText());
    if (d.hasNonNull("requires_skill")) built.withRequiresSkill(d.get("requires_skill").asText());
    if (d.hasNonNull("skill_catalog_handle")) built.withSkills(Attach.skills(d.get("skill_catalog_handle").asText()));
    if (d.hasNonNull("result_text_field")) built.withResultTextField(d.get("result_text_field").asText());
    if (d.hasNonNull("entity_type")) built.withEntityType(d.get("entity_type").asText());
    if (d.hasNonNull("output_schema")) built.withOutputSchema(d.get("output_schema"));
    if (d.hasNonNull("input_schema")) built.withInputSchema(d.get("input_schema"));
    return built;
  }

  private static Subagent subagent(String name, JsonNode descriptor, Raw.Handler handler) {
    JsonNode d = descriptor == null || descriptor.isNull() ? Host.F.objectNode() : descriptor;
    String description = d.hasNonNull("description") ? d.get("description").asText() : "";
    Subagent built = handler.asynchronous
        ? new AsyncSubagent(name, description, asyncFunction(name, handler))
        : new Subagent(name, description, function(name, handler));
    if (flag(d, "return_direct") != null) built.withReturnDirect(flag(d, "return_direct"));
    if (flag(d, "requires_approval") != null) built.withRequiresApproval(flag(d, "requires_approval"));
    return built;
  }

  private static String nameOf(JsonNode descriptor) {
    return descriptor != null && descriptor.hasNonNull("name") ? descriptor.get("name").asText() : "";
  }

  /** The per-run request of a JSON request: its members typed, the objects and values it holds set through the builder methods. */
  static AgentRunRequest options(JsonNode request) {
    request = Host.definition(request);
    ObjectNode plain = request.deepCopy();
    VALUES.forEach(plain::remove);
    AgentRunRequest built = Host.build(AgentRunRequest.class, plain);
    Host.Comparison found = new Host.Comparison("agent.run", false);
    found.whole("AgentRunRequest", plain, Host.toJson(built), "");
    found.done();
    List<Tool> tools = new ArrayList<>();
    for (JsonNode descriptor : request.path("tools")) {
      tools.add(tool(nameOf(descriptor), descriptor, null));
    }
    if (!tools.isEmpty()) built.withTools(tools);
    List<Tool> workflows = new ArrayList<>();
    for (JsonNode descriptor : request.path("workflows")) {
      workflows.add(tool(nameOf(descriptor), descriptor, null));
    }
    if (!workflows.isEmpty()) built.withWorkflows(workflows);
    List<SubagentDefinition> definitions = new ArrayList<>();
    for (JsonNode definition : request.path("subagents")) {
      definitions.add(Host.typed(SubagentDefinition.class, definition));
    }
    if (!definitions.isEmpty()) built.withSubagentDefinitions(definitions);
    String h;
    if ((h = handle(request, "blob_table_handle")) != null) built.withBlobTable(Attach.blobTable(h));
    if ((h = handle(request, "object_table_handle")) != null) built.withObjectTable(Attach.objectTable(h));
    if ((h = handle(request, "persistence_handle")) != null) built.withPersistence(Attach.persistence(h));
    if ((h = handle(request, "data_policy_handle")) != null) built.withDataPolicy(Attach.dataPolicy(h));
    if ((h = handle(request, "secret_masker_handle")) != null) built.withSecretMasker(Attach.secretMasker(h));
    if ((h = handle(request, "skill_catalog_handle")) != null) built.withSkills(Attach.skills(h));
    if ((h = handle(request, "context_handle")) != null) built.withContext(Attach.context(h));
    if ((h = handle(request, "memory_handle")) != null) built.withMemory(Attach.memory(h));
    if ((h = handle(request, "sandbox_handle")) != null) built.withSandbox(Attach.sandbox(h));
    if ((h = handle(request, "plan_handle")) != null) built.withPlan(Attach.plan(h));
    if ((h = handle(request, "event_bus_handle")) != null) built.withEventBus(Attach.eventBus(h));
    if (request.hasNonNull("mcp_client_handles")) {
      List<McpClient> clients = new ArrayList<>();
      request.get("mcp_client_handles").forEach(item -> clients.add(Attach.mcpClient(item.asText())));
      built.withMcpClients(clients);
    }
    return built;
  }

  /** The agent of the handlers: their tools, workflows and subagents join the request, the others are the agent's own. */
  static Agent agent(AgentRunRequest options, AgentHandlers handlers) {
    Agent agent = new Agent();
    if (!handlers.tools.isEmpty()) {
      List<Tool> tools = new ArrayList<>(options.getTools() == null ? List.of() : options.getTools());
      handlers.tools.forEach(host -> tools.add(tool(nameOf(host.descriptor), host.descriptor, host.handler)));
      options.withTools(tools);
    }
    if (!handlers.workflows.isEmpty()) {
      List<Tool> workflows = new ArrayList<>(options.getWorkflows() == null ? List.of() : options.getWorkflows());
      handlers.workflows.forEach(host -> workflows.add(tool(nameOf(host.descriptor), host.descriptor, host.handler)));
      options.withWorkflows(workflows);
    }
    if (!handlers.hostSubagents.isEmpty()) {
      List<Subagent> subagents = new ArrayList<>(options.getSubagents() == null ? List.of() : options.getSubagents());
      handlers.hostSubagents.forEach(host -> subagents.add(subagent(nameOf(host.descriptor), host.descriptor, host.handler)));
      options.withSubagents(subagents);
    }
    if (!handlers.hostPersistence.isEmpty()) {
      Map<String, BiFunction<ObjectNode, Cancellation, Object>> hooks = new LinkedHashMap<>();
      handlers.hostPersistence.forEach((hook, handler) -> hooks.put(hook, function(hook, handler)));
      agent.withPersistenceHooks(hooks);
    }
    if (handlers.stream != null) {
      StreamHandler stream = handlers.stream;
      agent.withOnEvent(event -> {
        try {
          stream.call(event);
        } catch (RuntimeException error) {
          throw error;
        } catch (Exception error) {
          throw new RuntimeException(error);
        }
      });
    }
    if (handlers.lifecycle != null) {
      LifecycleHandler lifecycle = handlers.lifecycle;
      agent.withOnLifecycle(request -> {
        try {
          return lifecycle.call(request);
        } catch (RuntimeException error) {
          throw error;
        } catch (Exception error) {
          throw new RuntimeException(error);
        }
      });
    }
    if (handlers.model != null) {
      ModelHandler model = handlers.model;
      agent.withModelHandler((request, chunks) -> {
        try {
          return model.call(request, chunks);
        } catch (RuntimeException error) {
          throw error;
        } catch (Exception error) {
          throw new RuntimeException(error);
        }
      });
    }
    if (handlers.draftModel != null) {
      ModelHandler draft = handlers.draftModel;
      agent.withDraftModelHandler((request, chunks) -> {
        try {
          return draft.call(request, chunks);
        } catch (RuntimeException error) {
          throw error;
        } catch (Exception error) {
          throw new RuntimeException(error);
        }
      });
    }
    if (handlers.policyDecision != null) {
      PolicyDecisionHandler policy = handlers.policyDecision;
      agent.withPolicyHandler(request -> {
        try {
          return policy.call(Host.MAPPER.valueToTree(request));
        } catch (RuntimeException error) {
          throw error;
        } catch (Exception error) {
          throw new RuntimeException(error);
        }
      });
    }
    if (handlers.toolStages != null) {
      agent.withOnToolStage(function("tool_stage", handlers.toolStages));
    }
    return agent;
  }

  /** Whether the public Agent class serves the run: the SDK's compose reports a host model's configuration and every function-less
   * tool as a host callable, so a run with a host model beside a model configuration, or with an operation tool, goes through the
   * raw entry points (still layered by Rust as the class does). */
  static boolean supported(JsonNode request, AgentHandlers handlers) {
    JsonNode given = Host.definition(request);
    boolean hostModel = handlers.model != null || handlers.draftModel != null;
    if (hostModel && given.hasNonNull("model_config")) {
      return false;
    }
    // A descriptor left in the request has no host function: the SDK's compose reports every function-less tool as a host callable.
    if (given.path("tools").size() > 0 || given.path("workflows").size() > 0) {
      return false;
    }
    // A host tool without a name has no public Tool (its name is required): Rust sees the descriptor as it is, through the raw entry points.
    return handlers.tools.stream().allMatch(tool -> tool.descriptor != null && tool.descriptor.hasNonNull("name"));
  }

  private static String promptOf(JsonNode request) {
    return request.hasNonNull("user_prompt") ? request.get("user_prompt").asText() : "";
  }

  /** A part of the run, built before anything is sent: a payload it cannot hold is unholdable. */
  private static <T> T unsent(java.util.function.Supplier<T> build) {
    try {
      return build.get();
    } catch (io.github.ishharness.errors.IshError error) {
      if (error instanceof Host.Unholdable || !"decode_failed".equals(error.getCode())) {
        throw error;
      }
      throw new Host.Unholdable(error.getMessage());
    } catch (Host.InvokeError error) {
      error.unholdable = "decode_failed".equals(error.code);
      throw error;
    }
  }

  static AgentRunResponse run(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    AgentRunRequest options = unsent(() -> options(request));
    Agent agent = unsent(() -> agent(options, handlers));
    if (cancel != null) options.withCancellation(cancel);
    return agent.run(promptOf(request), options);
  }

  static CompletableFuture<AgentRunResponse> runAsync(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    AgentRunRequest options = unsent(() -> options(request));
    Agent agent = unsent(() -> agent(options, handlers));
    if (cancel != null) options.withCancellation(cancel);
    return agent.runAsync(promptOf(request), options);
  }

  static AgentStream stream(JsonNode request, AgentHandlers handlers, Cancellation cancel) {
    AgentRunRequest options = unsent(() -> options(request));
    Agent agent = unsent(() -> agent(options, handlers));
    if (cancel != null) options.withCancellation(cancel);
    return agent.stream(promptOf(request), options);
  }
}

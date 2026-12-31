package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;

/** The case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or acp).
 * run.py is the client of all three (see session_entries.py). `http` prints the port of `Agent.serveHttp` and serves until standard input
 * ends; `acp` is `Agent.serveAcp`; `sdk` runs the calls that arrive as JSON lines on standard input, one line of answer each. */
final class SessionEntries {
  private final Agent agent;
  private AgentSession session;
  private SessionEventStream events;
  private AgentStream turn;

  /** An agent with functions of its own calls the handle's controls in their async forms. */
  private final boolean asynchronous;

  private SessionEntries(Agent agent, boolean asynchronous) {
    this.agent = agent;
    this.asynchronous = asynchronous;
  }

  static void run(JsonNode testCase, PrintStream stdout) throws IOException {
    ObjectNode modelConfig = Host.MAPPER.createObjectNode().put("provider", "openai_chat").put("name", "gpt-4.1");
    if (!testCase.has("keyless")) {
      modelConfig.put("base_url", System.getenv("ISH_CONFORMANCE_MOCK_URL")).put("api_key", "conformance-test-key");
    }
    Path store = Path.of(testCase.get("storage_path").asText(), "sessions.db");
    SessionFunctions.Observed functions = new SessionFunctions.Observed(testCase);
    Agent agent = new Agent().withName("conformance-session").withInstructions("answer briefly")
        .withPersistence(new Persistence(new PersistenceOptions().withPath(store.toString())))
        .withSandbox(new Sandbox(new SandboxOptions().withRootDir(testCase.get("workspace").asText())))
        .withPlan(new Plan()).withContextWindowTokens(testCase.get("context_window_tokens").asLong())
        .withTools(functions.tools(testCase.path("tools")));
    agent = testCase.has("model") ? agent.withModelHandler(functions::model) : agent.withModelConfig(modelConfig);
    if (testCase.has("max_tool_result_chars")) {
      agent = agent.withMaxToolResultChars(testCase.get("max_tool_result_chars").asLong());
    }
    if (testCase.has("secret")) {
      SecretMasker masker = new SecretMasker(new SecretMaskerOptions());
      masker.register(testCase.get("secret").asText());
      agent = agent.withSecretMasker(masker);
    }
    if (testCase.has("subagent_definitions")) {
      List<SubagentDefinition> children = new ArrayList<>();
      testCase.get("subagent_definitions").forEach(child -> children.add(Host.typed(SubagentDefinition.class, child)));
      agent = agent.withSubagentDefinitions(children);
    }
    if (testCase.has("skills")) {
      Skills skills = new Skills();
      for (JsonNode skill : testCase.get("skills")) {
        skills.register(skill.get("name").asText(), skill.get("content").asText(),
            new SkillsRegisterRequest().withDescription(skill.get("description").asText()));
      }
      agent = agent.withSkills(skills);
    }
    String entry = testCase.get("entry").asText();
    if (entry.equals("acp")) {
      List<String> authEnvNames = new ArrayList<>();
      testCase.path("auth_env_names").forEach(name -> authEnvNames.add(name.asText()));
      agent.serveAcp(new SessionServeAcpRequest().withSettingsFiles(testCase.get("settings_files").asBoolean()).withAuthEnvNames(authEnvNames));
      return;
    }
    if (entry.equals("http")) {
      AgentHttpServer server = agent.serveHttp(
          new SessionServeHttpRequest().withOptions(new SessionHttpServerOptions().withAllowSessionCwd(true).withAllowStdioMcpServers(true).withAuthToken("conformance")));
      stdout.println(Host.MAPPER.createObjectNode().put("port", server.address().getPort()));
      System.in.readAllBytes();
      server.close();
      return;
    }
    SessionEntries entries = new SessionEntries(agent, testCase.has("tools"));
    BufferedReader calls = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
    for (String line = calls.readLine(); line != null; line = calls.readLine()) {
      ObjectNode answer = Host.MAPPER.createObjectNode();
      try {
        answer.set("ok", Host.toJson(entries.call(Host.MAPPER.readTree(line))));
      } catch (IshError error) {
        answer.put("code", error.getCode()).put("error", error.getMessage());
      }
      stdout.println(answer);
    }
  }

  private Object call(JsonNode call) {
    switch (call.get("do").asText()) {
      case "cancel", "answer_permission", "set_mode", "set_config", "config", "jobs", "end_job", "rules", "delete_rule":
        return control(call);
      case "start":
        AgentSessionOptions options = new AgentSessionOptions().withCwd(call.get("cwd").asText());
        if (call.has("interactive")) {
          options = options.withInteractive(call.get("interactive").asBoolean());
        }
        if (call.has("commands")) {
          options = options.withCommands(call.get("commands").asBoolean());
        }
        if (call.has("settings_files")) {
          options = options.withSettingsFiles(call.get("settings_files").asBoolean());
        }
        if (call.has("additional_folders")) {
          List<String> folders = new ArrayList<>();
          call.get("additional_folders").forEach(folder -> folders.add(folder.asText()));
          options = options.withAdditionalFolders(folders);
        }
        if (call.has("mcp_servers")) {
          options = options.withMcpServers(servers(call.get("mcp_servers")));
        }
        return opened(agent.startSession(new SessionStartRequest().withOptions(options)));
      case "enqueue_parts":
        return session.enqueue(parts(call.get("parts")), new SessionEnqueueRequest().withMessageId(call.get("message_id").asText()));
      case "resend_queued": {
        var read = session.queue().getMessages().get(0).getParts();
        var edited = new ArrayList<PromptPart>();
        read.forEach(part -> edited.add(Host.typed(PromptPart.class, Host.toJson(part))));
        edited.get(0).withText(call.get("text").asText());
        var updated = session.updateQueued(call.get("message_id").asText(), new SessionUpdateQueuedRequest().withParts(edited));
        ObjectNode answer = Host.F.objectNode();
        answer.set("queued", Host.toJson(read));
        answer.set("updated", Host.toJson(updated.getParts()));
        return answer;
      }
      case "resend_restored": {
        var last = session.checkpoints().getCheckpoints().get(0).getCheckpointId();
        var prompt = session.restoreCheckpoint(last, RestoreScope.of("conversation")).getConversation().getPrompt();
        var run = session.promptParts(prompt);
        ObjectNode answer = Host.F.objectNode();
        answer.set("restored", Host.toJson(prompt));
        for (var item = run.next(); item.isPresent(); item = run.next()) {
          if (item.get().getEventType().equals("turn_start")) {
            answer.set("started", Host.toJson(Host.typed(TurnStart.class, Host.toJson(item.get().getData())).getPrompt()));
          }
        }
        return answer;
      }
      case "update_parts":
        return session.updateQueued(call.get("message_id").asText(), new SessionUpdateQueuedRequest().withParts(parts(call.get("parts"))));
      case "prompt_parts":
        session.promptParts(parts(call.get("parts")));
        return null;
      case "typed_prompts": {
        AgentSession loaded = agent.loadSession(call.get("session_id").asText());
        SessionEventStream stream = loaded.events(new SessionEventsRequest().withAfterSequence(0L));
        var event = stream.next().orElseThrow();
        while (!event.getKind().equals(CoreEventKind.TURN_START)) {
          event = stream.next().orElseThrow();
        }
        ObjectNode answer = Host.F.objectNode();
        answer.set("stored", Host.toJson(Host.typed(TurnStart.class, Host.toJson(event.getPayload())).getPrompt()));
        answer.set("later", Host.toJson(Host.typed(TurnStart.class, call.get("later")).getPrompt()));
        loaded.close();
        return answer;
      }
      case "load":
        SessionLoadRequest load = new SessionLoadRequest();
        if (call.has("mcp_servers")) {
          load = load.withMcpServers(servers(call.get("mcp_servers")));
        }
        return opened(agent.loadSession(call.get("session_id").asText(), load), call.path("after_sequence").asLong());
      case "event":
        return events.next().orElse(null);
      case "prompt":
        turn = session.prompt(call.get("text").asText());
        return null;
      case "turn_event":
        return turn.next().orElse(null);
      case "answer_question": {
        var answer = new SessionAnswerQuestionRequest();
        if (call.has("selected")) {
          var selected = new java.util.ArrayList<String>();
          call.get("selected").forEach(item -> selected.add(item.asText()));
          answer = answer.withSelected(selected);
        }
        if (call.has("text")) {
          answer = answer.withText(call.get("text").asText());
        }
        return session.answerQuestion(call.get("request_id").asText(), answer);
      }
      case "answer_plan": {
        var answer = new SessionAnswerPlanRequest();
        if (call.has("mode")) {
          answer = answer.withMode(call.get("mode").asText());
        }
        if (call.has("text")) {
          answer = answer.withText(call.get("text").asText());
        }
        return session.answerPlan(call.get("request_id").asText(), PlanDecision.of(call.get("decision").asText()), answer);
      }
      case "restore_checkpoint":
        return session.restoreCheckpoint(call.get("checkpoint_id").asText(), RestoreScope.of(call.get("restore").asText()));
      case "clear_checkpoint_files":
        return session.clearCheckpointFiles();
      case "enqueue":
        return session.enqueue(java.util.List.of(new PromptPart().withType("text").withText(call.get("text").asText())),
            new SessionEnqueueRequest().withDelivery(call.get("delivery").asText()).withMessageId(call.get("message_id").asText()));
      case "add_folder":
        return session.registerFolder(call.get("path").asText());
      case "set_trust":
        return session.setTrust(call.get("path").asText(), io.github.ishharness.types.TrustDecision.of(call.get("decision").asText()),
            call.get("content_hash").asText());
      case "fork": {
        AgentSession source = session;
        SessionForkRequest at = new SessionForkRequest();
        if (call.has("checkpoint_id")) {
          at = at.withCheckpointId(call.get("checkpoint_id").asText());
        }
        String copy = opened(source.fork(at));
        source.close();
        return copy;
      }
      case "set_title":
        return session.setTitle(call.get("title").asText());
      case "compact":
        return session.compact(new SessionCompactRequest().withInstructions(call.get("instructions").asText()));
      case "job_output":
        return session.jobOutput(call.get("job_id").asText(), new SessionJobOutputRequest().withPosition(0));
      case "history": {
        SessionHistoryRequest page = new SessionHistoryRequest();
        if (call.has("before")) {
          page = page.withBefore(call.get("before").asLong());
        }
        if (call.has("limit")) {
          page = page.withLimit(call.get("limit").asLong());
        }
        return session.history(page);
      }
      case "search":
        return agent.searchSessions(call.get("query").asText());
      case "close":
        session.close();
        return null;
      default:
        throw new IllegalArgumentException("unknown call " + call);
    }
  }

  /** A control of the handle, in its sync or its async form. */
  private Object control(JsonNode call) {
    String what = call.get("do").asText();
    switch (what) {
      case "cancel":
        if (asynchronous) {
          return waited(session.cancelAsync());
        }
        session.cancel();
        return null;
      case "answer_permission": {
        String request = call.get("request_id").asText();
        PermissionOptionId option = PermissionOptionId.of(call.get("option_id").asText());
        if (asynchronous) {
          return waited(session.answerPermissionAsync(request, option));
        }
        session.answerPermission(request, option);
        return null;
      }
      case "set_mode": {
        SessionMode mode = SessionMode.of(call.get("mode").asText());
        return asynchronous ? waited(session.setModeAsync(mode)) : session.setMode(mode);
      }
      case "set_config": {
        String key = call.get("key").asText();
        String value = call.get("value").asText();
        return asynchronous ? waited(session.setConfigAsync(key, value)) : session.setConfig(key, value);
      }
      case "config":
        return asynchronous ? waited(session.configAsync()) : session.config();
      case "rules":
        return asynchronous ? waited(session.rulesAsync()) : session.rules();
      case "delete_rule": {
        String rule = call.get("rule_id").asText();
        if (asynchronous) {
          return waited(session.deleteRuleAsync(rule));
        }
        session.deleteRule(rule);
        return null;
      }
      case "jobs":
        return asynchronous ? waited(session.jobsAsync()) : session.jobs();
      default: {
        String job = call.get("job_id").asText();
        return asynchronous ? waited(session.endJobAsync(job)) : session.endJob(job);
      }
    }
  }

  /** The result of an async form, its error as the sync form throws it. */
  private static <T> T waited(CompletableFuture<T> later) {
    try {
      return later.join();
    } catch (CompletionException error) {
      if (error.getCause() instanceof IshError cause) {
        throw cause;
      }
      throw error;
    }
  }

  private static List<McpServerSpec> servers(JsonNode given) {
    var servers = new ArrayList<McpServerSpec>();
    given.forEach(server -> servers.add(Host.typed(McpServerSpec.class, server)));
    return servers;
  }

  private static List<PromptPart> parts(JsonNode given) {
    var parts = new ArrayList<PromptPart>();
    given.forEach(part -> parts.add(Host.typed(PromptPart.class, part)));
    return parts;
  }

  private String opened(AgentSession opened) {
    return opened(opened, 0);
  }

  private String opened(AgentSession opened, long after) {
    session = opened;
    events = opened.events(new SessionEventsRequest().withAfterSequence(after));
    return opened.id();
  }
}

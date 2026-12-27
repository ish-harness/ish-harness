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

/** The case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or acp).
 * run.py is the client of all three (see session_entries.py). `http` prints the port of `Agent.serveHttp` and serves until standard input
 * ends; `acp` is `Agent.serveAcp`; `sdk` runs the calls that arrive as JSON lines on standard input, one line of answer each. */
final class SessionEntries {
  private final Agent agent;
  private AgentSession session;
  private SessionEventStream events;
  private AgentStream turn;

  private SessionEntries(Agent agent) {
    this.agent = agent;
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
      agent.serveAcp(new SessionServeAcpRequest().withSettingsFiles(testCase.get("settings_files").asBoolean()));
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
    SessionEntries entries = new SessionEntries(agent);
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
        return opened(agent.startSession(new SessionStartRequest().withOptions(options)));
      case "load":
        return opened(agent.loadSession(call.get("session_id").asText()), call.path("after_sequence").asLong());
      case "event":
        return events.next().orElse(null);
      case "prompt":
        turn = session.prompt(call.get("text").asText());
        return null;
      case "turn_event":
        return turn.next().orElse(null);
      case "cancel":
        session.cancel();
        return null;
      case "answer_permission":
        session.answerPermission(call.get("request_id").asText(), PermissionOptionId.of(call.get("option_id").asText()));
        return null;
      case "set_mode":
        return session.setMode(SessionMode.of(call.get("mode").asText()));
      case "set_config":
        return session.setConfig(call.get("key").asText(), call.get("value").asText());
      case "answer_question": {
        var selected = new java.util.ArrayList<String>();
        call.get("selected").forEach(item -> selected.add(item.asText()));
        return session.answerQuestion(call.get("request_id").asText(), new SessionAnswerQuestionRequest().withSelected(selected));
      }
      case "answer_plan":
        return session.answerPlan(call.get("request_id").asText(), PlanDecision.of(call.get("decision").asText()),
            new SessionAnswerPlanRequest().withMode(call.get("mode").asText()));
      case "restore_checkpoint":
        return session.restoreCheckpoint(call.get("checkpoint_id").asText(), RestoreScope.of(call.get("restore").asText()));
      case "clear_checkpoint_files":
        return session.clearCheckpointFiles();
      case "enqueue":
        return session.enqueue(java.util.List.of(new TextPart().withType("text").withText(call.get("text").asText())),
            new SessionEnqueueRequest().withDelivery(call.get("delivery").asText()).withMessageId(call.get("message_id").asText()));
      case "add_folder":
        return session.registerFolder(call.get("path").asText());
      case "set_trust":
        return session.setTrust(call.get("path").asText(), io.github.ishharness.types.TrustDecision.of(call.get("decision").asText()),
            call.get("content_hash").asText());
      case "jobs":
        return session.jobs();
      case "end_job":
        return session.endJob(call.get("job_id").asText());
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

  private String opened(AgentSession opened) {
    return opened(opened, 0);
  }

  private String opened(AgentSession opened, long after) {
    session = opened;
    events = opened.events(new SessionEventsRequest().withAfterSequence(after));
    return opened.id();
  }
}

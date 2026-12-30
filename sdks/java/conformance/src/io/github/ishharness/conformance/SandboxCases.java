package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.Agent;
import io.github.ishharness.AgentSession;
import io.github.ishharness.AgentStream;
import io.github.ishharness.Persistence;
import io.github.ishharness.PersistenceOptions;
import io.github.ishharness.Sandbox;
import io.github.ishharness.SandboxBackend;
import io.github.ishharness.SandboxBackendOptions;
import io.github.ishharness.SandboxOptions;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** The case kinds of the sandboxes that are no folder of this machine: an application's own functions, and what a container's options are refused for before
 * any engine is asked. */
final class SandboxCases {
  private SandboxCases() {}

  private static ObjectNode obj() {
    return JsonNodeFactory.instance.objectNode();
  }

  /** An application's sandbox without a machine behind it: files in a map, and commands answered as a shell would answer the text ish sends (its closing marks
   * carry the id of the call). */
  private static final class AppSandbox {
    private static final Pattern MARK = Pattern.compile("#ISH-[0-9A-Za-z_-]+");
    private static final Pattern MOVE = Pattern.compile("p='([^']*)'; t='([^']*)'");
    final Map<String, byte[]> files = new ConcurrentHashMap<>();
    final List<SandboxCommand> asked = new CopyOnWriteArrayList<>();
    final List<String> closed = new CopyOnWriteArrayList<>();
    final List<String> uploadedFor = new CopyOnWriteArrayList<>();
    final List<String> downloadedFor = new CopyOnWriteArrayList<>();
    final CountDownLatch second = new CountDownLatch(1);

    SandboxCommandResult execute(SandboxCommand request) {
      asked.add(request);
      String command = request.getCommand();
      if (command.contains("refuse this")) {
        throw new IllegalStateException("the box is full");
      }
      if (command.contains("no box today")) {
        throw new SandboxUnavailableError("there is no box", new SandboxUnavailableDetails());
      }
      if (command.contains("lost the box")) {
        throw new SandboxGoneError("the box is gone");
      }
      if (command.contains("stop the work")) {
        throw new CancelledError("the work was stopped", new CancelledDetails());
      }
      String said = "ran in the app";
      if (command.contains("wait for the second")) {
        try {
          said = second.await(20, TimeUnit.SECONDS) ? "both ran" : "alone";
        } catch (InterruptedException interrupted) {
          throw new IllegalStateException(interrupted);
        }
      } else if (command.contains("the second")) {
        second.countDown();
      }
      Matcher mark = MARK.matcher(command);
      if (!mark.find()) {
        throw new IllegalStateException("no mark");
      }
      String word = written(command);
      if (word != null) {
        return new SandboxCommandResult().withExitCode(0).withOutput("\n" + mark.group() + " " + word + "\n" + mark.group() + " end\n");
      }
      return new SandboxCommandResult().withExitCode(0)
          .withOutput("\n" + mark.group() + " done 0 " + said.length() + "\n" + mark.group() + " end\n" + said);
    }

    /** The answer to the two scripts around the upload of a file that is written: nothing is at its path yet, and it is put there under its name. */
    private String written(String command) {
      Matcher moved = MOVE.matcher(command);
      if (command.contains("say ok") && moved.find()) {
        files.put(moved.group(1), files.remove(moved.group(2)));
        return "ok";
      }
      return command.contains("say missing") ? "missing" : null;
    }

    List<SandboxFile> upload(SandboxUpload request) {
      uploadedFor.add(request.getSessionId());
      List<SandboxFile> failed = new ArrayList<>();
      for (SandboxFile file : request.getFiles()) {
        if (file.getPath().startsWith("/locked/")) {
          failed.add(new SandboxFile().withPath(file.getPath()).withError(SandboxFileProblem.PERMISSION_DENIED));
        } else {
          files.put(file.getPath(), file.getContent() == null ? new byte[0] : file.getContent());
        }
      }
      return failed;
    }

    List<SandboxFile> download(SandboxDownload request) {
      downloadedFor.add(request.getSessionId());
      List<SandboxFile> found = new ArrayList<>();
      for (String path : request.getPaths()) {
        byte[] content = files.get(path);
        SandboxFile file = new SandboxFile().withPath(path);
        found.add(content == null ? file.withError(SandboxFileProblem.FILE_NOT_FOUND) : file.withContent(content));
      }
      return found;
    }
  }

  private static ArrayNode shown(List<SandboxFile> files) {
    ArrayNode out = JsonNodeFactory.instance.arrayNode();
    for (SandboxFile file : files) {
      ObjectNode one = out.addObject().put("path", file.getPath());
      if (file.getContent() == null) {
        one.putNull("bytes");
      } else {
        ArrayNode bytes = one.putArray("bytes");
        for (byte b : file.getContent()) {
          bytes.add(b & 0xff);
        }
      }
      one.put("error", file.getError() == null ? null : file.getError().value());
    }
    return out;
  }

  private static ObjectNode failure(Runnable call) {
    ObjectNode out = obj().putNull("code").putNull("message");
    try {
      call.run();
    } catch (IshError error) {
      out.put("code", error.getCode()).put("message", error.getMessage());
    }
    return out;
  }

  private static Agent agent(Sandbox sandbox, String command) {
    AtomicBoolean called = new AtomicBoolean();
    return new Agent().withSandbox(sandbox).withModelHandler((request, chunks) -> called.getAndSet(true)
        ? new ModelResponse().withContent("done")
        : new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call-1").withName("bash").withArguments(obj().put("command", command)))));
  }

  /** An application's functions as the sandbox of an agent's tools and of the application's own calls. */
  static JsonNode backend(JsonNode testCase) {
    AppSandbox app = new AppSandbox();
    SandboxBackend backend = new SandboxBackend(new SandboxBackendOptions()
        .withExecute(app::execute).withUploadFiles(app::upload).withDownloadFiles(app::download).withWorkingDir("/work").withClose(session -> app.closed.add(String.valueOf(session.getSessionId()))));
    Sandbox sandbox = new Sandbox(new SandboxOptions().withBackend(backend));
    ObjectNode out = obj().put("working_dir", sandbox.workingDir()).put("root_dir", sandbox.getRootDir());
    CompletableFuture<String> first = CompletableFuture.supplyAsync(() -> sandbox.execute("wait for the second"));
    out.put("second", sandbox.execute("the second"));
    out.put("first", first.join());
    SandboxCommand asked = app.asked.stream().filter(c -> c.getCommand().contains("the second") && !c.getCommand().contains("wait for")).findFirst().orElseThrow();
    out.set("asked", obj().put("session_id", asked.getSessionId()).put("timeout_given", asked.getTimeout() > 0));
    out.set("uploaded", shown(sandbox.uploadFiles(List.of(new SandboxFile().withPath("/work/a.bin").withContent(new byte[] {0, (byte) 159, (byte) 255}),
        new SandboxFile().withPath("/locked/b").withContent(new byte[0])))));
    out.set("downloaded", shown(sandbox.downloadFiles(List.of("/work/none", "/work/a.bin"))));
    out.set("failed", failure(() -> sandbox.execute("refuse this")));
    out.set("unavailable", failure(() -> sandbox.execute("no box today")));
    out.set("gone", failure(() -> sandbox.execute("lost the box")));
    out.set("cancelled", failure(() -> sandbox.execute("stop the work")));
    out.set("unknown_session", failure(() -> sandbox.execute("the second", new SandboxExecuteRequest().withSessionId("nobody"))).get("code"));

    int before = app.asked.size();
    out.put("agent", agent(sandbox, "build it").run("Build it.").getContent());
    out.set("agent_without_a_box", failure(() -> agent(sandbox, "no box today").run("Build it.")).get("code"));
    out.set("agent_cancelled", failure(() -> agent(sandbox, "stop the work").run("Build it.")).get("code"));
    out.put("agent_ran_in_app", app.asked.stream().skip(before).anyMatch(c -> c.getCommand().contains("build it")));
    backend.close();
    out.put("after_backend_close", sandbox.execute("still there"));
    sandbox.close();
    ArrayNode closed = out.putArray("closed_sessions");
    app.closed.forEach(id -> closed.add("null".equals(id) ? null : id));
    return out;
  }

  /** An agent whose sandbox is an application's functions, asked in sessions over one store. The text of a prompt is the command (`write` and a path: the
   * file) its model calls a tool with; the model then answers with what it was told of the call. */
  private static final class SandboxSessions {
    final AppSandbox app = new AppSandbox();
    final Sandbox sandbox;
    final Agent agent;
    private final SandboxBackend backend;
    private final Persistence store;
    private final Path mark; // a command that ran on this machine would leave this file
    private final Map<String, String> names = new ConcurrentHashMap<>();

    SandboxSessions(Path folder, SandboxBackendOptions options) {
      mark = folder.resolve("ran-here");
      backend = new SandboxBackend(options.withExecute(app::execute).withUploadFiles(app::upload).withDownloadFiles(app::download).withWorkingDir("/work")
          .withClose(session -> app.closed.add(session.getSessionId())));
      sandbox = new Sandbox(new SandboxOptions().withBackend(backend));
      store = new Persistence(new PersistenceOptions().withPath(folder.resolve("sessions.db").toString()));
      agent = new Agent().withSandbox(sandbox).withPersistence(store).withModelHandler((request, chunks) -> answer(request));
    }

    private ModelResponse answer(HostModelRequest request) {
      ChatMessage last = request.getMessages().get(request.getMessages().size() - 1);
      StringBuilder said = new StringBuilder();
      for (ContentPart part : last.getContent() == null ? List.<ContentPart>of() : last.getContent()) {
        said.append(part instanceof TextPart words ? words.getText() : "");
      }
      String text = said.toString();
      if (last.getRole().equals("tool")) {
        return new ModelResponse().withContent(text);
      }
      boolean writes = text.startsWith("write ");
      ObjectNode arguments = writes
          ? obj().put("path", text.substring(6)).put("content", "kept")
          : obj().put("command", text + "; echo x > '" + mark.toString().replace('\\', '/') + "'");
      return new ModelResponse().withToolCalls(List.of(new ToolCall().withId("call-1").withName(writes ? "write" : "bash").withArguments(arguments)));
    }

    AgentSession start(String name) {
      AgentSession session = agent.startSession(new SessionStartRequest().withOptions(new AgentSessionOptions().withMode(SessionMode.AUTO)));
      names.put(session.id(), name);
      return session;
    }

    /** What the model said of the call it made for this prompt. */
    String ask(AgentSession session, String text) {
      AgentStream stream = session.prompt(text);
      stream.forEach(event -> {});
      return stream.result().getContent();
    }

    /** The ids the functions were given, under the names of the sessions here. */
    ArrayNode who(List<String> ids) {
      ArrayNode out = JsonNodeFactory.instance.arrayNode();
      ids.forEach(id -> out.add(id == null ? null : names.getOrDefault(id, "unknown")));
      return out;
    }

    /** For whom the commands with this text ran, each once. */
    ArrayNode ranFor(String text) {
      List<String> ids = new ArrayList<>();
      app.asked.stream().filter(command -> command.getCommand().contains(text)).forEach(command -> ids.add(command.getSessionId()));
      return who(eachOnce(ids));
    }

    ObjectNode ranForEach(String... texts) {
      ObjectNode out = obj();
      for (String text : texts) {
        out.set(text, ranFor(text));
      }
      return out;
    }

    boolean ranHere() {
      return Files.exists(mark);
    }

    void close() {
      sandbox.close();
      backend.close();
      store.close();
    }
  }

  private static List<String> eachOnce(List<String> items) {
    return new ArrayList<>(new LinkedHashSet<>(items));
  }

  /** `scope: "session"`, the default: each session is told apart by its id, and is closed with it. */
  private static ObjectNode sessionsOfTheirOwn(Path folder) {
    SandboxSessions here = new SandboxSessions(folder, new SandboxBackendOptions());
    AppSandbox app = here.app;
    AgentSession one = here.start("one");
    AgentSession two = here.start("two");
    String oneId = one.id();
    ObjectNode out = obj().put("ids_differ", !oneId.equals(two.id()));
    SandboxState state = one.info().getSandbox();
    out.set("state", obj().put("mode", state.getMode().value()).put("backend", state.getBackend().value()).put("files", state.getFiles().value())
        .put("network", state.getNetwork().value()));
    out.putArray("told").add(here.ask(one, "first step")).add(here.ask(one, "next step")).add(here.ask(two, "other step"));
    out.set("ran_for", here.ranForEach("first step", "next step", "other step"));
    here.ask(two, "write /work/two.txt");
    out.set("uploaded_for", here.who(eachOnce(app.uploadedFor)));
    out.put("written", new String(app.files.getOrDefault("/work/two.txt", new byte[0]), StandardCharsets.UTF_8));
    app.downloadedFor.clear();
    here.sandbox.downloadFiles(List.of("/work/two.txt"), new SandboxDownloadFilesRequest().withSessionId(oneId));
    here.sandbox.execute("asked directly", new SandboxExecuteRequest().withSessionId(two.id()));
    here.sandbox.execute("outside a session");
    ObjectNode direct = out.putObject("direct");
    direct.set("download", here.who(app.downloadedFor));
    direct.set("execute", here.ranFor("asked directly"));
    direct.set("outside", here.ranFor("outside a session"));
    out.put("refused", here.ask(one, "refuse this"));
    out.put("gone", here.ask(one, "lost the box"));
    out.set("unavailable", failure(() -> here.ask(one, "no box today")));
    out.put("after_the_errors", here.ask(one, "step after"));
    out.set("closed_before", here.who(app.closed));
    one.close();
    out.set("closed_with_one", here.who(app.closed));
    out.set("closed_session", failure(() -> here.sandbox.execute("too late", new SandboxExecuteRequest().withSessionId(oneId))).get("code"));
    AgentSession again = here.agent.loadSession(oneId);
    out.put("loaded", here.ask(again, "loaded step"));
    out.set("loaded_for", here.ranFor("loaded step"));
    again.close();
    two.close();
    out.set("closed_with_both", here.who(app.closed));
    here.close();
    out.set("closed_at_the_end", here.who(app.closed));
    return out.put("ran_on_this_machine", here.ranHere());
  }

  /** `scope: "shared"`: no session is told of, and none closes it. */
  private static ObjectNode sandboxSharedBySessions(Path folder) {
    SandboxSessions here = new SandboxSessions(folder, new SandboxBackendOptions().withScope(SandboxScope.SHARED));
    AgentSession one = here.start("one");
    AgentSession two = here.start("two");
    here.ask(one, "first step");
    here.ask(two, "other step");
    here.ask(two, "write /work/two.txt");
    ObjectNode out = obj();
    out.set("ran_for", here.ranForEach("first step", "other step"));
    out.set("uploaded_for", here.who(eachOnce(here.app.uploadedFor)));
    one.close();
    two.close();
    out.set("closed_with_the_sessions", here.who(here.app.closed));
    here.close();
    out.set("closed_at_the_end", here.who(here.app.closed));
    return out.put("ran_on_this_machine", here.ranHere());
  }

  private static Path folderOf(JsonNode testCase, String scope) {
    try {
      return Files.createDirectories(Path.of(testCase.get("storage_path").asText(), scope));
    } catch (IOException error) {
      throw new UncheckedIOException(error);
    }
  }

  /** An application's functions as the sandbox of sessions: whose sandbox each call means, when it is told that one is over, and what a failure becomes. */
  static JsonNode backendSessions(JsonNode testCase) {
    ObjectNode out = obj();
    out.set("session", sessionsOfTheirOwn(folderOf(testCase, "session")));
    out.set("shared", sandboxSharedBySessions(folderOf(testCase, "shared")));
    return out;
  }

  private static ObjectNode refusal(ContainerOptions container, SandboxOptions options) {
    return failure(() -> new Sandbox(options.withContainer(container)));
  }

  private static SessionStartRequest inFolder(java.nio.file.Path folder, SandboxMode sandbox) {
    return new SessionStartRequest().withOptions(new AgentSessionOptions().withCwd(folder.toString()).withSandbox(sandbox));
  }

  /** The folder of a session is mounted in its container, and its sandbox option has the one value of that. */
  private static ObjectNode containerSession() {
    java.nio.file.Path folder;
    try {
      folder = java.nio.file.Files.createTempDirectory("ish-container-session-");
    } catch (java.io.IOException error) {
      throw new java.io.UncheckedIOException(error);
    }
    ContainerOptions container = new ContainerOptions().withImage("img:1").withEngine(ContainerEngine.PODMAN).withMountWorkspace(true);
    try (Sandbox sandbox = new Sandbox(new SandboxOptions().withContainer(container))) {
      Agent agent = new Agent().withSandbox(sandbox).withModelHandler((request, chunks) -> new ModelResponse().withContent("done"));
      ObjectNode refused = failure(() -> agent.startSession(inFolder(folder, SandboxMode.OFF)));
      try (AgentSession session = agent.startSession(inFolder(folder, SandboxMode.CONTAINER))) {
        SandboxState state = session.info().getSandbox();
        ObjectNode out = obj().put("mode", state.getMode().value()).put("files", state.getFiles().value()).put("network", state.getNetwork().value())
            .put("backend", state.getBackend().value()).put("write_roots", state.getWriteRoots().size());
        out.set("refused", refused.get("code"));
        return out;
      }
    } finally {
      folder.toFile().delete();
    }
  }

  /** What a container is refused for before any engine is asked. */
  static JsonNode containerOptions(JsonNode testCase) {
    ObjectNode out = obj();
    out.set("network_off_with_a_network", refusal(new ContainerOptions().withImage("img:1").withNetwork(true), new SandboxOptions().withNetwork(false)));
    try (Sandbox closed = new Sandbox(new SandboxOptions().withContainer(new ContainerOptions().withImage("img:1")).withNetwork(false))) {
      out.put("network_off_without_one", "accepted");
    }
    try (Sandbox open = new Sandbox(new SandboxOptions().withContainer(new ContainerOptions().withImage("img:1").withNetwork(true)))) {
      out.set("command_network_off", failure(() -> open.execute("true", new SandboxExecuteRequest().withNetwork(false))));
    }
    out.set("shared_workspace", refusal(new ContainerOptions().withImage("img:1").withScope(SandboxScope.SHARED).withMountWorkspace(true), new SandboxOptions()));
    out.set("session", containerSession());
    out.set("with_root_dir", refusal(new ContainerOptions().withImage("img:1"), new SandboxOptions().withRootDir("/x")));
    out.set("with_folder_limit", refusal(new ContainerOptions().withImage("img:1"), new SandboxOptions().withMaxMemoryBytes(1L)));
    out.set("key_in_environment", refusal(new ContainerOptions().withImage("img:1").withEnvironment(Map.of("OPENAI_API_KEY", "x")), new SandboxOptions()));
    out.set("no_image", refusal(new ContainerOptions().withImage(""), new SandboxOptions()));
    out.set("relative_working_dir", refusal(new ContainerOptions().withImage("img:1").withWorkingDir("work"), new SandboxOptions()));
    return out;
  }
}

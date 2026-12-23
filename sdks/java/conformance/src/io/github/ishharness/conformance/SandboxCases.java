package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.Agent;
import io.github.ishharness.AgentSession;
import io.github.ishharness.Sandbox;
import io.github.ishharness.SandboxBackend;
import io.github.ishharness.SandboxBackendOptions;
import io.github.ishharness.SandboxOptions;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;
import java.util.ArrayList;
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
    final Map<String, byte[]> files = new ConcurrentHashMap<>();
    final List<SandboxCommand> asked = new CopyOnWriteArrayList<>();
    final List<String> closed = new CopyOnWriteArrayList<>();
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
      return new SandboxCommandResult().withExitCode(0)
          .withOutput("\n" + mark.group() + " done 0 " + said.length() + "\n" + mark.group() + " end\n" + said);
    }

    List<SandboxFile> upload(SandboxUpload request) {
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
    out.set("unknown_session", failure(() -> sandbox.execute("the second", new SandboxExecuteRequest().withSessionId("nobody"))).get("code"));

    int before = app.asked.size();
    out.put("agent", agent(sandbox, "build it").run("Build it.").getContent());
    out.set("agent_without_a_box", failure(() -> agent(sandbox, "no box today").run("Build it.")).get("code"));
    out.put("agent_ran_in_app", app.asked.stream().skip(before).anyMatch(c -> c.getCommand().contains("build it")));
    backend.close();
    out.put("after_backend_close", sandbox.execute("still there"));
    sandbox.close();
    ArrayNode closed = out.putArray("closed_sessions");
    app.closed.forEach(id -> closed.add("null".equals(id) ? null : id));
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
        ObjectNode out = obj().put("mode", state.getMode().toString()).put("files", state.getFiles().toString()).put("network", state.getNetwork().toString())
            .put("backend", state.getBackend().toString()).put("write_roots", state.getWriteRoots().size());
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

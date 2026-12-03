package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.IOException;
import java.io.InputStream;
import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.MemoryLayout;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermission;
import java.util.ArrayList;
import java.util.Collection;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionException;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Consumer;
import java.util.function.Function;

/** Client for the process-local ISH Rust C ABI. Requires JDK 25 or newer. */
public final class IshClient implements AutoCloseable {
  private static final int EXPECTED_ABI_MAJOR = 1;
  static final ObjectMapper JSON = new ObjectMapper();
  private static final AtomicLong STORAGE_IDS = new AtomicLong(1);
  private static final ConcurrentHashMap<Long, StorageConnectorBridge> STORAGE_CONNECTORS = new ConcurrentHashMap<>();
  // Keep loaded native libraries mapped for the process lifetime so Windows
  // FreeLibrary cannot unmap ish_core while Tokio's global runtime threads run.
  private static final ConcurrentHashMap<Path, SymbolLookup> LOADED_LIBRARIES = new ConcurrentHashMap<>();
  private static volatile Path EXTRACTED_BUNDLED_LIBRARY;

  private final SymbolLookup symbols;
  private final MethodHandle call;
  private final MethodHandle free;
  private final MethodHandle abiVersion;
  private final MethodHandle openStorageConnector;
  private final MethodHandle workflowGraphRun;
  private final MethodHandle workflowCallbackStepRun;
  private final MethodHandle transactionalSideEffectRun;
  private final MethodHandle stream;
  private final MethodHandle runWithPolicy;
  private final MethodHandle runWithPolicyCancelable;
  private final MethodHandle streamWithPolicy;
  private final MethodHandle streamWithPolicyCancelable;
  private final MethodHandle runWithPolicyDecision;
  private final MethodHandle runWithPolicyDecisionCancelable;
  private final MethodHandle runWithPolicyDecisionAndTools;
  private final MethodHandle runWithPolicyDecisionAndToolsCancelable;
  private final MethodHandle streamWithPolicyDecision;
  private final MethodHandle streamWithPolicyDecisionCancelable;
  private final MethodHandle streamWithPolicyDecisionAndTools;
  private final MethodHandle streamWithPolicyDecisionAndToolsCancelable;
  private final MethodHandle streamCancelable;
  private final MethodHandle tokenNew;
  private final MethodHandle tokenCancel;
  private final MethodHandle tokenFree;
  private final MethodHandle runWithTools;
  private final MethodHandle runWithToolsCancelable;
  private final MethodHandle runCancelable;
  private final MethodHandle streamWithTools;
  private final MethodHandle streamWithToolsCancelable;
  private final MethodHandle runCallbacksV2;
  private final MethodHandle runCallbacksV2Cancelable;
  private final MethodHandle streamCallbacksV2;
  private final MethodHandle streamCallbacksV2Cancelable;
  private final MethodHandle runCallbacksV3;
  private final MethodHandle runCallbacksV3Cancelable;
  private final MethodHandle streamCallbacksV3;
  private final MethodHandle streamCallbacksV3Cancelable;
  private boolean closed;

  /** Load the native library from an explicit path. */
  public IshClient(Path libraryPath) {
    Objects.requireNonNull(libraryPath, "libraryPath");
    Path absolutePath = libraryPath.toAbsolutePath().normalize();
    if (!Files.isRegularFile(absolutePath)) {
      throw new IllegalArgumentException("ISH native library does not exist: " + absolutePath);
    }
    this.symbols = LOADED_LIBRARIES.computeIfAbsent(
        absolutePath, path -> SymbolLookup.libraryLookup(path, Arena.global()));
    Linker linker = Linker.nativeLinker();
    this.call =
        downcall(
            linker,
            "ish_ffi_call",
            FunctionDescriptor.of(ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
    this.free = downcall(linker, "ish_ffi_free", FunctionDescriptor.ofVoid(ValueLayout.ADDRESS));
    this.abiVersion =
        downcall(linker, "ish_ffi_abi_version", FunctionDescriptor.of(ValueLayout.JAVA_INT));
    this.openStorageConnector = downcall(linker, "ish_ffi_persistence_open_connector",
        FunctionDescriptor.of(ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
    this.workflowGraphRun = downcall(linker, "ish_ffi_workflow_graph_run", addressDescriptor(4));
    this.workflowCallbackStepRun = downcall(linker, "ish_ffi_workflow_callback_step_run", addressDescriptor(5));
    this.transactionalSideEffectRun = downcall(linker, "ish_ffi_transactional_side_effect_run", addressDescriptor(4));
    this.stream =
        downcall(
            linker,
            "ish_ffi_agent_stream",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runWithPolicy =
        downcall(
            linker,
            "ish_ffi_agent_run_with_policy",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runWithPolicyCancelable =
        downcall(
            linker,
            "ish_ffi_agent_run_with_policy_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamWithPolicy =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_policy",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamWithPolicyCancelable =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_policy_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runWithPolicyDecision =
        downcall(
            linker,
            "ish_ffi_agent_run_with_policy_decision",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runWithPolicyDecisionCancelable =
        downcall(
            linker,
            "ish_ffi_agent_run_with_policy_decision_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runWithPolicyDecisionAndTools =
        downcall(
            linker,
            "ish_ffi_agent_run_with_policy_decision_and_tools",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runWithPolicyDecisionAndToolsCancelable =
        downcall(
            linker,
            "ish_ffi_agent_run_with_policy_decision_and_tools_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamWithPolicyDecision =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_policy_decision",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamWithPolicyDecisionCancelable =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_policy_decision_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamWithPolicyDecisionAndTools =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_policy_decision_and_tools",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamWithPolicyDecisionAndToolsCancelable =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamCancelable =
        downcall(
            linker,
            "ish_ffi_agent_stream_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.tokenNew =
        downcall(
            linker, "ish_ffi_cancellation_token_new", FunctionDescriptor.of(ValueLayout.ADDRESS));
    this.tokenCancel =
        downcall(
            linker,
            "ish_ffi_cancellation_token_cancel",
            FunctionDescriptor.ofVoid(ValueLayout.ADDRESS));
    this.tokenFree =
        downcall(
            linker,
            "ish_ffi_cancellation_token_free",
            FunctionDescriptor.ofVoid(ValueLayout.ADDRESS));
    this.runWithTools =
        downcall(
            linker,
            "ish_ffi_agent_run_with_tools",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runWithToolsCancelable =
        downcall(
            linker,
            "ish_ffi_agent_run_with_tools_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runCancelable =
        downcall(
            linker,
            "ish_ffi_agent_run_cancelable",
            FunctionDescriptor.of(ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
    this.streamWithTools =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_tools",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamWithToolsCancelable =
        downcall(
            linker,
            "ish_ffi_agent_stream_with_tools_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runCallbacksV2 =
        downcall(
            linker,
            "ish_ffi_agent_run_callbacks_v2",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runCallbacksV2Cancelable =
        downcall(
            linker,
            "ish_ffi_agent_run_callbacks_v2_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamCallbacksV2 =
        downcall(
            linker,
            "ish_ffi_agent_stream_callbacks_v2",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.streamCallbacksV2Cancelable =
        downcall(
            linker,
            "ish_ffi_agent_stream_callbacks_v2_cancelable",
            FunctionDescriptor.of(
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS,
                ValueLayout.ADDRESS));
    this.runCallbacksV3 =
        downcallOptional(linker, "ish_ffi_agent_run_callbacks_v3", addressDescriptor(11));
    this.runCallbacksV3Cancelable =
        downcallOptional(linker, "ish_ffi_agent_run_callbacks_v3_cancelable", addressDescriptor(12));
    this.streamCallbacksV3 =
        downcallOptional(linker, "ish_ffi_agent_stream_callbacks_v3", addressDescriptor(12));
    this.streamCallbacksV3Cancelable =
        downcallOptional(linker, "ish_ffi_agent_stream_callbacks_v3_cancelable", addressDescriptor(13));
    checkAbiMajor();
  }

  /** Load the platform-default library name from the native library path. */
  public static IshClient load() {
    String configured = System.getenv("ISH_NATIVE_LIBRARY");
    if (configured != null && !configured.isBlank() && Files.isRegularFile(Path.of(configured))) {
      return new IshClient(Path.of(configured));
    }
    String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
    String filename;
    if (os.contains("mac") || os.contains("darwin")) {
      filename = "libish_core.dylib";
    } else if (os.contains("win")) {
      filename = "ish_core.dll";
    } else {
      filename = "libish_core.so";
    }
    Optional<Path> found =
        System.getProperty("java.library.path", "")
            .lines()
            .flatMap(
                directory ->
                    directory.isBlank()
                        ? java.util.stream.Stream.empty()
                        : java.util.stream.Stream.of(Path.of(directory).resolve(filename)))
            .filter(Files::isRegularFile)
            .findFirst();
    if (found.isPresent()) return new IshClient(found.get());

    Path bundled = extractBundledNativeLibrary();
    if (bundled != null) return new IshClient(bundled);
    throw new IllegalStateException(
        "Could not find "
            + filename
            + " on java.library.path or in the ISH Java artifact; set ISH_NATIVE_LIBRARY or pass its path to new IshClient(Path)");
  }

  /** Resource path for the current host platform, or null when it is unsupported. */
  static String nativeLibraryResourcePath(String osName, String architecture) {
    String os = osName.toLowerCase(Locale.ROOT);
    String arch = architecture.toLowerCase(Locale.ROOT);
    if (os.contains("mac") || os.contains("darwin")) {
      if (arch.equals("aarch64") || arch.equals("arm64")) {
        return "/native/macos-arm64/libish_core.dylib";
      }
    } else if (os.contains("win")) {
      if (arch.equals("amd64") || arch.equals("x86_64") || arch.equals("x64")) {
        return "/native/windows-x86_64/ish_core.dll";
      }
    } else if (os.contains("linux")) {
      if (arch.equals("amd64") || arch.equals("x86_64") || arch.equals("x64")) {
        return "/native/linux-x86_64/libish_core.so";
      }
      if (arch.equals("aarch64") || arch.equals("arm64")) {
        return "/native/linux-aarch64/libish_core.so";
      }
    }
    return null;
  }

  /**
   * Extract the native runtime bundled in the Maven artifact. The extracted file is kept for the
   * process lifetime because the Rust runtime owns background threads and Windows cannot unload
   * its DLL safely while those threads remain alive.
   */
  static Path extractBundledNativeLibrary() {
    Path extracted = EXTRACTED_BUNDLED_LIBRARY;
    if (extracted != null && Files.isRegularFile(extracted)) return extracted;
    synchronized (IshClient.class) {
      extracted = EXTRACTED_BUNDLED_LIBRARY;
      if (extracted != null && Files.isRegularFile(extracted)) return extracted;

    String resource =
        nativeLibraryResourcePath(
            System.getProperty("os.name", ""), System.getProperty("os.arch", ""));
      if (resource == null) return null;
      try (InputStream input = IshClient.class.getResourceAsStream(resource)) {
        if (input == null) return null;
        String filename = resource.substring(resource.lastIndexOf('/') + 1);
        Path directory = Files.createTempDirectory("ish-harness-native-");
        try {
          Files.setPosixFilePermissions(
              directory,
              java.util.Set.of(
                  PosixFilePermission.OWNER_READ,
                  PosixFilePermission.OWNER_WRITE,
                  PosixFilePermission.OWNER_EXECUTE));
        } catch (UnsupportedOperationException ignored) {
          // Windows does not expose POSIX permissions.
        }
        Path library = directory.resolve(filename);
        Files.copy(input, library);
        EXTRACTED_BUNDLED_LIBRARY = library;
        return library;
      } catch (IOException error) {
        throw new IllegalStateException("Could not extract bundled ISH native library", error);
      }
    }
  }

  /** Call any operation exposed by the Rust JSON ABI and return its decoded envelope. */
  public JsonNode invoke(String operation, JsonNode payload) {
    ensureOpen();
    Objects.requireNonNull(operation, "operation");
    JsonNode safePayload = payload == null ? JSON.createObjectNode() : payload;
    try (Arena callArena = Arena.ofConfined()) {
      MemorySegment operationString = callArena.allocateFrom(operation);
      MemorySegment payloadString = callArena.allocateFrom(JSON.writeValueAsString(safePayload));
      MemorySegment response = (MemorySegment) call.invokeExact(operationString, payloadString);
      return decodeAndFree(response);
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH operation failed before returning a response", e);
    }
  }

  String openStorageConnector(StorageConnector connector, String optionsJson) {
    return openStorageConnector(connector, optionsJson, null);
  }

  String openWorkflowPersistenceAdapter(WorkflowPersistenceAdapter adapter) {
    return openStorageConnector(null, "{\"workflow_adapter\":true}", Objects.requireNonNull(adapter));
  }

  private String openStorageConnector(StorageConnector connector, String optionsJson, WorkflowPersistenceAdapter adapter) {
    ensureOpen();
    long id = STORAGE_IDS.getAndIncrement();
    StorageConnectorBridge bridge = new StorageConnectorBridge(connector, adapter);
    STORAGE_CONNECTORS.put(id, bridge);
    try (Arena callArena = Arena.ofConfined()) {
      MemorySegment options = callArena.allocateFrom(optionsJson);
      MemorySegment response = (MemorySegment) openStorageConnector.invokeExact(
          options, bridge.callbackStub(), bridge.freeStub(), bridge.closeStub(), MemorySegment.ofAddress(id));
      JsonNode envelope = JSON.readTree(readCString(response));
      free.invokeExact(response);
      if (!envelope.path("ok").asBoolean(false)) throw new IshException(envelope.path("error").asText("Storage connector registration failed"));
      return envelope.path("data").path("handle").asText();
    } catch (Throwable error) {
      StorageConnectorBridge removed = STORAGE_CONNECTORS.remove(id);
      if (removed != null) removed.close();
      throw rethrow("Could not register storage connector", error);
    }
  }

  JsonNode runWorkflowGraph(String graphJson, String workflowId, String initialStateJson,
      String persistenceHandle, DurableWorkflow.StepHandler step) {
    ensureOpen();
    Objects.requireNonNull(step, "step");
    // Rust invokes host step callbacks from Tokio's blocking pool.
    try (Arena arena = Arena.ofShared()) {
      JsonNode graph = JSON.readTree(graphJson);
      Map<String, ToolInvoker> handlers = new LinkedHashMap<>();
      for (JsonNode node : graph.path("nodes")) {
        String handler = node.path("handler").asText();
        if (!handler.isBlank()) handlers.put(handler, (input, ignored) -> step.run(handler, input));
        String compensate = node.path("compensate").asText();
        if (!compensate.isBlank()) handlers.put(compensate, (input, ignored) -> step.run(compensate, input));
      }
      HostToolBridge bridge = new HostToolBridge(handlers, null);
      ObjectNode request = JSON.createObjectNode();
      request.put("handle", persistenceHandle);
      request.put("workflow_id", workflowId);
      request.set("graph", graph);
      request.set("initial_state", JSON.readTree(initialStateJson));
      MemorySegment requestSegment = arena.allocateFrom(JSON.writeValueAsString(request));
      MemorySegment response = (MemorySegment) workflowGraphRun.invokeExact(requestSegment,
          bridge.toolStub(arena), bridge.releaseStub(arena), MemorySegment.NULL);
      JsonNode result = decodeAndFree(response);
      bridge.rethrowCallbackFailure();
      return result;
    } catch (Throwable error) {
      throw rethrow("Rust workflow graph execution failed", error);
    }
  }

  JsonNode runWorkflowCallbackStep(String requestJson, String stepName,
      Function<JsonNode, JsonNode> callback, CancellationToken cancellationToken) {
    ensureOpen();
    Objects.requireNonNull(callback, "callback");
    try (Arena arena = Arena.ofShared()) {
      Map<String, ToolInvoker> handlers = new LinkedHashMap<>();
      handlers.put(stepName, (input, ignored) -> callback.apply(input));
      HostToolBridge bridge = new HostToolBridge(handlers, cancellationToken);
      MemorySegment request = arena.allocateFrom(requestJson);
      MemorySegment response = (MemorySegment) workflowCallbackStepRun.invokeExact(request,
          bridge.toolStub(arena), bridge.releaseStub(arena), MemorySegment.NULL,
          (MemorySegment) (cancellationToken == null ? MemorySegment.NULL : cancellationToken.address()));
      JsonNode outcome = decodeAndFree(response);
      bridge.rethrowCallbackFailure();
      return outcome;
    } catch (Throwable error) {
      throw rethrow("Rust workflow callback step failed", error);
    }
  }

  JsonNode runTransactionalSideEffect(String requestJson, String toolName,
      String idempotencyKey,
      TransactionalSideEffectSupport.Executor execute,
      Function<String, ? extends CompletionStage<Optional<JsonNode>>> statusLookup) {
    ensureOpen();
    Objects.requireNonNull(execute, "execute");
    try (Arena arena = Arena.ofShared()) {
      Map<String, ToolInvoker> handlers = new LinkedHashMap<>();
      handlers.put(toolName, (arguments, ignored) ->
          awaitStage(execute.execute(toolName, arguments, idempotencyKey)));
      handlers.put("__ish_status_lookup", (arguments, ignored) -> {
        if (statusLookup == null) throw new IllegalStateException("Status lookup required but not provided");
        String key = arguments.path("idempotency_key").asText();
        Optional<JsonNode> found = awaitStage(statusLookup.apply(key));
        return found == null || found.isEmpty() ? JSON.getNodeFactory().nullNode() : found.get();
      });
      HostToolBridge bridge = new HostToolBridge(handlers, null);
      MemorySegment request = arena.allocateFrom(requestJson);
      MemorySegment response = (MemorySegment) transactionalSideEffectRun.invokeExact(request,
          bridge.toolStub(arena), bridge.releaseStub(arena), MemorySegment.NULL);
      JsonNode result = decodeAndFree(response);
      bridge.rethrowCallbackFailure();
      return result;
    } catch (Throwable error) {
      throw rethrow("Rust transactional side-effect execution failed", error);
    }
  }

  private static <T> T awaitStage(CompletionStage<T> stage) {
    return Objects.requireNonNull(stage, "host callback returned null CompletionStage")
        .toCompletableFuture().join();
  }

  private static final class StorageConnectorBridge implements AutoCloseable {
    private final StorageConnector connector;
    private final WorkflowPersistenceAdapter workflowAdapter;
    private final Arena arena = Arena.ofShared();
    private final Map<Long, Arena> resultArenas = new ConcurrentHashMap<>();
    private final MemorySegment callbackStub;
    private final MemorySegment freeStub;
    private final MemorySegment closeStub;

    StorageConnectorBridge(StorageConnector connector, WorkflowPersistenceAdapter adapter) {
      this.connector = connector;
      this.workflowAdapter = adapter;
      try {
        Linker linker = Linker.nativeLinker();
        MethodHandles.Lookup lookup = MethodHandles.lookup();
        MethodHandle callback = lookup.findVirtual(StorageConnectorBridge.class, "call",
            MethodType.methodType(int.class, MemorySegment.class, MemorySegment.class, MemorySegment.class)).bindTo(this);
        MethodHandle release = lookup.findVirtual(StorageConnectorBridge.class, "release",
            MethodType.methodType(void.class, MemorySegment.class, MemorySegment.class)).bindTo(this);
        MethodHandle onClose = lookup.findVirtual(StorageConnectorBridge.class, "onClose",
            MethodType.methodType(void.class, MemorySegment.class)).bindTo(this);
        callbackStub = linker.upcallStub(callback, FunctionDescriptor.of(ValueLayout.JAVA_INT,
            ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS), arena);
        freeStub = linker.upcallStub(release, FunctionDescriptor.ofVoid(ValueLayout.ADDRESS, ValueLayout.ADDRESS), arena);
        closeStub = linker.upcallStub(onClose, FunctionDescriptor.ofVoid(ValueLayout.ADDRESS), arena);
      } catch (Throwable error) { throw rethrow("Could not create storage connector callbacks", error); }
    }
    MemorySegment callbackStub() { return callbackStub; }
    MemorySegment freeStub() { return freeStub; }
    MemorySegment closeStub() { return closeStub; }

    private int call(MemorySegment requestPointer, MemorySegment responsePointer, MemorySegment userData) {
      String response;
      int status = 0;
      try {
        JsonNode request = JSON.readTree(readCString(requestPointer));
        String collection = request.path("collection").asText();
        String key = request.path("key").asText();
        response = switch (request.path("op").asText()) {
          case "workflow_adapter" -> {
            JsonNode arguments = request.path("arguments");
            yield switch (request.path("method").asText()) {
              case "get_step_result" -> JSON.writeValueAsString(workflowAdapter.getStepResult(arguments));
              case "claim_workflow_step" -> JSON.writeValueAsString(workflowAdapter.claimWorkflowStep(arguments));
              case "save_step_result" -> { workflowAdapter.saveStepResult(arguments); yield "null"; }
              default -> throw new IllegalArgumentException("Unknown workflow persistence callback");
            };
          }
          case "get" -> { JsonNode value = connector.get(collection, key); yield value == null ? "null" : JSON.writeValueAsString(value); }
          case "put" -> { connector.put(collection, key, request.path("record")); yield "null"; }
          case "put_if" -> JSON.writeValueAsString(connector.putIfUnsigned(collection, key, request.path("record"), request.path("expected_revision").isNumber() ? request.path("expected_revision").bigIntegerValue() : null));
          case "query" -> JSON.writeValueAsString(connector.queryWide(collection, request.path("filters"), request.path("order_by").isTextual() ? request.path("order_by").asText() : null, request.path("descending").asBoolean(), request.path("limit").isNumber() ? request.path("limit").bigIntegerValue() : null));
          case "delete" -> JSON.writeValueAsString(connector.delete(collection, key));
          default -> throw new IllegalArgumentException("Unknown storage operation " + request.path("op").asText());
        };
      } catch (Throwable error) {
        status = -1;
        try { response = JSON.writeValueAsString(Map.of("error", String.valueOf(error.getMessage()))); }
        catch (IOException ignored) { response = "{\"error\":\"storage callback failed\"}"; }
      }
      byte[] bytes = (response + "\0").getBytes(java.nio.charset.StandardCharsets.UTF_8);
      Arena resultArena = Arena.ofShared();
      MemorySegment result = resultArena.allocate(bytes.length, 1);
      result.copyFrom(MemorySegment.ofArray(bytes));
      resultArenas.put(result.address(), resultArena);
      responsePointer.reinterpret(ValueLayout.ADDRESS.byteSize()).set(ValueLayout.ADDRESS, 0, result);
      return status;
    }
    private void release(MemorySegment response, MemorySegment userData) {
      Arena resultArena = resultArenas.remove(response.address());
      if (resultArena != null) resultArena.close();
    }
    private void onClose(MemorySegment userData) {
      StorageConnectorBridge removed = STORAGE_CONNECTORS.remove(userData.address());
      if (removed != null) removed.close();
    }
    @Override public void close() { resultArenas.values().forEach(Arena::close); resultArenas.clear(); arena.close(); }
  }

  /** Return the full Rust ABI schema catalog or one operation's schema. */
  public JsonNode schema(String operation) {
    ObjectNode request = JSON.createObjectNode();
    if (operation != null) request.put("operation", operation);
    return invoke("abi.schema", request);
  }

  /** Validate a request payload against the Rust-published operation schema. */
  public JsonNode validate(String operation, JsonNode payload) {
    Objects.requireNonNull(operation, "operation");
    Objects.requireNonNull(payload, "payload");
    ObjectNode request = JSON.createObjectNode().put("operation", operation);
    request.set("payload", payload);
    return invoke("abi.validate", request);
  }

  /** Convenience wrapper for the Rust-owned agent.run operation. */
  public JsonNode runAgent(AgentRequest request) {
    Objects.requireNonNull(request, "request");
    if (request.lifecycleHook() != null || request.hasModelProvider())
      return runAgentCallbacksV2(request, null, null);
    if (request.hasHostTools()) return runAgentWithTools(request);
    return invoke("agent.run", request.toJson(this));
  }

  /**
   * Run on a worker thread so asynchronous lifecycle hooks can complete without blocking the
   * caller.
   */
  public CompletionStage<JsonNode> runAgentAsync(AgentRequest request) {
    Objects.requireNonNull(request, "request");
    return CompletableFuture.supplyAsync(() -> runAgent(request));
  }

  /** Run with cooperative cancellation propagated through Rust, including nested subagents. */
  public JsonNode runAgent(AgentRequest request, CancellationToken cancellationToken) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(cancellationToken, "cancellationToken");
    if (request.lifecycleHook() != null || request.hasModelProvider())
      return runAgentCallbacksV2(request, null, cancellationToken);
    if (request.hasHostTools()) return runAgentWithTools(request, cancellationToken);
    try (Arena arena = Arena.ofConfined()) {
      MemorySegment payload = arena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      MemorySegment response =
          (MemorySegment) runCancelable.invokeExact(payload, cancellationToken.address());
      return decodeAndFree(response);
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("Cancelable ISH agent run failed", e);
    }
  }

  /** Cancellable asynchronous run; cancel the supplied token to stop Rust and nested agents. */
  public CompletionStage<JsonNode> runAgentAsync(
      AgentRequest request, CancellationToken cancellationToken) {
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(cancellationToken, "cancellationToken");
    return CompletableFuture.supplyAsync(() -> runAgent(request, cancellationToken));
  }

  /** Run with host data-plane authorization. Callback exceptions fail closed. */
  public JsonNode runAgentWithPolicy(AgentRequest request, PolicyAuthorizer authorizer) {
    Objects.requireNonNull(authorizer, "authorizer");
    return runAgentWithPolicyDecision(
        request, input -> JSON.getNodeFactory().booleanNode(authorizer.authorize(input)), null);
  }

  /** Run with a reusable DataPlanePolicy callback. */
  public JsonNode runAgentWithPolicy(AgentRequest request, DataPlanePolicy policy) {
    return runAgentWithPolicyDecision(request, policy::evaluateHostCallback, null);
  }

  /** Run with host authorization and cooperative Rust cancellation. */
  public JsonNode runAgentWithPolicy(
      AgentRequest request, PolicyAuthorizer authorizer, CancellationToken cancellationToken) {
    Objects.requireNonNull(authorizer, "authorizer");
    Objects.requireNonNull(cancellationToken, "cancellationToken");
    return runAgentWithPolicyDecision(
        request,
        input -> JSON.getNodeFactory().booleanNode(authorizer.authorize(input)),
        cancellationToken);
  }

  /** Run with a reusable DataPlanePolicy callback and Rust cancellation. */
  public JsonNode runAgentWithPolicy(
      AgentRequest request, DataPlanePolicy policy, CancellationToken cancellationToken) {
    return runAgentWithPolicyDecision(
        request, input -> policy.evaluateHostCallback(input, cancellationToken), cancellationToken);
  }

  /** Run with an asynchronous host policy callback without blocking the calling thread. */
  public CompletionStage<JsonNode> runAgentWithPolicyAsync(
      AgentRequest request, DataPlanePolicy policy) {
    return runAgentWithPolicyAsync(request, policy, null);
  }

  /** Run with an asynchronous host policy callback without blocking the calling thread. */
  public CompletionStage<JsonNode> runAgentWithPolicyAsync(
      AgentRequest request, DataPlanePolicy policy, CancellationToken cancellationToken) {
    Objects.requireNonNull(policy, "policy");
    return CompletableFuture.supplyAsync(
        () -> runAgentWithPolicy(request, policy, cancellationToken));
  }

  /**
   * Run with an asynchronous policy callback; callback completion is awaited before Rust continues.
   */
  public CompletionStage<JsonNode> runAgentWithPolicyAsync(
      AgentRequest request, AsyncPolicyEvaluator evaluator) {
    return runAgentWithPolicyAsync(request, evaluator, null);
  }

  /**
   * Run with an asynchronous policy callback; callback completion is awaited before Rust continues.
   */
  public CompletionStage<JsonNode> runAgentWithPolicyAsync(
      AgentRequest request, AsyncPolicyEvaluator evaluator, CancellationToken cancellationToken) {
    Objects.requireNonNull(evaluator, "evaluator");
    return CompletableFuture.supplyAsync(
        () ->
            runAgentWithPolicyDecision(
                request,
                input ->
                    JSON.valueToTree(
                        awaitPolicyCallback(evaluator.evaluate(input), cancellationToken)),
                cancellationToken));
  }

  /** Stream with host authorization and optional native cancellation. */
  public JsonNode streamAgentWithPolicy(
      AgentRequest request,
      Consumer<JsonNode> onEvent,
      PolicyAuthorizer authorizer,
      CancellationToken cancellationToken) {
    Objects.requireNonNull(authorizer, "authorizer");
    return streamAgentWithPolicyDecision(
        request,
        onEvent,
        input -> JSON.getNodeFactory().booleanNode(authorizer.authorize(input)),
        cancellationToken);
  }

  /** Stream with a reusable DataPlanePolicy callback. */
  public JsonNode streamAgentWithPolicy(
      AgentRequest request,
      Consumer<JsonNode> onEvent,
      DataPlanePolicy policy,
      CancellationToken cancellationToken) {
    return streamAgentWithPolicyDecision(
        request,
        onEvent,
        input -> policy.evaluateHostCallback(input, cancellationToken),
        cancellationToken);
  }

  /** Stream with an asynchronous policy callback without blocking the calling thread. */
  public CompletionStage<JsonNode> streamAgentWithPolicyAsync(
      AgentRequest request, Consumer<JsonNode> onEvent, DataPlanePolicy policy) {
    return streamAgentWithPolicyAsync(request, onEvent, policy, null);
  }

  /** Stream with an asynchronous policy callback without blocking the calling thread. */
  public CompletionStage<JsonNode> streamAgentWithPolicyAsync(
      AgentRequest request,
      Consumer<JsonNode> onEvent,
      DataPlanePolicy policy,
      CancellationToken cancellationToken) {
    Objects.requireNonNull(policy, "policy");
    return CompletableFuture.supplyAsync(
        () -> streamAgentWithPolicy(request, onEvent, policy, cancellationToken));
  }

  /**
   * Stream with an asynchronous policy callback; event callbacks remain ordered and synchronous.
   */
  public CompletionStage<JsonNode> streamAgentWithPolicyAsync(
      AgentRequest request, Consumer<JsonNode> onEvent, AsyncPolicyEvaluator evaluator) {
    return streamAgentWithPolicyAsync(request, onEvent, evaluator, null);
  }

  /**
   * Stream with an asynchronous policy callback; event callbacks remain ordered and synchronous.
   */
  public CompletionStage<JsonNode> streamAgentWithPolicyAsync(
      AgentRequest request,
      Consumer<JsonNode> onEvent,
      AsyncPolicyEvaluator evaluator,
      CancellationToken cancellationToken) {
    Objects.requireNonNull(evaluator, "evaluator");
    return CompletableFuture.supplyAsync(
        () ->
            streamAgentWithPolicyDecision(
                request,
                onEvent,
                input ->
                    JSON.valueToTree(
                        awaitPolicyCallback(evaluator.evaluate(input), cancellationToken)),
                cancellationToken));
  }

  private static Object awaitPolicyCallback(
      CompletionStage<?> stage, CancellationToken cancellationToken) {
    var future = stage.toCompletableFuture();
    while (true) {
      if (cancellationToken != null && cancellationToken.isCancelled()) {
        future.cancel(true);
        throw new IshException("StreamCancelled: execution cancelled");
      }
      try {
        return future.get(20, java.util.concurrent.TimeUnit.MILLISECONDS);
      } catch (java.util.concurrent.TimeoutException ignored) {
      } catch (InterruptedException error) {
        Thread.currentThread().interrupt();
        throw new IshException("Asynchronous policy evaluation was interrupted", error);
      } catch (java.util.concurrent.ExecutionException error) {
        Throwable cause = error.getCause();
        if (cause instanceof RuntimeException runtime) throw runtime;
        throw new IshException("Asynchronous policy evaluation failed", cause);
      }
    }
  }

  private JsonNode runAgentWithPolicyDecision(
      AgentRequest request,
      PolicyDecisionEvaluator evaluator,
      CancellationToken cancellationToken) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(evaluator, "evaluator");
    if (request.lifecycleHook() != null)
      return runAgentCallbacksV2(request, evaluator, cancellationToken);
    // ISH may invoke these stubs on Tokio worker threads, so their lifetime
    // must not be confined to the Java thread making the downcall.
    try (Arena arena = Arena.ofShared()) {
      PolicyDecisionBridge bridge = new PolicyDecisionBridge(evaluator);
      MemorySegment callback = bridge.stub(arena);
      MemorySegment release = bridge.releaseStub(arena);
      MemorySegment payload = arena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      HostToolBridge tools =
          request.hasHostTools()
              ? new HostToolBridge(request.hostTools(), cancellationToken)
              : null;
      MemorySegment response;
      if (tools == null) {
        response =
            cancellationToken == null
                ? (MemorySegment)
                    runWithPolicyDecision.invokeExact(
                        payload, callback, release, MemorySegment.NULL)
                : (MemorySegment)
                    runWithPolicyDecisionCancelable.invokeExact(
                        payload,
                        callback,
                        release,
                        MemorySegment.NULL,
                        cancellationToken.address());
      } else {
        MemorySegment toolStub = tools.toolStub(arena);
        MemorySegment releaseTool = tools.releaseStub(arena);
        response =
            cancellationToken == null
                ? (MemorySegment)
                    runWithPolicyDecisionAndTools.invokeExact(
                        payload, callback, release, toolStub, releaseTool, MemorySegment.NULL)
                : (MemorySegment)
                    runWithPolicyDecisionAndToolsCancelable.invokeExact(
                        payload,
                        callback,
                        release,
                        toolStub,
                        releaseTool,
                        MemorySegment.NULL,
                        cancellationToken.address());
      }
      JsonNode result;
      try {
        result = decodeAndFree(response);
      } catch (RuntimeException error) {
        bridge.rethrowCallbackFailure();
        if (tools != null) tools.rethrowCallbackFailure();
        throw error;
      }
      bridge.rethrowCallbackFailure();
      if (tools != null) tools.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH agent run with policy decisions failed", e);
    }
  }

  private JsonNode streamAgentWithPolicyDecision(
      AgentRequest request,
      Consumer<JsonNode> onEvent,
      PolicyDecisionEvaluator evaluator,
      CancellationToken cancellationToken) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(onEvent, "onEvent");
    Objects.requireNonNull(evaluator, "evaluator");
    if (request.lifecycleHook() != null)
      return streamCallbacksV2(request, onEvent, evaluator, cancellationToken);
    try (Arena arena = Arena.ofShared()) {
      CallbackBridge events = new CallbackBridge(onEvent);
      PolicyDecisionBridge policyBridge = new PolicyDecisionBridge(evaluator);
      MemorySegment eventStub = callbackStub(arena, events);
      MemorySegment policyStub = policyBridge.stub(arena);
      MemorySegment releaseStub = policyBridge.releaseStub(arena);
      MemorySegment payload = arena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      HostToolBridge tools =
          request.hasHostTools()
              ? new HostToolBridge(request.hostTools(), cancellationToken)
              : null;
      MemorySegment response;
      if (tools == null) {
        response =
            cancellationToken == null
                ? (MemorySegment)
                    streamWithPolicyDecision.invokeExact(
                        payload, eventStub, policyStub, releaseStub, MemorySegment.NULL)
                : (MemorySegment)
                    streamWithPolicyDecisionCancelable.invokeExact(
                        payload,
                        eventStub,
                        policyStub,
                        releaseStub,
                        MemorySegment.NULL,
                        cancellationToken.address());
      } else {
        MemorySegment toolStub = tools.toolStub(arena);
        MemorySegment releaseTool = tools.releaseStub(arena);
        response =
            cancellationToken == null
                ? (MemorySegment)
                    streamWithPolicyDecisionAndTools.invokeExact(
                        payload,
                        eventStub,
                        policyStub,
                        releaseStub,
                        toolStub,
                        releaseTool,
                        MemorySegment.NULL)
                : (MemorySegment)
                    streamWithPolicyDecisionAndToolsCancelable.invokeExact(
                        payload,
                        eventStub,
                        policyStub,
                        releaseStub,
                        toolStub,
                        releaseTool,
                        MemorySegment.NULL,
                        cancellationToken.address());
      }
      JsonNode result;
      try {
        result = decodeAndFree(response);
      } catch (RuntimeException error) {
        events.rethrowCallbackFailure();
        policyBridge.rethrowCallbackFailure();
        if (tools != null) tools.rethrowCallbackFailure();
        throw error;
      }
      events.rethrowCallbackFailure();
      policyBridge.rethrowCallbackFailure();
      if (tools != null) tools.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH stream with policy decisions failed", e);
    }
  }

  private JsonNode runAgentCallbacksV2(
      AgentRequest request,
      PolicyDecisionEvaluator evaluator,
      CancellationToken cancellationToken) {
    ensureOpen();
    try (Arena arena = Arena.ofShared()) {
      MemorySegment payload = arena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      LifecycleBridge lifecycle = new LifecycleBridge(request.lifecycleHook());
      MemorySegment lifecycleStub = lifecycle.stub(arena);
      MemorySegment lifecycleRelease = lifecycle.releaseStub(arena);
      PolicyDecisionBridge policy = evaluator == null ? null : new PolicyDecisionBridge(evaluator);
      MemorySegment policyStub = policy == null ? MemorySegment.NULL : policy.stub(arena);
      MemorySegment policyRelease = policy == null ? MemorySegment.NULL : policy.releaseStub(arena);
      HostToolBridge tools =
          request.hasHostTools()
              ? new HostToolBridge(request.hostTools(), cancellationToken)
              : null;
      HostModelBridge model =
          request.hasModelProvider() ? new HostModelBridge(request.modelProvider()) : null;
      MemorySegment toolStub = tools == null ? MemorySegment.NULL : tools.toolStub(arena);
      MemorySegment toolRelease = tools == null ? MemorySegment.NULL : tools.releaseStub(arena);
      MemorySegment modelStub = model == null ? MemorySegment.NULL : model.stub(arena);
      MemorySegment modelRelease = model == null ? MemorySegment.NULL : model.releaseStub(arena);
      MemorySegment response;
      if (model != null) {
        if (runCallbacksV3 == null || runCallbacksV3Cancelable == null)
          throw new IllegalStateException("The loaded Rust library does not support host model callbacks.");
        response = cancellationToken == null
            ? (MemorySegment) runCallbacksV3.invokeExact(
                payload, MemorySegment.NULL, policyStub, policyRelease, toolStub, toolRelease,
                lifecycleStub, lifecycleRelease, modelStub, modelRelease, MemorySegment.NULL)
            : (MemorySegment) runCallbacksV3Cancelable.invokeExact(
                payload, MemorySegment.NULL, policyStub, policyRelease, toolStub, toolRelease,
                lifecycleStub, lifecycleRelease, modelStub, modelRelease, MemorySegment.NULL,
                cancellationToken.address());
      } else {
        response = cancellationToken == null
            ? (MemorySegment) runCallbacksV2.invokeExact(
                payload, MemorySegment.NULL, policyStub, policyRelease, toolStub, toolRelease,
                lifecycleStub, lifecycleRelease, MemorySegment.NULL)
            : (MemorySegment) runCallbacksV2Cancelable.invokeExact(
                payload, MemorySegment.NULL, policyStub, policyRelease, toolStub, toolRelease,
                lifecycleStub, lifecycleRelease, MemorySegment.NULL, cancellationToken.address());
      }
      JsonNode result;
      try {
        result = decodeAndFree(response);
      } catch (RuntimeException error) {
        lifecycle.rethrowCallbackFailure();
        if (policy != null) policy.rethrowCallbackFailure();
        if (tools != null) tools.rethrowCallbackFailure();
        if (model != null) model.rethrowCallbackFailure();
        throw error;
      }
      lifecycle.rethrowCallbackFailure();
      if (policy != null) policy.rethrowCallbackFailure();
      if (tools != null) tools.rethrowCallbackFailure();
      if (model != null) model.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH agent run with shared lifecycle callbacks failed", e);
    }
  }

  private JsonNode streamCallbacksV2(
      AgentRequest request,
      Consumer<JsonNode> onEvent,
      PolicyDecisionEvaluator evaluator,
      CancellationToken cancellationToken) {
    ensureOpen();
    try (Arena arena = Arena.ofShared()) {
      CallbackBridge events = new CallbackBridge(onEvent);
      MemorySegment eventStub = callbackStub(arena, events);
      LifecycleBridge lifecycle = new LifecycleBridge(request.lifecycleHook());
      MemorySegment lifecycleStub = lifecycle.stub(arena);
      MemorySegment lifecycleRelease = lifecycle.releaseStub(arena);
      PolicyDecisionBridge policy = evaluator == null ? null : new PolicyDecisionBridge(evaluator);
      MemorySegment policyStub = policy == null ? MemorySegment.NULL : policy.stub(arena);
      MemorySegment policyRelease = policy == null ? MemorySegment.NULL : policy.releaseStub(arena);
      HostToolBridge tools =
          request.hasHostTools()
              ? new HostToolBridge(request.hostTools(), cancellationToken)
              : null;
      HostModelBridge model =
          request.hasModelProvider() ? new HostModelBridge(request.modelProvider()) : null;
      MemorySegment toolStub = tools == null ? MemorySegment.NULL : tools.toolStub(arena);
      MemorySegment toolRelease = tools == null ? MemorySegment.NULL : tools.releaseStub(arena);
      MemorySegment modelStub = model == null ? MemorySegment.NULL : model.stub(arena);
      MemorySegment modelRelease = model == null ? MemorySegment.NULL : model.releaseStub(arena);
      MemorySegment payload = arena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      MemorySegment response;
      if (model != null) {
        if (streamCallbacksV3 == null || streamCallbacksV3Cancelable == null)
          throw new IllegalStateException("The loaded Rust library does not support host model callbacks.");
        response = cancellationToken == null
            ? (MemorySegment) streamCallbacksV3.invokeExact(
                payload, eventStub, MemorySegment.NULL, policyStub, policyRelease,
                toolStub, toolRelease, lifecycleStub, lifecycleRelease, modelStub, modelRelease,
                MemorySegment.NULL)
            : (MemorySegment) streamCallbacksV3Cancelable.invokeExact(
                payload, eventStub, MemorySegment.NULL, policyStub, policyRelease,
                toolStub, toolRelease, lifecycleStub, lifecycleRelease, modelStub, modelRelease,
                MemorySegment.NULL, cancellationToken.address());
      } else {
        response = cancellationToken == null
            ? (MemorySegment) streamCallbacksV2.invokeExact(
                payload, eventStub, MemorySegment.NULL, policyStub, policyRelease,
                toolStub, toolRelease, lifecycleStub, lifecycleRelease, MemorySegment.NULL)
            : (MemorySegment) streamCallbacksV2Cancelable.invokeExact(
                payload, eventStub, MemorySegment.NULL, policyStub, policyRelease,
                toolStub, toolRelease, lifecycleStub, lifecycleRelease, MemorySegment.NULL,
                cancellationToken.address());
      }
      JsonNode result;
      try {
        result = decodeAndFree(response);
      } catch (RuntimeException error) {
        events.rethrowCallbackFailure();
        lifecycle.rethrowCallbackFailure();
        if (policy != null) policy.rethrowCallbackFailure();
        if (tools != null) tools.rethrowCallbackFailure();
        if (model != null) model.rethrowCallbackFailure();
        throw error;
      }
      events.rethrowCallbackFailure();
      lifecycle.rethrowCallbackFailure();
      if (policy != null) policy.rethrowCallbackFailure();
      if (tools != null) tools.rethrowCallbackFailure();
      if (model != null) model.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH stream with shared lifecycle callbacks failed", e);
    }
  }

  private JsonNode runAgentWithTools(AgentRequest request) {
    ensureOpen();
    try (Arena callArena = Arena.ofShared()) {
      MemorySegment payload = callArena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      HostToolBridge bridge = new HostToolBridge(request.hostTools(), null);
      MemorySegment callback = bridge.toolStub(callArena);
      MemorySegment release = bridge.releaseStub(callArena);
      MemorySegment response =
          (MemorySegment) runWithTools.invokeExact(payload, callback, release, MemorySegment.NULL);
      JsonNode result = decodeAndFree(response);
      bridge.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH agent run with host tools failed", e);
    }
  }

  private JsonNode runAgentWithTools(AgentRequest request, CancellationToken cancellationToken) {
    ensureOpen();
    try (Arena arena = Arena.ofShared()) {
      MemorySegment payload = arena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      HostToolBridge bridge = new HostToolBridge(request.hostTools(), cancellationToken);
      MemorySegment callback = bridge.toolStub(arena);
      MemorySegment release = bridge.releaseStub(arena);
      MemorySegment response =
          (MemorySegment)
              runWithToolsCancelable.invokeExact(
                  payload, callback, release, MemorySegment.NULL, cancellationToken.address());
      JsonNode result = decodeAndFree(response);
      bridge.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("Cancelable ISH agent run with host tools failed", e);
    }
  }

  /** Stream agent events. The callback runs synchronously on the native calling thread. */
  public JsonNode streamAgent(AgentRequest request, Consumer<JsonNode> onEvent) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(onEvent, "onEvent");
    if (request.lifecycleHook() != null || request.hasModelProvider())
      return streamCallbacksV2(request, onEvent, null, null);
    if (request.hasHostTools()) return streamAgentWithTools(request, onEvent, null);
    try (Arena callArena = Arena.ofShared()) {
      CallbackBridge bridge = new CallbackBridge(onEvent);
      MemorySegment callback = callbackStub(callArena, bridge);
      MemorySegment payload = callArena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      MemorySegment response =
          (MemorySegment) stream.invokeExact(payload, callback, MemorySegment.NULL);
      JsonNode result = decodeAndFree(response);
      bridge.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH stream failed", e);
    }
  }

  /** Stream without blocking the calling thread; callbacks stay ordered on the worker thread. */
  public CompletionStage<JsonNode> streamAgentAsync(
      AgentRequest request, Consumer<JsonNode> onEvent) {
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(onEvent, "onEvent");
    return CompletableFuture.supplyAsync(() -> streamAgent(request, onEvent));
  }

  private JsonNode streamAgentWithTools(
      AgentRequest request, Consumer<JsonNode> onEvent, CancellationToken cancellationToken) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(onEvent, "onEvent");
    try (Arena callArena = Arena.ofShared()) {
      CallbackBridge events = new CallbackBridge(onEvent);
      MemorySegment eventStub = callbackStub(callArena, events);
      HostToolBridge tools = new HostToolBridge(request.hostTools(), cancellationToken);
      MemorySegment toolStub = tools.toolStub(callArena);
      MemorySegment releaseStub = tools.releaseStub(callArena);
      MemorySegment payload = callArena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      MemorySegment response;
      if (cancellationToken == null) {
        response =
            (MemorySegment)
                streamWithTools.invokeExact(
                    payload, eventStub, toolStub, releaseStub, MemorySegment.NULL);
      } else {
        response =
            (MemorySegment)
                streamWithToolsCancelable.invokeExact(
                    payload,
                    eventStub,
                    toolStub,
                    releaseStub,
                    MemorySegment.NULL,
                    cancellationToken.address());
      }
      JsonNode result = decodeAndFree(response);
      events.rethrowCallbackFailure();
      tools.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("ISH stream with host tools failed", e);
    }
  }

  /**
   * Start a cancelable stream. The returned token may be cancelled from another thread and must be
   * closed after the stream call has completed.
   */
  public CancellationToken newCancellationToken() {
    ensureOpen();
    try {
      MemorySegment address = (MemorySegment) tokenNew.invokeExact();
      if (address.equals(MemorySegment.NULL)) {
        throw new IshException("Native ISH cancellation token allocation failed");
      }
      return new CancellationToken(address);
    } catch (Throwable e) {
      throw rethrow("Could not allocate cancellation token", e);
    }
  }

  /** Stream agent events with a cancellation token owned by this client. */
  public JsonNode streamAgent(
      AgentRequest request, Consumer<JsonNode> onEvent, CancellationToken cancellationToken) {
    ensureOpen();
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(onEvent, "onEvent");
    Objects.requireNonNull(cancellationToken, "cancellationToken");
    if (request.lifecycleHook() != null || request.hasModelProvider())
      return streamCallbacksV2(request, onEvent, null, cancellationToken);
    if (request.hasHostTools()) return streamAgentWithTools(request, onEvent, cancellationToken);
    try (Arena callArena = Arena.ofShared()) {
      CallbackBridge bridge = new CallbackBridge(onEvent);
      MemorySegment callback = callbackStub(callArena, bridge);
      MemorySegment payload = callArena.allocateFrom(JSON.writeValueAsString(request.toJson(this)));
      MemorySegment response =
          (MemorySegment)
              streamCancelable.invokeExact(
                  payload, callback, MemorySegment.NULL, cancellationToken.address());
      JsonNode result = decodeAndFree(response);
      bridge.rethrowCallbackFailure();
      return result;
    } catch (IOException e) {
      throw new IshException("Could not encode ISH request", e);
    } catch (Throwable e) {
      throw rethrow("Cancelable ISH stream failed", e);
    }
  }

  /** Cancellable stream without blocking the caller; cancel the token to stop Rust execution. */
  public CompletionStage<JsonNode> streamAgentAsync(
      AgentRequest request, Consumer<JsonNode> onEvent, CancellationToken cancellationToken) {
    Objects.requireNonNull(request, "request");
    Objects.requireNonNull(onEvent, "onEvent");
    Objects.requireNonNull(cancellationToken, "cancellationToken");
    return CompletableFuture.supplyAsync(() -> streamAgent(request, onEvent, cancellationToken));
  }

  @Override
  public synchronized void close() {
    if (!closed) {
      closed = true;
    }
  }

  private MemorySegment callbackStub(Arena arena, CallbackBridge bridge) throws Throwable {
    MethodHandle target =
        MethodHandles.lookup()
            .findVirtual(
                CallbackBridge.class,
                "accept",
                MethodType.methodType(void.class, MemorySegment.class, MemorySegment.class))
            .bindTo(bridge);
    return Linker.nativeLinker()
        .upcallStub(
            target, FunctionDescriptor.ofVoid(ValueLayout.ADDRESS, ValueLayout.ADDRESS), arena);
  }

  private JsonNode decodeAndFree(MemorySegment response) {
    if (response == null || response.equals(MemorySegment.NULL)) {
      throw new IshException("ISH returned a null response pointer");
    }
    try {
      // C returns an allocated NUL-terminated string. FFM models the
      // returned address with a zero-length segment, so provide a
      // bounded view before decoding it.
      String text = readCString(response);
      JsonNode envelope = JSON.readTree(text);
      if (envelope == null || !envelope.isObject()) {
        throw new IshException("ISH returned a malformed JSON envelope");
      }
      if (!envelope.path("ok").asBoolean(false)) {
        throw new IshException(
            envelope.path("error").asText("Unknown ISH error"),
            envelope.path("code").asText(null),
            envelope.get("details"));
      }
      return envelope.path("data");
    } catch (IOException e) {
      throw new IshException("ISH returned invalid JSON", e);
    } finally {
      try {
        free.invokeExact(response);
      } catch (Throwable e) {
        throw rethrow("Could not release ISH response memory", e);
      }
    }
  }

  private static String readCString(MemorySegment pointer) {
    if (pointer == null || pointer.equals(MemorySegment.NULL)) {
      throw new IshException("ISH supplied a null UTF-8 string pointer");
    }
    return pointer.reinterpret(64L * 1024 * 1024).getString(0);
  }

  private MethodHandle downcall(Linker linker, String name, FunctionDescriptor descriptor) {
    MemorySegment symbol =
        symbols
            .find(name)
            .orElseThrow(() -> new IllegalStateException("ISH library is missing symbol " + name));
    return linker.downcallHandle(symbol, descriptor);
  }

  private MethodHandle downcallOptional(Linker linker, String name, FunctionDescriptor descriptor) {
    return symbols.find(name).map(symbol -> linker.downcallHandle(symbol, descriptor)).orElse(null);
  }

  private static FunctionDescriptor addressDescriptor(int argumentCount) {
    MemoryLayout[] arguments = new MemoryLayout[argumentCount];
    java.util.Arrays.fill(arguments, ValueLayout.ADDRESS);
    return FunctionDescriptor.of(ValueLayout.ADDRESS, arguments);
  }

  private void checkAbiMajor() {
    try {
      int version = (int) abiVersion.invokeExact();
      int major = (version >>> 16) & 0xffff;
      if (major != EXPECTED_ABI_MAJOR) {
        throw new IllegalStateException(
            "Unsupported ISH ABI major " + major + " (expected " + EXPECTED_ABI_MAJOR + ")");
      }
    } catch (Throwable e) {
      throw rethrow("Could not read ISH ABI version", e);
    }
  }

  private void ensureOpen() {
    if (closed) {
      throw new IllegalStateException("IshClient is closed");
    }
  }

  private static RuntimeException rethrow(String message, Throwable cause) {
    if (cause instanceof RuntimeException runtimeException) {
      return runtimeException;
    }
    return new IshException(message, cause);
  }

  private final class CallbackBridge {
    private final Consumer<JsonNode> callback;
    private volatile Throwable failure;

    private CallbackBridge(Consumer<JsonNode> callback) {
      this.callback = callback;
    }

    @SuppressWarnings("unused")
    private void accept(MemorySegment eventJson, MemorySegment ignoredUserData) {
      try {
        callback.accept(JSON.readTree(readCString(eventJson)));
      } catch (Throwable throwable) {
        // Never unwind through C. Surface callback failures after the native call returns.
        failure = throwable;
      }
    }

    private void rethrowCallbackFailure() {
      if (failure != null) {
        throw new IshException("ISH stream event callback failed", failure);
      }
    }
  }

  @FunctionalInterface
  public interface ToolHandler {
    Object invoke(JsonNode arguments) throws Exception;
  }

  /** Host-language child-agent callback used by {@link AgentSubagent}. */
  @FunctionalInterface
  public interface HostSubagentHandler {
    Object invoke(JsonNode arguments, CancellationToken cancellationToken) throws Exception;
  }

  /** Host-language decision for a Rust data-plane authorization request. */
  @FunctionalInterface
  public interface PolicyAuthorizer {
    boolean authorize(JsonNode request) throws Exception;
  }

  /** Asynchronous policy decision callback used by the async run and stream overloads. */
  @FunctionalInterface
  public interface AsyncPolicyEvaluator {
    CompletionStage<?> evaluate(JsonNode request) throws Exception;
  }

  @FunctionalInterface
  private interface PolicyDecisionEvaluator {
    JsonNode evaluate(JsonNode request) throws Exception;
  }

  /** An asynchronous Java tool body; Rust still owns tool scheduling. */
  @FunctionalInterface
  public interface AsyncToolHandler {
    CompletionStage<?> invoke(JsonNode arguments) throws Exception;
  }

  /** Host model provider invoked with messages, tools, output schema, and model options from Rust. */
  @FunctionalInterface
  public interface HostModelProvider {
    Object generate(JsonNode request) throws Exception;
  }

  /** Awaitable host model provider used by asynchronous agent methods. */
  @FunctionalInterface
  public interface AsyncHostModelProvider {
    CompletionStage<?> generate(JsonNode request) throws Exception;
  }

  /** Host tool callback that receives the run token when the caller enables cancellation. */
  @FunctionalInterface
  public interface CancellableToolHandler {
    Object invoke(JsonNode arguments, CancellationToken cancellationToken) throws Exception;
  }

  /** Awaitable host tool callback that receives the run token when cancellation is enabled. */
  @FunctionalInterface
  public interface CancellableAsyncToolHandler {
    CompletionStage<?> invoke(JsonNode arguments, CancellationToken cancellationToken)
        throws Exception;
  }

  @FunctionalInterface
  private interface ToolInvoker {
    Object invoke(JsonNode arguments, CancellationToken cancellationToken) throws Exception;
  }

  private static final class PolicyBridge {
    private static final FunctionDescriptor POLICY_CALLBACK =
        FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private final PolicyAuthorizer callback;
    private volatile Throwable failure;

    private PolicyBridge(PolicyAuthorizer callback) {
      this.callback = callback;
    }

    MemorySegment stub(Arena arena) {
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    PolicyBridge.class,
                    "authorize",
                    MethodType.methodType(int.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, POLICY_CALLBACK, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java policy callback", e);
      }
    }

    @SuppressWarnings("unused")
    private int authorize(MemorySegment requestPointer, MemorySegment ignoredUserData) {
      try {
        return callback.authorize(JSON.readTree(readCString(requestPointer))) ? 1 : 0;
      } catch (Throwable throwable) {
        failure = throwable;
        return -1;
      }
    }

    private void rethrowCallbackFailure() {
      if (failure != null) throw policyCallbackException(failure);
    }
  }

  private static final class PolicyDecisionBridge {
    private static final FunctionDescriptor POLICY_CALLBACK =
        FunctionDescriptor.of(
            ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private static final FunctionDescriptor POLICY_RELEASE =
        FunctionDescriptor.ofVoid(ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private final PolicyDecisionEvaluator callback;
    private final Map<Long, Arena> resultArenas = new ConcurrentHashMap<>();
    private volatile Throwable failure;

    private PolicyDecisionBridge(PolicyDecisionEvaluator callback) {
      this.callback = callback;
    }

    MemorySegment stub(Arena arena) {
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    PolicyDecisionBridge.class,
                    "decide",
                    MethodType.methodType(
                        int.class, MemorySegment.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, POLICY_CALLBACK, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java policy-decision callback", e);
      }
    }

    MemorySegment releaseStub(Arena arena) {
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    PolicyDecisionBridge.class,
                    "release",
                    MethodType.methodType(void.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, POLICY_RELEASE, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java policy-result release callback", e);
      }
    }

    @SuppressWarnings("unused")
    private int decide(
        MemorySegment requestPointer, MemorySegment resultPointer, MemorySegment ignoredUserData) {
      try {
        JsonNode request = JSON.readTree(readCString(requestPointer));
        JsonNode decision = Objects.requireNonNull(callback.evaluate(request), "policy decision");
        Arena resultArena = Arena.ofShared();
        MemorySegment encoded = resultArena.allocateFrom(JSON.writeValueAsString(decision));
        resultArenas.put(encoded.address(), resultArena);
        resultPointer
            .reinterpret(ValueLayout.ADDRESS.byteSize())
            .set(ValueLayout.ADDRESS, 0, encoded);
        return 0;
      } catch (Throwable throwable) {
        failure = throwable;
        return -1;
      }
    }

    @SuppressWarnings("unused")
    private void release(MemorySegment resultPointer, MemorySegment ignoredUserData) {
      if (resultPointer == null || resultPointer.equals(MemorySegment.NULL)) return;
      Arena resultArena = resultArenas.remove(resultPointer.address());
      if (resultArena != null) resultArena.close();
    }

    private void rethrowCallbackFailure() {
      if (failure != null) throw policyCallbackException(failure);
    }
  }

  private static IshException policyCallbackException(Throwable failure) {
    for (Throwable cause = failure; cause != null; cause = cause.getCause()) {
      if (cause.getMessage() != null && cause.getMessage().startsWith("StreamCancelled:"))
        return new IshException(cause.getMessage(), failure);
    }
    return new IshException("ISH policy callback failed", failure);
  }

  private static final class LifecycleBridge {
    private static final FunctionDescriptor CALLBACK =
        FunctionDescriptor.of(
            ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private static final FunctionDescriptor RELEASE =
        FunctionDescriptor.ofVoid(ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private final Function<JsonNode, JsonNode> callback;
    private final Map<Long, Arena> resultArenas = new ConcurrentHashMap<>();
    private volatile Throwable failure;

    private LifecycleBridge(Function<JsonNode, JsonNode> callback) {
      this.callback = callback;
    }

    MemorySegment stub(Arena arena) {
      if (callback == null) return MemorySegment.NULL;
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    LifecycleBridge.class,
                    "dispatch",
                    MethodType.methodType(
                        int.class, MemorySegment.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, CALLBACK, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java lifecycle callback", e);
      }
    }

    MemorySegment releaseStub(Arena arena) {
      if (callback == null) return MemorySegment.NULL;
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    LifecycleBridge.class,
                    "release",
                    MethodType.methodType(void.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, RELEASE, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException(
            "Could not create Java lifecycle result release callback", e);
      }
    }

    @SuppressWarnings("unused")
    private int dispatch(
        MemorySegment requestPointer, MemorySegment resultPointer, MemorySegment ignoredUserData) {
      boolean bestEffortLifecycleFailure = false;
      try {
        JsonNode request = JSON.readTree(readCString(requestPointer));
        String event = request.path("event").asText();
        bestEffortLifecycleFailure = "model_chunk".equals(event) || "model_error".equals(event);
        JsonNode replacement = callback.apply(request);
        if (replacement == null || replacement.isNull()) return 1;
        Arena resultArena = Arena.ofShared();
        MemorySegment encoded = resultArena.allocateFrom(JSON.writeValueAsString(replacement));
        resultArenas.put(encoded.address(), resultArena);
        resultPointer
            .reinterpret(ValueLayout.ADDRESS.byteSize())
            .set(ValueLayout.ADDRESS, 0, encoded);
        return 0;
      } catch (Throwable throwable) {
        if (!bestEffortLifecycleFailure) failure = throwable;
        return -1;
      }
    }

    @SuppressWarnings("unused")
    private void release(MemorySegment resultPointer, MemorySegment ignoredUserData) {
      if (resultPointer == null || resultPointer.equals(MemorySegment.NULL)) return;
      Arena resultArena = resultArenas.remove(resultPointer.address());
      if (resultArena != null) resultArena.close();
    }

    private void rethrowCallbackFailure() {
      if (failure != null) throw new IshException("ISH lifecycle callback failed", failure);
    }
  }

  private static final class HostModelBridge {
    private static final FunctionDescriptor MODEL_CALLBACK =
        FunctionDescriptor.of(
            ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private static final FunctionDescriptor MODEL_RELEASE =
        FunctionDescriptor.ofVoid(ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private final HostModelProvider callback;
    private final Map<Long, Arena> resultArenas = new ConcurrentHashMap<>();
    private volatile Throwable failure;

    private HostModelBridge(HostModelProvider callback) {
      this.callback = callback;
    }

    MemorySegment stub(Arena arena) {
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    HostModelBridge.class,
                    "generate",
                    MethodType.methodType(
                        int.class, MemorySegment.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, MODEL_CALLBACK, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java host model callback", e);
      }
    }

    MemorySegment releaseStub(Arena arena) {
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    HostModelBridge.class,
                    "release",
                    MethodType.methodType(void.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, MODEL_RELEASE, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java model-result release callback", e);
      }
    }

    @SuppressWarnings("unused")
    private int generate(
        MemorySegment requestPointer, MemorySegment resultPointer, MemorySegment ignoredUserData) {
      try {
        JsonNode request = JSON.readTree(readCString(requestPointer));
        Object response = Objects.requireNonNull(callback.generate(request), "host model response");
        Arena resultArena = Arena.ofShared();
        MemorySegment encoded = resultArena.allocateFrom(JSON.writeValueAsString(response));
        resultArenas.put(encoded.address(), resultArena);
        resultPointer
            .reinterpret(ValueLayout.ADDRESS.byteSize())
            .set(ValueLayout.ADDRESS, 0, encoded);
        return 0;
      } catch (Throwable throwable) {
        failure = throwable;
        Arena resultArena = Arena.ofShared();
        MemorySegment encoded = resultArena.allocateFrom(throwable.getMessage() == null
            ? throwable.getClass().getSimpleName() : throwable.getMessage());
        resultArenas.put(encoded.address(), resultArena);
        resultPointer
            .reinterpret(ValueLayout.ADDRESS.byteSize())
            .set(ValueLayout.ADDRESS, 0, encoded);
        return -1;
      }
    }

    @SuppressWarnings("unused")
    private void release(MemorySegment resultPointer, MemorySegment ignoredUserData) {
      Arena resultArena = resultArenas.remove(resultPointer.address());
      if (resultArena != null) resultArena.close();
    }

    private void rethrowCallbackFailure() {
      if (failure != null) throw new IshException("Java host model callback failed", failure);
    }
  }

  private static final class HostToolBridge {
    private static final FunctionDescriptor TOOL_CALLBACK =
        FunctionDescriptor.of(
            ValueLayout.JAVA_INT,
            ValueLayout.ADDRESS,
            ValueLayout.ADDRESS,
            ValueLayout.ADDRESS,
            ValueLayout.ADDRESS);
    private static final FunctionDescriptor TOOL_RELEASE =
        FunctionDescriptor.ofVoid(ValueLayout.ADDRESS, ValueLayout.ADDRESS);
    private final Map<String, ToolInvoker> handlers;
    private final CancellationToken cancellationToken;
    private final ConcurrentHashMap<Long, Arena> resultArenas = new ConcurrentHashMap<>();
    private volatile Throwable callbackFailure;

    private HostToolBridge(Map<String, ToolInvoker> handlers, CancellationToken cancellationToken) {
      this.handlers = handlers;
      this.cancellationToken = cancellationToken;
    }

    MemorySegment toolStub(Arena arena) {
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    HostToolBridge.class,
                    "call",
                    MethodType.methodType(
                        int.class,
                        MemorySegment.class,
                        MemorySegment.class,
                        MemorySegment.class,
                        MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, TOOL_CALLBACK, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java tool callback", e);
      }
    }

    MemorySegment releaseStub(Arena arena) {
      try {
        MethodHandle target =
            MethodHandles.lookup()
                .findVirtual(
                    HostToolBridge.class,
                    "release",
                    MethodType.methodType(void.class, MemorySegment.class, MemorySegment.class))
                .bindTo(this);
        return Linker.nativeLinker().upcallStub(target, TOOL_RELEASE, arena);
      } catch (ReflectiveOperationException e) {
        throw new IllegalStateException("Could not create Java tool result release callback", e);
      }
    }

    @SuppressWarnings("unused")
    private int call(
        MemorySegment namePointer,
        MemorySegment argumentsPointer,
        MemorySegment resultOut,
        MemorySegment ignoredUserData) {
      try {
        String name = readCString(namePointer);
        ToolInvoker handler = handlers.get(name);
        if (handler == null)
          throw new IllegalArgumentException("No Java tool registered as '" + name + "'");
        JsonNode arguments = JSON.readTree(readCString(argumentsPointer));
        Object value = handler.invoke(arguments, cancellationToken);
        return writeResult(
            resultOut, value instanceof String text ? text : JSON.writeValueAsString(value), 0);
      } catch (Throwable error) {
        Throwable cause = error;
        while ((cause instanceof CompletionException || cause instanceof ExecutionException)
            && cause.getCause() != null) {
          cause = cause.getCause();
        }
        return writeResult(
            resultOut, cause.getMessage() == null ? cause.toString() : cause.getMessage(), 1);
      }
    }

    private int writeResult(MemorySegment resultOut, String text, int status) {
      Arena resultArena = Arena.ofShared();
      try {
        MemorySegment result = resultArena.allocateFrom(text);
        resultArenas.put(result.address(), resultArena);
        resultOut.reinterpret(ValueLayout.ADDRESS.byteSize()).set(ValueLayout.ADDRESS, 0, result);
        return status;
      } catch (Throwable error) {
        resultArena.close();
        callbackFailure = error;
        resultOut
            .reinterpret(ValueLayout.ADDRESS.byteSize())
            .set(ValueLayout.ADDRESS, 0, MemorySegment.NULL);
        return 1;
      }
    }

    @SuppressWarnings("unused")
    private void release(MemorySegment resultPointer, MemorySegment ignoredUserData) {
      Arena resultArena = resultArenas.remove(resultPointer.address());
      if (resultArena != null) resultArena.close();
    }

    private void rethrowCallbackFailure() {
      if (callbackFailure != null)
        throw new IshException("Java tool callback bridge failed", callbackFailure);
    }
  }

  /** JSON request builder for the generic Rust agent.run operation. */
  /** Typed metadata for host callback tools configured in an {@link AgentRequest}. */
  public static final class AgentToolOptions {
    private final Map<String, Object> values = new LinkedHashMap<>();

    public AgentToolOptions readOnly(boolean enabled) {
      values.put("read_only", enabled);
      return this;
    }

    public AgentToolOptions returnDirect(boolean enabled) {
      values.put("return_direct", enabled);
      return this;
    }

    public AgentToolOptions exposedToModel(boolean enabled) {
      values.put("exposed_to_model", enabled);
      return this;
    }

    public AgentToolOptions requiresApproval(boolean enabled) {
      values.put("requires_approval", enabled);
      return this;
    }

    /** Require the named skill to be active before Rust exposes or executes the tool. */
    public AgentToolOptions requiresSkill(String skillName) {
      if (Objects.requireNonNull(skillName, "skillName").isBlank())
        throw new IllegalArgumentException("skillName must not be blank");
      values.put("requires_skill", skillName);
      return this;
    }

    /** Bind the Rust catalog handle used to evaluate the skill requirement. */
    public AgentToolOptions skillCatalogHandle(String handle) {
      if (Objects.requireNonNull(handle, "handle").isBlank())
        throw new IllegalArgumentException("handle must not be blank");
      values.put("skill_catalog_handle", handle);
      return this;
    }

    public AgentToolOptions secretInputs(List<String> paths) {
      Objects.requireNonNull(paths, "paths");
      values.put("secret_inputs", List.copyOf(paths));
      return this;
    }

    public AgentToolOptions rawHandles(boolean enabled) {
      values.put("raw_handles", enabled);
      return this;
    }

    public AgentToolOptions parallelSafe(boolean enabled) {
      values.put("parallel_safe", enabled);
      return this;
    }

    public AgentToolOptions mutates(boolean enabled) {
      values.put("mutates", enabled);
      return this;
    }

    public AgentToolOptions unfoldable(boolean enabled) {
      values.put("unfoldable", enabled);
      return this;
    }

    public AgentToolOptions unfoldStrategy(String strategy) {
      Objects.requireNonNull(strategy, "strategy");
      values.put("unfold_strategy", strategy);
      return this;
    }

    private Map<String, Object> toMap() {
      return Map.copyOf(values);
    }
  }

  /** Typed descriptor for a tool whose operation executes inside the Rust runtime. */
  public static final class AgentOperationTool {
    private final ObjectNode value = JSON.createObjectNode();

    public AgentOperationTool(String name, String operation) {
      if (Objects.requireNonNull(name, "name").isBlank())
        throw new IllegalArgumentException("tool name must not be blank");
      if (Objects.requireNonNull(operation, "operation").isBlank())
        throw new IllegalArgumentException("tool operation must not be blank");
      value.put("name", name);
      value.put("operation", operation);
    }

    public AgentOperationTool description(String description) {
      value.put("description", Objects.requireNonNull(description, "description"));
      return this;
    }

    public AgentOperationTool parameters(JsonNode parameters) {
      return putObject("parameters", parameters);
    }

    public AgentOperationTool resultTextField(String field) {
      value.put("result_text_field", Objects.requireNonNull(field, "field"));
      return this;
    }

    public AgentOperationTool basePayload(JsonNode payload) {
      return putObject("base_payload", payload);
    }

    public AgentOperationTool options(AgentToolOptions options) {
      Objects.requireNonNull(options, "options")
          .toMap()
          .forEach((key, item) -> value.set(key, JSON.valueToTree(item)));
      return this;
    }

    public ObjectNode toJson() {
      return value.deepCopy();
    }

    private AgentOperationTool putObject(String field, JsonNode item) {
      Objects.requireNonNull(item, field);
      if (!item.isObject()) throw new IllegalArgumentException(field + " must be a JSON object");
      value.set(field, item.deepCopy());
      return this;
    }
  }

  public static final class AgentRequest implements AutoCloseable {
    private final ObjectNode payload = JSON.createObjectNode();
    private final Map<String, ToolInvoker> hostTools = new ConcurrentHashMap<>();
    private final List<AgentSubagent> hostSubagents = new ArrayList<>();
    private IshClient hostSubagentClient;
    private ContextStore contextStore;
    private ContextStore implicitContextStore;
    private IshClient implicitContextClient;
    private boolean closed;
    private Function<JsonNode, JsonNode> lifecycleHook;
    private Function<JsonNode, ? extends CompletionStage<JsonNode>> asyncLifecycleHook;
    private HostModelProvider modelProvider;

    public AgentRequest(String model, String systemPrompt, String userPrompt) {
      ObjectNode modelConfig = payload.putObject("model");
      modelConfig.put("name", Objects.requireNonNull(model, "model"));
      payload.put("system_prompt", Objects.requireNonNull(systemPrompt, "systemPrompt"));
      payload.put("user_prompt", Objects.requireNonNull(userPrompt, "userPrompt"));
    }

    /** Create a run using the defaults owned by the Rust runtime. */
    public AgentRequest(String userPrompt) {
      payload.put("user_prompt", Objects.requireNonNull(userPrompt, "userPrompt"));
    }

    /** Set the model name while leaving provider defaults to Rust. */
    public AgentRequest model(String model) {
      payload.with("model").put("name", Objects.requireNonNull(model, "model"));
      return this;
    }

    /**
     * Register shared Rust lifecycle hooks; return an updated context JSON or null for no change.
     */
    public AgentRequest lifecycle(Function<JsonNode, JsonNode> callback) {
      lifecycleHook = Objects.requireNonNull(callback, "callback");
      asyncLifecycleHook = null;
      return this;
    }

    /** Register an awaitable Rust lifecycle hook; run through an async client method. */
    public AgentRequest lifecycleAsync(
        Function<JsonNode, ? extends CompletionStage<JsonNode>> callback) {
      asyncLifecycleHook = Objects.requireNonNull(callback, "callback");
      lifecycleHook = null;
      return this;
    }

    /** Provide a custom host model while keeping agent orchestration in Rust. */
    public AgentRequest modelProvider(HostModelProvider callback) {
      modelProvider = Objects.requireNonNull(callback, "callback");
      return this;
    }

    /** Provide an awaitable custom host model while keeping agent orchestration in Rust. */
    public AgentRequest modelProviderAsync(AsyncHostModelProvider callback) {
      Objects.requireNonNull(callback, "callback");
      modelProvider = request -> callback.generate(request).toCompletableFuture().join();
      return this;
    }

    private HostModelProvider modelProvider() {
      return modelProvider;
    }

    private boolean hasModelProvider() {
      return modelProvider != null;
    }

    private Function<JsonNode, JsonNode> lifecycleHook() {
      if (lifecycleHook != null) return lifecycleHook;
      if (asyncLifecycleHook == null) return null;
      var callback = asyncLifecycleHook;
      return request -> callback.apply(request).toCompletableFuture().join();
    }

    public AgentRequest provider(String provider) {
      payload.with("model").put("provider", provider);
      return this;
    }

    /** Use ordered provider fallback implemented by the shared Rust model cascade. */
    public AgentRequest modelCascade(ModelCascade cascade) {
      Objects.requireNonNull(cascade, "cascade");
      payload.set("model", cascade.toJson());
      return this;
    }

    public AgentRequest agentName(String name) {
      payload.put("agent_name", Objects.requireNonNull(name, "name"));
      return this;
    }

    /** Attach Rust-backed context and automatically mount its shared Blackboard tools. */
    public AgentRequest context(ContextStore context) {
      ensureOpen();
      contextStore = Objects.requireNonNull(context, "context");
      return this;
    }

    /** Apply shared Rust preset defaults; currently supports "nano". */
    public AgentRequest preset(String name) {
      payload.put("preset", Objects.requireNonNull(name, "name"));
      return this;
    }

    /** Keep persistence local and enable default secret masking when no handles are supplied. */
    public AgentRequest sovereign(boolean enabled) {
      payload.put("sovereign", enabled);
      return this;
    }

    /** Configure a provider-backed speculative draft model. */
    public AgentRequest speculativeDraftModel(JsonNode model) {
      Objects.requireNonNull(model, "model");
      if (!model.isObject())
        throw new IllegalArgumentException(
            "speculative draft model must be a provider configuration object");
      payload.set("speculative_draft_model", model.deepCopy());
      return this;
    }

    /** Select the speculative tool execution gate; currently only read_only is supported. */
    public AgentRequest speculativeGate(String gate) {
      if (!"read_only".equals(gate))
        throw new IllegalArgumentException("speculative gate must be read_only");
      payload.put("speculative_gate", gate);
      return this;
    }

    public AgentRequest systemPrompt(String prompt) {
      payload.put("system_prompt", Objects.requireNonNull(prompt, "prompt"));
      return this;
    }

    String currentSystemPrompt() {
      return payload.path("system_prompt").asText("");
    }

    /** Attach an existing Rust skill catalog to this agent run. */
    public AgentRequest skillCatalogHandle(String handle) {
      if (Objects.requireNonNull(handle, "handle").isBlank())
        throw new IllegalArgumentException("handle must not be blank");
      payload.put("skill_catalog_handle", handle);
      return this;
    }

    /** Append the shared Rust-generated catalog instructions unless already present. */
    public AgentRequest appendSystemPromptBlock(String block) {
      Objects.requireNonNull(block, "block");
      String current = payload.path("system_prompt").asText("");
      if (!current.contains("### Available Skills (Progressive Disclosure)"))
        payload.put("system_prompt", current.isBlank() ? block : current + "\n\n" + block);
      return this;
    }

    public AgentRequest userPrompt(String prompt) {
      payload.put("user_prompt", Objects.requireNonNull(prompt, "prompt"));
      return this;
    }

    public AgentRequest baseUrl(String value) {
      payload.with("model").put("base_url", value);
      return this;
    }

    public AgentRequest apiKey(String value) {
      payload.with("model").put("api_key", value);
      return this;
    }

    public AgentRequest temperature(double value) {
      payload.with("model").put("temperature", value);
      return this;
    }

    public AgentRequest maxOutputTokens(int value) {
      payload.with("model").put("max_output_tokens", value);
      return this;
    }

    public AgentRequest reasoningEffort(String value) {
      payload.with("model").put("reasoning_effort", value);
      return this;
    }

    public AgentRequest modelTimeout(double seconds) {
      if (!Double.isFinite(seconds))
        throw new IllegalArgumentException("model timeout must be finite");
      payload.with("model").put("timeout", seconds);
      return this;
    }

    public AgentRequest store(boolean enabled) {
      payload.with("model").put("store", enabled);
      return this;
    }

    public AgentRequest extraHeaders(JsonNode headers) {
      return putModelObject("extra_headers", headers);
    }

    public AgentRequest extraBody(JsonNode body) {
      return putModelObject("extra_body", body);
    }

    public AgentRequest streamOptionsIncludeUsage(boolean enabled) {
      payload.with("model").put("stream_options_include_usage", enabled);
      return this;
    }

    public AgentRequest anthropicPromptCaching(boolean enabled) {
      payload.with("model").put("anthropic_prompt_caching", enabled);
      return this;
    }

    public AgentRequest modelPromptCostPerMillionTokens(double value) {
      putNonNegativeModelRate("prompt_cost_per_million_tokens", value);
      return this;
    }

    public AgentRequest modelCompletionCostPerMillionTokens(double value) {
      putNonNegativeModelRate("completion_cost_per_million_tokens", value);
      return this;
    }

    public AgentRequest modelCachedPromptCostPerMillionTokens(double value) {
      putNonNegativeModelRate("cached_prompt_cost_per_million_tokens", value);
      return this;
    }

    public AgentRequest modelCacheWriteCostPerMillionTokens(double value) {
      putNonNegativeModelRate("cache_write_cost_per_million_tokens", value);
      return this;
    }

    public AgentRequest modelCostRateProvenance(JsonNode provenance) {
      return putModelObject("cost_rate_provenance", provenance);
    }

    private AgentRequest putModelObject(String name, JsonNode value) {
      Objects.requireNonNull(value, name);
      if (!value.isObject()) throw new IllegalArgumentException(name + " must be a JSON object");
      payload.with("model").set(name, value.deepCopy());
      return this;
    }

    private void putNonNegativeModelRate(String name, double value) {
      if (!Double.isFinite(value))
        throw new IllegalArgumentException(name + " must be finite");
      payload.with("model").put(name, value);
    }

    public AgentRequest traceId(String value) {
      payload.put("trace_id", value);
      return this;
    }

    public AgentRequest maxTurns(int maxTurns) {
      payload.put("max_turns", maxTurns);
      return this;
    }

    public AgentRequest maxUnfoldedCalls(int maximum) {
      payload.put("max_unfolded_calls", maximum);
      return this;
    }

    public AgentRequest maxTokens(long maxTokens) {
      payload.put("max_total_tokens", maxTokens);
      return this;
    }

    public AgentRequest maxCostUsd(double value) {
      payload.put("max_cost_usd", value);
      return this;
    }

    public AgentRequest promptCostPerMillionTokens(double value) {
      putNonNegativeRate("prompt_cost_per_million_tokens", value);
      return this;
    }

    public AgentRequest completionCostPerMillionTokens(double value) {
      putNonNegativeRate("completion_cost_per_million_tokens", value);
      return this;
    }

    public AgentRequest cachedPromptCostPerMillionTokens(double value) {
      putNonNegativeRate("cached_prompt_cost_per_million_tokens", value);
      return this;
    }

    public AgentRequest cacheWriteCostPerMillionTokens(double value) {
      putNonNegativeRate("cache_write_cost_per_million_tokens", value);
      return this;
    }

    /** Attach provenance for the rates used by Rust cost accounting. */
    public AgentRequest costRateProvenance(JsonNode provenance) {
      Objects.requireNonNull(provenance, "provenance");
      if (!provenance.isObject())
        throw new IllegalArgumentException("cost rate provenance must be a JSON object");
      payload.set("cost_rate_provenance", provenance.deepCopy());
      return this;
    }

    private void putNonNegativeRate(String name, double value) {
      if (!Double.isFinite(value))
        throw new IllegalArgumentException(name + " must be finite");
      payload.put(name, value);
    }

    /** Select Rust's behavior when a token or cost budget is exceeded. */
    public AgentRequest onBudgetExceeded(String behavior) {
      Objects.requireNonNull(behavior, "behavior");
      payload.put("on_budget_exceeded", behavior);
      return this;
    }

    /** Enable the shared Rust circuit breaker for repeated tool failures. */
    public AgentRequest enableCircuitBreaker(boolean enabled) {
      payload.put("enable_circuit_breaker", enabled);
      return this;
    }

    public AgentRequest timeout(double seconds) {
      payload.put("timeout", seconds);
      return this;
    }

    public AgentRequest history(JsonNode messages) {
      Objects.requireNonNull(messages, "messages");
      if (!messages.isArray()) throw new IllegalArgumentException("history must be a JSON array");
      payload.set("history", messages.deepCopy());
      return this;
    }

    public AgentRequest traceContext(JsonNode context) {
      Objects.requireNonNull(context, "context");
      if (!context.isObject())
        throw new IllegalArgumentException("trace context must be a JSON object");
      payload.set("trace_context", context.deepCopy());
      return this;
    }

    public AgentRequest workerId(long id) {
      payload.put("worker_id", id);
      return this;
    }

    /** Enable Rust-owned observation virtualization. */
    public AgentRequest autoVirtualize(boolean enabled) {
      payload.put("auto_virtualize", enabled);
      return this;
    }

    public AgentRequest virtualizeThreshold(int characters) {
      payload.put("virtualize_threshold", characters);
      return this;
    }

    /** Configure Rust-owned automatic offloading of oversized tool observations. */
    public AgentRequest contextOffload(int maxBytes, String directory, int previewChars) {
      Objects.requireNonNull(directory, "directory");
      payload.set(
          "context_offload",
          JSON.valueToTree(
              Map.of(
                  "max_bytes", maxBytes, "offload_dir", directory, "preview_chars", previewChars)));
      return this;
    }

    /** Replace oversized tool observations with Rust-owned compact references. */
    public AgentRequest tombstoneObservations(boolean enabled) {
      payload.put("tombstone_observations", enabled);
      return this;
    }

    public AgentRequest tombstoneThreshold(int characters) {
      payload.put("tombstone_threshold", characters);
      return this;
    }

    public AgentRequest contextWindowTokens(int value) {
      payload.put("context_window_tokens", value);
      return this;
    }

    /** Enable Rust-owned conversation compaction. */
    public AgentRequest contextCompaction(boolean enabled) {
      payload.put("context_compaction", enabled);
      return this;
    }

    /** Set the conversation length at which Rust-owned compaction begins. */
    public AgentRequest compactionTurnThreshold(int turns) {
      payload.put("compaction_turn_threshold", turns);
      return this;
    }

    /** Configure Rust-owned final-output validation and bounded repair. */
    public AgentRequest structuredOutputSchema(JsonNode schema) {
      Objects.requireNonNull(schema, "schema");
      payload.set("structured_output_schema", schema.deepCopy());
      return this;
    }

    /** Set the Rust-owned output-repair attempt budget; Rust normalizes out-of-range values. */
    public AgentRequest structuredOutputRetries(int retries) {
      payload.put("structured_output_retries", retries);
      return this;
    }

    /** Enable Rust-owned validation that the final response contains required artifacts. */
    public AgentRequest artifactBarrier(boolean enabled) {
      payload.put("artifact_barrier", enabled);
      return this;
    }

    /** Set artifact names required by the final response. */
    public AgentRequest expectedArtifacts(java.util.Collection<String> artifacts) {
      Objects.requireNonNull(artifacts, "artifacts");
      if (artifacts.stream().anyMatch(Objects::isNull))
        throw new IllegalArgumentException("expected artifacts must not contain null");
      payload.set("expected_artifacts", JSON.valueToTree(artifacts));
      return this;
    }

    /** Set the non-negative maximum number of artifact-repair attempts. */
    public AgentRequest maxArtifactRetries(int retries) {
      payload.put("max_artifact_retries", retries);
      return this;
    }

    public AgentRequest maxDepth(int value) {
      ensureOpen();
      payload.put("max_depth", value);
      return this;
    }

    public AgentRequest passByReference(boolean value) {
      ensureOpen();
      payload.put("pass_by_reference", value);
      return this;
    }

    /** Configure child agents executed inside the shared Rust runner. */
    public AgentRequest subagents(JsonNode definitions) {
      Objects.requireNonNull(definitions, "definitions");
      if (!definitions.isArray())
        throw new IllegalArgumentException("subagents must be a JSON array");
      hostSubagents.clear();
      payload.set("subagents", definitions.deepCopy());
      return this;
    }

    public AgentRequest subagents(java.util.Collection<AgentSubagent> definitions) {
      Objects.requireNonNull(definitions, "definitions");
      var values = JSON.createArrayNode();
      hostSubagents.clear();
      for (AgentSubagent definition : definitions) {
        Objects.requireNonNull(definition, "subagent definition");
        if (definition.hostExecute == null) {
          values.add(definition.toJson());
          continue;
        }
        hostSubagents.add(definition);
      }
      payload.set("subagents", values);
      return this;
    }

    public AgentRequest sessionId(String sessionId) {
      payload.put("session_id", sessionId);
      return this;
    }

    public AgentRequest persistenceHandle(String handle) {
      payload.put("persistence_handle", handle);
      return this;
    }

    public AgentRequest checkpointRunId(String runId) {
      payload.put("checkpoint_run_id", runId);
      return this;
    }

    public AgentRequest resumeCheckpoint(boolean enabled) {
      payload.put("resume_checkpoint", enabled);
      return this;
    }

    public AgentRequest executionFingerprint(String fingerprint) {
      payload.put("execution_fingerprint", fingerprint);
      return this;
    }

    public AgentRequest initialSourceData(JsonNode data) {
      return putObject("initial_source_data", data);
    }

    public AgentRequest inheritedSourceData(JsonNode data) {
      return putObject("inherited_source_data", data);
    }

    public AgentRequest dataPlanePolicy(JsonNode policy) {
      return putObject("data_plane_policy", policy);
    }

    public AgentRequest dataPolicyHandle(String handle) {
      payload.put("data_policy_handle", handle);
      return this;
    }

    public AgentRequest secretMaskerHandle(String handle) {
      payload.put("secret_masker_handle", handle);
      return this;
    }

    public AgentRequest objectTableHandle(String handle) {
      payload.put("object_table_handle", handle);
      return this;
    }

    public AgentRequest blobTableHandle(String handle) {
      payload.put("blob_table_handle", handle);
      return this;
    }

    public AgentRequest skipRustDeref(boolean enabled) {
      payload.put("skip_rust_deref", enabled);
      return this;
    }

    public AgentRequest resolveSourceDataInRust(boolean enabled) {
      payload.put("resolve_source_data_in_rust", enabled);
      return this;
    }

    /** Apply the custom policy sanitizer to literal string tool arguments in Rust. */
    public AgentRequest sanitizeLiteralArguments(boolean enabled) {
      payload.put("sanitize_literal_arguments", enabled);
      return this;
    }

    public AgentRequest knownSecrets(Collection<String> secrets) {
      Objects.requireNonNull(secrets, "secrets");
      if (secrets.stream().anyMatch(Objects::isNull))
        throw new IllegalArgumentException("known secrets must not contain null");
      payload.set("known_secrets", JSON.valueToTree(secrets));
      return this;
    }

    public AgentRequest approvedActions(Collection<JsonNode> actions) {
      Objects.requireNonNull(actions, "actions");
      if (actions.stream().anyMatch(action -> action == null || !action.isObject()))
        throw new IllegalArgumentException("approved actions must be JSON objects");
      payload.set("approved_actions", JSON.valueToTree(actions));
      return this;
    }

    public AgentRequest guardrails(JsonNode rules) {
      return putObject("guardrails", rules);
    }

    private AgentRequest putObject(String key, JsonNode value) {
      Objects.requireNonNull(value, key);
      if (!value.isObject()) throw new IllegalArgumentException(key + " must be a JSON object");
      payload.set(key, value.deepCopy());
      return this;
    }

    public AgentRequest tool(
        String name, String description, JsonNode parameters, ToolHandler handler) {
      return tool(name, description, parameters, handler, Map.of());
    }

    public AgentRequest tool(
        String name,
        String description,
        JsonNode parameters,
        ToolHandler handler,
        Map<String, ?> metadata) {
      Objects.requireNonNull(handler, "handler");
      return registerTool(
          name,
          description,
          parameters,
          (arguments, cancellationToken) -> handler.invoke(arguments),
          metadata);
    }

    public AgentRequest tool(
        String name, String description, JsonNode parameters, CancellableToolHandler handler) {
      return tool(name, description, parameters, handler, Map.of());
    }

    public AgentRequest tool(
        String name,
        String description,
        JsonNode parameters,
        CancellableToolHandler handler,
        Map<String, ?> metadata) {
      Objects.requireNonNull(handler, "handler");
      return registerTool(name, description, parameters, handler::invoke, metadata);
    }

    public AgentRequest tool(
        String name,
        String description,
        JsonNode parameters,
        CancellableToolHandler handler,
        AgentToolOptions options) {
      Objects.requireNonNull(options, "options");
      return tool(name, description, parameters, handler, options.toMap());
    }

    private AgentRequest registerTool(
        String name,
        String description,
        JsonNode parameters,
        ToolInvoker handler,
        Map<String, ?> metadata) {
      Objects.requireNonNull(name, "name");
      Objects.requireNonNull(handler, "handler");
      if (hostTools.containsKey(name))
        throw new IllegalArgumentException("Duplicate tool name: " + name);
      ObjectNode tool =
          JSON.createObjectNode()
              .put("name", name)
              .put("description", description == null ? "" : description);
      tool.set(
          "parameters",
          parameters == null
              ? JSON.createObjectNode().put("type", "object")
              : parameters.deepCopy());
      metadata.forEach((key, value) -> tool.set(key, JSON.valueToTree(value)));
      payload.withArray("tools").add(tool);
      hostTools.put(name, handler);
      return this;
    }

    public AgentRequest tool(
        String name,
        String description,
        JsonNode parameters,
        ToolHandler handler,
        AgentToolOptions options) {
      Objects.requireNonNull(options, "options");
      return tool(name, description, parameters, handler, options.toMap());
    }

    /** Register a tool backed by a CompletionStage-returning Java function. */
    public AgentRequest asyncTool(
        String name, String description, JsonNode parameters, AsyncToolHandler handler) {
      return asyncTool(name, description, parameters, handler, Map.of());
    }

    public AgentRequest asyncTool(
        String name,
        String description,
        JsonNode parameters,
        AsyncToolHandler handler,
        Map<String, ?> metadata) {
      Objects.requireNonNull(handler, "handler");
      return registerTool(
          name,
          description,
          parameters,
          (arguments, cancellationToken) -> {
            CompletionStage<?> stage =
                Objects.requireNonNull(
                    handler.invoke(arguments), "async tool returned a null CompletionStage");
            return stage.toCompletableFuture().join();
          },
          metadata);
    }

    public AgentRequest asyncTool(
        String name,
        String description,
        JsonNode parameters,
        AsyncToolHandler handler,
        AgentToolOptions options) {
      Objects.requireNonNull(options, "options");
      return asyncTool(name, description, parameters, handler, options.toMap());
    }

    /** Register an awaitable tool callback that can observe run cancellation. */
    public AgentRequest asyncTool(
        String name, String description, JsonNode parameters, CancellableAsyncToolHandler handler) {
      return asyncTool(name, description, parameters, handler, Map.of());
    }

    public AgentRequest asyncTool(
        String name,
        String description,
        JsonNode parameters,
        CancellableAsyncToolHandler handler,
        Map<String, ?> metadata) {
      Objects.requireNonNull(handler, "handler");
      return registerTool(
          name,
          description,
          parameters,
          (arguments, cancellationToken) -> {
            CompletionStage<?> stage =
                Objects.requireNonNull(
                    handler.invoke(arguments, cancellationToken),
                    "async tool returned a null CompletionStage");
            return stage.toCompletableFuture().join();
          },
          metadata);
    }

    public AgentRequest asyncTool(
        String name,
        String description,
        JsonNode parameters,
        CancellableAsyncToolHandler handler,
        AgentToolOptions options) {
      Objects.requireNonNull(options, "options");
      return asyncTool(name, description, parameters, handler, options.toMap());
    }

    public AgentRequest operationTool(
        String name, String operation, String description, JsonNode parameters) {
      return operationTool(name, operation, description, parameters, Map.of(), Map.of());
    }

    public AgentRequest operationTool(
        String name,
        String operation,
        String description,
        JsonNode parameters,
        Map<String, ?> basePayload,
        Map<String, ?> metadata) {
      Objects.requireNonNull(name, "name");
      Objects.requireNonNull(operation, "operation");
      ObjectNode tool = JSON.createObjectNode().put("name", name).put("operation", operation);
      if (description != null) tool.put("description", description);
      if (parameters != null) tool.set("parameters", parameters.deepCopy());
      if (!basePayload.isEmpty()) tool.set("base_payload", JSON.valueToTree(basePayload));
      metadata.forEach((key, value) -> tool.set(key, JSON.valueToTree(value)));
      payload.withArray("tools").add(tool);
      return this;
    }

    public AgentRequest operationTool(
        String name,
        String operation,
        String description,
        JsonNode parameters,
        Map<String, ?> basePayload,
        AgentToolOptions options) {
      Objects.requireNonNull(options, "options");
      return operationTool(name, operation, description, parameters, basePayload, options.toMap());
    }

    /** Adds a complete Rust-generated tool descriptor without reinterpreting its metadata. */
    public AgentRequest operationTool(JsonNode descriptor) {
      Objects.requireNonNull(descriptor, "descriptor");
      if (!descriptor.isObject()
          || descriptor.path("name").asText().isBlank()
          || descriptor.path("operation").asText().isBlank()) {
        throw new IllegalArgumentException(
            "Rust operation tool descriptor needs name and operation");
      }
      payload.withArray("tools").add(descriptor.deepCopy());
      return this;
    }

    public AgentRequest operationTool(AgentOperationTool descriptor) {
      return operationTool(Objects.requireNonNull(descriptor, "descriptor").toJson());
    }

    private boolean hasHostTools() {
      return !hostTools.isEmpty() || !hostSubagents.isEmpty();
    }

    private Map<String, ToolInvoker> hostTools() {
      return Map.copyOf(hostTools);
    }

    public AgentRequest options(Map<String, ?> values) {
      values.forEach((key, value) -> payload.set(key, JSON.valueToTree(value)));
      return this;
    }

    public AgentRequest modelOptions(Map<String, ?> values) {
      values.forEach((key, value) -> payload.with("model").set(key, JSON.valueToTree(value)));
      return this;
    }

    public ObjectNode toJson() {
      ensureOpen();
      if (!hostSubagents.isEmpty())
        throw new IllegalStateException("Host callback subagents require toJson(IshClient)");
      return toJsonWithContext(null, contextStore);
    }

    /**
     * Serialize using this client, creating a request-owned Rust ContextStore for PBR by default.
     */
    public ObjectNode toJson(IshClient client) {
      Objects.requireNonNull(client, "client");
      ensureOpen();
      ContextStore resolved = contextStore;
      if (resolved == null && payload.path("pass_by_reference").asBoolean(false)) {
        resolved = implicitContextStore(client);
      }
      registerHostSubagentTaskTool(client);
      return toJsonWithContext(client, resolved);
    }

    private void registerHostSubagentTaskTool(IshClient client) {
      if (hostSubagents.isEmpty()) return;
      if (hostSubagentClient != null && hostSubagentClient != client)
        throw new IllegalStateException("Host subagent callbacks are already bound to another IshClient");
      if (hostSubagentClient == client) return;
      hostTools.put(
          "task",
          (arguments, cancellationToken) -> {
            ObjectNode normalizeRequest = JSON.createObjectNode();
            normalizeRequest.set("arguments", arguments == null ? JSON.nullNode() : arguments);
            JsonNode normalized = client.invoke("subagent.task.normalize", normalizeRequest);
            String name = normalized.path("subagent_name").asText("");
            AgentSubagent child = hostSubagents.stream()
                .filter(item -> item.value.path("name").asText().equals(name))
                .findFirst()
                .orElse(null);
            if (child == null) {
              return client.invoke(
                      "subagent.task.schema", JSON.valueToTree(Map.of("host_subagents", hostSubagents.stream()
                          .map(item -> Map.of(
                              "name", item.value.path("name").asText(),
                              "description", item.value.path("description").asText(""),
                              "return_direct", item.value.path("return_direct").asBoolean(false),
                              "requires_approval", item.requiresApproval))
                          .toList(), "unknown_name", name)))
                  .path("unknown_message").asText();
            }
            return child.hostExecute.invoke(normalized, cancellationToken);
          });
      hostSubagentClient = client;
    }

    private ObjectNode toJsonWithContext(IshClient owner, ContextStore context) {
      ObjectNode result = payload.deepCopy();
      if (context == null && hostSubagents.isEmpty()) return result;
      if (owner == null)
        throw new IllegalStateException("Request planning requires the owning IshClient");

      ObjectNode planRequest = JSON.createObjectNode();
      planRequest.put("agent_name", result.path("agent_name").asText("agent"));
      if (result.has("system_prompt")) planRequest.set("instructions", result.get("system_prompt"));
      if (result.has("tools")) planRequest.set("tools", result.get("tools").deepCopy());
      if (result.has("subagents")) planRequest.set("subagents", result.get("subagents").deepCopy());
      ArrayNode hostDescriptors = JSON.createArrayNode();
      hostSubagents.forEach(child -> hostDescriptors.add(JSON.createObjectNode()
          .put("name", child.value.path("name").asText())
          .put("description", child.value.path("description").asText(""))
          .put("return_direct", child.value.path("return_direct").asBoolean(false))
          .put("requires_approval", child.requiresApproval)));
      planRequest.set("host_subagents", hostDescriptors);
      if (context != null) {
        String agentName = result.path("agent_name").asText("agent");
        ArrayNode contextTools = JSON.createArrayNode();
        context.agentTools(agentName).forEach(tool -> contextTools.add(tool.deepCopy()));
        planRequest.set("context_tools", contextTools);
        String contextPrompt = context.prompt();
        if (!contextPrompt.isBlank()) planRequest.put("context_prompt", contextPrompt);
        ArrayNode projections = JSON.createArrayNode();
        JsonNode contextKeys = result.path("context_keys");
        if (contextKeys.isArray()) {
          contextKeys.forEach(keyNode -> {
            if (!keyNode.isTextual()) return;
            String key = keyNode.asText();
            var hostValue = context.findHostValue(key);
            String value;
            if (hostValue.found()) {
              if (hostValue.value() == null) return;
              value = hostValue.value().toString();
            } else {
              JsonNode entry = context.get(key);
              if (entry == null || entry.isNull() || entry.path("value").isNull()) return;
              value = owner.invoke("context.prompt_projection", JSON.valueToTree(Map.of("value", entry.get("value"))))
                  .path("value").asText();
            }
            projections.add(JSON.createObjectNode().put("key", key).put("value", value));
          });
        }
        planRequest.set("context_projections", projections);
      }
      for (String key : List.of("skill_catalog_handle", "max_active_skills", "max_skill_prompt_items", "catalog_format"))
        if (result.has(key)) planRequest.set(key, result.get(key).deepCopy());

      JsonNode plan = owner.invoke("agent.request.plan", planRequest);
      if (plan.has("system_prompt")) result.set("system_prompt", plan.get("system_prompt").deepCopy());
      if (plan.has("tools")) result.set("tools", plan.get("tools").deepCopy());
      return result;
    }

    private synchronized ContextStore implicitContextStore(IshClient client) {
      ensureOpen();
      if (implicitContextStore == null) {
        implicitContextStore = new ContextStore(client);
        implicitContextClient = client;
      } else if (implicitContextClient != client) {
        throw new IllegalStateException(
            "AgentRequest implicit context belongs to a different IshClient");
      }
      return implicitContextStore;
    }

    private void ensureOpen() {
      if (closed) throw new IllegalStateException("AgentRequest is closed");
    }

    /**
     * Close the request-owned implicit Rust context; caller-supplied contexts remain caller-owned.
     */
    @Override
    public synchronized void close() {
      if (closed) return;
      closed = true;
      if (implicitContextStore != null) implicitContextStore.close();
    }
  }

  /** Typed builder for a portable Rust-executed child agent. */
  public static final class AgentSubagent {
    private final ObjectNode value = JSON.createObjectNode();
    private HostSubagentHandler hostExecute;
    private boolean requiresApproval;

    public AgentSubagent(String name) {
      this(name, "");
    }

    public AgentSubagent(String name, String instructions) {
      value.put("name", Objects.requireNonNull(name, "name"));
      value.put("instructions", Objects.requireNonNull(instructions, "instructions"));
    }

    public AgentSubagent description(String description) {
      value.put("description", description);
      return this;
    }

    /** Set a child-specific provider/model configuration object; omission inherits the parent. */
    public AgentSubagent model(JsonNode config) {
      if (config == null || !config.isObject())
        throw new IllegalArgumentException("subagent model configuration must be an object");
      value.set("model", config.deepCopy());
      return this;
    }

    public AgentSubagent model(ModelProviderOptions config) {
      Objects.requireNonNull(config, "config");
      value.set("model", config.toJson());
      return this;
    }

    public AgentSubagent tools(java.util.Collection<String> names) {
      value.set("tools", JSON.valueToTree(names));
      return this;
    }

    public AgentSubagent maxTurns(int count) {
      value.put("max_turns", count);
      return this;
    }

    public AgentSubagent maxDepth(int count) {
      value.put("max_depth", count);
      return this;
    }

    public AgentSubagent passByReference(boolean enabled) {
      value.put("pass_by_reference", enabled);
      return this;
    }

    /** Return this child result directly when it is the only configured child. */
    public AgentSubagent returnDirect(boolean enabled) {
      value.put("return_direct", enabled);
      return this;
    }

    /** Execute this child through a host-language callback instead of the Rust child runner. */
    public AgentSubagent hostExecute(HostSubagentHandler callback) {
      hostExecute = Objects.requireNonNull(callback, "callback");
      return this;
    }

    /** Require approval before the host callback runs. */
    public AgentSubagent requiresApproval(boolean enabled) {
      requiresApproval = enabled;
      return this;
    }

    public AgentSubagent subagents(java.util.Collection<AgentSubagent> children) {
      var values = JSON.createArrayNode();
      children.forEach(child -> values.add(child.toJson()));
      value.set("subagents", values);
      return this;
    }

    public ObjectNode toJson() {
      return value.deepCopy();
    }
  }

  /** Native cancellation token; close only after all associated runs and streams return. */
  public final class CancellationToken implements AutoCloseable {
    private final MemorySegment address;
    private volatile boolean cancelled;
    private boolean tokenClosed;

    private CancellationToken(MemorySegment address) {
      this.address = address;
    }

    public synchronized void cancel() {
      if (tokenClosed) throw new IllegalStateException("Cancellation token is closed");
      cancelled = true;
      try {
        tokenCancel.invokeExact(address);
      } catch (Throwable e) {
        throw rethrow("Could not cancel ISH run or stream", e);
      }
    }

    public boolean isCancelled() {
      return cancelled;
    }

    private synchronized MemorySegment address() {
      if (tokenClosed) throw new IllegalStateException("Cancellation token is closed");
      return address;
    }

    @Override
    public synchronized void close() {
      if (!tokenClosed) {
        tokenClosed = true;
        try {
          tokenFree.invokeExact(address);
        } catch (Throwable e) {
          throw rethrow("Could not free cancellation token", e);
        }
      }
    }
  }

  /** Exception for native ABI failures or Rust error envelopes. */
  public static final class IshException extends RuntimeException {
    private final String code;
    private final JsonNode details;

    public IshException(String message) {
      this(message, null, null, null);
    }

    public IshException(String message, Throwable cause) {
      this(message, null, null, cause);
    }

    private IshException(String message, String code, JsonNode details) {
      this(message, code, details, null);
    }

    private IshException(String message, String code, JsonNode details, Throwable cause) {
      super(message, cause);
      this.code = code;
      this.details = details;
    }

    public String code() {
      return code;
    }

    public JsonNode details() {
      return details;
    }
  }
}

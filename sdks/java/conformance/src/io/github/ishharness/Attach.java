package io.github.ishharness;

/** The runner's way to the SDK's package-private attach points: a class over a handle that already exists (the runner owns the
 * handle and closes it itself, so the class never releases it). Mirrors `ish_harness::conformance` of the Rust runner. */
public final class Attach {
  private Attach() {}

  public static Workflow workflow(String handle) {
    return Workflow.borrow(handle);
  }

  public static BlobTable blobTable(String handle) {
    return BlobTable.borrow(handle);
  }

  public static ObjectTable objectTable(String handle) {
    return ObjectTable.borrow(handle);
  }

  public static Persistence persistence(String handle) {
    return Persistence.borrow(handle);
  }

  public static DataPolicy dataPolicy(String handle) {
    return DataPolicy.borrow(handle);
  }

  public static SecretMasker secretMasker(String handle) {
    return SecretMasker.borrow(handle);
  }

  public static Skills skills(String handle) {
    return Skills.borrow(handle);
  }

  public static Context context(String handle) {
    return Context.borrow(handle);
  }

  public static Memory memory(String handle) {
    return Memory.borrow(handle);
  }

  public static Sandbox sandbox(String handle) {
    return Sandbox.borrow(handle);
  }

  public static Plan plan(String handle) {
    return Plan.borrow(handle);
  }

  public static EventBus eventBus(String handle) {
    return EventBus.borrow(handle);
  }

  /** The EventBus over `handle` that releases it when closed (`ish_harness::conformance::attach_event_bus`). */
  public static EventBus eventBusOwned(String handle) {
    return EventBus.attach(handle);
  }

  public static McpClient mcpClient(String handle) {
    return McpClient.borrow(handle);
  }

  /** The native handle of a stream (`ish_harness::conformance::stream_handle`). */
  public static String streamHandle(AgentStream stream) {
    try {
      java.lang.reflect.Field field = AgentStream.class.getDeclaredField("stream");
      field.setAccessible(true);
      return ((HandleCell) field.get(stream)).id();
    } catch (ReflectiveOperationException error) {
      throw new IllegalStateException(error);
    }
  }
}

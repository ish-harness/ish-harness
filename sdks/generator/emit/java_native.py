"""Java native binding: the FFM (java.lang.foreign) layer over the C ABI, generated from sdks/c/include/ish.h and the description.

One downcall handle per ish_ffi_* entry the runtime description uses, plus the completion upcall stub. It marshals C types and
decides nothing: the session, the codec and the cancellation bridge are the runtime files.
"""

from __future__ import annotations

import re

from java_util import BANNER, PKG, lit

INTERNAL = PKG + ".internal"

# The ish.h functions the runtime (describe/runtime.json) calls: the ABI version and the blocking call, the response free, the
# spawn entry point of every completion call, the completion of a request, the cancellation tokens.
CORE = ("ish_ffi_abi_version", "ish_ffi_abi_check", "ish_ffi_call", "ish_ffi_free", "ish_ffi_spawn_completion", "ish_ffi_callback_complete",
        "ish_ffi_callback_fail", "ish_ffi_callback_reject_async", "ish_ffi_callback_answers_later", "ish_ffi_callback_on_loop", "ish_ffi_callback_chunk", "ish_ffi_cancellation_token_create",
        "ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_release", "ish_ffi_union_variant",
        "ish_ffi_cancellation_token_is_cancelled_id", "ish_ffi_cancellation_token_live_count",
        "ish_ffi_envelope_normalize", "ish_ffi_error_details", "ish_ffi_host_error", "ish_ffi_host_quiesce")
LAYOUT = {"const char *": "A", "char *": "A", "uint64_t": "ValueLayout.JAVA_LONG", "uint32_t": "ValueLayout.JAVA_INT", "int32_t": "ValueLayout.JAVA_INT",
          "ish_completion_callback": "A", "ish_stream_callback": "A", "void *": "A", "void": None}


def protos(header: str) -> dict[str, tuple[str, list[str]]]:
    text = re.sub(r"typedef[^;]*;", "", re.sub(r"/\*.*?\*/", "", header, flags=re.S), flags=re.S)
    out = {}
    for m in re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", text, flags=re.S | re.M):
        ret, name, params = " ".join(m.group(1).split()), m.group(2), m.group(3).strip()
        types = []
        for p in ([] if params in ("", "void") else params.split(",")):
            p = re.sub(r"\s*\*", " *", " ".join(p.split()))
            m = re.match(r"^(.*?[\s\*])(\w+)$", p)
            types.append((m.group(1).strip() if m and m.group(1).strip() else p).replace("* ", "*").replace("*", " *").replace("  ", " "))
        out[name] = (ret, types)
    return out


def descriptor(ret: str, types: list[str]) -> str:
    args = ", ".join(LAYOUT[t] for t in types)
    if LAYOUT[ret] is None:
        return f"FunctionDescriptor.ofVoid({args})"
    return f"FunctionDescriptor.of({', '.join([LAYOUT[ret]] + ([args] if args else []))})"


def native_java(d: dict, header: str) -> str:
    table = protos(header)
    rt = d["runtime"]
    opens = [v["entry"] for v in rt["retained_sessions"].values()] + [rt["connector"]["entry"], rt["agent"]["sessions"]["entry"]]
    for name in (*CORE, *opens):
        if name not in table:
            raise SystemExit(f"ish.h has no {name}")
    for name in opens:
        if [LAYOUT[t] for t in table[name][1]] != ["A", "A", "A", "ValueLayout.JAVA_INT"] or table[name][0] != "char *":
            raise SystemExit(f"{name} is not an open completion entry point (payload, notify, user data, timeout)")
    abi = d["abi"]

    def bind(name: str) -> str:
        ret, types = table[name]
        return f"bind({lit(name)}, {descriptor(ret, types)})"

    open_rows = ",\n        ".join(f"Map.entry({lit(n)}, {bind(n)})" for n in opens)
    return (BANNER + f"package {INTERNAL};\n\n" + """import com.fasterxml.jackson.databind.JsonNode;
import io.github.ishharness.errors.IshError;
import java.lang.foreign.Arena;
import java.lang.foreign.AddressLayout;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/** The FFM layer over the C ABI: one downcall handle per ish_ffi_* entry point the runtime uses and the completion upcall stub. It marshals C types and decides nothing. */
public final class Native {
""" + f"""  /** The ABI major version this SDK needs. */
  public static final int ABI_MAJOR = {abi['major']};
  /** The first ABI minor this SDK needs. */
  public static final int ABI_MINOR = {abi['minor']};

""" + """  private static final Linker LINKER = Linker.nativeLinker();
  private static final AddressLayout A = ValueLayout.ADDRESS;

  // The library is pinned for the process lifetime (the arena is never closed once the library is adopted): the Rust runtime owns threads that
  // outlive any client. A library that fails to bind or to pass the ABI check is unloaded by closing its arena (open, unload).
  private final Arena arena;
  /** The file this library was opened from. */
  private final String path;
  private final SymbolLookup symbols;
  private final Map<Long, Sink> sessions = new ConcurrentHashMap<>();
  private final AtomicLong keys = new AtomicLong();
  private final MemorySegment notifier;
""" + f"""  private final MethodHandle abiVersion;
  private final MethodHandle abiCheck;
  private final MethodHandle call;
  private final MethodHandle free;
  private final MethodHandle spawn;
  private final MethodHandle complete;
  private final MethodHandle fail;
  private final MethodHandle rejectAsync;
  private final MethodHandle answersLater;
  private final MethodHandle onLoop;
  private final MethodHandle chunk;
  private final MethodHandle tokenCreate;
  private final MethodHandle tokenCancel;
  private final MethodHandle tokenRelease;
  private final MethodHandle tokenIsCancelled;
  private final MethodHandle tokenLiveCount;
  private final MethodHandle unionVariant;
  private final MethodHandle hostError;
  private final MethodHandle envelopeNormalize;
  private final MethodHandle errorDetails;
  private final MethodHandle hostQuiesce;
  private final Map<String, MethodHandle> opens;

  /** What receives the host notifications of a call. */
  public interface Sink {{
    /** One host notification (a request when `id` is not 0, a notice otherwise), delivered on a Rust thread that must not block. */
    void notify(long id, String name, String arguments);
  }}

  /** Loads the library at `path` and binds the entry points; whatever fails unloads it again. */
  public static Native open(String path) {{
    Arena arena = Arena.ofShared();
    try {{
      return new Native(path, arena);
    }} catch (Throwable error) {{
      arena.close();
      throw error;
    }}
  }}

  /** Unloads a library that failed the ABI check: nothing of it stays in the process. */
  public void unload() {{
    arena.close();
  }}

  private Native(String path, Arena arena) {{
    this.path = path;
    this.arena = arena;
    symbols = Kernel.symbols(path, arena);
    free = {bind('ish_ffi_free')};
    envelopeNormalize = {bind('ish_ffi_envelope_normalize')};
    errorDetails = {bind('ish_ffi_error_details')};
    abiCheck = {bind('ish_ffi_abi_check')};
    abiVersion = {bind('ish_ffi_abi_version')};
    call = {bind('ish_ffi_call')};
    spawn = {bind('ish_ffi_spawn_completion')};
    complete = {bind('ish_ffi_callback_complete')};
    fail = {bind('ish_ffi_callback_fail')};
    rejectAsync = {bind('ish_ffi_callback_reject_async')};
    answersLater = {bind('ish_ffi_callback_answers_later')};
    onLoop = {bind('ish_ffi_callback_on_loop')};
    chunk = {bind('ish_ffi_callback_chunk')};
    tokenCreate = {bind('ish_ffi_cancellation_token_create')};
    tokenCancel = {bind('ish_ffi_cancellation_token_cancel_id')};
    tokenRelease = {bind('ish_ffi_cancellation_token_release')};
    tokenIsCancelled = {bind('ish_ffi_cancellation_token_is_cancelled_id')};
    tokenLiveCount = {bind('ish_ffi_cancellation_token_live_count')};
    unionVariant = {bind('ish_ffi_union_variant')};
    hostError = {bind('ish_ffi_host_error')};
    hostQuiesce = {bind('ish_ffi_host_quiesce')};
    opens = Map.ofEntries(
        {open_rows});
    notifier = upcall(path);
  }}
""" + """
  private MethodHandle bind(String name, FunctionDescriptor descriptor) {
    Map<String, JsonNode> symbol = Map.of("symbol", Wire.str(name));
    return symbols.find(name).map(address -> LINKER.downcallHandle(address, descriptor)).orElseThrow(() -> HostErrors.raise("library_symbol_missing", symbol, null));
  }

  private MemorySegment upcall(String path) {
    try {
      MethodHandle target = MethodHandles.lookup()
          .findVirtual(Native.class, "notify", MethodType.methodType(void.class, long.class, MemorySegment.class, MemorySegment.class, MemorySegment.class)).bindTo(this);
      return LINKER.upcallStub(target, FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG, A, A, A), arena);
    } catch (ReflectiveOperationException error) {
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(path)), error);
    }
  }

  private static String text(MemorySegment pointer) {
    return pointer.reinterpret(Long.MAX_VALUE).getString(0);
  }

  private MemorySegment cString(Arena scope, String value) {
    if (value == null) {
      return MemorySegment.NULL;
    }
    if (value.indexOf(0) >= 0) {
      throw Errors.fromEnvelope(Wire.parse(hostError("nul_byte", "{}")));
    }
    return scope.allocateFrom(value);
  }

  /** Calls an entry point. A native function raises nothing; what the JVM itself raises around the call (the library was unloaded, the
   * JVM is out of memory) is raised as it is: it is not a failure to load the library, and no catalogue error is made of it. */
  private Object invoke(MethodHandle handle, Object... arguments) {
    try {
      return handle.invokeWithArguments(arguments);
    } catch (RuntimeException | Error error) {
      throw error;
    } catch (Throwable error) {
      // a method handle declares Throwable, but a downcall raises no checked exception; were one to arrive, it names its library
      throw HostErrors.raise("library_load_failed", Map.of("path", Wire.str(path)), error);
    }
  }

  /** The text of an answer the library allocated (released here), or null for a NULL answer. */
  private String raw(MemorySegment answer) {
    if (answer.address() == 0) {
      return null;
    }
    String text = text(answer);
    invoke(free, answer);
    return text;
  }

  /** The text of an answer Rust normalized: native_null when it answered no text. */
  private String take(MemorySegment answer) {
    String text = raw(answer);
    if (text == null) {
      throw HostErrors.raise("native_null", Map.of(), null);
    }
    return text;
  }

  /** An answer of the library as the normalized envelope Rust decides (`ish_ffi_envelope_normalize`); a NULL answer goes through it too. */
  private String answered(MemorySegment answer) {
    return normalize(raw(answer));
  }

  /** Rust's normalization of a raw native answer (null for a NULL answer): a well-formed envelope with a code and details on every failure. */
  public String normalize(String raw) {
    try (Arena scope = Arena.ofConfined()) {
      return take((MemorySegment) invoke(envelopeNormalize, cString(scope, raw)));
    }
  }

  /** The typed details Rust decides for an error `code` and its `detailsJson`. */
  public String errorDetails(String code, String detailsJson) {
    try (Arena scope = Arena.ofConfined()) {
      return take((MemorySegment) invoke(errorDetails, cString(scope, code), cString(scope, detailsJson)));
    }
  }

  /** Every completion notification lands here, on a Rust thread that must not block and must not see an exception. */
  private void notify(long id, MemorySegment name, MemorySegment arguments, MemorySegment user) {
    try {
      Optional.ofNullable(sessions.get(user.address())).ifPresent(session -> session.notify(id, text(name), text(arguments)));
    } catch (Throwable ignored) {
      // an exception must not unwind into Rust
    }
  }

  /** Has Rust stop calling into the JVM when it shuts down ({@link #quiesce}). A library first loaded while the JVM shuts down is left as it is: no hook can be added any more. */
  public void quiesceAtExit() {
    try {
      Runtime.getRuntime().addShutdownHook(Thread.ofPlatform().name("ish-quiesce").unstarted(this::quiesce));
    } catch (IllegalStateException exiting) {
      // the shutdown hooks run already: the hook that made this call is one of them and still needs the library
    }
  }

  /** Rust stops calling into the JVM, for good (`ish_ffi_host_quiesce`); a run that is still alive ends with an error first, for whoever waits for it. */
  private void quiesce() {
    invoke(hostQuiesce);
  }

  /** The ABI version the library reports ({@code major << 16 | minor}). */
  public long abiVersion() {
    return Integer.toUnsignedLong((int) invoke(abiVersion));
  }

  /** Checks whether this library can serve ABI `ABI_MAJOR`.`ABI_MINOR`. */
  public String abiCheck() {
    return answered((MemorySegment) invoke(abiCheck, ABI_MAJOR, ABI_MINOR));
  }

  /** Decides which variant of a Rust union (`Condition` or `StorageRequest`) `valueJson` belongs to. */
  public String unionVariant(String unionName, String valueJson) {
    try (Arena scope = Arena.ofConfined()) {
      return answered((MemorySegment) invoke(unionVariant, cString(scope, unionName), cString(scope, valueJson)));
    }
  }

  /** The failure envelope of a host-side error: Rust fills the catalogue's message template from `detailsJson` (`ish_ffi_host_error`). */
  public String hostError(String code, String detailsJson) {
    try (Arena scope = Arena.ofConfined()) {
      return answered((MemorySegment) invoke(hostError, cString(scope, code), cString(scope, detailsJson)));
    }
  }

  /** The blocking call: the operation name and the JSON payload in, the JSON envelope out (null for a null answer). */
  public String call(String operation, String payload) {
    try (Arena scope = Arena.ofConfined()) {
      return answered((MemorySegment) invoke(call, cString(scope, operation), cString(scope, payload)));
    }
  }

  /** Starts a completion entry point on a Rust thread; the session's `__ish_done` notice delivers its envelope. */
  public void spawn(String entry, String payload, Sink session, long key, long token, int timeoutMs, int mask) {
    try (Arena scope = Arena.ofConfined()) {
      int status = (int) invoke(spawn, cString(scope, entry), cString(scope, payload), MemorySegment.NULL, notifier, MemorySegment.ofAddress(key), token, timeoutMs, mask);
      if (!Wire.hostAccepted("spawn", status)) {
        Map<String, JsonNode> refused = Map.of("status", Wire.integer((long) status));
        throw HostErrors.raise("spawn_failed", refused, null);
      }
    }
  }

  /** Runs an open entry point of a retained session: the opened object's envelope comes back at once. */
  public String open(String entry, String payload, long key, int timeoutMs) {
    try (Arena scope = Arena.ofConfined()) {
      return answered((MemorySegment) invoke(opens.get(entry), cString(scope, payload), notifier, MemorySegment.ofAddress(key), timeoutMs));
    }
  }

  public int callbackComplete(long id, String result) {
    try (Arena scope = Arena.ofConfined()) {
      return (int) invoke(complete, id, cString(scope, result));
    }
  }

  public int callbackFail(long id, String report) {
    try (Arena scope = Arena.ofConfined()) {
      return (int) invoke(fail, id, cString(scope, report));
    }
  }

  public int callbackRejectAsync(long id) {
    return (int) invoke(rejectAsync, id);
  }

  public int callbackAnswersLater(long id) {
    return (int) invoke(answersLater, id);
  }

  public int callbackOnLoop(long id, long eventLoop) {
    return (int) invoke(onLoop, id, eventLoop);
  }

  public int callbackChunk(long id, String text) {
    try (Arena scope = Arena.ofConfined()) {
      return (int) invoke(chunk, id, cString(scope, text));
    }
  }

  public long tokenCreate() {
    return (long) invoke(tokenCreate);
  }

  public int tokenCancel(long id) {
    return (int) invoke(tokenCancel, id);
  }

  public int tokenRelease(long id) {
    return (int) invoke(tokenRelease, id);
  }

  /** Whether Rust's token `id` was cancelled. */
  public boolean tokenIsCancelled(long id) {
    return (int) invoke(tokenIsCancelled, id) != 0;
  }

  /** How many cancellation tokens are live in Rust. */
  public long tokenLiveCount() {
    return (long) invoke(tokenLiveCount);
  }

  /** Registers a session; the returned key is the user data Rust hands back with every notification. */
  public long register(Sink session) {
    long key = keys.incrementAndGet();
    sessions.put(key, session);
    return key;
  }

  public void unregister(long key) {
    sessions.remove(key);
  }
}
""")

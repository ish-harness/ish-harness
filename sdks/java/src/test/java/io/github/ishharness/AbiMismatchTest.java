package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.Kernel;
import io.github.ishharness.internal.Native;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** A library that fails its own ABI check is the one that says what failed: it is not the process's library yet, so nothing else can. */
class AbiMismatchTest {
  private static final String MESSAGE = "unsupported ISH ABI version 0x00050000; this SDK needs major 7, minor >= 0";

  private static final Set<String> ASKED = new TreeSet<>();

  /** The child JVM: what a load asks of the library, then how loading it failed, at the first attempt and at the second. */
  public static void main(String[] arguments) throws Throwable {
    recordOneLoad();
    for (int attempt = 0; attempt < 2; attempt++) {
      try {
        Kernel.load();
        System.out.println("LOAD succeeded");
      } catch (IshError error) {
        System.out.println("LOAD " + error.getClass().getSimpleName() + " " + error.getCode() + " " + error.getMessage() + " " + new java.util.TreeMap<>(error.getRawDetails()));
      }
    }
  }

  public static void asked(String symbol) {
    ASKED.add(symbol);
  }

  /** The check and unload of a load, on a library whose every entry point writes its name down before it runs. */
  @SuppressWarnings("unchecked")
  private static void recordOneLoad() throws Throwable {
    Native library = Native.open(System.getenv("ISH_NATIVE_LIBRARY"));
    Field handles = Native.class.getDeclaredField("handles");
    handles.setAccessible(true);
    MethodHandle note = MethodHandles.lookup().findStatic(AbiMismatchTest.class, "asked", MethodType.methodType(void.class, String.class));
    var recorded = new HashMap<String, MethodHandle>();
    ((Map<String, MethodHandle>) handles.get(library)).forEach((name, call) ->
        recorded.put(name, MethodHandles.foldArguments(call, MethodHandles.insertArguments(note, 0, name))));
    handles.set(library, recorded);
    Method ready = Kernel.class.getDeclaredMethod("ready", Native.class);
    ready.setAccessible(true);
    try {
      ready.invoke(null, library);
    } catch (InvocationTargetException refused) {
      System.out.println("ASKED " + ASKED);
    }
  }

  /** The child JVM's output lines that tell how the load failed, with the test library failing what `faults` names. */
  private static void expect(String faults, String type, Path folder) throws Exception {
    String hooked = System.getenv("ISH_TEST_HOOK_LIBRARY");
    assertTrue(hooked != null && !hooked.isEmpty(), "ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote.");
    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-Duser.home=" + System.getProperty("user.home"), "-cp", System.getProperty("java.class.path"), AbiMismatchTest.class.getName()).redirectErrorStream(true);
    builder.environment().put("ISH_NATIVE_LIBRARY", hooked);
    builder.environment().put("ISH_ABI_FAULT_INJECT", faults);
    Path unions = folder.resolve("unions.txt");
    builder.environment().put("ISH_ABI_UNION_TRACE_FILE", unions.toString());
    Process process = builder.start();
    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
    assertEquals(0, process.waitFor(), output);
    String line = "LOAD " + type + " library_abi_mismatch " + MESSAGE + " {found=\"0x00050000\", major=6, minor=0}";
    assertEquals(List.of(line, line), output.lines().filter(printed -> printed.startsWith("LOAD ")).toList(), output);
    // nothing else is asked of a refused library: these entry points, and of its union questions only the class of its error
    assertEquals(List.of("ASKED [ish_ffi_abi_check, ish_ffi_envelope_normalize, ish_ffi_free, ish_ffi_union_variant]"),
        output.lines().filter(printed -> printed.startsWith("ASKED ")).toList(), output);
    assertEquals(List.of("ErrorType", "ErrorType", "ErrorType"), Files.readAllLines(unions).stream().map(entry -> entry.split("\t")[0]).toList(), output);
  }

  @Test
  void aLibraryThatFailsItsAbiCheckNamesTheErrorItself(@TempDir Path folder) throws Exception {
    expect("abi.check", "NativeLibraryError", folder);
  }

  /** A library that cannot say which class its error has: the caller gets what it answered as a plain IshError, once. */
  @Test
  void aLibraryThatCannotNameTheClassOfItsErrorStillRaisesIt(@TempDir Path folder) throws Exception {
    expect("abi.check,union.ErrorType", "IshError", folder);
  }
}

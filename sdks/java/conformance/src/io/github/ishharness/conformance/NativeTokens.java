package io.github.ishharness.conformance;

import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;

/** The native cancellation tokens of the C ABI, called directly as the Rust runner calls `ish_core::ffi` (the SDK keeps
 * its own token bridge internal): create, cancel by id, release. The library is the one ISH_NATIVE_LIBRARY names (the
 * file the SDK loaded too), else the platform file name for the system loader. */
final class NativeTokens {
  private NativeTokens() {}

  private static final MethodHandle CREATE;
  private static final MethodHandle CANCEL;
  private static final MethodHandle RELEASE;

  static {
    String path = System.getenv("ISH_NATIVE_LIBRARY");
    SymbolLookup symbols = SymbolLookup.libraryLookup(
        path == null || path.isEmpty() ? System.mapLibraryName("ish_core") : path, Arena.global());
    Linker linker = Linker.nativeLinker();
    CREATE = linker.downcallHandle(symbols.findOrThrow("ish_ffi_cancellation_token_create"),
        FunctionDescriptor.of(ValueLayout.JAVA_LONG));
    CANCEL = linker.downcallHandle(symbols.findOrThrow("ish_ffi_cancellation_token_cancel_id"),
        FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG));
    RELEASE = linker.downcallHandle(symbols.findOrThrow("ish_ffi_cancellation_token_release"),
        FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG));
  }

  /** ish_ffi_cancellation_token_create. */
  static long create() {
    try {
      return (long) CREATE.invokeExact();
    } catch (Throwable error) {
      throw new IllegalStateException("ish_ffi_cancellation_token_create: " + error, error);
    }
  }

  /** ish_ffi_cancellation_token_cancel_id. */
  static int cancel(long id) {
    try {
      return (int) CANCEL.invokeExact(id);
    } catch (Throwable error) {
      throw new IllegalStateException("ish_ffi_cancellation_token_cancel_id: " + error, error);
    }
  }

  /** ish_ffi_cancellation_token_release. */
  static int release(long id) {
    try {
      return (int) RELEASE.invokeExact(id);
    } catch (Throwable error) {
      throw new IllegalStateException("ish_ffi_cancellation_token_release: " + error, error);
    }
  }
}

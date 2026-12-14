package io.github.ishharness;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.Locale;
import java.util.Map;
import java.util.Optional;
import java.util.stream.Stream;

/** Finds and loads the native library. The lookup is the same in every ISH SDK: the explicit path given to the client (loaded as given); else the file the environment variable ISH_NATIVE_LIBRARY names (it must exist); else the library bundled with the package; else the platform file name for the system loader. A process loads one library: the first load decides, and a later explicit path naming another file fails. */
final class Kernel {
  private static final String ENV = "ISH_NATIVE_LIBRARY";
  private static final Map<String, String> FILES = Map.of("macos", "libish_core.dylib", "windows", "ish_core.dll", "linux", "libish_core.so");
  private static final Map<String, String> BUNDLED = Map.of(
      "macos-aarch64", "/native/macos-arm64/libish_core.dylib", "windows-x86_64", "/native/windows-x86_64/ish_core.dll",
      "linux-x86_64", "/native/linux-x86_64/libish_core.so", "linux-aarch64", "/native/linux-aarch64/libish_core.so");
  private static final Map<String, String> ARCHITECTURES = Map.of("amd64", "x86_64", "x86_64", "x86_64", "x64", "x86_64", "aarch64", "aarch64", "arm64", "aarch64");
  private static Native loaded;
  private static String loadedFrom;

  private Kernel() {}

  /** The operating system key: macos, windows or linux. */
  private static String system() {
    String name = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
    return name.contains("mac") || name.contains("darwin") ? "macos" : name.contains("win") ? "windows" : "linux";
  }

  private static String architecture() {
    return ARCHITECTURES.getOrDefault(System.getProperty("os.arch", "").toLowerCase(Locale.ROOT), "");
  }

  private static Optional<String> text(String value) {
    return Optional.ofNullable(value).map(String::trim).filter(trimmed -> !trimmed.isEmpty());
  }

  private static String mustBeFile(String path) {
    if (!new File(path).isFile()) {
      throw IshException.library(ENV + "=" + path + " is not a file");
    }
    return path;
  }

  /** Copies the bundled library to a private temporary directory, kept for the process lifetime. */
  private static String extract(String resource) {
    try (InputStream input = Kernel.class.getResourceAsStream(resource)) {
      File library = File.createTempFile("ish-harness-native-", resource.substring(resource.lastIndexOf('/') + 1));
      library.deleteOnExit();
      try (OutputStream output = new FileOutputStream(library)) {
        input.transferTo(output);
      }
      return library.getPath();
    } catch (IOException | RuntimeException error) {
      return FILES.get(system());
    }
  }

  private static Optional<String> bundled() {
    return Optional.ofNullable(BUNDLED.get(system() + "-" + architecture())).filter(resource -> Kernel.class.getResource(resource) != null).map(Kernel::extract);
  }

  /** The library to load for `explicit` (none: blank). */
  static String locate(String explicit) {
    return Stream.of(text(explicit), text(System.getenv(ENV)).map(Kernel::mustBeFile), bundled()).flatMap(Optional::stream).findFirst().orElse(FILES.get(system()));
  }

  private static boolean sameFile(String first, String second) {
    try {
      return first.equals(second) || new File(first).getCanonicalFile().equals(new File(second).getCanonicalFile());
    } catch (IOException | RuntimeException error) {
      return false;
    }
  }

  private static Native ready(Native library) {
    long version = library.abiVersion();
    if (version >> 16 != Native.ABI_MAJOR || (version & 0xFFFF) < Native.ABI_MINOR) {
      throw IshException.library(String.format("unsupported ISH ABI version 0x%08X; this SDK needs major %d, minor >= %d", version, Native.ABI_MAJOR, Native.ABI_MINOR));
    }
    return library;
  }

  /** The process's library, loaded and ABI-checked on first use. */
  static synchronized Native load(String explicit) {
    if (loaded != null) {
      text(explicit).filter(path -> !sameFile(path, loadedFrom)).ifPresent(path -> {
        throw IshException.library(String.format("libish_core is already loaded from %s; a process loads one library (asked for %s)", loadedFrom, path));
      });
      return loaded;
    }
    String found = locate(explicit);
    try {
      loaded = ready(new Native(found));
    } catch (LinkageError | IllegalArgumentException error) {
      throw IshException.library(error.getMessage() + "; set " + ENV + " or pass the library path");
    }
    loadedFrom = found;
    return loaded;
  }
}

package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Arrays;
import java.util.HexFormat;
import java.util.Locale;
import java.util.Map;
import java.util.Optional;

/** Finds and loads the native library.
 * %%LOOKUP%% */
final class Kernel {
  private static final String ENV = "ISH_NATIVE_LIBRARY";
%%TABLES%%
  private static Native loaded;
  private static String loadedFrom;

  private Kernel() {}

  /** The operating system key: macos, windows or linux. */
  private static String system() {
    String name = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
    return name.contains("mac") || name.contains("darwin") ? "macos" : name.contains("win") ? "windows" : "linux";
  }

  /** The package-relative path of the bundled copy for an operating system key and a processor name, if the table lists it. */
  static Optional<String> bundledRelative(String system, String machine) {
    return Optional.ofNullable(BUNDLED.get(system + "-" + ARCHITECTURES.get(machine.toLowerCase(Locale.ROOT))));
  }

  private static Optional<String> text(String value) {
    if (value != null && value.indexOf(0) >= 0) {
      throw IshException.hostError("nul_byte", Map.of(), null);
    }
    return Optional.ofNullable(value).map(String::strip).filter(stripped -> !stripped.isBlank());
  }

  private static String mustBeFile(String path) {
    if (!new File(path).isFile()) {
      throw IshException.hostError("library_not_found", Map.of("path", Json.str(path)), null);
    }
    return path;
  }

  /** The bundled library extracted to a content-addressed file, one per library build on the machine (see extractBytes). */
  private static String extract(String resource) {
    try (InputStream input = Kernel.class.getResourceAsStream(resource)) {
      return extractBytes(resource.substring(resource.lastIndexOf('/') + 1), input.readAllBytes());
    } catch (IOException error) {
      throw IshException.hostError("library_load_failed", Map.of("path", Json.str(resource)), error);
    }
  }

  /** The library bytes at <java.io.tmpdir>/ish-harness/<abi>-<sha256>/<name>: the path depends only on the content, so every JVM
   * and every call gets the same file and nothing is created per process; an intact file is reused as it is (a loaded Windows DLL
   * can be neither replaced nor deleted), a missing or damaged one is written to a temporary file and renamed into place
   * (concurrent JVMs are safe: a lost race finds the same bytes already there). */
  static String extractBytes(String name, byte[] bytes) throws IOException {
    File directory = new File(new File(System.getProperty("java.io.tmpdir"), "ish-harness"), Native.ABI_MAJOR + "." + Native.ABI_MINOR + "-" + digest(bytes));
    File library = new File(directory, name);
    if (!intact(library, bytes)) {
      publish(directory, library, bytes);
    }
    return library.getPath();
  }

  private static String digest(byte[] bytes) {
    try {
      return HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(bytes));
    } catch (NoSuchAlgorithmException error) {
      throw IshException.hostError("library_load_failed", Map.of("path", Json.str("SHA-256")), error);
    }
  }

  private static boolean intact(File library, byte[] bytes) {
    try (InputStream input = new FileInputStream(library)) {
      return Arrays.equals(input.readAllBytes(), bytes);
    } catch (IOException error) {
      return false;
    }
  }

  /** Writes the bytes beside the library and renames them into place. File.renameTo does not replace an existing file on
   * Windows, so a damaged file in the way is deleted first; a file that cannot be deleted (a loaded Windows DLL) or that another
   * JVM placed meanwhile is fine when its bytes are intact. */
  private static void publish(File directory, File library, byte[] bytes) throws IOException {
    directory.mkdirs();
    File part = File.createTempFile("part-", ".tmp", directory);
    try {
      try (OutputStream output = new FileOutputStream(part)) {
        output.write(bytes);
      }
      if (!replace(part, library) && !intact(library, bytes)) {
        throw IshException.hostError("library_load_failed", Map.of("path", Json.str(library.getPath())), null);
      }
    } finally {
      part.delete();
    }
  }

  private static boolean replace(File part, File library) {
    return part.renameTo(library) || (library.delete() && part.renameTo(library));
  }

  private static Optional<String> bundled() {
    return bundledRelative(system(), System.getProperty("os.arch", "")).map(relative -> "/" + relative).filter(resource -> Kernel.class.getResource(resource) != null).map(Kernel::extract);
  }

  /** The library to load: the explicit path, else `configured` (the value of ISH_NATIVE_LIBRARY), each an existing file; else the bundled copy; else the platform file name for the system loader. */
  static String locate(String explicit, String configured) {
    Optional<String> found = text(explicit).or(() -> text(configured)).map(Kernel::mustBeFile).or(Kernel::bundled);
    return found.isPresent() ? found.get() : FILES.get(system());
  }

  private static boolean sameFile(String first, String second) {
    try {
      return first.equals(second) || new File(first).getCanonicalFile().equals(new File(second).getCanonicalFile());
    } catch (IOException | RuntimeException error) {
      return false;
    }
  }

  /** The library after Rust's ABI check; one that fails it is unloaded (its answer is already freed). */
  private static Native ready(Native library) {
    try {
      Json.readEnvelope(library, library.abiCheck());
    } catch (RuntimeException | Error error) {
      library.unload();
      throw error;
    }
    return library;
  }

  /** The process's library, loaded and ABI-checked on first use. */
  static synchronized Native load(String explicit) {
    if (loaded != null) {
      text(explicit).filter(path -> !sameFile(path, loadedFrom)).ifPresent(path -> {
        Map<String, JsonNode> refused = Map.of("loaded", Json.str(loadedFrom), "asked", Json.str(path));
        throw IshException.hostError("library_already_loaded", refused, null);
      });
      return loaded;
    }
    String found = locate(explicit, System.getenv(ENV));
    try {
      loaded = ready(Native.open(found));
    } catch (LinkageError | IllegalArgumentException error) {
      throw IshException.hostError("library_load_failed", Map.of("path", Json.str(found)), error);
    }
    loadedFrom = found;
    return loaded;
  }
}

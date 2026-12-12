package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import io.github.ishharness.ffi.NativeLocator;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.zip.ZipEntry;
import java.util.zip.ZipOutputStream;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Lookup order and jar extraction of the generated native locator. The environment-dependent steps run in a child JVM so
 * that the parent's environment, library path and extraction cache are not touched. */
class NativeLocatorTest {
  /** Child entry point: prints the located path, or the failure message prefixed with FAIL:. */
  public static final class Probe {
    public static void main(String[] args) {
      try {
        System.out.println("OK:" + NativeLocator.locate(args.length > 0 && !args[0].isEmpty() ? args[0] : null));
      } catch (RuntimeException error) {
        System.out.println("FAIL:" + error.getMessage());
      }
    }
  }

  private static String realLibrary() {
    String configured = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(configured != null && new File(configured).isFile(), "ISH_NATIVE_LIBRARY must name the library");
    return configured;
  }

  private static String probe(Path workDir, List<String> jvmArgs, String extraClasspath, String explicit, String envLibrary) throws Exception {
    List<String> command = new ArrayList<>();
    command.add(Path.of(System.getProperty("java.home"), "bin", "java").toString());
    command.addAll(jvmArgs);
    command.add("--enable-native-access=ALL-UNNAMED");
    command.add("-cp");
    command.add(System.getProperty("java.class.path") + (extraClasspath == null ? "" : File.pathSeparator + extraClasspath));
    command.add(Probe.class.getName());
    command.add(explicit == null ? "" : explicit);
    ProcessBuilder builder = new ProcessBuilder(command).directory(workDir.toFile()).redirectErrorStream(true);
    builder.environment().remove("ISH_NATIVE_LIBRARY");
    if (envLibrary != null) builder.environment().put("ISH_NATIVE_LIBRARY", envLibrary);
    Process process = builder.start();
    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
    assertEquals(0, process.waitFor(), output);
    return output.lines().filter(line -> line.startsWith("OK:") || line.startsWith("FAIL:")).findFirst().orElseThrow(() -> new AssertionError(output));
  }

  private static Path jarWith(Path directory, String library) throws Exception {
    String resource = NativeLocator.resourcePath(System.getProperty("os.name"), System.getProperty("os.arch"));
    Assumptions.assumeTrue(resource != null, "this platform has no bundled library layout");
    Path jar = directory.resolve("bundle.jar");
    try (ZipOutputStream out = new ZipOutputStream(Files.newOutputStream(jar))) {
      out.putNextEntry(new ZipEntry(resource.substring(1)));
      Files.copy(Path.of(library), out);
      out.closeEntry();
    }
    return jar;
  }

  @Test
  void resourcePathNamesEachBundledPlatformAndNullElsewhere() {
    assertEquals("/native/macos-arm64/libish_core.dylib", NativeLocator.resourcePath("Mac OS X", "aarch64"));
    assertNull(NativeLocator.resourcePath("Mac OS X", "x86_64"));
    assertEquals("/native/windows-x86_64/ish_core.dll", NativeLocator.resourcePath("Windows 11", "amd64"));
    assertEquals("/native/linux-x86_64/libish_core.so", NativeLocator.resourcePath("Linux", "x64"));
    assertEquals("/native/linux-aarch64/libish_core.so", NativeLocator.resourcePath("Linux", "arm64"));
    assertNull(NativeLocator.resourcePath("FreeBSD", "amd64"));
    assertTrue(NativeLocator.fileName().contains("ish_core"));
  }

  @Test
  void explicitPathWinsAndIsReturnedAsGivenEvenWhenMissing() {
    assertEquals("/no/such/lib", NativeLocator.locate("  /no/such/lib "));
    assertThrows(RuntimeException.class, () -> new IshClient(Path.of("/no/such/lib")), "a missing explicit file fails at load time");
  }

  @Test
  void bareNamesGoToTheSystemLoaderAndFailuresNameTheLibrary(@TempDir Path dir) throws Exception {
    realLibrary();
    // ISH_NATIVE_LIBRARY must name an existing file; an explicit bare name goes to the system loader as given
    assertEquals("FAIL:ISH_NATIVE_LIBRARY=ish_core_missing is not a file", probe(dir, List.of(), null, null, "ish_core_missing"));
    assertEquals("OK:ish_core_missing", probe(dir, List.of(), null, "ish_core_missing", null));
    IllegalStateException error = assertThrows(IllegalStateException.class, () -> new io.github.ishharness.ffi.NativeLib("ish_core_missing"));
    assertTrue(error.getMessage().contains("'ish_core_missing'") && error.getCause() != null, error.getMessage());
    String missing = dir.resolve("missing.so").toString();
    assertEquals("FAIL:ISH_NATIVE_LIBRARY=" + missing + " is not a file", probe(dir, List.of(), null, null, missing));
  }

  @Test
  void environmentVariableBeatsLibraryPathAndBundledJar(@TempDir Path dir) throws Exception {
    String library = realLibrary();
    Path fakeDir = Files.createDirectory(dir.resolve("libpath"));
    Files.write(fakeDir.resolve(NativeLocator.fileName()), new byte[] {1});
    Path jar = jarWith(dir, library);
    String located = probe(dir, List.of("-Djava.library.path=" + fakeDir), jar.toString(), null, library);
    assertEquals("OK:" + library, located);
  }

  @Test
  void javaLibraryPathIsNotConsultedBeforeTheBundledJar(@TempDir Path dir) throws Exception {
    String library = realLibrary();
    Path libDir = Files.createDirectory(dir.resolve("libpath"));
    Files.copy(Path.of(library), libDir.resolve(NativeLocator.fileName()));
    Path jar = jarWith(dir, library);
    String located = probe(dir, List.of("-Djava.library.path=" + libDir), jar.toString(), null, null);
    assertTrue(located.startsWith("OK:") && Path.of(located.substring(3)).getParent().getFileName().toString().startsWith("ish-harness-native-"), located);
  }

  @Test
  void bundledJarResourceIsExtractedToAPrivateDirectoryAndLoads(@TempDir Path dir) throws Exception {
    String library = realLibrary();
    Path jar = jarWith(dir, library);
    String located = probe(dir, List.of("-Djava.library.path=" + dir.resolve("empty")), jar.toString(), null, null);
    assertTrue(located.startsWith("OK:"), located);
    Path extracted = Path.of(located.substring(3));
    assertTrue(extracted.getParent().getFileName().toString().startsWith("ish-harness-native-"), extracted.toString());
    assertEquals(Files.size(Path.of(library)), Files.size(extracted));
    assertNotEquals(Path.of(library), extracted);
    // the test JVM already loaded ISH_NATIVE_LIBRARY (one library per process), so the copy is compared, not loaded
    assertEquals(-1L, Files.mismatch(Path.of(library), extracted));
  }

  @Test
  void withoutPathEnvironmentOrBundleTheFileNameGoesToTheSystemLoader(@TempDir Path dir) throws Exception {
    realLibrary();
    assertEquals("OK:" + NativeLocator.fileName(), probe(dir, List.of(), null, null, null));
  }
}

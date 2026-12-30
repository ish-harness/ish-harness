"""The generated Java tests (src/test/java/io/github/ishharness/Generated*.java), written against the 0.2.0 surface.

Every test here reads the one SDK description (describe/api.json) or a shared table (native_library.py, envelope_tests.py); none is written by hand.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "describe"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from targets import native_library as lib  # noqa: E402
import native_tests  # noqa: E402
from java_util import BANNER, const_name, getter, ident, lit, setter  # noqa: E402

HEAD = f"// {BANNER}\npackage io.github.ishharness;\n\n"
ASSERTS = "import static org.junit.jupiter.api.Assertions.{};\n"


def asserts(*names: str) -> str:
    return "".join(ASSERTS.format(n) for n in sorted(names)) + "\n"


def sample(t: dict) -> str:
    """A Java value for a positional member of a class: a scalar value, else null (a class does not validate what it holds)."""
    return {"string": '"x"', "integer": "1", "number": "1.0", "boolean": "true"}.get(t["k"], "null")


def eager(c: dict) -> bool:
    """A class a caller constructs whose constructor makes its Rust handle (the generator rule `eager_handle`)."""
    return c["kind"] == "handle" and c.get("constructible", True) and not c.get("extends") and (c.get("creator") or {}).get("kind") in ("operation", "entry")


def options_name(description: dict, c: dict) -> str | None:
    """The options class of an eager handle: `<Type>Options`, `<Type>OptionsInit` when that is a schema type; None without optional members."""
    if not any(not m.get("positional") for m in c.get("members", [])):
        return None
    name = c["name"] + "Options"
    return name + "Init" if name in description["types"] else name


def classes(description: dict) -> str:
    """Every public class that is not a handle a caller constructs builds without a native call (the eager handles are in `eager_handles`)."""
    tests = []
    for name, c in description["classes"].items():
        if c["internal"] or c.get("extends") or c["kind"] in ("static", "stream"):
            continue
        if not c.get("constructible", True) or eager(c):
            continue
        positional = [m for m in c["members"] if m.get("positional")]
        args = ", ".join(sample(m["type"]) if not m.get("host") and not m.get("handle") else "null" for m in positional)
        check = "".join(f"    assertEquals({sample(m['type'])}, value.{getter(ident(m['name']))}());\n" for m in positional if m["type"]["k"] in ("string", "integer", "number", "boolean") and not m.get("host") and not m.get("handle"))
        close = "    value.close();\n    value.close();\n" if c.get("close") and c["creator"]["kind"] in ("operation", "entry") else ""
        tests.append(f"  @Test\n  void {ident(name)[:1].lower() + ident(name)[1:]}Constructs() {{\n    {name} value = new {name}({args});\n    assertNotNull(value);\n{check}{close}  }}\n")
    return (HEAD + asserts("assertEquals", "assertNotNull") + "import io.github.ishharness.types.*;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** Every value, static and borrowing class the SDK description defines constructs with its required members and no native call. */\n"
            "class GeneratedClassTest {\n" + "\n".join(tests) + "}\n")


def unions(description: dict, cases: list[tuple[str, str, str]]) -> str:
    rows = "".join(f"      new String[] {{{json.dumps(n)}, {json.dumps(v)}, {json.dumps(text)}}},\n" for n, v, text in cases)
    return (HEAD + asserts("assertEquals") + "import com.fasterxml.jackson.databind.JsonNode;\nimport io.github.ishharness.internal.*;\nimport java.lang.reflect.Method;\nimport java.util.List;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** Every variant of every union decodes to its own variant, whatever order the variants are tried in. */\n"
            "class GeneratedUnionTest {\n"
            "  private static final List<String[]> CASES = List.of(\n" + rows.rstrip().rstrip(",") + "\n  );\n\n"
            "  @Test\n  void aVariantDecodesToItself() throws Exception {\n"
            "    for (String[] row : CASES) {\n"
            "      Method decode = Unions.class.getMethod(\"decode\" + row[0], JsonNode.class);\n"
            "      Object value = decode.invoke(null, Wire.parse(row[2]));\n"
            "      assertEquals(row[1], value.getClass().getSimpleName(), row[0]);\n"
            "    }\n  }\n}\n")


def lookup(description: dict) -> str:
    cases = list(lib.CASES)
    message = native_tests._message(description)
    out = [HEAD + asserts("assertEquals", "assertThrows", "assertTrue")
           + "import io.github.ishharness.errors.IshError;\nimport io.github.ishharness.internal.HostErrors;\nimport io.github.ishharness.internal.Kernel;\nimport io.github.ishharness.internal.Native;\nimport java.io.IOException;\nimport java.nio.file.Files;\nimport java.nio.file.Path;\nimport java.util.List;\nimport java.util.Map;\n"
           "import java.util.Optional;\nimport org.junit.jupiter.api.Test;\nimport org.junit.jupiter.api.io.TempDir;\n\n"
           "/** The native-library lookup (sdks/generator/targets/native_library.py): ISH_NATIVE_LIBRARY, then the bundled copy, always by absolute path. */\n"
           "class GeneratedLibraryLookupTest {\n"
           f"  private static final String MESSAGE = {json.dumps(message)};\n"
           f"  private static final List<String> FILES = List.of({', '.join(json.dumps(f) for f in sorted(lib.FILES.values()))});\n\n"
           '  private static String fill(String text, Path root) {\n    return text == null ? null : text.replace("{file}", root.resolve("libish_core.test").toString()).replace("{directory}", root.resolve("directory").toString())'
           '.replace("{missing}", root.resolve("missing").resolve("libish_core.test").toString()).replace("{relative}", RELATIVE)'
           '.replace("{drive_relative}", drive(Path.of("").toAbsolutePath().toString()) + RELATIVE).replace("{rooted}", rooted(Path.of(RELATIVE).toAbsolutePath().toString()));\n  }\n\n'
           '  /** The root of a path without its last separator: "C:" or a share on Windows, nothing elsewhere. */\n'
           '  private static String root(String path) {\n    return path.substring(0, Path.of(path).getRoot().toString().length() - 1);\n  }\n\n'
           '  /** A share has no drive letter: the plain relative name. */\n'
           '  private static String drive(String path) {\n    return root(path).endsWith(":") ? root(path) : "";\n  }\n\n'
           '  private static String rooted(String path) {\n    return path.substring(root(path).length()).replace(\'/\', \'\\\\\');\n  }\n\n'
           "  /** The relative name of an existing regular file in the current folder (made by the test that names it). */\n"
           '  private static final String RELATIVE = "ish-lookup-" + ProcessHandle.current().pid() + ".test";\n\n'
           "  private static void prepare(Path root) throws IOException {\n"
           '    Files.writeString(root.resolve("libish_core.test"), "not a library");\n    Files.createDirectories(root.resolve("directory"));\n  }\n\n'
           "  private static void notFound(Path root, String configured, String path) throws IOException {\n    prepare(root);\n    String text = fill(path, root);\n"
           "    IshError refused = assertThrows(IshError.class, () -> Kernel.locate(fill(configured, root)));\n"
           '    assertEquals("library_not_found", refused.getCode());\n    assertEquals(1, refused.getRawDetails().size());\n    assertEquals(text, refused.getRawDetails().get("path").asText());\n'
           '    assertEquals(MESSAGE.replace("{path}", text), refused.getMessage());\n  }\n\n'
           "  private static void nulByte(Path root, String configured) throws IOException {\n    prepare(root);\n"
           '    IshError refused = assertThrows(IshError.class, () -> Kernel.locate(fill(configured, root)));\n    assertEquals("nul_byte", refused.getCode());\n  }\n\n'
           "  private static void located(Path root, String configured, String path) throws IOException {\n    prepare(root);\n    assertEquals(fill(path, root), Kernel.locate(fill(configured, root)));\n  }\n\n"
           "  private static void bundledOrSystem(Path root, String configured) throws IOException {\n    prepare(root);\n"
           "    String found;\n    try {\n      found = Kernel.locate(fill(configured, root));\n    } catch (IshError refused) {\n"
           "      assertEquals(\"library_not_found\", refused.getCode());\n      assertTrue(FILES.contains(refused.getRawDetails().get(\"path\").asText()), refused.getMessage());\n      return;\n    }\n"
           "    assertTrue(Path.of(found).isAbsolute() && FILES.contains(Path.of(found).getFileName().toString()), found);\n  }\n"]
    for n, c, o in cases:
        name = "".join(p.capitalize() if i else p for i, p in enumerate(n.split("_")))
        kind, _, rest = o.partition(":")
        configured = json.dumps(c) if c is not None else "null"
        call = (f"notFound(root, {configured}, {json.dumps(rest)})" if kind == "not_found" else f"located(root, {configured}, {json.dumps(rest)})" if kind == "path"
                else f"nulByte(root, {configured})" if kind == "nul_byte" else f"bundledOrSystem(root, {configured})")
        out.append(f"\n  @Test\n  void {name}(@TempDir Path root) throws IOException {{\n    {call};\n  }}\n")
    out.append("\n  @Test\n  void aLibraryInAFolderWhoseNameIsNotAsciiLoads(@TempDir Path root) throws IOException {\n"
               '    Path source = Path.of(Kernel.locate(System.getenv("ISH_NATIVE_LIBRARY")));\n'
               f"    Path folder = Files.createDirectory(root.resolve({json.dumps(lib.NON_ASCII_FOLDER)}));\n"
               "    Path copy = Files.copy(source, folder.resolve(source.getFileName()));\n"
               "    Native.open(copy.toString()).unload();\n"
               "    Files.delete(copy); // Windows deletes no file of a loaded library: it was unloaded\n  }\n"
               "\n  /** A file the system loader refuses is library_load_failed with the operating system's own text as the cause. */\n"
               "  @Test\n  void aFileThatIsNoLibraryFailsWithTheSystemLoadersOwnText(@TempDir Path root) throws Exception {\n"
               '    Path file = Files.writeString(root.resolve("ish_core.test"), "not a library");\n'
               '    List<String> lines = loads("CAUSE", "--enable-native-access=ALL-UNNAMED", System.getProperty("java.class.path"), file.toString(), root);\n'
               "    assertEquals(2, lines.size(), lines.toString());\n"
               '    for (String line : lines) {\n      assertTrue(!List.of("CAUSE null", "CAUSE ").contains(line), "the cause says why: " + line);\n    }\n  }\n'
               "\n  /** What the JVM itself raises around a native call (here: the library was unloaded) is raised as it is; it is not a failure to load\n"
               "   * the library, and no catalogue error with an empty path is made of it. */\n"
               "  @Test\n  void whatTheJvmRaisesAroundANativeCallIsRaisedAsItIs(@TempDir Path root) throws IOException {\n"
               '    Path source = Path.of(Kernel.locate(System.getenv("ISH_NATIVE_LIBRARY")));\n'
               "    Native opened = Native.open(Files.copy(source, root.resolve(source.getFileName())).toString());\n"
               "    opened.unload();\n    assertThrows(IllegalStateException.class, opened::abiVersion);\n  }\n")
    rows = ", ".join(f"new String[] {{{json.dumps(code)}, {json.dumps(text)}}}" for code, text, _ in native_tests._unanswered(description))
    out.append("\n  /** A failure a library cannot word about itself is worded here: a child JVM that has no library, and whose ISH_NATIVE_LIBRARY names no file,\n"
               "   * still answers the code with the catalogue's message. */\n"
               "  @Test\n  void aLibraryThatCannotAnswerIsNeverAskedToWordIt(@TempDir Path root) throws Exception {\n"
               f"    for (String[] row : List.of({rows})) {{\n"
               '      ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED", "-cp", System.getProperty("java.class.path"),\n'
               "          GeneratedLibraryLookupTest.class.getName(), row[0]);\n"
               '      builder.environment().put("ISH_NATIVE_LIBRARY", root.resolve("missing").resolve("libish_core.test").toString());\n'
               "      builder.redirectErrorStream(true);\n      Process process = builder.start();\n"
               "      String output = new String(process.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8).trim();\n"
               "      assertEquals(0, process.waitFor(), output);\n"
               "      assertEquals(row[0] + \" \" + row[1], output.substring(output.lastIndexOf('\\n') + 1));\n    }\n  }\n\n"
               "  /** What {@link Loads} prints after {@code prefix} (LOAD: the failure; CAUSE: its cause's own text) in a child JVM that is started with the option {@code access}, with {@code library} as ISH_NATIVE_LIBRARY (null: unset) and a\n"
               "   * temporary directory that does not exist: the refusal is what is reported, not what a fallback runs into after it. */\n"
               "  private static List<String> loads(String prefix, String access, String classPath, String library, Path cache) throws Exception {\n"
               '    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), access, "-Djava.io.tmpdir=" + cache.resolve("missing"), "-cp", classPath,\n'
               '        Loads.class.getName());\n'
               '    builder.environment().remove("ISH_NATIVE_LIBRARY");\n'
               '    Optional.ofNullable(library).ifPresent(path -> builder.environment().put("ISH_NATIVE_LIBRARY", path));\n'
               '    builder.environment().put("ISH_CACHE_DIR", cache.toString());\n'
               "    builder.redirectErrorStream(true);\n    Process process = builder.start();\n"
               "    String output = new String(process.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);\n"
               "    assertEquals(0, process.waitFor(), output);\n"
               '    return output.lines().filter(line -> line.startsWith(prefix + " ")).toList();\n  }\n\n'
               "  /** A JVM that refuses native access cannot open the library: that is library_load_failed, naming the file, with the JVM's own\n"
               "   * refusal as the cause, at the second attempt as at the first; it is not an exception of the JVM's that escapes the SDK. */\n"
               "  @Test\n  void aJvmThatRefusesNativeAccessFailsWithLibraryLoadFailed(@TempDir Path root) throws Exception {\n"
               '    String library = Kernel.locate(System.getenv("ISH_NATIVE_LIBRARY"));\n'
               '    String line = "LOAD library_load_failed IllegalCallerException " + library;\n'
               '    assertEquals(List.of(line, line), loads("LOAD", "--illegal-native-access=deny", System.getProperty("java.class.path"), library, root));\n  }\n\n'
               "  /** The same refusal when the library is the bundled copy (here: a folder on the class path that carries it): the first calls\n"
               "   * refused are the ones that ask who the user is, before anything is extracted. */\n"
               "  @Test\n  void aJvmThatRefusesNativeAccessFailsWithLibraryLoadFailedForTheBundledCopy(@TempDir Path root) throws Exception {\n"
               '    Path source = Path.of(Kernel.locate(System.getenv("ISH_NATIVE_LIBRARY")));\n'
               '    String system = source.toString().endsWith(".dll") ? "windows" : source.toString().endsWith(".dylib") ? "macos" : "linux";\n'
               '    Path copy = root.resolve("package").resolve(Kernel.bundledRelative(system, System.getProperty("os.arch")).orElseThrow());\n'
               "    Files.createDirectories(copy.getParent());\n    Files.copy(source, copy);\n"
               '    List<String> lines = loads("LOAD", "--illegal-native-access=deny", root.resolve("package") + java.io.File.pathSeparator + System.getProperty("java.class.path"), null, root.resolve("cache"));\n'
               "    assertEquals(2, lines.size(), lines.toString());\n"
               '    for (String line : lines) {\n      assertTrue(line.startsWith("LOAD library_load_failed IllegalCallerException ") && line.endsWith(source.getFileName().toString()), line);\n    }\n  }\n\n'
               "  /** The child JVM of the tests above: how loading the library failed, twice (its code, the class of its cause and the file it names). */\n"
               "  static final class Loads {\n    private Loads() {}\n\n    private static String load() {\n      try {\n        Kernel.load();\n"
               '        return "loaded";\n      } catch (IshError error) {\n'
               '        Throwable cause = error.getCause();\n'
               '        System.out.println("CAUSE " + (cause == null ? null : String.valueOf(cause.getMessage()).strip()));\n'
               '        return error.getCode() + " " + (cause == null ? null : cause.getClass().getSimpleName()) + " " + error.getRawDetails().get("path").asText();\n      }\n    }\n\n'
               '    public static void main(String[] args) {\n      System.out.println("LOAD " + load());\n      System.out.println("LOAD " + load());\n    }\n  }\n\n'
               "  /** The child JVM of the test of the codes the SDK words itself: the host error of the code. */\n"
               "  public static void main(String[] args) {\n    IshError error;\n    try {\n      error = HostErrors.raise(args[0], Map.of(), null);\n    } catch (IshError refused) {\n      error = refused;\n    }\n"
               '    System.out.println(error.getCode() + " " + error.getMessage());\n  }\n')
    for index, (s, m, p) in enumerate(lib.BUNDLED_CASES):
        want = f"Optional.of({json.dumps(p)})" if p else "Optional.empty()"
        out.append(f"\n  @Test\n  void bundledCopyPath{index}() {{\n    assertEquals({want}, Kernel.bundledRelative({json.dumps(s)}, {json.dumps(m)}));\n  }}\n")
    out.append("}\n")
    return "".join(out)


def envelope(rows: list[tuple[str, str | None, str, str]], success_without_data: str, long_string: int) -> str:
    body = "\n".join(f"      new String[] {{{json.dumps(n)}, {json.dumps(raw) if raw is not None else 'null'}, {json.dumps(c)}, {json.dumps(m)}}}," for n, raw, c, m in rows)
    return (HEAD + asserts("assertEquals", "assertThrows", "assertTrue")
            + "import io.github.ishharness.errors.IshError;\nimport io.github.ishharness.internal.Wire;\nimport io.github.ishharness.types.*;\nimport java.util.List;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** A raw native answer is raised exactly as Rust normalises it (ish_ffi_envelope_normalize), the same in every SDK. */\n"
            "class GeneratedEnvelopeTest {\n  private static final List<String[]> CASES = List.of(\n" + body.rstrip(",") + "\n  );\n\n"
            "  @Test\n  void aRawNativeAnswerIsRaisedAsRustNormalisesIt() {\n    for (String[] row : CASES) {\n"
            "      IshError raised = assertThrows(IshError.class, () -> Wire.readEnvelope(row[1]), row[0]);\n"
            "      assertEquals(row[2], raised.getCode(), row[0]);\n      assertEquals(row[3], raised.getMessage(), row[0]);\n      assertEquals(0, raised.getRawDetails().size(), row[0]);\n    }\n  }\n\n"
            "  @Test\n  void aCodeOutsideTheCatalogueIsUnclassified() {\n"
            "    IshError raised = assertThrows(IshError.class, () -> Wire.readEnvelope(\"{\\\"ok\\\":false,\\\"error\\\":\\\"x\\\",\\\"code\\\":\\\"not_in_the_catalogue\\\"}\"));\n"
            "    assertEquals(\"unclassified_error\", raised.getCode());\n    assertEquals(\"x\", raised.getMessage());\n  }\n\n"
            f"  @Test\n  void aSuccessWithoutDataAnswersNull() {{\n    assertTrue(Wire.readEnvelope({json.dumps(success_without_data)}).isNull());\n  }}\n\n"
            "  @Test\n  void anAnswerHoldingOneStringOfOver20MillionCharactersIsReadWhole() {\n"
            f"    String text = \"a\".repeat({long_string});\n"
            "    AgentRunResponse answer = new Agent().withModelHandler((request, chunks) -> new ModelResponse().withContent(text)).run(\"go\");\n"
            f"    assertTrue(answer.getContent().length() == {long_string} && answer.getContent().equals(text), \"content of \" + answer.getContent().length() + \" characters\");\n"
            "  }\n}\n")


def extraction() -> str:
    return (HEAD + asserts("assertArrayEquals", "assertEquals", "assertFalse", "assertThrows", "assertTrue")
            + "import io.github.ishharness.errors.IshError;\nimport io.github.ishharness.internal.Kernel;\nimport java.io.IOException;\nimport java.nio.charset.StandardCharsets;\n"
            "import java.nio.file.DirectoryStream;\nimport java.nio.file.Files;\nimport java.nio.file.LinkOption;\nimport java.nio.file.Path;\nimport java.nio.file.attribute.PosixFilePermission;\n"
            "import java.nio.file.attribute.PosixFilePermissions;\nimport java.util.Locale;\nimport java.util.Map;\nimport java.util.Optional;\nimport java.util.Set;\nimport java.util.UUID;\nimport java.util.stream.Stream;\n"
            "import org.junit.jupiter.api.Assumptions;\nimport org.junit.jupiter.api.Test;\nimport org.junit.jupiter.api.io.TempDir;\n\n"
            "/** The bundled native library is extracted to one content-addressed file in a folder of the user's own, never to a new file per process\n"
            " * and never to a shared folder (the same rule as Go's native.ExtractBytes). */\n"
            "class GeneratedNativeExtractionTest {\n"
            "  @TempDir\n  Path temporary;\n\n"
            "  private static byte[] library(String seed) {\n    return (\"ish native extraction probe \" + seed).getBytes(StandardCharsets.UTF_8);\n  }\n\n"
            "  private static boolean posix() {\n    return !System.getProperty(\"os.name\", \"\").toLowerCase(Locale.ROOT).contains(\"win\");\n  }\n\n"
            "  private static long perProcessEntries() throws IOException {\n"
            "    try (DirectoryStream<Path> entries = Files.newDirectoryStream(Path.of(System.getProperty(\"java.io.tmpdir\")), \"ish-harness*\")) {\n"
            "      long count = 0;\n      for (Path ignored : entries) {\n        count++;\n      }\n      return count;\n    }\n  }\n\n"
            "  /** The base is refused, as the loader's own folder and as one it shares. */\n"
            "  private static void refused(Path base, byte[] bytes) {\n"
            "    for (boolean shared : new boolean[] {false, true}) {\n"
            "      IshError raised = assertThrows(IshError.class, () -> Kernel.extractBytesIn(base, shared, \"libprobe.so\", bytes));\n"
            "      assertEquals(\"library_load_failed\", raised.getCode());\n    }\n  }\n\n"
            "  @Test\n  void extractingTwiceGivesTheSameFileAndCreatesNothingPerProcess() throws Exception {\n"
            "    String seed = UUID.randomUUID().toString();\n    long before = perProcessEntries();\n    Path base = temporary.resolve(\"ish\");\n"
            "    Path first = Path.of(Kernel.extractBytesIn(base, false, \"libprobe.so\", library(seed)));\n"
            "    assertTrue(first.startsWith(base.resolve(\"native\")), first.toString());\n"
            "    assertEquals(first.toString(), Kernel.extractBytesIn(base, false, \"libprobe.so\", library(seed)));\n"
            "    assertArrayEquals(library(seed), Files.readAllBytes(first));\n"
            "    try (Stream<Path> siblings = Files.list(first.getParent())) {\n      assertEquals(1, siblings.count(), \"no part file is left beside the library\");\n    }\n"
            "    if (posix()) {\n"
            "      for (Path path : new Path[] {base, base.resolve(\"native\"), first.getParent(), first}) {\n"
            "        Set<PosixFilePermission> permissions = Files.getPosixFilePermissions(path);\n"
            "        for (PosixFilePermission bit : permissions) {\n          assertTrue(bit.name().startsWith(\"OWNER\"), path + \" is owner-only: \" + permissions);\n        }\n      }\n    }\n"
            "    Files.writeString(first, \"damaged\");\n"
            "    assertEquals(first.toString(), Kernel.extractBytesIn(base, false, \"libprobe.so\", library(seed)));\n"
            "    assertArrayEquals(library(seed), Files.readAllBytes(first), \"a damaged file is replaced by the right bytes\");\n"
            "    assertFalse(first.toString().equals(Kernel.extractBytesIn(base, false, \"libprobe.so\", library(seed + \"x\"))), \"other content gets another file\");\n"
            "    assertEquals(before, perProcessEntries(), \"nothing appears in the shared temporary folder\");\n  }\n\n"
            "  /** Callers that start together extract together, over no file or a damaged one: each gets the file, none is refused because another is replacing it. */\n"
            "  @Test\n  void firstExtractionsAtOnceAllSucceed() throws Exception {\n"
            "    byte[] bytes = library(UUID.randomUUID().toString().repeat(1 << 14));\n"
            "    for (int round = 0; round < 100; round++) {\n"
            "      Path base = temporary.resolve(\"together-\" + round);\n      if (posix() && round % 2 == 1) {\n        Files.writeString(Path.of(Kernel.extractBytesIn(base, false, \"libprobe.so\", bytes)), \"damaged\");\n      }\n"
            "      java.util.stream.IntStream.range(0, 8).parallel().forEach(caller -> {\n"
            "        try {\n          Kernel.extractBytesIn(base, false, \"libprobe.so\", bytes);\n"
            "        } catch (IOException error) {\n          throw new java.io.UncheckedIOException(error);\n        }\n      });\n    }\n  }\n\n"
            "  @Test\n  void theExtractionFolderFollowsTheCacheRules() {\n"
            "    Path t = temporary.resolve(\"t\");\n"
            "    String c = temporary.resolve(\"c\").toString(), x = temporary.resolve(\"x\").toString(), h = temporary.resolve(\"h\").toString(), r = temporary.resolve(\"r\").toString();\n"
            "    assertEquals(Path.of(c, \"ish\"), Kernel.cacheBase(Map.of(\"ISH_CACHE_DIR\", c, \"XDG_CACHE_HOME\", x, \"HOME\", h), \"linux\", t.toString(), \"1000\"));\n"
            "    // a later variable that no path can spell (here a NUL; a non-ASCII name in an ASCII locale) does not decide over ISH_CACHE_DIR\n"
            "    assertEquals(Path.of(c, \"ish\"), Kernel.cacheBase(Map.of(\"ISH_CACHE_DIR\", c, \"XDG_CACHE_HOME\", \"/a\\0b\", \"HOME\", \"/a\\0b\"), \"linux\", t.toString(), \"1000\"));\n"
            "    assertEquals(Path.of(x, \"ish\"), Kernel.cacheBase(Map.of(\"XDG_CACHE_HOME\", x, \"HOME\", h), \"linux\", t.toString(), \"1000\"));\n"
            "    assertEquals(Path.of(h, \".cache\", \"ish\"), Kernel.cacheBase(Map.of(\"XDG_CACHE_HOME\", \"relative\", \"HOME\", h), \"linux\", t.toString(), \"1000\"));\n"
            "    assertEquals(Path.of(h, \"Library\", \"Caches\", \"ish\"), Kernel.cacheBase(Map.of(\"XDG_CACHE_HOME\", x, \"HOME\", h), \"macos\", t.toString(), \"1000\"));\n"
            "    assertEquals(Path.of(r, \"ish\"), Kernel.cacheBase(Map.of(\"XDG_RUNTIME_DIR\", r), \"linux\", t.toString(), \"1000\"));\n"
            "    assertEquals(t.resolve(\"ish-1000\"), Kernel.cacheBase(Map.of(), \"linux\", t.toString(), \"1000\"));\n"
            "    if (!posix()) {\n      assertEquals(Path.of(x, \"ish\"), Kernel.cacheBase(Map.of(\"LOCALAPPDATA\", x, \"HOME\", h), \"windows\", t.toString(), \"tag\"));\n    }\n  }\n\n"
            "  /** A folder of the test's own, owner-only whatever the umask: the folder a base is made in is checked. */\n"
            "  private Path folder(String name) throws IOException {\n    Path made = Files.createDirectory(temporary.resolve(name));\n"
            "    if (posix()) {\n      Files.setPosixFilePermissions(made, java.nio.file.attribute.PosixFilePermissions.fromString(\"rwx------\"));\n    }\n    return made;\n  }\n\n"
            "  /** A cache variable that no path can spell is a cache base that cannot be used: library_load_failed, not the JVM's own exception. */\n"
            "  @Test\n  void aCacheVariableThatIsNoPathIsLibraryLoadFailed() {\n"
            "    IshError raised = assertThrows(IshError.class, () -> Kernel.cacheBase(Map.of(\"ISH_CACHE_DIR\", \"/a\\0b\"), \"linux\", temporary.toString(), \"1000\"));\n"
            "    assertEquals(\"library_load_failed\", raised.getCode());\n    assertEquals(\"/a\\0b\", raised.getRawDetails().get(\"path\").asText());\n  }\n\n"
            "  /** A folder other users have the rights to (Windows) or the mode (Unix), made for the test. */\n"
            "  private Path enclosing(int mode, String rights) throws Exception {\n"
            "    Path made = Files.createDirectory(Files.createTempDirectory(temporary, \"of-\").resolve(\"enclosing\"));\n"
            "    if (posix()) {\n      Files.setAttribute(made, \"unix:mode\", mode);\n    } else {\n"
            "      assertTrue(icacls(made.toString(), \"/grant\", \"*S-1-1-0:\" + rights), \"icacls grants \" + rights);\n    }\n    return made;\n  }\n\n"
            "  /** A folder another user can swap things in holds no base, its own or a shared one: a base there could be replaced after its check. It is\n"
            "   * refused before anything is created in it. A folder every user can only add to (the sticky bit of /tmp; the access list of\n"
            "   * C:\\Windows\\Temp) does. */\n"
            "  @Test\n  void aBaseInAFolderWhereOthersCanSwapItIsRefused() throws Exception {\n"
            "    byte[] bytes = library(UUID.randomUUID().toString());\n"
            "    for (boolean shared : new boolean[] {false, true}) {\n"
            "      for (String rights : new String[] {\"(DC)\", \"(D)\", \"(WDAC)\", \"(WO)\", \"M\", \"F\"}) {\n"
            "        Path open = enclosing(0777, rights);\n"
            "        IshError raised = assertThrows(IshError.class, () -> Kernel.extractBytesIn(open.resolve(\"ish\"), shared, \"libprobe.so\", bytes), rights);\n"
            "        assertEquals(\"library_load_failed\", raised.getCode());\n        assertEquals(open.toString(), raised.getRawDetails().get(\"path\").asText());\n"
            "        assertEquals(0, entries(open), \"nothing is created in a refused folder\");\n      }\n"
            "      Kernel.extractBytesIn(enclosing(01777, \"(S,WD,AD,X)\").resolve(\"ish\"), shared, \"libprobe.so\", bytes);\n    }\n"
            "    // an entry for what is created inside does not apply to the folder; the loader's own base takes it off again\n"
            "    Kernel.extractBytesIn(enclosing(01777, \"(OI)(CI)(IO)F\").resolve(\"ish\"), false, \"libprobe.so\", bytes);\n  }\n\n"
            "  /** The usual folders hold a base: this process's temporary directory and the system's shared one. Where the machine gives every user full\n"
            "   * control of the shared one (some Windows runner images do), it is refused as any such folder is. */\n"
            "  @Test\n  void theUsualTemporaryFoldersHoldABase() throws Exception {\n"
            "    Path shared = posix() ? Path.of(\"/tmp\") : Path.of(System.getenv(\"SystemRoot\"), \"Temp\");\n"
            "    for (Path folder : new Path[] {Path.of(System.getProperty(\"java.io.tmpdir\")), shared}) {\n"
            "      Path base = folder.resolve(\"ish-test-\" + UUID.randomUUID());\n"
            "      if (folder.equals(shared) && !posix() && java.util.regex.Pattern.compile(\"\\\\\\\\Users:(\\\\(I\\\\))?\\\\((F|M)\\\\)\").matcher(accessList(folder)).find()) {\n"
            "        IshError raised = assertThrows(IshError.class, () -> Kernel.extractBytesIn(base, false, \"libprobe.so\", library(UUID.randomUUID().toString())));\n"
            "        assertEquals(\"library_load_failed\", raised.getCode());\n        continue;\n      }\n"
            "      Path library = Path.of(Kernel.extractBytesIn(base, false, \"libprobe.so\", library(UUID.randomUUID().toString())));\n"
            "      for (Path made = library; !made.equals(folder); made = made.getParent()) {\n        Files.delete(made);\n      }\n    }\n  }\n\n"
            "  @Test\n  void theUserIdComesFromTheCLibraryElseFromAFileTheJvmCreates() throws Exception {\n"
            "    Assumptions.assumeTrue(posix(), \"Unix user ids\");\n"
            "    assertEquals(42L, Kernel.userId(Optional.of(42L), temporary));\n"
            "    Path probe = Files.createTempFile(temporary, \"owner\", \".txt\");\n"
            "    long expected = Integer.toUnsignedLong((Integer) Files.getAttribute(probe, \"unix:uid\"));\n    Files.delete(probe);\n"
            "    assertEquals(expected, Kernel.userId(Optional.empty(), temporary), \"without getuid the id is the owner of a file the JVM creates\");\n"
            "    try (Stream<Path> left = Files.list(temporary)) {\n      assertEquals(0, left.count(), \"the probe file is deleted\");\n    }\n"
            "    assertThrows(java.io.IOException.class, () -> Kernel.userId(Optional.empty(), temporary.resolve(\"missing\")), \"no answer is never a guess\");\n  }\n\n"
            "  @Test\n  void theTemporaryFolderIsNamedForTheUser() throws Exception {\n"
            "    String tag = Kernel.userTag();\n    assertTrue(tag.matches(posix() ? \"[0-9]+\" : \"S-1-[0-9]+(-[0-9]+)+\"), tag);\n"
            "    assertEquals(\"ish-\" + tag, Kernel.temporaryBase(temporary.toString(), tag).getFileName().toString());\n  }\n\n"
            "  private static boolean icacls(String path, String flag, String value) throws Exception {\n"
            "    Process process = new ProcessBuilder(\"icacls\", path, flag, value).redirectErrorStream(true).start();\n"
            "    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);\n"
            "    System.err.println(\"icacls \" + path + \" \" + flag + \" \" + value + \": \" + output);\n    return process.waitFor() == 0;\n  }\n\n"
            "  private static boolean ownerOnly(Path path) throws Exception {\n    return Kernel.ownerOnly(path);\n  }\n\n"
            "  /** The access list of the path as icacls prints it. */\n"
            "  private static String accessList(Path path) throws Exception {\n"
            "    Process process = new ProcessBuilder(\"icacls\", path.toString()).redirectErrorStream(true).start();\n"
            "    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);\n"
            "    assertEquals(0, process.waitFor(), output);\n    return output;\n  }\n\n"
            "  private static long entries(Path folder) throws Exception {\n    try (Stream<Path> inside = Files.list(folder)) {\n      return inside.count();\n    }\n  }\n\n"
            "  /** Windows: a base the loader shares with the core (the cache base) is checked and never rewritten. One that allows only the user and the\n"
            "   * system's own accounts is used as it is, and the loader's own folders below it allow the user alone; one that lets everyone write is\n"
            "   * refused, left as it is, and nothing is created in it. */\n"
            "  @Test\n  void onWindowsASharedBaseIsCheckedAndNeverRewritten() throws Exception {\n"
            "    Assumptions.assumeFalse(posix(), \"Windows access lists\");\n"
            "    Path base = folder(\"ish\");\n"
            "    String before = accessList(base);\n"
            "    Path library = Path.of(Kernel.extractBytesIn(base, true, \"probe.dll\", library(UUID.randomUUID().toString())));\n"
            "    assertEquals(before, accessList(base), \"the shared base is not rewritten\");\n"
            "    for (Path path : new Path[] {base.resolve(\"native\"), library.getParent(), library}) {\n"
            "      assertTrue(ownerOnly(path), path + \" allows only its owner\");\n    }\n"
            "    Path open = folder(\"ish-open\");\n"
            "    assertTrue(icacls(open.toString(), \"/grant\", \"*S-1-1-0:(OI)(CI)F\"), \"icacls grants everyone write\");\n"
            "    String opened = accessList(open);\n"
            "    IshError raised = assertThrows(IshError.class, () -> Kernel.extractBytesIn(open, true, \"probe.dll\", library(UUID.randomUUID().toString())));\n"
            "    assertEquals(\"library_load_failed\", raised.getCode());\n"
            "    assertEquals(opened, accessList(open), \"a refused shared base is not rewritten\");\n"
            "    assertEquals(0, entries(open), \"nothing is created in a refused shared base\");\n  }\n\n"
            "  /** Windows: a folder made for its owner alone lists OWNER RIGHTS beside the system's accounts (Python's tempfile.mkdtemp makes one).\n"
            "   * That entry gives no one but the owner anything, so the folder is used, as a shared base and as the loader's own. */\n"
            "  @Test\n  void onWindowsAFolderThatAllowsItsOwnerByOwnerRightsIsUsed() throws Exception {\n"
            "    Assumptions.assumeFalse(posix(), \"Windows access lists\");\n"
            "    for (boolean shared : new boolean[] {false, true}) {\n"
            "      Path base = folder(\"ish-owner-rights-\" + shared);\n"
            "      Process made = new ProcessBuilder(\"icacls\", base.toString(), \"/inheritance:r\", \"/grant\", \"*S-1-3-4:(OI)(CI)F\",\n"
            "          \"*S-1-5-18:(OI)(CI)F\", \"*S-1-5-32-544:(OI)(CI)F\").inheritIO().start();\n"
            "      assertEquals(0, made.waitFor(), \"icacls gives the folder to its owner\");\n"
            "      Kernel.extractBytesIn(base, shared, \"probe.dll\", library(UUID.randomUUID().toString()));\n    }\n  }\n\n"
            "  /** Windows: the list the loader gives its own folder is protected. An entry added to the parent afterwards, inherited by everything\n"
            "   * below it, does not reach the folder or the file. */\n"
            "  @Test\n  void onWindowsTheOwnFoldersDoNotInheritFromTheParent() throws Exception {\n"
            "    Assumptions.assumeFalse(posix(), \"Windows access lists\");\n"
            "    Path parent = folder(\"parent\");\n    Path base = parent.resolve(\"ish-own\");\n"
            "    Path library = Path.of(Kernel.extractBytesIn(base, false, \"probe.dll\", library(UUID.randomUUID().toString())));\n"
            "    assertTrue(icacls(parent.toString(), \"/grant\", \"*S-1-1-0:(OI)(CI)F\"), \"icacls grants everyone write on the parent\");\n"
            "    for (Path path : new Path[] {base, base.resolve(\"native\"), library.getParent(), library}) {\n"
            "      assertTrue(ownerOnly(path), path + \" inherited nothing from its parent\");\n    }\n  }\n\n"
            "  /** Windows: a junction where a base should be is refused, whoever made it and wherever it points, before the owner or the access list\n"
            "   * of what it points to is read; the folder it points to is not written to and its access list is not changed. */\n"
            "  @Test\n  void onWindowsAJunctionIsRefusedAndWhatItPointsToIsLeftAlone() throws Exception {\n"
            "    Assumptions.assumeFalse(posix(), \"Windows junctions\");\n"
            "    Path target = folder(\"target\");\n"
            "    assertTrue(icacls(target.toString(), \"/grant\", \"*S-1-1-0:(OI)(CI)F\"), \"icacls grants everyone write\");\n"
            "    Path junction = temporary.resolve(\"ish-junction\");\n"
            "    Process made = new ProcessBuilder(\"cmd\", \"/c\", \"mklink\", \"/J\", junction.toString(), target.toString()).redirectErrorStream(true).start();\n"
            "    String output = new String(made.getInputStream().readAllBytes(), StandardCharsets.UTF_8);\n"
            "    assertEquals(0, made.waitFor(), output);\n"
            "    String before = accessList(target);\n"
            "    refused(junction, library(UUID.randomUUID().toString()));\n"
            "    assertEquals(before, accessList(target), \"the folder behind the junction keeps its access list\");\n"
            "    assertEquals(0, entries(target), \"nothing is written behind the junction\");\n  }\n\n"
            "  @Test\n  void onWindowsTheFoldersAndTheFileAllowOnlyTheOwner() throws Exception {\n"
            "    Assumptions.assumeFalse(posix(), \"Windows access lists\");\n"
            "    Path base = folder(\"ish-shared\");\n"
            "    assertTrue(icacls(base.toString(), \"/grant\", \"*S-1-1-0:(OI)(CI)F\"), \"icacls grants everyone write\");\n"
            "    assertFalse(ownerOnly(base), \"everyone can write the folder\");\n"
            "    Path library = Path.of(Kernel.extractBytesIn(base, false, \"probe.dll\", library(UUID.randomUUID().toString())));\n"
            "    for (Path path : new Path[] {base, base.resolve(\"native\"), library.getParent(), library}) {\n"
            "      assertTrue(ownerOnly(path), path + \" allows only its owner\");\n    }\n  }\n\n"
            "  @Test\n  void onWindowsAFolderAnotherAccountOwnsIsRefused() throws Exception {\n"
            "    Assumptions.assumeFalse(posix(), \"Windows owners\");\n"
            "    Path base = folder(\"ish-theirs\");\n"
            "    // another account: the first of SYSTEM and the Administrators group that does not own this process's files\n"
            "    String me = Kernel.userTag();\n"
            "    String other = Stream.of(\"S-1-5-18\", \"S-1-5-32-544\").filter(sid -> !sid.equals(me)).findFirst().orElseThrow();\n"
            "    Assumptions.assumeTrue(icacls(base.toString(), \"/setowner\", \"*\" + other), \"this account can give a folder to another owner\");\n"
            "    refused(base, library(UUID.randomUUID().toString()));\n"
            "    assertFalse(Files.exists(base.resolve(\"native\")), \"nothing is created in a folder another account owns\");\n  }\n\n"
            "  @Test\n  void aFolderOthersCanWriteOrALinkIsRefused() throws Exception {\n"
            "    Assumptions.assumeTrue(posix(), \"Windows folders carry access lists, not Unix modes\");\n"
            "    byte[] bytes = library(UUID.randomUUID().toString());\n"
            "    Path shared = folder(\"shared\");\n"
            "    Files.setPosixFilePermissions(shared, PosixFilePermissions.fromString(\"rwxrwxrwx\"));\n"
            "    refused(shared, bytes);\n"
            "    Path base = temporary.resolve(\"base\");\n"
            "    Path first = Path.of(Kernel.extractBytesIn(base, false, \"libprobe.so\", bytes));\n"
            "    Files.setPosixFilePermissions(first.getParent(), PosixFilePermissions.fromString(\"rwxr-xrwx\"));\n"
            "    refused(base, bytes);\n"
            "    Path linked = folder(\"linked\");\n"
            "    Files.createSymbolicLink(linked.resolve(\"native\"), folder(\"elsewhere\"));\n"
            "    refused(linked, bytes);\n  }\n\n"
            "  @Test\n  void aFileOthersCanWriteOrALinkIsReplaced() throws Exception {\n"
            "    Assumptions.assumeTrue(posix(), \"Windows files carry access lists, not Unix modes\");\n"
            "    byte[] bytes = library(UUID.randomUUID().toString());\n    Path base = temporary.resolve(\"base\");\n"
            "    Path first = Path.of(Kernel.extractBytesIn(base, false, \"libprobe.so\", bytes));\n"
            "    Files.setPosixFilePermissions(first, PosixFilePermissions.fromString(\"rw-rw-rw-\"));\n"
            "    assertEquals(first.toString(), Kernel.extractBytesIn(base, false, \"libprobe.so\", bytes));\n"
            "    assertEquals(PosixFilePermissions.fromString(\"rw-------\"), Files.getPosixFilePermissions(first), \"a file others can write is replaced owner-only\");\n"
            "    Path decoy = Files.write(temporary.resolve(\"decoy\"), bytes);\n    Files.delete(first);\n    Files.createSymbolicLink(first, decoy);\n"
            "    assertEquals(first.toString(), Kernel.extractBytesIn(base, false, \"libprobe.so\", bytes));\n"
            "    assertTrue(Files.isRegularFile(first, LinkOption.NOFOLLOW_LINKS), \"a link in place of the file is replaced by a file\");\n  }\n\n"
            "  @Test\n  void anotherJvmGetsTheSameFileInTheUsersCacheFolder() throws Exception {\n"
            "    String seed = UUID.randomUUID().toString();\n    long before = perProcessEntries();\n    Path cache = temporary.resolve(\"cache\");\n"
            "    Path first = Path.of(Kernel.extractBytesIn(cache.resolve(\"ish\"), false, \"libprobe.so\", library(seed)));\n"
            "    String java = Path.of(System.getProperty(\"java.home\"), \"bin\", \"java\").toString();\n"
            "    ProcessBuilder builder = new ProcessBuilder(java, \"--enable-native-access=ALL-UNNAMED\", \"-cp\", System.getProperty(\"java.class.path\"), GeneratedNativeExtractionTest.class.getName(), seed)\n        .redirectError(ProcessBuilder.Redirect.INHERIT);\n"
            "    builder.environment().put(\"ISH_CACHE_DIR\", cache.toString());\n"
            "    Process process = builder.start();\n"
            "    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8).trim();\n"
            "    assertEquals(0, process.waitFor(), output);\n"
            "    assertEquals(first.toString(), output);\n"
            "    assertEquals(before, perProcessEntries());\n  }\n\n"
            "  /** What a child JVM whose cache folder is {@code cache} and whose temporary directory is {@code scratch} prints: the extracted path, or\n"
            "   * {@code refused} and the folder the failure names. */\n"
            "  private static String extractedBy(Path cache, Path scratch) throws Exception {\n"
            "    String java = Path.of(System.getProperty(\"java.home\"), \"bin\", \"java\").toString();\n"
            "    ProcessBuilder builder = new ProcessBuilder(java, \"--enable-native-access=ALL-UNNAMED\", \"-Djava.io.tmpdir=\" + scratch, \"-cp\", System.getProperty(\"java.class.path\"),\n"
            "        GeneratedNativeExtractionTest.class.getName(), UUID.randomUUID().toString()).redirectError(ProcessBuilder.Redirect.INHERIT);\n"
            "    builder.environment().put(\"ISH_CACHE_DIR\", cache.toString());\n"
            "    Process process = builder.start();\n"
            "    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8).trim();\n"
            "    assertEquals(0, process.waitFor(), output);\n    return output;\n  }\n\n"
            "  /** Lets other users write the folder: group-writable on Unix; on Windows an entry of its access list, like the one a folder on a second\n"
            "   * drive inherits for Authenticated Users. */\n"
            "  private static Path opened(Path folder) throws Exception {\n    Files.createDirectory(folder);\n    if (posix()) {\n"
            "      Files.setPosixFilePermissions(folder, PosixFilePermissions.fromString(\"rwxrwxr-x\"));\n    } else {\n"
            "      assertTrue(icacls(folder.toString(), \"/grant\", \"*S-1-5-11:(OI)(CI)M\"), \"icacls grants authenticated users write\");\n    }\n    return folder;\n  }\n\n"
            "  /** Who may do what with the folder: its mode, on Windows its access list. */\n"
            "  private static String access(Path folder) throws Exception {\n"
            "    return posix() ? PosixFilePermissions.toString(Files.getPosixFilePermissions(folder)) : accessList(folder);\n  }\n\n"
            "  /** A cache base others can write (a home whose folders are made group-writable) is not used and not changed: the bytes go under the\n"
            "   * temporary base, and the cache base keeps its mode or access list and stays empty. */\n"
            "  @Test\n  void aCacheBaseOthersCanWriteIsLeftAsItIsAndTheTemporaryBaseIsUsed() throws Exception {\n"
            "    Path cache = folder(\"cache\");\n    Path scratch = folder(\"tmp\");\n"
            "    Path base = opened(cache.resolve(\"ish\"));\n    String before = access(base);\n"
            "    String output = extractedBy(cache, scratch);\n"
            "    assertTrue(Path.of(output).startsWith(Kernel.temporaryBase(scratch.toString(), Kernel.userTag())), output);\n"
            "    assertEquals(before, access(base), \"the cache base keeps its mode or access list\");\n"
            "    assertEquals(0, entries(base), \"nothing is created in the cache base\");\n  }\n\n"
            "  /** When neither base can be used the failure is the cache base's: it names that folder. */\n"
            "  @Test\n  void whenNoBaseCanBeUsedTheFailureNamesTheCacheBase() throws Exception {\n"
            "    Path cache = folder(\"cache\");\n    Path notAFolder = Files.createFile(temporary.resolve(\"file\"));\n"
            "    Path base = opened(cache.resolve(\"ish\"));\n"
            "    assertEquals(\"refused \" + base, extractedBy(cache, notAFolder));\n  }\n\n"
            "  @Test\n  void anUnwritableCacheFolderFallsBackToTheUsersTemporaryFolder() throws Exception {\n"
            "    Assumptions.assumeTrue(posix() && !\"root\".equals(System.getProperty(\"user.name\")), \"needs Unix modes that bind the current user\");\n"
            "    Path readOnly = folder(\"read-only\");\n    Path scratch = folder(\"tmp\");\n"
            "    Files.setPosixFilePermissions(readOnly, PosixFilePermissions.fromString(\"r-x------\"));\n"
            "    try {\n"
            "      String java = Path.of(System.getProperty(\"java.home\"), \"bin\", \"java\").toString();\n"
            "      ProcessBuilder builder = new ProcessBuilder(java, \"--enable-native-access=ALL-UNNAMED\", \"-Djava.io.tmpdir=\" + scratch, \"-cp\", System.getProperty(\"java.class.path\"),\n"
            "          GeneratedNativeExtractionTest.class.getName(), UUID.randomUUID().toString()).redirectError(ProcessBuilder.Redirect.INHERIT);\n"
            "      builder.environment().put(\"ISH_CACHE_DIR\", readOnly.resolve(\"cache\").toString());\n"
            "      Process process = builder.start();\n"
            "      String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8).trim();\n"
            "      assertEquals(0, process.waitFor(), output);\n"
            "      assertTrue(Path.of(output).getParent().getParent().getParent().getFileName().toString().startsWith(\"ish-\"), output);\n"
            "      assertTrue(Path.of(output).startsWith(scratch), output);\n"
            "    } finally {\n      Files.setPosixFilePermissions(readOnly, PosixFilePermissions.fromString(\"rwx------\"));\n    }\n  }\n\n"
            "  /** The second JVM of anotherJvmGetsTheSameFileInTheUsersCacheFolder: the default folder, here ISH_CACHE_DIR. */\n"
            "  /** The child JVM: the path the bytes were extracted to, or {@code refused} and the folder the failure names. */\n"
            "  public static void main(String[] arguments) throws Exception {\n    try {\n      System.out.print(Kernel.extractBytes(\"libprobe.so\", library(arguments[0])));\n"
            "    } catch (IshError refused) {\n      System.out.print(\"refused \" + refused.getRawDetails().get(\"path\").asText());\n    }\n  }\n}\n")


def typing(description: dict, plan: list[dict]) -> str:
    """Every open-enum constant is a value of its own member type, in a request and in a response (the chains come from typing_tests.plan)."""
    def build_expr(chain, leaf: str) -> str:
        expr = leaf
        for index in range(len(chain) - 1, -1, -1):
            struct, f, container = chain[index]
            value = {"one": expr, "list": f"java.util.List.of({expr})", "map": f'java.util.Map.of("k", {expr})'}[container]
            expr = f"new {struct}().{setter(ident(f['name']))}({value})"
        return expr

    def reader(chain, enum: str) -> list[str]:
        lines = [f"    java.util.List<{enum}> found = new java.util.ArrayList<>();"]
        var, depth = "root", 1
        for index, (_struct, f, container) in enumerate(chain):
            nxt = f"v{index}"
            tab = "    " * depth
            lines.append(f"{tab}var {nxt} = {var}.{getter(ident(f['name']))}();")
            lines.append(f"{tab}if ({nxt} != null) {{")
            depth += 1
            if container != "one":
                item = f"{nxt}Item"
                source = nxt if container == "list" else f"{nxt}.values()"
                lines.append(f"{'    ' * depth}for (var {item} : {source}) {{")
                depth += 1
                nxt = item
            var = nxt
        lines.append(f"{'    ' * depth}found.add({var});")
        for level in range(depth - 1, 0, -1):
            lines.append("    " * level + "}")
        lines.append("    return found;")
        return lines

    out = [HEAD + asserts("assertEquals", "assertFalse", "assertTrue")
           + "import io.github.ishharness.internal.*;\nimport io.github.ishharness.types.*;\nimport org.junit.jupiter.api.Test;\n\n"
           "/** Every open-enum constant is a value of its own member type, in a request and in a response. */\nclass GeneratedTypingTest {\n"]
    for case in plan:
        enum = case["enum"]
        n = enum["name"]
        seen: set[str] = set()
        names = []
        for v in enum["values"]:
            c = const_name(v["name"])
            while c in seen:
                c += "_"
            seen.add(c)
            names.append((c, v["value"]))
        build, read = case["build"], case["read"]
        bt, rt = build[0][0], read[0][0]
        out.append(
            f"  private static {bt} build{n}({n} value) {{\n    return {build_expr(build, 'value')};\n  }}\n\n"
            f"  private static {rt} make{n}({n} value) {{\n    return {build_expr(read, 'value')};\n  }}\n\n"
            f"  private static java.util.List<{n}> read{n}({rt} root) {{\n" + "\n".join(reader(read, n)) + "\n  }\n\n"
            f"  private static boolean known{n}({n} value) {{\n    return java.util.List.of({', '.join(f'{n}.{c}' for c, _ in names)}).contains(value);\n  }}\n\n"
            f"  @Test\n  void {n[:1].lower() + n[1:]}ConstantsAreValuesOfTheirMemberType() {{\n"
            f"    java.util.Map<{n}, String> constants = new java.util.LinkedHashMap<>();\n"
            + "".join(f"    constants.put({n}.{c}, {lit(json.dumps(v))});\n" for c, v in names) +
            f"    for (java.util.Map.Entry<{n}, String> constant : constants.entrySet()) {{\n"
            f"      assertTrue(Wire.text({bt}Codec.encode(build{n}(constant.getKey()))).contains(constant.getValue()), \"{n} \" + constant.getValue() + \" is in the request\");\n"
            f"      assertEquals(java.util.List.of(constant.getKey()), read{n}(make{n}(constant.getKey())));\n"
            f"      assertTrue(known{n}(constant.getKey()));\n"
            f"    }}\n    assertFalse(known{n}(new {n}(\"no such value\")));\n  }}\n\n")
    return "".join(out).rstrip() + "\n}\n"


def nulls(description: dict) -> str:
    """A member Rust sent as explicit null is written back as null while unset; an absent one stays absent; a set one is written as its value."""
    from java_util import getter as get, ident as idn, setter as set_
    for name in sorted(description["types"]):
        ty = description["types"][name]
        if ty["kind"] != "struct" or name in ("ToolDescriptor",):
            continue
        field = next((f for f in ty["fields"] if f["type"]["k"] == "string" and f["nullable"] and not f.get("host") and not f.get("handle") and f.get("key")), None)
        if field:
            break
    else:
        raise SystemExit("no struct with a nullable string member for the explicit-null test")
    key, member = field["key"], idn(field["name"])
    return (HEAD + asserts("assertEquals", "assertFalse", "assertTrue")
            + "import com.fasterxml.jackson.databind.JsonNode;\nimport io.github.ishharness.internal.*;\nimport io.github.ishharness.types.*;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** A value decoded from Rust keeps three states per optional member: absent, null, set. */\n"
            "class GeneratedNullTest {\n"
            "  @Test\n  void aMemberRustSentAsNullIsWrittenBackAsNullAndAnAbsentOneStaysAbsent() {\n"
            f"    {name} sent = {name}Codec.decode(Wire.parse({json.dumps('{' + json.dumps(key) + ': null}')}));\n"
            f"    JsonNode written = Wire.folded({name}Codec.encode(sent));\n"
            f"    assertTrue(written.has({json.dumps(key)}) && written.get({json.dumps(key)}).isNull());\n"
            f"    JsonNode absent = Wire.folded({name}Codec.encode({name}Codec.decode(Wire.parse(\"{{}}\"))));\n"
            f"    assertFalse(absent.has({json.dumps(key)}));\n"
            f"    sent.{set_(member)}(\"set\");\n"
            f"    assertEquals(\"set\", Wire.folded({name}Codec.encode(sent)).get({json.dumps(key)}).asText());\n"
            f"    {name} built = new {name}();\n    built.{set_(member)}((String) null);\n"
            f"    assertFalse(Wire.folded({name}Codec.encode(built)).has({json.dumps(key)}), \"a host-built request never records a null\");\n"
            "  }\n}\n")


def eager_handles(description: dict) -> str:
    """The handles a caller constructs make their Rust handle in the constructor: the creator operation runs there and not at the first call (read from the
    core's ABI trace, in a child JVM because the library reads `ISH_ABI_TRACE_FILE` once), `close` is idempotent, a call on a closed handle fails with
    `handle_closed`, and without a native library the construction itself fails (`library_not_found`). Handles with required members are built by the conformance suite."""
    cases, refused, needing = [], [], []
    for name, c in description["classes"].items():
        if c["internal"] or not eager(c) or not c.get("close"):
            continue
        if (c.get("creator") or {}).get("needs_input"):
            if c["creator"].get("op") and not any(m.get("positional") or m["required"] for m in c["members"]):
                opts = options_name(description, c)
                needing.append((name, c["creator"]["op"], f"new {name}({f'new {opts}()' if opts else ''})"))
            continue
        positional = [m for m in c["members"] if m.get("positional")]
        if not positional and any(m["required"] for m in c["members"]):
            continue
        if positional:
            # A member the creator never receives (carried only, like a workflow id) cannot make Rust refuse the construction.
            if not any(m.get("carried_only") for m in positional) and all(m["type"]["k"] == "string" and not m.get("host") and not m.get("handle") for m in positional) and c["creator"]["kind"] == "operation":
                args = ", ".join(["null"] * len(positional) + ([f"new {options_name(description, c)}()"] if options_name(description, c) else []))
                refused.append((name, args))
            continue
        opts = options_name(description, c)
        cases.append((name, c["creator"]["op"], f"new {name}({f'new {opts}()' if opts else ''})"))
    arms = "".join(f"      case {json.dumps(n)} -> {{\n        {n} object = {expr};\n        yield after(trace, creator, () -> io.github.ishharness.internal.Handled.id(object), object::close);\n      }}\n" for n, _, expr in cases)
    rows = "".join(f"      new String[] {{{json.dumps(n)}, {json.dumps(op)}}},\n" for n, op, _ in cases)
    refusals = "".join(f"  @Test\n  void {n[:1].lower() + n[1:]}RefusesAMissingRequiredMemberAtConstruction() {{\n    live();\n    assertThrows(IshError.class, () -> new {n}({a}));\n  }}\n\n" for n, a in refused)
    refusals += "".join(f"  @Test\n  void {n[:1].lower() + n[1:]}RefusesConstructionWithoutArguments() {{\n    live();\n"
                        f"    IshError refused = assertThrows(IshError.class, () -> {expr});\n"
                        f'    assertEquals("invalid_argument", refused.getCode());\n'
                        f"    assertTrue(refused.getMessage().contains({json.dumps(op + ' requires')}), refused.getMessage());\n  }}\n\n" for n, op, expr in needing)
    return (HEAD + asserts("assertEquals", "assertThrows", "assertTrue") + "import static org.junit.jupiter.api.Assumptions.assumeTrue;\n\n"
            "import io.github.ishharness.errors.IshError;\nimport io.github.ishharness.types.*;\nimport java.nio.file.Files;\nimport java.nio.file.Path;\nimport java.util.List;\n"
            "import java.util.function.Supplier;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** A handle class is made in its constructor: Rust runs the creator operation there and not at the first call, construction throws Rust's error, `close` is idempotent and a call on a closed handle fails with handle_closed. */\n"
            "class GeneratedEagerTest {\n"
            f"  private static final List<String[]> CLASSES = List.of(\n{rows.rstrip().rstrip(',')}\n  );\n\n"
            "  private static boolean live() {\n    String library = System.getenv(\"ISH_NATIVE_LIBRARY\");\n    boolean found = library != null && Files.exists(Path.of(library));\n"
            "    assumeTrue(found, \"needs the native library (ISH_NATIVE_LIBRARY)\");\n    return found;\n  }\n\n"
            "  /** Runs `class` in a child JVM (the library reads the trace file once) and returns what it printed: the creator count after construction, after the first use and after close, then the error code of a use after close. */\n"
            "  private static String[] child(String name, String creator, Path trace, String library) throws Exception {\n"
            "    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty(\"java.home\"), \"bin\", \"java\").toString(), \"--enable-native-access=ALL-UNNAMED\", \"-cp\", System.getProperty(\"java.class.path\"),\n"
            "        GeneratedEagerTest.class.getName(), name, creator, trace.toString());\n"
            "    builder.environment().put(\"ISH_ABI_TRACE_FILE\", trace.toString());\n"
            "    if (library != null) {\n      builder.environment().put(\"ISH_NATIVE_LIBRARY\", library);\n    }\n"
            "    builder.redirectErrorStream(true);\n    Process process = builder.start();\n    String output = new String(process.getInputStream().readAllBytes(), java.nio.charset.StandardCharsets.UTF_8).trim();\n"
            "    assertEquals(0, process.waitFor(), output);\n    return output.substring(output.lastIndexOf('\\n') + 1).split(\" \");\n  }\n\n"
            "  @Test\n  void aHandleClassFailsAtConstructionWithoutTheNativeLibrary() throws Exception {\n    for (String[] row : CLASSES) {\n"
            "      Path directory = Files.createTempDirectory(\"ish-eager-\");\n"
            "      String[] answer = child(row[0], row[1], directory.resolve(\"abi.txt\"), directory.resolve(\"missing\").resolve(\"libish_core.test\").toString());\n"
            "      assertEquals(\"library_not_found\", answer[0], row[0]);\n    }\n  }\n\n"
            "  @Test\n  void aHandleClassRunsItsCreatorInTheConstructorClosesTwiceAndRefusesACallAfterClose() throws Exception {\n    live();\n    for (String[] row : CLASSES) {\n"
            "      Path directory = Files.createTempDirectory(\"ish-eager-\");\n"
            "      String[] answer = child(row[0], row[1], directory.resolve(\"abi.txt\"), null);\n"
            "      assertEquals(List.of(\"1\", \"1\", \"1\", \"handle_closed\"), List.of(answer), row[0]);\n    }\n  }\n\n"
            + refusals +
            "  /** The child JVM: construct, count the creator calls in the trace, use the handle, close twice, use it again. */\n"
            "  public static void main(String[] args) throws Exception {\n    String name = args[0];\n    String creator = args[1];\n    Path trace = Path.of(args[2]);\n"
            "    String printed;\n    try {\n      printed = String.join(\" \", build(name, creator, trace));\n    } catch (IshError error) {\n      printed = error.getCode();\n    }\n"
            "    System.out.println(printed);\n  }\n\n"
            "  private static long created(Path trace, String creator) throws Exception {\n    if (!Files.exists(trace)) {\n      return 0;\n    }\n"
            "    return Files.readAllLines(trace).stream().filter(line -> line.startsWith(creator + \"\\t\")).count();\n  }\n\n"
            "  private static String[] after(Path trace, String creator, Supplier<String> use, Runnable close) throws Exception {\n"
            "    String constructed = Long.toString(created(trace, creator));\n    use.get();\n    String used = Long.toString(created(trace, creator));\n"
            "    close.run();\n    close.run();\n    String closed = Long.toString(created(trace, creator));\n    String code = \"none\";\n"
            "    try {\n      use.get();\n    } catch (IshError error) {\n      code = error.getCode();\n    }\n    return new String[] {constructed, used, closed, code};\n  }\n\n"
            "  private static String[] build(String name, String creator, Path trace) throws Exception {\n    return switch (name) {\n" + arms
            + "      default -> throw new IllegalArgumentException(name);\n    };\n  }\n}\n")


def error_details(description: dict) -> str:
    """A typed error detail that is a list of a struct (`x-ish-list`, e.g. ApprovalRequired.history: list<ChatMessage>) is a List of that struct, and is written to the raw details as a JSON array."""
    from java_util import pascal

    tests = []
    for cls, v in description["errors"]["classes"].items():
        for member, spec in v["details"].items():
            if spec.get("x-ish-list") and spec.get("x-ish-type"):
                n, d, item = f"{pascal(cls)}Error", f"{pascal(cls)}Details", spec["x-ish-type"]
                required = "".join(f'.{setter(ident(m))}("r")' for m in v["required"])
                tests.append(f"  @Test\n  void {ident(cls)[:1].lower() + ident(cls)[1:]}{pascal(member)}IsAListOf{item}() {{\n"
                             f"    {d} details = new {d}().{setter(ident(member))}(List.of(new {item}(), new {item}())){required};\n"
                             f"    {n} error = new {n}(\"m\", details);\n"
                             f"    assertEquals(2, error.getDetails().{getter(ident(member))}().size());\n"
                             f"    assertTrue(error.getRawDetails().get({lit(member)}).isArray());\n"
                             f"    assertEquals(2, error.getRawDetails().get({lit(member)}).size());\n  }}\n")
    if not tests:
        raise SystemExit("no typed error detail is a list of a struct")
    return (HEAD + asserts("assertEquals", "assertTrue") + "import io.github.ishharness.errors.*;\nimport io.github.ishharness.types.*;\nimport java.util.List;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** A typed error detail that is a list of a struct is a List of it, in the typed details and in the raw ones. */\nclass GeneratedErrorDetailsTest {\n" + "\n".join(tests) + "}\n")


ROUND_TRIPS = ("ModelUsage", "ToolToggles", "Warning", "Job", "TextPart", "ImagePart", "ReasoningPart", "ChatMessage")


def _full(types: dict, ref: dict, depth: int = 0):
    """A JSON value of a type with every member set."""
    k = ref["k"]
    if k == "string":
        return "x"
    if k == "integer":
        return 3
    if k == "number":
        return 1.5
    if k == "boolean":
        return True
    if k == "list":
        return [_full(types, ref["of"], depth + 1)]
    if k == "map":
        return {}
    if k != "type":
        return None
    t = types[ref["name"]]
    if t["kind"] == "enum":
        return t["values"][0]["value"]
    if t["kind"] == "union":
        return _full(types, {"k": "type", "name": t["variants"][0]}, depth + 1)
    if t["kind"] == "struct" and depth < 4:
        return {f["key"]: f.get("const") if f.get("const") is not None else _full(types, f["type"], depth + 1) for f in t["fields"] if not f.get("host") and not f.get("handle") and f["type"]["k"] != "json"}
    return None


def round_trips(description: dict) -> str:
    """The structs the 0.2.1 description added decode and encode unchanged, with every member set (cached_prompt_tokens and the other `ModelUsage` counts read back)."""
    tests = []
    for name in ROUND_TRIPS:
        ty = description["types"][name]
        sample = _full(description["types"], {"k": "type", "name": name})
        reads = ""
        if name == "ModelUsage":
            reads = "".join(f"    assertEquals({json.dumps(sample[f['key']])}L, value.{getter(ident(f['name']))}());\n" for f in ty["fields"] if f["type"]["k"] == "integer")
        tests.append(f"  @Test\n  void {name[:1].lower() + name[1:]}RoundTrips() {{\n    JsonNode sample = Wire.parse({json.dumps(json.dumps(sample, sort_keys=True))});\n"
                     f"    {name} value = {name}Codec.decode(sample);\n{reads}    assertEquals(sample, Wire.folded({name}Codec.encode(value)));\n"
                     "  }\n")
    return (HEAD + asserts("assertEquals") + "import com.fasterxml.jackson.databind.JsonNode;\nimport io.github.ishharness.internal.*;\nimport io.github.ishharness.types.*;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** The structs of the 0.2.1 description decode and encode unchanged. */\nclass GeneratedRoundTripTest {\n" + "\n".join(tests) + "}\n")

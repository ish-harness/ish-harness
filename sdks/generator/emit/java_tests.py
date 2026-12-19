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


def classes(description: dict) -> str:
    """Every public class the description defines constructs (no native library is touched until a call needs one)."""
    tests = []
    for name, c in description["classes"].items():
        if c["internal"] or c.get("extends") or c["kind"] in ("static", "stream"):
            continue
        if not c.get("constructible", True):
            continue
        positional = [m for m in c["members"] if m.get("positional")]
        args = ", ".join(sample(m["type"]) if not m.get("host") and not m.get("handle") else "null" for m in positional)
        check = "".join(f"    assertEquals({sample(m['type'])}, value.{getter(ident(m['name']))}());\n" for m in positional if m["type"]["k"] in ("string", "integer", "number", "boolean") and not m.get("host") and not m.get("handle"))
        close = "    value.close();\n    value.close();\n" if c.get("close") and c["creator"]["kind"] in ("operation", "entry") else ""
        tests.append(f"  @Test\n  void {ident(name)[:1].lower() + ident(name)[1:]}Constructs() {{\n    {name} value = new {name}({args});\n    assertNotNull(value);\n{check}{close}  }}\n")
    return (HEAD + asserts("assertEquals", "assertNotNull") + "import io.github.ishharness.types.*;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** Every public class the SDK description defines constructs with its required members; a handle class that never made its handle closes without a native call. */\n"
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
           + "import io.github.ishharness.errors.IshError;\nimport io.github.ishharness.internal.Kernel;\nimport java.io.IOException;\nimport java.nio.file.Files;\nimport java.nio.file.Path;\nimport java.util.List;\n"
           "import java.util.Optional;\nimport org.junit.jupiter.api.Test;\nimport org.junit.jupiter.api.io.TempDir;\n\n"
           "/** The native-library lookup (sdks/generator/targets/native_library.py): ISH_NATIVE_LIBRARY, then the bundled copy, then the system loader. */\n"
           "class GeneratedLibraryLookupTest {\n"
           f"  private static final String MESSAGE = {json.dumps(message)};\n"
           f"  private static final List<String> FILES = List.of({', '.join(json.dumps(f) for f in sorted(lib.FILES.values()))});\n\n"
           '  private static String fill(String text, Path root) {\n    return text == null ? null : text.replace("{file}", root.resolve("libish_core.test").toString()).replace("{directory}", root.resolve("directory").toString())'
           '.replace("{missing}", root.resolve("missing").resolve("libish_core.test").toString());\n  }\n\n'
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
           "    assertTrue(FILES.contains(Path.of(Kernel.locate(fill(configured, root))).getFileName().toString()));\n  }\n"]
    for n, c, o in cases:
        name = "".join(p.capitalize() if i else p for i, p in enumerate(n.split("_")))
        kind, _, rest = o.partition(":")
        configured = json.dumps(c) if c is not None else "null"
        call = (f"notFound(root, {configured}, {json.dumps(rest)})" if kind == "not_found" else f"located(root, {configured}, {json.dumps(rest)})" if kind == "path"
                else f"nulByte(root, {configured})" if kind == "nul_byte" else f"bundledOrSystem(root, {configured})")
        out.append(f"\n  @Test\n  void {name}(@TempDir Path root) throws IOException {{\n    {call};\n  }}\n")
    for index, (s, m, p) in enumerate(lib.BUNDLED_CASES):
        want = f"Optional.of({json.dumps(p)})" if p else "Optional.empty()"
        out.append(f"\n  @Test\n  void bundledCopyPath{index}() {{\n    assertEquals({want}, Kernel.bundledRelative({json.dumps(s)}, {json.dumps(m)}));\n  }}\n")
    out.append("}\n")
    return "".join(out)


def envelope(rows: list[tuple[str, str | None, str, str]], success_without_data: str) -> str:
    body = "\n".join(f"      new String[] {{{json.dumps(n)}, {json.dumps(raw) if raw is not None else 'null'}, {json.dumps(c)}, {json.dumps(m)}}}," for n, raw, c, m in rows)
    return (HEAD + asserts("assertEquals", "assertThrows", "assertTrue")
            + "import io.github.ishharness.errors.IshError;\nimport io.github.ishharness.internal.Wire;\nimport java.util.List;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** A raw native answer is raised exactly as Rust normalises it (ish_ffi_envelope_normalize), the same in every SDK. */\n"
            "class GeneratedEnvelopeTest {\n  private static final List<String[]> CASES = List.of(\n" + body.rstrip(",") + "\n  );\n\n"
            "  @Test\n  void aRawNativeAnswerIsRaisedAsRustNormalisesIt() {\n    for (String[] row : CASES) {\n"
            "      IshError raised = assertThrows(IshError.class, () -> Wire.readEnvelope(row[1]), row[0]);\n"
            "      assertEquals(row[2], raised.getCode(), row[0]);\n      assertEquals(row[3], raised.getMessage(), row[0]);\n      assertEquals(0, raised.getRawDetails().size(), row[0]);\n    }\n  }\n\n"
            "  @Test\n  void aCodeOutsideTheCatalogueIsTheCataloguesMalformedEnvelope() {\n"
            "    IshError raised = assertThrows(IshError.class, () -> Wire.readEnvelope(\"{\\\"ok\\\":false,\\\"error\\\":\\\"x\\\",\\\"code\\\":\\\"not_in_the_catalogue\\\"}\"));\n"
            "    assertEquals(\"envelope_malformed\", raised.getCode());\n    assertEquals(\"the native answer is not a valid ISH envelope\", raised.getMessage());\n  }\n\n"
            f"  @Test\n  void aSuccessWithoutDataAnswersNull() {{\n    assertTrue(Wire.readEnvelope({json.dumps(success_without_data)}).isNull());\n  }}\n}}\n")


def extraction() -> str:
    return (HEAD + asserts("assertArrayEquals", "assertEquals")
            + "import io.github.ishharness.internal.Kernel;\nimport java.io.IOException;\nimport java.nio.charset.StandardCharsets;\nimport java.nio.file.DirectoryStream;\nimport java.nio.file.Files;\nimport java.nio.file.Path;\n"
            "import java.nio.file.FileVisitResult;\nimport java.nio.file.SimpleFileVisitor;\nimport java.nio.file.attribute.BasicFileAttributes;\nimport java.util.UUID;\nimport java.util.stream.Stream;\nimport org.junit.jupiter.api.Test;\n\n"
            "/** The bundled native library is extracted to one content-addressed file, never to a new file per process. */\n"
            "class GeneratedNativeExtractionTest {\n"
            "  private static byte[] library(String seed) {\n    return (\"ish native extraction probe \" + seed).getBytes(StandardCharsets.UTF_8);\n  }\n\n"
            "  private static long perProcessEntries() throws IOException {\n"
            "    try (DirectoryStream<Path> entries = Files.newDirectoryStream(Path.of(System.getProperty(\"java.io.tmpdir\")), \"ish-harness-native-*\")) {\n"
            "      long count = 0;\n      for (Path ignored : entries) {\n        count++;\n      }\n      return count;\n    }\n  }\n\n"
            "  private static void remove(Path directory) throws IOException {\n"
            "    Files.walkFileTree(directory, new SimpleFileVisitor<Path>() {\n      @Override\n      public FileVisitResult visitFile(Path file, BasicFileAttributes attributes) throws IOException {\n        Files.delete(file);\n        return FileVisitResult.CONTINUE;\n      }\n\n      @Override\n      public FileVisitResult postVisitDirectory(Path dir, IOException error) throws IOException {\n        Files.delete(dir);\n        return FileVisitResult.CONTINUE;\n      }\n    });\n  }\n\n"
            "  @Test\n  void extractingTwiceGivesTheSameFileAndCreatesNothingPerProcess() throws Exception {\n"
            "    String seed = UUID.randomUUID().toString();\n    long before = perProcessEntries();\n"
            "    Path first = Path.of(Kernel.extractBytes(\"libprobe.so\", library(seed)));\n"
            "    try {\n"
            "      assertEquals(first.toString(), Kernel.extractBytes(\"libprobe.so\", library(seed)));\n"
            "      assertArrayEquals(library(seed), Files.readAllBytes(first));\n"
            "      try (Stream<Path> siblings = Files.list(first.getParent())) {\n        assertEquals(1, siblings.count(), \"no part file is left beside the library\");\n      }\n"
            "      Files.writeString(first, \"damaged\");\n"
            "      assertEquals(first.toString(), Kernel.extractBytes(\"libprobe.so\", library(seed)));\n"
            "      assertArrayEquals(library(seed), Files.readAllBytes(first), \"a damaged file is replaced by the right bytes\");\n"
            "      assertEquals(before, perProcessEntries(), \"no ish-harness-native-* entry appears\");\n"
            "    } finally {\n      remove(first.getParent());\n    }\n  }\n\n"
            "  @Test\n  void anotherJvmGetsTheSameFile() throws Exception {\n"
            "    String seed = UUID.randomUUID().toString();\n    long before = perProcessEntries();\n"
            "    Path first = Path.of(Kernel.extractBytes(\"libprobe.so\", library(seed)));\n"
            "    try {\n"
            "      String java = Path.of(System.getProperty(\"java.home\"), \"bin\", \"java\").toString();\n"
            "      Process process = new ProcessBuilder(java, \"-cp\", System.getProperty(\"java.class.path\"), GeneratedNativeExtractionTest.class.getName(), seed).redirectErrorStream(true).start();\n"
            "      String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8).trim();\n"
            "      assertEquals(0, process.waitFor(), output);\n"
            "      assertEquals(first.toString(), output);\n"
            "      assertEquals(before, perProcessEntries());\n"
            "    } finally {\n      remove(first.getParent());\n    }\n  }\n\n"
            "  /** The second JVM of anotherJvmGetsTheSameFile. */\n"
            "  public static void main(String[] arguments) throws Exception {\n    System.out.print(Kernel.extractBytes(\"libprobe.so\", library(arguments[0])));\n  }\n}\n")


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
            f"    JsonNode written = {name}Codec.encode(sent);\n"
            f"    assertTrue(written.has({json.dumps(key)}) && written.get({json.dumps(key)}).isNull());\n"
            f"    JsonNode absent = {name}Codec.encode({name}Codec.decode(Wire.parse(\"{{}}\")));\n"
            f"    assertFalse(absent.has({json.dumps(key)}));\n"
            f"    sent.{set_(member)}(\"set\");\n"
            f"    assertEquals(\"set\", {name}Codec.encode(sent).get({json.dumps(key)}).asText());\n"
            f"    {name} built = new {name}();\n    built.{set_(member)}((String) null);\n"
            f"    assertFalse({name}Codec.encode(built).has({json.dumps(key)}), \"a host-built request never records a null\");\n"
            "  }\n}\n")

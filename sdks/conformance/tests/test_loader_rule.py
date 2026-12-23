"""The one loader rule of check_glue.py: only the generated native-library lookup file of each SDK may touch the file system or the
environment, and only for the lookup's capabilities. Per SDK: the real loader passes, the same code in any other file fails, and a
primitive outside the lookup fails even inside the loader."""

import sys
from pathlib import Path

GENERATOR = Path(__file__).resolve().parents[2] / "generator"
sys.path.insert(0, str(GENERATOR))

import check_glue  # noqa: E402

ROOT = check_glue.ROOT
LOADER = check_glue.LOADER_FILES
OTHER = {
    "python": "sdks/python/src/ish/streams.py",
    "typescript": "sdks/typescript/src/classes.ts",
    "go": "sdks/go/ish/top.go",
    "csharp": "sdks/csharp/ish/Classes.g.cs",
    "java": "sdks/java/src/main/java/io/github/ishharness/Json.java",
}
# One primitive per SDK that the lookup does not need: banned even inside the loader.
OUTSIDE_LOOKUP = {
    "python": "data = open(path).read()",
    "typescript": 'import { readFileSync } from "node:fs"; const data = readFileSync(path);',
    "go": "data, err := os.ReadFile(path)",
    "csharp": "var data = File.ReadAllText(path);",
    "java": "byte[] data = Files.readAllBytes(path);",
}
# What each lookup does (is-regular-file, same-file identity, the environment variable): the allowed shape inside the lookup function.
LOOKUP = {
    "python": 'ENV = "ISH_NATIVE_LIBRARY"\ndef load_native():\n    ok = os.path.isfile(path)\n    value = os.environ.get(ENV)\n',
    "typescript": 'import { statSync } from "node:fs";\nconst ENV = "ISH_NATIVE_LIBRARY";\nfunction loadNative() {\n  const ok = statSync(path).isFile();\n  const v = process.env[ENV];\n}\n',
    "go": 'import "os"\nconst Env = "ISH_NATIVE_LIBRARY"\nfunc Load() {\n  info, err := os.Stat(path)\n  value := os.Getenv(Env)\n}\n',
    "csharp": 'class C {\n  public const string Env = "ISH_NATIVE_LIBRARY";\n  public static void Load() {\n    var ok = new FileInfo(path).Exists;\n    var v = Environment.GetEnvironmentVariable(Env);\n  }\n}\n',
    "java": 'class Kernel {\n  private static final String ENV = "ISH_NATIVE_LIBRARY";\n  static void load() {\n    boolean ok = new File(path).isFile();\n    String v = System.getenv(ENV);\n  }\n}\n',
}


def test_every_sdk_with_a_loader_has_one_identified_loader_file():
    assert set(LOADER) == {"python", "typescript", "go", "csharp", "java"}
    for sdk, rel in LOADER.items():
        assert (ROOT / rel).is_file(), (sdk, rel)


def test_the_real_loaders_use_only_the_lookup_primitives():
    for sdk, rel in LOADER.items():
        text = "\n".join(line for _, line in check_glue.counted((ROOT / rel).read_text(encoding="utf-8"), sdk))
        assert check_glue.filesystem_hits(sdk, rel, text) == [], sdk


def test_lookup_primitives_are_allowed_in_the_loader_only():
    for sdk, code in LOOKUP.items():
        assert check_glue.filesystem_hits(sdk, LOADER[sdk], code) == [], sdk
        assert check_glue.filesystem_hits(sdk, OTHER[sdk], code), sdk


def test_a_primitive_outside_the_lookup_is_banned_even_in_the_loader():
    for sdk, code in OUTSIDE_LOOKUP.items():
        assert check_glue.filesystem_hits(sdk, LOADER[sdk], code), sdk
        assert check_glue.filesystem_hits(sdk, OTHER[sdk], code), sdk


EXTRACT = {
    "java": ("import java.nio.file.Files;\nclass Kernel {\n  static void publish() {\n    Path part = Files.createTempFile(directory, a, b); Files.write(part, bytes); Files.move(part, library);\n"
             "    Files.deleteIfExists(part); System.getProperty(\"java.io.tmpdir\");\n  }\n"
             "  static void privateFolder() {\n    Files.createDirectories(folder); Files.isDirectory(folder);\n  }\n"
             "  static void ownedAndClosed() {\n    Files.getAttribute(path, \"unix:uid\"); Files.getPosixFilePermissions(path);\n  }\n"
             "  static void verified() {\n    Files.isRegularFile(library); Files.readAllBytes(library);\n  }\n"
             "  static void ownedAndLocked() {\n    Files.getFileAttributeView(path, AclFileAttributeView.class);\n  }\n"
             "  static void owner() {\n    System.getProperty(\"java.io.tmpdir\");\n  }\n}\n"),
    "go": 'import (\n  "os"\n  "path/filepath"\n)\nfunc publish() error {\n  dir := filepath.Join(os.TempDir(), "ish-1000")\n  os.MkdirAll(dir, 0o700)\n  part, err := os.CreateTemp(dir, "part-*.tmp")\n  os.Rename(part.Name(), library)\n  os.Remove(library)\n  data, err := os.ReadFile(library)\n  return err\n}\nfunc ownFolder() error {\n  info, err := os.Lstat(folder)\n  return err\n}\nfunc Private(path string) bool {\n  info, err := os.Lstat(path)\n  return err == nil && info.IsDir()\n}\n',
}


def test_only_java_and_go_may_extract_a_bundled_copy():
    """The copy the system loader cannot open (a jar entry, a go:embed file) is extracted to a content-addressed file: Java's and Go's loader do it
    in the same capability; the other SDKs bundle a plain file and may not."""
    assert {sdk for sdk, caps in check_glue.LOADER_CAPABILITIES.items() if "extract" in caps} == set(EXTRACT)
    for sdk, code in EXTRACT.items():
        assert check_glue.filesystem_hits(sdk, LOADER[sdk], code) == [], sdk
        assert check_glue.filesystem_hits(sdk, OTHER[sdk], code), sdk
    # the capability is the extraction's own primitives: creating or deleting trees, writing at will and the like stay banned
    assert check_glue.filesystem_hits("go", LOADER["go"], "func publish() { f, err := os.Create(path) }")
    assert check_glue.filesystem_hits("go", LOADER["go"], "func publish() { os.RemoveAll(path) }")
    assert check_glue.filesystem_hits("go", LOADER["go"], "func publish() { os.WriteFile(path, data, 0o600) }")
    assert check_glue.filesystem_hits("go", LOADER["go"], 'import "io/ioutil"\nfunc publish() {}\n')
    assert check_glue.filesystem_hits("go", LOADER["go"], "func publish() { os.Chmod(path, 0o777) }")
    assert check_glue.filesystem_hits("go", LOADER["go"], "func Private() { os.Getuid() }")
    assert check_glue.filesystem_hits("java", LOADER["java"], "class Kernel {\n  static void publish() {\n    Files.walk(path);\n  }\n}\n")
    assert check_glue.filesystem_hits("java", LOADER["java"], "class Kernel {\n  static void publish() {\n    Files.setPosixFilePermissions(path, p);\n  }\n}\n")
    assert check_glue.filesystem_hits("java", LOADER["java"], "class Kernel {\n  static void publish() {\n    var out = new FileOutputStream(part);\n  }\n}\n")
    for sdk in ("python", "typescript", "csharp"):
        assert "extract" not in check_glue.LOADER_CAPABILITIES[sdk]


def test_extraction_primitives_outside_the_extraction_functions_are_banned_even_in_the_go_loader():
    assert check_glue.filesystem_hits("go", LOADER["go"], "func other() { os.MkdirAll(dir, 0o755) }\n")
    assert check_glue.filesystem_hits("go", LOADER["go"], "func other() { os.CreateTemp(dir, name) }\n")
    assert check_glue.filesystem_hits("go", LOADER["go"], "func other() { os.Rename(a, b) }\n")


def test_lookup_primitives_outside_lookup_functions_are_banned_even_in_the_loader():
    non_lookup = {
        "python": "def other():\n    return os.path.isfile(path)\n",
        "typescript": 'function other() { return statSync(path).isFile(); }\n',
        "go": "func other() { os.Stat(path) }\n",
        "csharp": "class C { static void Other() { new FileInfo(path); } }\n",
        "java": "class Kernel { static void other() { new File(path).isFile(); } }\n",
    }
    for sdk, code in non_lookup.items():
        assert check_glue.filesystem_hits(sdk, LOADER[sdk], code), sdk


def test_rust_has_no_loader_and_no_file_system():
    assert "rust" not in LOADER
    assert check_glue.filesystem_hits("rust", "crates/ish-harness/src/lib.rs", "let v = std::env::var(X);")
    assert check_glue.filesystem_hits("rust", "crates/ish-harness/src/lib.rs", "let v = std::fs::read(p);")


def test_the_real_tree_passes_the_gate():
    problems = []
    for lang in ("go", "csharp", "java", "typescript", "rust"):
        for path in check_glue.files(lang):
            rel = path.relative_to(ROOT).as_posix()
            problems += check_glue.filesystem_problems(lang, rel, "\n".join(check_glue.code_lines(path, lang)))
    assert problems == []


# A library that fails to bind or the ABI check is unloaded before the failure is raised: the same in every SDK that loads one. The call that
# does it, per loader (Go's release is the cgo binding's, called by the loader's adopt).
UNLOAD = {
    "python": r"^\s*_unload\(opened\)$",
    "typescript": r"^\s*lib\.unload\(\);$",
    "go": r"^\s*lib\.release\(\)$",
    "csharp": r"^\s*NativeLibrary\.Free\(handle\);$",
    "java": r"^\s*library\.unload\(\);$",
}


def test_every_loader_unloads_a_library_that_fails_the_abi_check():
    import re

    for sdk, pattern in UNLOAD.items():
        text = (ROOT / LOADER[sdk]).read_text(encoding="utf-8")
        assert re.search(pattern, text, re.M), sdk
        without = "\n".join(line for line in text.splitlines() if not re.search(pattern, line))
        assert not re.search(pattern, without, re.M), sdk


def test_java_extraction_may_import_only_the_java_nio_file_names_it_uses():
    """The extraction imports named java.nio.file classes; another class of the package, or a fully qualified use in code, stays a finding
    even inside the loader's extraction functions."""
    allowed = "import java.nio.file.Files;\nimport java.nio.file.attribute.PosixFilePermissions;\nclass Kernel {\n  static void verified() {\n  }\n}\n"
    assert check_glue.filesystem_hits("java", LOADER["java"], allowed) == []
    for code in (
        "import java.nio.file.DirectoryStream;\nclass Kernel {\n  static void verified() {\n  }\n}\n",
        "import java.nio.file.*;\nclass Kernel {\n  static void verified() {\n  }\n}\n",
        "class Kernel {\n  static void verified() {\n    var data = java.nio.file.Files.readString(library);\n  }\n}\n",
    ):
        assert check_glue.filesystem_hits("java", LOADER["java"], code), code

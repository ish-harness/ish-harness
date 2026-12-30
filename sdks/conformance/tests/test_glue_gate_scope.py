"""What check_glue.py reads and what its loader exemption covers: the Go runtime packages are scanned, a lookup function's exemption opens
at its declaration only, a loader reads the environment variables its documented lookup names and no other, and no Python module is
plumbing by a name the generator no longer writes. Each test plants the violation the gate must report."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

import pytest

GEN = Path(__file__).resolve().parents[2] / "generator"


@pytest.fixture()
def check_glue():
    """A private copy of the gate module: a test may point its ROOT, MANIFEST and SOURCES at a fixture tree."""
    spec = importlib.util.spec_from_file_location("check_glue_scope", GEN / "check_glue.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    yield module
    del sys.modules[spec.name]


def _tree(root: Path, files: dict[str, str]) -> None:
    for rel, text in files.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text, encoding="utf-8")


def test_a_timer_in_a_go_runtime_package_fails_the_gate(check_glue, tmp_path: Path, capsys) -> None:
    """`internal/core`, `internal/wire` and `internal/inner` are the Go SDK's runtime: SDK code like `ish/`, read with the gate's own globs."""
    patterns = check_glue.SOURCES["go"][1]
    for package in ("core", "wire", "inner", "native"):
        root = tmp_path / package
        _tree(root, {
            "sdks/go/ish/top.go": "package ish\n\nfunc Top() int { return 1 }\n",
            f"sdks/go/internal/{package}/planted.go": f"package {package}\n\nimport \"time\"\n\nfunc pause() {{ time.Sleep(time.Second) }}\n",
            check_glue.LOADER_FILES["python"]: "# fixture loader\n",
            "glue.json": json.dumps({"go": {}}),
        })
        check_glue.ROOT, check_glue.MANIFEST = root, root / "glue.json"
        check_glue.SOURCES = {"go": (root / "sdks/go", patterns)}
        assert check_glue.main([]) == 1, package
        assert f"schema-derived file sdks/go/internal/{package}/planted.go uses 'time.Sleep'" in capsys.readouterr().err, package


# A file-system primitive on a line that CALLS a lookup function, in a function that is not one: the exemption must not open there.
CALL_OF_A_LOOKUP_FUNCTION = {
    "csharp": ("class Library {\n  static void Other(string name) {\n    var found = Load(new FileInfo(name));\n    var data = File.ReadAllText(name);\n  }\n}\n",
               ["FileInfo", "File."]),
    "java": ("class Kernel {\n  static void other(String name) {\n    Object o = probe(new File(name), owner(name), uid(name));\n    byte[] data = Files.readAllBytes(path);\n  }\n}\n",
             ["new File(", "Files.readAllBytes"]),
}
DECLARATION_OF_A_LOOKUP_FUNCTION = {
    "csharp": "class Library {\n  internal static void Load() {\n    var ok = new FileInfo(path).Exists;\n  }\n  private static string? BundledCopy() =>\n    Path.Combine(AppContext.BaseDirectory, name);\n}\n",
    "java": "class Kernel {\n  public static synchronized Native load() {\n    boolean ok = new File(path).isFile();\n    return null;\n  }\n"
            "  private static Optional<String> bundled() {\n    return Optional.of(new File(path).getCanonicalFile().toString());\n  }\n}\n",
}


def test_a_call_of_a_lookup_function_opens_no_exemption(check_glue) -> None:
    for sdk, (code, expected) in CALL_OF_A_LOOKUP_FUNCTION.items():
        hits = check_glue.filesystem_hits(sdk, check_glue.LOADER_FILES[sdk], code)
        for primitive in expected:
            assert primitive in hits, (sdk, primitive, hits)
    for sdk, code in DECLARATION_OF_A_LOOKUP_FUNCTION.items():
        assert check_glue.filesystem_hits(sdk, check_glue.LOADER_FILES[sdk], code) == [], sdk


# An environment read inside a lookup function, of a variable the documented lookup does not name.
UNDOCUMENTED_READ = {
    "python": 'ENV = "ISH_NATIVE_LIBRARY"\ndef load_native():\n    return os.environ.get("LD_LIBRARY_PATH")\n',
    "typescript": 'const ENV = "ISH_NATIVE_LIBRARY";\nfunction loadNative() {\n  return process.env["LD_LIBRARY_PATH"];\n}\n',
    "go": 'const Env = "ISH_NATIVE_LIBRARY"\nfunc Load() {\n  value := os.Getenv("LD_LIBRARY_PATH")\n}\n',
    "csharp": 'class C {\n  public static void Load() {\n    var v = Environment.GetEnvironmentVariable("LD_LIBRARY_PATH");\n  }\n}\n',
    "java": 'class Kernel {\n  static void load() {\n    String v = System.getenv("LD_LIBRARY_PATH");\n  }\n}\n',
}
# The same read through a variable that is not the constant bound to ISH_NATIVE_LIBRARY.
UNBOUND_NAME = {
    "python": "def load_native():\n    return os.environ.get(name)\n",
    "typescript": "function loadNative() {\n  return process.env[name];\n}\n",
    "go": "func Load() {\n  value := os.Getenv(name)\n}\n",
    "csharp": "class C {\n  public static void Load() {\n    var v = Environment.GetEnvironmentVariable(name);\n  }\n}\n",
    "java": "class Kernel {\n  static void load() {\n    String v = System.getenv(name);\n  }\n}\n",
}


def test_a_loader_reads_only_the_variables_its_lookup_documents(check_glue) -> None:
    for sdk, code in UNDOCUMENTED_READ.items():
        assert check_glue.filesystem_hits(sdk, check_glue.LOADER_FILES[sdk], code), sdk
    for sdk, code in UNBOUND_NAME.items():
        assert check_glue.filesystem_hits(sdk, check_glue.LOADER_FILES[sdk], code), sdk


def test_the_cache_folder_variables_are_the_documented_ones(check_glue) -> None:
    """An extracting loader (Go, Java) hands the environment to its cache-folder rule; the names read from it are the ones the package-root
    text of targets/native_library.py lists. A loader that only looks a file up reads ISH_NATIVE_LIBRARY and nothing else."""
    handed = {
        "go": 'func ExtractBytes() {{\n  base := CacheBase(os.Getenv, goos)\n}}\nfunc cacheRoots(getenv func(string) string) []string {{\n  return []string{{getenv("{name}")}}\n}}\n',
        "java": 'class Kernel {{\n  public static String extractBytes() {{\n    return cacheBase(System.getenv());\n  }}\n'
                '  static Path cacheBase(Map<String, String> environment) {{\n    return absolute(environment.get("{name}"));\n  }}\n}}\n',
    }
    for sdk, code in handed.items():
        loader = check_glue.LOADER_FILES[sdk]
        assert check_glue.filesystem_hits(sdk, loader, code.format(name="XDG_CACHE_HOME")) == [], sdk
        assert check_glue.filesystem_hits(sdk, loader, code.format(name="TMPDIR")) == ['"TMPDIR"'], sdk
    cache = {"ISH_NATIVE_LIBRARY", "ISH_CACHE_DIR", "LOCALAPPDATA", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "HOME"}
    assert check_glue.loader_environment("go") == cache
    assert check_glue.loader_environment("java") == cache
    for sdk in ("python", "typescript", "csharp"):
        assert check_glue.loader_environment(sdk) == {"ISH_NATIVE_LIBRARY"}, sdk
    # a loader without the extract capability hands the environment to nothing
    assert check_glue.filesystem_hits("csharp", check_glue.LOADER_FILES["csharp"],
                                      "class C {\n  public static void Load() {\n    var all = Environment.GetEnvironmentVariables();\n  }\n}\n")
    assert check_glue.filesystem_hits("typescript", check_glue.LOADER_FILES["typescript"], "function loadNative() {\n  const all = process.env;\n}\n")
    assert check_glue.filesystem_hits("python", check_glue.LOADER_FILES["python"], "def load_native():\n    return dict(os.environ)\n")


def test_no_python_module_is_plumbing_by_a_name_the_generator_does_not_write(check_glue, tmp_path: Path, capsys) -> None:
    """Only the runtime and the loader are kernel modules. A module called `_ops_gen.py` (a name of an earlier generator) is read as the
    schema-derived code it would be: a thread in it fails."""
    _tree(tmp_path, {
        check_glue.LOADER_FILES["python"]: "# fixture loader\n",
        f"{check_glue.PYTHON}/_ops_gen.py": "import threading\n\n\ndef start():\n    threading.Thread(target=print).start()\n",
        "glue.json": json.dumps({"python": {}}),
    })
    check_glue.ROOT, check_glue.MANIFEST, check_glue.SOURCES = tmp_path, tmp_path / "glue.json", {}
    assert check_glue.main([]) == 1
    assert "schema-derived code in sdks/python/src/ish/_ops_gen.py uses 'threading.'" in capsys.readouterr().err
    assert check_glue.PYTHON_HAND_WRITTEN == {"_kernel.py", "_loader.py"}


PRINTS = {
    "go": 'fmt.Fprintln(os.Stderr, err)', "csharp": "Console.Error.WriteLine(error);", "java": "System.err.println(error);",
    "typescript": "process.stderr.write(text);", "rust": 'eprintln!("{error}");', "go-c": "fprintf(stderr, text);",
}


def test_no_sdk_writes_to_the_programs_streams(check_glue) -> None:
    for lang, line in PRINTS.items():
        found = check_glue.always_banned(lang, "file", [line], False)
        assert any("print of its own" in problem for problem in found), (lang, found)
    for line in ("print(error)", "sys.stderr.write(text)"):
        assert [hit for hit in check_glue.python_rules.always_banned_hits(line) if hit[0] == "print of its own"], line

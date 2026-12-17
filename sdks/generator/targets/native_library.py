"""The native-library lookup: ONE definition, rendered identically into every SDK that loads a library.

This runs before libish_core is loaded, so Rust cannot decide it; the generator owns it. Everything below (the order, the
platform table, the error each failure raises) is emitted into the SDK description (describe/api.json `runtime.library`), into
the loader of every SDK (Python, TypeScript, Go, C#, Java; Rust links the core in process and has no loader), into the README
"Library lookup" sections and into the per-SDK lookup tests (emit/native_tests.py), from the data in this file.

The lookup, in this order; the first step that yields a path decides:

1. the explicit path given to the client (`native_library`, trimmed; blank is none): it must name an existing regular file;
2. the environment variable ISH_NATIVE_LIBRARY (trimmed; blank is none): the same rule;
3. the copy bundled with the package, at `native/<os>-<arch>/<file>` under the package root (PLATFORMS), when that file exists
   (a Go build embeds the file of its platform's module, and the copy is extracted like the jar's);
4. the platform file name (libish_core.so, libish_core.dylib or ish_core.dll), resolved by the system loader.

A path that is not an existing regular file in step 1 or 2 is `library_not_found`. The loader's other failures are
`library_load_failed` (the system loader refused the file), `library_symbol_missing` (an entry point is absent),
`library_abi_mismatch` (Rust's own answer to ish_ffi_abi_check, passed through ish_ffi_envelope_normalize like every answer;
a NULL answer is `native_null`) and `library_already_loaded` (a process loads one library: the first load decides, and a later
explicit path naming a different file fails).
"""

from __future__ import annotations

ENV = "ISH_NATIVE_LIBRARY"
OPTION = "native_library"
FILES = {"linux": "libish_core.so", "macos": "libish_core.dylib", "windows": "ish_core.dll"}
# The names a runtime reports for its processor, mapped to the table's architecture.
ARCHITECTURES = {"x86_64": "x86_64", "amd64": "x86_64", "x64": "x86_64", "aarch64": "aarch64", "arm64": "aarch64"}
ARCHITECTURE_KEYS = ("x86_64", "aarch64")
BUNDLED_DIRECTORY = "native"
# The operating system key of every runtime: windows, macos, else linux.
PLATFORMS = [(system, arch) for system in FILES for arch in ARCHITECTURE_KEYS]
# The platforms the release builds and bundles (the lookup table lists every platform the SDKs recognise).
SHIPPED = [("linux", "x86_64"), ("linux", "aarch64"), ("macos", "aarch64"), ("windows", "x86_64")]
# What "the package root" is in each SDK that bundles.
PACKAGE_ROOT = {
    "python": "the `ish` package directory (`ish/native/<os>-<arch>/<file>` in a platform wheel)",
    "typescript": "the package root (`native/<os>-<arch>/<file>` beside `dist/` in the npm package)",
    "csharp": "the application's base directory (the NuGet package copies `native/<os>-<arch>/<file>` there)",
    "java": "the jar's resources (`/native/<os>-<arch>/<file>`, extracted to a content-addressed temporary file before loading)",
    "go": "the platform module's root (`native/<os>-<arch>/<file>` embedded with `go:embed` in the per-platform module of the build, extracted to a content-addressed temporary file before loading)",
}
# The per-platform Go modules (sdks/go/native/<goos>-<goarch>, module path <GO_MODULE>/native/<goos>-<goarch>): one for every SHIPPED platform, so
# `go get` downloads the library of the user's platform only. A build tag selects the module of the build; the loader extracts its embedded
# file like Java's.
GO_MODULE = "github.com/ish-harness/ish-harness/sdks/go"
GO_OS = {"linux": "linux", "macos": "darwin", "windows": "windows"}
GO_ARCH = {"x86_64": "amd64", "aarch64": "arm64"}
SDKS = tuple(PACKAGE_ROOT)
# The ONE generated file of each SDK that holds the lookup (Rust links the core in process and has none). check_glue.py lets only this file
# touch the file system, and only for the capabilities in LOADER_CAPABILITIES; every other source of every SDK may not.
LOADER_FILES = {
    "python": "sdks/python/src/ish/_kernel.py",
    "typescript": "sdks/typescript/src/native.ts",
    "go": "sdks/go/internal/native/loader.go",
    "csharp": "sdks/csharp/native/Native.g.cs",
    "java": "sdks/java/src/main/java/io/github/ishharness/Kernel.java",
}
# lookup: is-regular-file and same-file identity (and the environment read) the lookup needs; extract: Java and Go write the bundled copy (a jar
# entry, an embedded file) to a content-addressed file, because the system loader cannot open either.
LOADER_CAPABILITIES = {"python": ("lookup",), "typescript": ("lookup",), "go": ("lookup", "extract"), "csharp": ("lookup",), "java": ("lookup", "extract")}
FAILURES = {
    "library_not_found": "step 1 or 2 named a path that is not an existing regular file (details: path)",
    "library_load_failed": "the system loader refused the file (details: path; the operating system's own text is the cause)",
    "library_symbol_missing": "the library lacks an entry point (details: symbol)",
    "library_abi_mismatch": "Rust's answer to ish_ffi_abi_check (details: found, major, minor)",
    "library_already_loaded": "a later explicit path names a different file than the one loaded (details: loaded, asked)",
    "native_null": "ish_ffi_abi_check answered NULL",
}
# The lookup tests: (name, explicit, configured, outcome). `{file}` is an existing regular file, `{directory}` an existing directory,
# `{missing}` a path that does not exist. An outcome is `path:<text>` (that path), `not_found:<text>` (library_not_found with that
# `path` detail) or `platform` (the bundled copy or the platform file name: the file name of this platform).
CASES = [
    ("explicit_file", "{file}", None, "path:{file}"),
    ("explicit_file_is_trimmed", "  {file}  ", None, "path:{file}"),
    ("explicit_missing", "{missing}", None, "not_found:{missing}"),
    ("explicit_directory", "{directory}", None, "not_found:{directory}"),
    ("explicit_wins_over_the_environment", "{file}", "{missing}", "path:{file}"),
    ("explicit_missing_is_not_rescued_by_the_environment", "{missing}", "{file}", "not_found:{missing}"),
    ("environment_file", None, "{file}", "path:{file}"),
    ("environment_missing", None, "{missing}", "not_found:{missing}"),
    ("environment_directory", "", "{directory}", "not_found:{directory}"),
    ("blank_explicit_and_environment_fall_through", "   ", "  ", "platform"),
    ("nothing_given_falls_through", None, None, "platform"),
]
# The bundled-path tests: (operating system key, processor name as a runtime reports it) -> the package-relative path, or None.
BUNDLED_CASES = [
    *[(system, arch, f"{BUNDLED_DIRECTORY}/{system}-{arch}/{FILES[system]}") for system, arch in PLATFORMS],
    ("linux", "amd64", f"{BUNDLED_DIRECTORY}/linux-x86_64/{FILES['linux']}"),
    ("linux", "arm64", f"{BUNDLED_DIRECTORY}/linux-aarch64/{FILES['linux']}"),
    ("macos", "x64", f"{BUNDLED_DIRECTORY}/macos-x86_64/{FILES['macos']}"),
    ("windows", "ARM64", f"{BUNDLED_DIRECTORY}/windows-aarch64/{FILES['windows']}"),
    ("linux", "riscv64", None),
    ("linux", "", None),
    ("freebsd", "x86_64", None),
]


def go_modules() -> list[dict]:
    """The per-platform Go modules, one per SHIPPED platform: directory, module path, the Go build constraint and the bundled file."""
    return [{"dir": f"native/{GO_OS[system]}-{GO_ARCH[arch]}", "module": f"{GO_MODULE}/native/{GO_OS[system]}-{GO_ARCH[arch]}", "goos": GO_OS[system], "goarch": GO_ARCH[arch],
             "constraint": f"{GO_OS[system]} && {GO_ARCH[arch]}", "bundled": f"{BUNDLED_DIRECTORY}/{system}-{arch}/{FILES[system]}"} for system, arch in SHIPPED]


def bundled_relative(system: str, machine: str) -> str | None:
    """The package-relative path of the bundled copy for an operating system key and a processor name, or None."""
    arch = ARCHITECTURES.get(machine.lower())
    return f"{BUNDLED_DIRECTORY}/{system}-{arch}/{FILES[system]}" if arch and system in FILES else None


def table() -> list[dict]:
    return [{"os": system, "arch": arch, "file": FILES[system], "bundled": bundled_relative(system, arch)} for system, arch in PLATFORMS]


def comment(prefix: str) -> str:
    """The lookup as the comment every loader carries."""
    lines = [
        "Library lookup, the same in every ISH SDK. The first step that yields a path decides:",
        f"1. the explicit path given to the client, trimmed (blank is none); it must name an existing regular file;",
        f"2. {ENV}, trimmed (blank is none); the same rule;",
        f"3. the copy bundled with the package at {BUNDLED_DIRECTORY}/<os>-<arch>/<file> under the package root, when that file exists;",
        f"4. the platform file name ({FILES['linux']}, {FILES['macos']} or {FILES['windows']}) for the system loader.",
        "A path that is not an existing regular file in step 1 or 2 is library_not_found. One library is loaded per process: the first",
        "load decides, and a later explicit path naming another file fails with library_already_loaded.",
    ]
    return "\n".join(f"{prefix} {line}" for line in lines)


def describe() -> dict:
    """The `runtime.library` section of the SDK description."""
    return {
        "description": "The only language-specific code: loading the native library and the raw FFI binding. Rust has none (it links the core in process). "
                       "The lookup is one algorithm, identical in every SDK that loads a library.",
        "environment": ENV,
        "option": OPTION,
        "lookup": [
            {"step": "explicit", "source": "the explicit path given to the client (trimmed; blank is none)", "rule": "must name an existing regular file, else library_not_found {path}"},
            {"step": "environment", "source": f"{ENV} (trimmed; blank is none)", "rule": "must name an existing regular file, else library_not_found {path}"},
            {"step": "bundled", "source": f"the copy bundled with the package at {BUNDLED_DIRECTORY}/<os>-<arch>/<file> under the package root",
             "rule": "used when that file exists; an unlisted operating system or processor finds nothing; where the system loader cannot open the copy (a jar entry, a Go embedded file) it is first extracted to a content-addressed temporary file"},
            {"step": "system", "source": "the platform file name for the system loader", "rule": "always yields a path"},
        ],
        "operating_systems": {"windows": "the Windows family", "macos": "macOS (darwin)", "linux": "every other operating system"},
        "architectures": ARCHITECTURES,
        "platforms": table(),
        "shipped": [f"{system}-{arch}" for system, arch in SHIPPED],
        "package_root": PACKAGE_ROOT,
        "loader_file": LOADER_FILES,
        "loader_capabilities": {sdk: list(caps) for sdk, caps in LOADER_CAPABILITIES.items()},
        "one_library": "A process loads one library: the first load decides; a later explicit path naming a different file (by resolved real path) fails with library_already_loaded {loaded, asked}.",
        "failures": FAILURES,
        "abi": "After loading, the SDK calls ish_ffi_abi_check(major, minor) and opens its answer like every native answer (ish_ffi_envelope_normalize first); a NULL answer is native_null and a failure answer is Rust's library_abi_mismatch.",
        "cases": [{"name": name, "explicit": explicit, "environment": configured, "outcome": outcome} for name, explicit, configured, outcome in CASES],
        "bundled_cases": [{"os": system, "processor": machine, "path": path} for system, machine, path in BUNDLED_CASES],
    }


OPTION_NAME = {"python": "native_library", "typescript": "nativeLibrary", "go": "NativeLibrary", "csharp": "NativeLibrary", "java": "nativeLibrary"}


def markdown(sdk: str) -> str:
    """The README "Library lookup" section of an SDK: the same text in every SDK, plus the SDK's option name and package root."""
    root = PACKAGE_ROOT[sdk]
    bundled = f"3. The copy bundled with the package, when it exists: `{BUNDLED_DIRECTORY}/<os>-<arch>/<file>` under {root}."
    rows = "\n".join(f"| {system} | {arch} | `{BUNDLED_DIRECTORY}/{system}-{arch}/{FILES[system]}` |" for system, arch in PLATFORMS)
    shipped = f"\nThe releases bundle {', '.join(f'`{s}-{a}`' for s, a in SHIPPED)}; the other rows are recognised, but no release carries them.\n"
    return f"""### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The explicit path given to the client (`{OPTION_NAME[sdk]}` in its options), trimmed; blank is none. It must name an existing regular file.
2. The `{ENV}` environment variable, trimmed; blank is none. It must name an existing regular file.
{bundled}
4. The platform file name (`{FILES['linux']}`, `{FILES['macos']}` or `{FILES['windows']}`) for the system loader.

A path in step 1 or 2 that is not an existing regular file fails with `library_not_found` (detail `path`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

A process loads one library: the first load decides, and a later explicit path naming a different file fails with `library_already_loaded` (details `loaded` and `asked`).

| OS | Architecture | Bundled copy |
| --- | --- | --- |
{rows}

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 3.
{shipped}"""

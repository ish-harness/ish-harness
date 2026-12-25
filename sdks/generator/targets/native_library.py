"""The native-library lookup: ONE definition, rendered identically into every SDK that loads a library.

This runs before libish_core is loaded, so Rust cannot decide it; the generator owns it. Everything below (the order, the
platform table, the error each failure raises) is emitted into the SDK description (describe/api.json `runtime.library`), into
the loader of every SDK (Python, TypeScript, Go, C#, Java; Rust links the core in process and has no loader), into the README
"Library lookup" sections and into the per-SDK lookup tests (emit/native_tests.py), from the data in this file.

The lookup, in this order; the first step that yields a path decides:

1. the environment variable ISH_NATIVE_LIBRARY (trimmed; blank is none): it must name an existing regular file by an absolute path; a relative value is
   refused, so nothing is ever loaded from the current folder. There is no client or options object, so no public API can hand the loader
   a path (rule 1 of docs/design/simple-agent-api.md). Trimming removes the characters of TRIM from both ends and no others: the six
   ASCII white-space characters. Each language's own "trim" removes a different set (a no-break space, U+001C to U+001F, a byte order
   mark), so no loader uses it;
2. the copy bundled with the package, at `native/<os>-<arch>/<file>` under the package root (PLATFORMS), when that file exists
   (a Go build embeds the file of its platform's module, and the copy is extracted like the jar's).

The system loader is always handed the absolute path of a file the lookup found, never a bare file name: a bare name would be searched
for (in the current folder too, on Windows and macOS), so a planted library in the folder a program runs in could be loaded. On
Windows every loader opens the path with the wide (UTF-16) call, so a path any user name or folder can spell loads, and with the safe
search flags (WINDOWS_SEARCH), so the library's own dependencies are searched for in its folder, the application's folder and the system
folders only: never in the current folder or on PATH. A loader whose own load call cannot say the flags opens the library with
LoadLibraryExW and the flags itself. TypeScript then loads it, which finds it in the process and searches for nothing, and releases the
first reference. Java keeps that module and looks the entry points up in it (GetProcAddress), because the JVM's own load reads the path in
the ANSI code page; unloading the library releases the module. When LoadLibraryExW refuses, the failure is `library_load_failed` and
nothing else is tried.

A path that is not an existing regular file in step 1 is `library_not_found`; so is a lookup where neither step yields a file (details:
the platform file name, libish_core.so, libish_core.dylib or ish_core.dll). A NUL byte in the configured path (before or after trimming, in any
step that handles a path) is the catalogue's `nul_byte`: the loader refuses it before it asks the operating system, whose own text differs per
platform. Rust links the core in process and has no loader, so no library path exists there; its `nul_byte` is the one of the call boundary (a
string that cannot become a C string), not of the lookup. The loader's other failures are
`library_load_failed` (the system loader refused the file), `library_symbol_missing` (an entry point is absent),
`library_abi_mismatch` (Rust's own answer to ish_ffi_abi_check, passed through ish_ffi_envelope_normalize like every answer).
`library_already_loaded` is gone: the library is loaded once, on first use, and nothing a caller
can pass later names another file, so no second, different file can be requested.

The failures of PRELOAD_CODES are worded by the SDK from the catalogue's message (error-codes.json host_codes), never by asking the
library: the four the lookup raises before a library is open, and the two a library cannot be trusted to word about itself, `native_null`
(ish_ffi_envelope_normalize answered no text) and `envelope_malformed` (its answer is not an envelope). The ABI check of a library that
answers NULL to everything therefore fails once with `native_null`; no loader asks that library for the message or starts the lookup
again while it is checking it.

Extraction (EXTRACTION), for the two SDKs whose bundled copy the system loader cannot open (a jar entry in Java, an embedded file in Go):
the folders and what the loader may do to each are one rule in both.
"""

from __future__ import annotations

ENV = "ISH_NATIVE_LIBRARY"
# The characters trimmed from both ends of ISH_NATIVE_LIBRARY, and the only ones: space, tab, line feed, vertical tab, form feed, carriage
# return. A value of these alone is blank (none given). Every loader trims with this set, not with its language's own trim.
TRIM = " \t\n\x0b\x0c\r"
# The host codes an SDK words itself from the catalogue's message, without asking the library: the lookup's (no library is open yet), and
# the two a library cannot be trusted to word about itself (its own normalize answered NULL, or something that is not an envelope).
UNANSWERED_CODES = ("native_null", "envelope_malformed")
PRELOAD_CODES = ("library_not_found", "library_load_failed", "library_symbol_missing", "nul_byte") + UNANSWERED_CODES
# Text ish_ffi_envelope_normalize never answers (it is not JSON): what the tests' library answers for `envelope_malformed`.
NOT_AN_ENVELOPE = "not an envelope"
FILES = {"linux": "libish_core.so", "macos": "libish_core.dylib", "windows": "ish_core.dll"}
# LoadLibraryExW flags of every loader on Windows: LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS.
WINDOWS_SEARCH = 0x00000100 | 0x00001000
# The names a runtime reports for its processor, mapped to the table's architecture.
ARCHITECTURES = {"x86_64": "x86_64", "amd64": "x86_64", "x64": "x86_64", "aarch64": "aarch64", "arm64": "aarch64"}
ARCHITECTURE_KEYS = ("x86_64", "aarch64")
BUNDLED_DIRECTORY = "native"
# The folder name of the load test (emit/native_tests.py): a copy of the library in a folder no ANSI code page can spell loads.
NON_ASCII_FOLDER = "ish-José-Ünïcödé-библиотека-库"
# The operating system key of every runtime: windows, macos, else linux.
PLATFORMS = [(system, arch) for system in FILES for arch in ARCHITECTURE_KEYS]
# The platforms the release builds and bundles (the lookup table lists every platform the SDKs recognise).
SHIPPED = [("linux", "x86_64"), ("linux", "aarch64"), ("macos", "aarch64"), ("windows", "x86_64")]
# EXTRACTION: the one rule of the two SDKs whose bundled copy the system loader cannot open (a jar entry in Java, an embedded file in Go).
# The folder below the base that is the loader's alone.
EXTRACTION_FOLDER = "native"
# Windows: the accounts a base the loader shares with the core may allow besides its owner: the operating system's own, which can take
# any folder anyway (SYSTEM, the Administrators group).
WINDOWS_SYSTEM_ACCOUNTS = ("S-1-5-18", "S-1-5-32-544")
# Windows: OWNER RIGHTS. An entry for it gives whoever owns the folder or file its rights, and no one else; the owner is checked
# apart, so such an entry gives no other account anything. A folder made for its owner alone has one (Python's tempfile.mkdtemp
# and os.mkdir with mode 0o700 give one).
WINDOWS_OWNER_RIGHTS = "S-1-3-4"
# Windows: the accounts that may also be able to swap what is in the folder a base is made in: the system's own, and TrustedInstaller, which
# owns the drive's root and the Windows folder.
WINDOWS_ENCLOSING_ACCOUNTS = WINDOWS_SYSTEM_ACCOUNTS + ("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",)
# The rights over a folder that let an account swap what is in it: FILE_DELETE_CHILD (delete or rename any entry), DELETE (rename the folder
# itself), WRITE_DAC and WRITE_OWNER (give itself the others), GENERIC_ALL. The rights to add files and folders are not among them: every user has
# them in C:\Windows\Temp, and in the root of a drive for folders.
WINDOWS_SWAP_RIGHTS = 0x40 | 0x10000 | 0x40000 | 0x80000 | 0x10000000
CACHE_ROOTS = "`ISH_CACHE_DIR`, `LOCALAPPDATA` on Windows, `~/Library/Caches` on macOS, `XDG_CACHE_HOME`, `~/.cache`, `XDG_RUNTIME_DIR`"
EXTRACTION = (
    f"The bundled copy is extracted to `<base>/{EXTRACTION_FOLDER}/<abi>-<sha256>/<file>`: the path depends only on the content, so every process gets the same file.",
    f"`<base>` is the cache base: the first of {CACHE_ROOTS} that is set, with `ish` added (the folder the core's job supervisor caches under). "
    "A cache base that cannot be used (a read-only home, a folder that fails the check below) is left as it is and the temporary base is used instead: "
    "`<temporary directory>/ish-<user>`, `<user>` being the user id on Unix and, on Windows, the security identifier (SID) that owns the process's new files. "
    "When that fails too, the failure is the cache base's (`library_load_failed`, details `path`).",
    "Every folder from the base down, and the file, must be real (a symbolic link, a Windows junction or any other reparse point is refused before its owner is read) "
    "and belong to the current user, and no other user may be able to write it: on Unix no group or other write bit; on Windows no allow entry in its access list for anyone but the owner.",
    "The folder a base is in must not let another user swap the base after it was checked. On Unix it belongs to the current user or root, and has the sticky bit (as `/tmp` "
    "has) or no group or other write bit. On Windows it belongs to the current user or the system's own accounts (SYSTEM, the Administrators group, TrustedInstaller), and no "
    "one else may delete or rename what is in it, rename it, or change its access list or owner; adding to it is allowed (as in `C:\\Windows\\Temp`, which is also accepted when its access "
    "list may not be read, as an ordinary user may not). A base in any other folder is refused, and nothing is created in it. The folders further up are not checked.",
    "The cache base is shared with the core, so the loader checks it and never changes its mode or access list; on Windows its list may also allow SYSTEM and the Administrators group. An entry for OWNER RIGHTS counts as one for the owner.",
    f"The folders that are the loader's alone (`{EXTRACTION_FOLDER}`, `<abi>-<sha256>` and the temporary base) are created owner-only; on Windows one whose list allows anyone else is given "
    "a protected list with one entry, full access for the owner, which nothing inherited from its parent can widen. On Unix no mode is ever changed.",
    "The sha256 of the bundled bytes is computed once, for the folder name; a file already there is reused when its bytes equal the bundled bytes, else the bytes are written to a temporary file of the process's own and renamed into place; on Unix the rename replaces in one step, so processes that start together never find the file missing; on Windows none replaces a file that holds the bytes. Every start reads the whole extracted file to compare it. A process stopped while it writes leaves its temporary `part-*.tmp` file there; the loaded library removes it once it was last written more than a day before the machine started.",
)

# What "the package root" is in each SDK that bundles.
PACKAGE_ROOT = {
    "python": "the `ish` package directory (`ish/native/<os>-<arch>/<file>` in a platform wheel)",
    "typescript": "the package root (`native/<os>-<arch>/<file>` beside `dist/` in the npm package)",
    "csharp": "the application's base directory (the NuGet package copies `native/<os>-<arch>/<file>` there)",
    "java": "the jar's resources (`/native/<os>-<arch>/<file>`, extracted before loading: see Extraction)",
    "go": "the platform module's root (`native/<os>-<arch>/<file>` embedded with `go:embed` in the per-platform module of the build, extracted before loading: see Extraction)",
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
    "python": "sdks/python/src/ish/_loader.py",
    "typescript": "sdks/typescript/src/native.ts",
    "go": "sdks/go/internal/native/loader.go",
    "csharp": "sdks/csharp/native/Native.g.cs",
    "java": "sdks/java/src/main/java/io/github/ishharness/internal/Kernel.java",
}
# A configured path Windows completes from nothing starts with a share (two separators) or has a drive with a root (the text after the
# drive letter). The same texts in every loader.
WINDOWS_SHARE_STARTS = ("\\\\", "//", "\\/", "/\\")
WINDOWS_DRIVE_ROOTS = (":\\", ":/")
# lookup: is-regular-file and same-file identity (and the environment read) the lookup needs; extract: Java and Go write the bundled copy (a jar
# entry, an embedded file) to a content-addressed file, because the system loader cannot open either.
LOADER_CAPABILITIES = {"python": ("lookup",), "typescript": ("lookup",), "go": ("lookup", "extract"), "csharp": ("lookup",), "java": ("lookup", "extract")}
FAILURES = {
    "nul_byte": "a path or string handed to the native side contains a NUL byte (the lookup refuses it before the operating system sees it)",
    "library_not_found": "step 1 named a path that is not an existing regular file (details: path), or neither step found a file (details: the platform file name)",
    "library_load_failed": "the system loader refused the file (details: path; the operating system's own text is the cause)",
    "library_symbol_missing": "the library lacks an entry point (details: symbol)",
    "library_abi_mismatch": "Rust's answer to ish_ffi_abi_check (details: found, major, minor)",
    "native_null": "ish_ffi_abi_check answered NULL",
}
# The lookup tests: (name, configured, outcome), `configured` being the value of ISH_NATIVE_LIBRARY (None: unset). `{file}` is an
# existing regular file, `{directory}` an existing directory, `{missing}` a path that does not exist, `{relative}` the relative name of an
# existing regular file in the current folder,
# `{drive_relative}` that name behind the current drive (nothing where there are no drives) and `{rooted}` the absolute path of the `{relative}`
# file without its drive, with backslashes (on Windows the current drive completes it, so it names that file). An outcome is `path:<text>` (that
# path), `not_found:<text>` (library_not_found with that `path` detail), `nul_byte` (the catalogue's nul_byte) or `platform` (the bundled copy or the platform file name: the
# file name of this platform).
CASES = [
    ("environment_file", "{file}", "path:{file}"),
    ("environment_file_is_trimmed", "  {file}  ", "path:{file}"),
    ("environment_file_is_trimmed_of_the_six_ascii_white_space_characters", f"{TRIM}{{file}}{TRIM}", "path:{file}"),
    # Characters one language's own trim removes and another's does not: none is trimmed, so each is part of the path, which no file has.
    ("environment_no_break_space_is_not_trimmed", "\u00a0{file}", "not_found:\u00a0{file}"),
    ("environment_information_separator_is_not_trimmed", "{file}\x1f", "not_found:{file}\x1f"),
    ("environment_byte_order_mark_is_not_trimmed", "\ufeff{file}", "not_found:\ufeff{file}"),
    ("environment_next_line_is_not_blank", "\u0085", "not_found:\u0085"),
    ("environment_relative_file_is_refused", "{relative}", "not_found:{relative}"),
    # Windows completes these two from the current folder or drive, so they are refused there as everywhere else. Both are
    # made from files the test writes, so on Windows each names an existing file.
    ("environment_drive_relative_is_refused", "{drive_relative}", "not_found:{drive_relative}"),
    ("environment_rooted_without_drive_is_refused", "{rooted}", "not_found:{rooted}"),
    ("environment_missing", "{missing}", "not_found:{missing}"),
    ("environment_directory", "{directory}", "not_found:{directory}"),
    ("environment_nul_byte", "a\x00b", "nul_byte"),
    ("environment_nul_byte_in_blank", "  \x00", "nul_byte"),
    ("blank_environment_falls_through", "  ", "platform"),
    ("environment_of_trimmed_characters_alone_is_blank", TRIM, "platform"),
    ("nothing_given_falls_through", None, "platform"),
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
        f"1. {ENV}, trimmed (blank is none); it must name an existing regular file by an absolute path;",
        f"2. the copy bundled with the package at {BUNDLED_DIRECTORY}/<os>-<arch>/<file> under the package root, when that file exists.",
        "The system loader is handed that absolute path, never a bare file name. A path that is not an existing regular file in step 1 is",
        "library_not_found, and so is a lookup where neither step finds a file. The library is loaded once, on first use.",
    ]
    return "\n".join(f"{prefix} {line}" for line in lines)


def describe() -> dict:
    """The `runtime.library` section of the SDK description."""
    return {
        "description": "The only language-specific code: loading the native library and the raw FFI binding. Rust has none (it links the core in process). "
                       "The lookup is one algorithm, identical in every SDK that loads a library.",
        "environment": ENV,
        "lookup": [
            {"step": "environment", "source": f"{ENV} (trimmed; blank is none)", "rule": "must name an existing regular file, else library_not_found {path}; named by an absolute path: a relative one is library_not_found (nothing is loaded from the current folder)"},
            {"step": "bundled", "source": f"the copy bundled with the package at {BUNDLED_DIRECTORY}/<os>-<arch>/<file> under the package root",
             "rule": "used when that file exists; an unlisted operating system or processor finds nothing; where the system loader cannot open the copy (a jar entry, a Go embedded file) it is first extracted to a content-addressed file in a folder only the user can write (extraction)"},
        ],
        "extraction": list(EXTRACTION),
        "not_found": "when neither step yields a file the lookup fails with library_not_found {path: the platform file name}; the system loader is always handed the absolute path of the file found, never a bare file name it would search for (in the current folder too, on Windows and macOS)",
        "windows": "the loader opens the path with the wide (UTF-16) call, so any folder name loads, and with LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, so the library's dependencies are searched for in its folder, the application's folder and the system folders only, never in the current folder or on PATH",
        "operating_systems": {"windows": "the Windows family", "macos": "macOS (darwin)", "linux": "every other operating system"},
        "architectures": ARCHITECTURES,
        "platforms": table(),
        "shipped": [f"{system}-{arch}" for system, arch in SHIPPED],
        "package_root": PACKAGE_ROOT,
        "loader_file": LOADER_FILES,
        "loader_capabilities": {sdk: list(caps) for sdk, caps in LOADER_CAPABILITIES.items()},
        "one_library": "A process loads the library once, on first use; no public API can name another file afterwards, so there is no library_already_loaded.",
        "failures": FAILURES,
        "abi": "After loading, the SDK calls ish_ffi_abi_check(major, minor) and opens its answer like every native answer (ish_ffi_envelope_normalize first); a NULL answer is native_null and a failure answer is Rust's library_abi_mismatch.",
        "cases": [{"name": name, "environment": configured, "outcome": outcome} for name, configured, outcome in CASES],
        "bundled_cases": [{"os": system, "processor": machine, "path": path} for system, machine, path in BUNDLED_CASES],
    }


def markdown(sdk: str) -> str:
    """The README "Library lookup" section of an SDK: the same text in every SDK, plus the SDK's package root."""
    root = PACKAGE_ROOT[sdk]
    bundled = f"2. The copy bundled with the package, when it exists: `{BUNDLED_DIRECTORY}/<os>-<arch>/<file>` under {root}."
    rows = "\n".join(f"| {system} | {arch} | `{BUNDLED_DIRECTORY}/{system}-{arch}/{FILES[system]}` |" for system, arch in PLATFORMS)
    extraction = ("\n#### Extraction\n\n" + "\n".join(f"- {line}" for line in EXTRACTION) + "\n") if "extract" in LOADER_CAPABILITIES[sdk] else ""
    shipped = f"\nThe releases bundle {', '.join(f'`{s}-{a}`' for s, a in SHIPPED)}; the other rows are recognised, but no release carries them.\n"
    return f"""### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The `{ENV}` environment variable, trimmed of ASCII white space at both ends (space, tab, line feed, vertical tab, form feed, carriage return, and nothing else); blank is none. It must name an existing regular file by an absolute path; a relative one is `library_not_found`, so nothing is ever loaded from the current folder. The SDKs have no client or options object, so this is the only way to name a library.
{bundled}

The library is always loaded by the absolute path of the file found, never by a bare file name that the system loader would search for (on Windows and macOS that search includes the current folder, where a planted library could wait). On a platform with no bundled copy, set `{ENV}`.

A path in step 1 that is not an existing regular file fails with `library_not_found` (detail `path`), and so does a lookup where neither step finds a file (detail `path`: the platform file name, `{FILES['linux']}`, `{FILES['macos']}` or `{FILES['windows']}`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

The library is loaded once, on first use, and stays loaded for the process. A library that passes no answer to the ABI check fails with `native_null`, and one whose answer is not an envelope with `envelope_malformed`; the SDK words both itself and does not ask that library again.
{extraction}
| OS | Architecture | Bundled copy |
| --- | --- | --- |
{rows}

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 2.
{shipped}"""

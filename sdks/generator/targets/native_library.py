"""Native library lookup, emitted into every SDK from this one definition.

This runs before libish_core is loaded, so it cannot come from Rust: the generator owns the one environment variable,
the one search order and the one-library-per-process rule, and renders them per language (a declared glue file in each
SDK, see glue.json). The search order:

1. the explicit path given to the client, loaded as given;
2. ISH_NATIVE_LIBRARY, when set: it must name an existing file;
3. the library bundled with the package, when the package bundles one for this platform (Go modules bundle none);
4. the platform file name (libish_core.so, libish_core.dylib or ish_core.dll), resolved by the system loader.

One library is loaded per process: the first load decides, and a later explicit path that names another file fails.
The loaded library must report ABI major ABI_MAJOR and a minor of at least the manifest's.
"""

from __future__ import annotations

ENV = "ISH_NATIVE_LIBRARY"
FILES = {"windows": "ish_core.dll", "macos": "libish_core.dylib", "linux": "libish_core.so"}
ORDER = [
    "Library lookup, the same in every ISH SDK: the explicit path given to the client (loaded as given); else",
    f"{ENV}, which must name an existing file; else the library bundled with the package; else the platform file",
    f"name ({FILES['linux']}, {FILES['macos']} or {FILES['windows']}) for the system loader. One library is loaded per",
    "process: the first load decides, and a later explicit path naming another file fails.",
]
NOT_FILE = f"{ENV}=%s is not a file"
ALREADY = "libish_core is already loaded from %s; a process loads one library (asked for %s)"
ABI = "unsupported ISH ABI version 0x%08X; this SDK needs major %d, minor >= %d"
HINT = f"; set {ENV} or pass the library path"


def comment(prefix: str) -> str:
    return "\n".join(f"{prefix} {line}" for line in ORDER)


def go(banner: str) -> str:
    return f"""{banner}

package native

import (
\t"fmt"
\t"os"
\t"runtime"
\t"strings"
\t"sync"
)

{comment("//")}

// LibraryEnv is the environment variable that names the native library.
const LibraryEnv = "{ENV}"

var loaded struct {{
\tsync.Mutex
\tlib  *Lib
\tpath string
}}

// LibraryFile is the platform file name of the native library.
func LibraryFile() string {{
\tswitch runtime.GOOS {{
\tcase "windows":
\t\treturn "{FILES['windows']}"
\tcase "darwin":
\t\treturn "{FILES['macos']}"
\t}}
\treturn "{FILES['linux']}"
}}

// Locate returns the library to load for explicit (empty: none). Go modules bundle no library.
func Locate(explicit string) (string, error) {{
\tif explicit = strings.TrimSpace(explicit); explicit != "" {{
\t\treturn explicit, nil
\t}}
\tif configured := strings.TrimSpace(os.Getenv(LibraryEnv)); configured != "" {{
\t\tif info, err := os.Stat(configured); err != nil || info.IsDir() {{
\t\t\treturn "", fmt.Errorf("{NOT_FILE}", configured)
\t\t}}
\t\treturn configured, nil
\t}}
\treturn LibraryFile(), nil
}}

// Load returns the process's library, loading and ABI-checking it on first use.
func Load(explicit string) (*Lib, error) {{
\tloaded.Lock()
\tdefer loaded.Unlock()
\tif loaded.lib != nil {{
\t\tif explicit = strings.TrimSpace(explicit); explicit != "" && !sameFile(explicit, loaded.path) {{
\t\t\treturn nil, fmt.Errorf("{ALREADY}", loaded.path, explicit)
\t\t}}
\t\treturn loaded.lib, nil
\t}}
\tpath, err := Locate(explicit)
\tif err != nil {{
\t\treturn nil, err
\t}}
\tlib, err := Open(path)
\tif err != nil {{
\t\treturn nil, fmt.Errorf("%w{HINT}", err)
\t}}
\tif abi := lib.AbiVersion(); abi>>16 != ABIMajor || abi&0xFFFF < ABIMinor {{
\t\tlib.Close()
\t\treturn nil, fmt.Errorf("{ABI}", abi, ABIMajor, ABIMinor)
\t}}
\tloaded.lib, loaded.path = lib, path
\treturn lib, nil
}}

func sameFile(a, b string) bool {{
\tx, errA := os.Stat(a)
\ty, errB := os.Stat(b)
\treturn a == b || (errA == nil && errB == nil && os.SameFile(x, y))
}}
"""


def go_marshal(banner: str) -> str:
    """Generic marshalling of the Go kernel, the same in every SDK's generated layer: the failure report of a host error,
    a context's cancellation as a native token id, the id an `__ish_cancel` notice names, and serving one completion
    request without letting a panic reach Rust."""
    return f"""{banner}

package native

import (
\t"context"
\t"encoding/json"
\t"errors"
\t"fmt"
\t"strings"
)

// Report is the failure report of a failed host callback, the text Rust parses and classifies once: compact JSON
// {{"type", "message"}} plus "code" and "details" when err is (or wraps) a typed ISH error.
func Report(err error) string {{
\ttypeName := fmt.Sprintf("%T", err)
\treport := map[string]any{{"type": typeName[strings.LastIndexAny(typeName, ".*")+1:], "message": err.Error()}}
\tvar typed interface {{
\t\tFailureReport() (typeName, code string, details json.RawMessage)
\t}}
\tif errors.As(err, &typed) {{
\t\tvar code string
\t\tvar details json.RawMessage
\t\treport["type"], code, details = typed.FailureReport()
\t\tif code != "" {{
\t\t\treport["code"] = code
\t\t}}
\t\tif len(details) > 0 {{
\t\t\treport["details"] = details
\t\t}}
\t}}
\ttext, _ := json.Marshal(report)
\treturn string(text)
}}

// ErrRejectAsync is the error of a handler that answered a blocking call with a future still pending: Settle rejects
// its request (ish_ffi_callback_reject_async) and Rust ends the call with code async_handler_in_sync_call.
var ErrRejectAsync = errors.New("async handler in a blocking call")

// Settle answers completion request id: its result, its failure report, or Rust's rejection of an async handler.
func (l *Lib) Settle(id uint64, out string, err error) {{
\tswitch {{
\tcase errors.Is(err, ErrRejectAsync):
\t\tl.CallbackRejectAsync(id)
\tcase err != nil:
\t\tl.CallbackFail(id, Report(err))
\tdefault:
\t\tl.CallbackComplete(id, out)
\t}}
}}

// CancelNoticeID is the request id an "__ish_cancel" notice names.
func CancelNoticeID(args string) (uint64, bool) {{
\tvar notice struct {{
\t\tID uint64 `json:"id"`
\t}}
\treturn notice.ID, json.Unmarshal([]byte(args), &notice) == nil
}}

// Serve runs one completion request's handler (nil: no handler for name); a panic becomes its error.
func Serve(h func(ctx context.Context, name, args string) (string, error), ctx context.Context, name, args string) (out string, err error) {{
\tdefer func() {{
\t\tif r := recover(); r != nil {{
\t\t\terr = fmt.Errorf("%s callback panicked: %v", name, r)
\t\t}}
\t}}()
\tif h == nil {{
\t\treturn "", fmt.Errorf("no host handler for %s", name)
\t}}
\treturn h(ctx, name, args)
}}

// TokenID returns a native cancellation token id (ish_ffi_cancellation_token_create) that ctx cancels, and its release.
// It returns 0 and a no-op release when ctx can never be cancelled.
func (l *Lib) TokenID(ctx context.Context) (uint64, func()) {{
\tif ctx == nil || ctx.Done() == nil {{
\t\treturn 0, func() {{}}
\t}}
\tid := l.CancellationTokenCreate()
\tstop := context.AfterFunc(ctx, func() {{ l.CancellationTokenCancelId(id) }})
\tif ctx.Err() != nil {{
\t\tl.CancellationTokenCancelId(id)
\t}}
\treturn id, func() {{
\t\tstop()
\t\tl.CancellationTokenRelease(id)
\t}}
}}
"""


def csharp(banner: str) -> str:
    return f"""{banner}
#nullable enable
namespace Ish.Harness.Native;

{comment("//")}
public static class NativeLoader
{{
    /// <summary>The environment variable that names the native library.</summary>
    public const string Env = "{ENV}";
    private static readonly object Gate = new();
    private static NativeLib? _lib;
    private static string? _path;

    /// <summary>The platform file name of the native library.</summary>
    public static string FileName => OperatingSystem.IsWindows() ? "{FILES['windows']}"
        : OperatingSystem.IsMacOS() ? "{FILES['macos']}" : "{FILES['linux']}";

    /// <summary>The library to load for explicitPath (null: none); the bundled library sits next to the application.</summary>
    public static string Locate(string? explicitPath)
    {{
        if (!string.IsNullOrWhiteSpace(explicitPath)) return explicitPath.Trim();
        var configured = Environment.GetEnvironmentVariable(Env)?.Trim();
        if (!string.IsNullOrEmpty(configured))
            return File.Exists(configured) ? configured : throw new DllNotFoundException(string.Format("{NOT_FILE.replace('%s', '{0}')}", configured));
        var bundled = Path.Combine(AppContext.BaseDirectory, FileName);
        return File.Exists(bundled) ? bundled : FileName;
    }}

    /// <summary>The process's library, loaded and ABI-checked on first use.</summary>
    public static NativeLib Load(string? explicitPath)
    {{
        lock (Gate)
        {{
            if (_lib is not null)
            {{
                if (!string.IsNullOrWhiteSpace(explicitPath) && !SameFile(explicitPath.Trim(), _path!))
                    throw new InvalidOperationException(string.Format("{ALREADY.replace('%s', '{0}', 1).replace('%s', '{1}', 1)}", _path, explicitPath.Trim()));
                return _lib;
            }}
            var path = Locate(explicitPath);
            NativeLib lib;
            try {{ lib = new NativeLib(path); }}
            catch (Exception error) when (error is DllNotFoundException or BadImageFormatException)
            {{
                throw new DllNotFoundException(error.Message + "{HINT}", error);
            }}
            var abi = lib.AbiVersion();
            if (abi >> 16 != NativeLib.AbiMajor || (abi & 0xFFFF) < NativeLib.AbiMinor)
                throw new NotSupportedException($"unsupported ISH ABI version 0x{{abi:X8}}; this SDK needs major {{NativeLib.AbiMajor}}, minor >= {{NativeLib.AbiMinor}}");
            _path = path;
            return _lib = lib;
        }}
    }}

    private static bool SameFile(string a, string b) =>
        a == b || (File.Exists(a) && File.Exists(b) && new FileInfo(a).FullName == new FileInfo(b).FullName);
}}
"""


def java(banner: str, pkg: str) -> str:
    return f"""{banner}
package {pkg}.ffi;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.PosixFilePermission;
import java.util.Locale;
import java.util.Set;

/** Finds and loads the native library. {" ".join(ORDER)} The bundled library is the native/&lt;os-arch&gt;/ resource of
 * the jar, extracted once per process. */
public final class NativeLocator {{
  /** The environment variable that names the native library. */
  public static final String ENV = "{ENV}";
  private static Path extracted;
  private static NativeLib lib;
  private static String path;

  private NativeLocator() {{}}

  /** The platform file name of the library. */
  public static String fileName() {{
    String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
    return os.contains("mac") || os.contains("darwin") ? "{FILES['macos']}" : os.contains("win") ? "{FILES['windows']}" : "{FILES['linux']}";
  }}

  /** The jar resource of this platform's library, or null when the platform is not bundled. */
  public static String resourcePath(String osName, String architecture) {{
    String os = osName.toLowerCase(Locale.ROOT);
    String arch = architecture.toLowerCase(Locale.ROOT);
    boolean x64 = arch.equals("amd64") || arch.equals("x86_64") || arch.equals("x64");
    boolean arm = arch.equals("aarch64") || arch.equals("arm64");
    if (os.contains("mac") || os.contains("darwin")) return arm ? "/native/macos-arm64/{FILES['macos']}" : null;
    if (os.contains("win")) return x64 ? "/native/windows-x86_64/{FILES['windows']}" : null;
    if (os.contains("linux")) return x64 ? "/native/linux-x86_64/{FILES['linux']}" : arm ? "/native/linux-aarch64/{FILES['linux']}" : null;
    return null;
  }}

  /** The library to load for explicit (null or blank: none). */
  public static String locate(String explicit) {{
    if (explicit != null && !explicit.isBlank()) return explicit.trim();
    String configured = System.getenv(ENV);
    if (configured != null && !configured.isBlank()) {{
      if (!new File(configured.trim()).isFile()) throw new IllegalStateException(String.format("{NOT_FILE}", configured.trim()));
      return configured.trim();
    }}
    Path bundled = extractBundled();
    return bundled != null ? bundled.toString() : fileName();
  }}

  /** The process's library, loaded and ABI-checked on first use. */
  public static synchronized NativeLib load(String explicit) {{
    if (lib != null) {{
      if (explicit != null && !explicit.isBlank() && !sameFile(explicit.trim(), path))
        throw new IllegalStateException(String.format("{ALREADY}", path, explicit.trim()));
      return lib;
    }}
    String found = locate(explicit);
    NativeLib loaded;
    try {{
      loaded = new NativeLib(found);
    }} catch (IllegalStateException error) {{
      throw new IllegalStateException(error.getMessage() + "{HINT}", error);
    }}
    long abi = loaded.abiVersion();
    if (abi >> 16 != NativeLib.ABI_MAJOR || (abi & 0xFFFF) < NativeLib.ABI_MINOR)
      throw new UnsupportedOperationException(String.format("{ABI}", abi, NativeLib.ABI_MAJOR, NativeLib.ABI_MINOR));
    path = found;
    return lib = loaded;
  }}

  private static boolean sameFile(String a, String b) {{
    try {{
      return a.equals(b) || Files.isSameFile(Path.of(a), Path.of(b));
    }} catch (IOException | RuntimeException error) {{
      return false;
    }}
  }}

  /** Copies the bundled library to a private temporary directory and returns it, or null when the jar carries none for this
   * platform. The file is kept for the process lifetime: the Rust runtime owns background threads, and a Windows DLL cannot be
   * unloaded while they run. */
  public static synchronized Path extractBundled() {{
    if (extracted != null && Files.isRegularFile(extracted)) return extracted;
    String resource = resourcePath(System.getProperty("os.name", ""), System.getProperty("os.arch", ""));
    if (resource == null) return null;
    try (InputStream input = NativeLocator.class.getResourceAsStream(resource)) {{
      if (input == null) return null;
      Path directory = Files.createTempDirectory("ish-harness-native-");
      try {{
        Files.setPosixFilePermissions(directory, Set.of(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_WRITE, PosixFilePermission.OWNER_EXECUTE));
      }} catch (UnsupportedOperationException ignored) {{
        // Windows has no POSIX permissions.
      }}
      Path library = directory.resolve(resource.substring(resource.lastIndexOf('/') + 1));
      Files.copy(input, library);
      extracted = library;
      return library;
    }} catch (IOException error) {{
      throw new IllegalStateException("Could not extract the bundled ISH native library", error);
    }}
  }}
}}
"""


def typescript_ffi(banner: str, header_text: str) -> str:
    """generated/ffi.ts: the koffi prototypes of ish.h (data only)."""
    callbacks, protos = typescript_prototypes(header_text)
    return f"""{banner}
// koffi prototypes of the callback types and entry points of ish.h, parsed from the header: a `void *` user pointer and
// a token pointer are integers (session and token ids); an owned `char *` result is an IshText.
export const CALLBACKS = [
{callbacks}
];
export const PROTOS: Record<string, string> = {{
{protos}
}};
"""


def typescript(banner: str, abi_minor: int) -> str:
    return f"""{banner}
{comment("//")}
import koffi from "koffi";
import {{ existsSync, statSync }} from "node:fs";
import {{ fileURLToPath }} from "node:url";
import {{ CALLBACKS, PROTOS }} from "./ffi.js";

/** The environment variable that names the native library. */
export const LIBRARY_ENV = "{ENV}";
/** The ABI major of libish_core, and the minimum minor (sdks/c/abi/operations.json). */
export const ABI_MAJOR = 1;
export const ABI_MINOR = {abi_minor};
const FILE = process.platform === "win32" ? "{FILES['windows']}" : process.platform === "darwin" ? "{FILES['macos']}" : "{FILES['linux']}";
/** A bound entry point of ish.h (koffi is dynamically typed). */
export type NativeFn = (...args: any[]) => any;
/** Every entry point of ish.h by name, bound on first use; an owned `char *` result is returned as a string (null for
 * NULL) and released with ish_ffi_free. */
export type Native = Record<string, NativeFn>;
interface Loaded {{ lib: ReturnType<typeof koffi.load>; native: Native; path: string; version: number }}
let loaded: Loaded | undefined;

/** The library to load for `explicit` (empty: none); the bundled library is native/<platform>-<arch>/ of the package. */
export function locateLibrary(explicit?: string): string {{
  if (explicit?.trim()) return explicit.trim();
  const configured = process.env[LIBRARY_ENV]?.trim();
  if (configured) {{
    if (!existsSync(configured) || !statSync(configured).isFile()) throw new Error(`{ENV}=${{configured}} is not a file`);
    return configured;
  }}
  const bundled = fileURLToPath(new URL(`../../native/${{process.platform}}-${{process.arch}}/${{FILE}}`, import.meta.url));
  return existsSync(bundled) ? bundled : FILE;
}}

const sameFile = (a: string, b: string): boolean => {{
  try {{ return a === b || statSync(a).ino === statSync(b).ino && statSync(a).dev === statSync(b).dev; }} catch {{ return false; }}
}};

/** The process's library, loaded and ABI-checked on first use. */
export function loadLibrary(explicit?: string): Loaded {{
  if (loaded) {{
    if (explicit?.trim() && !sameFile(explicit.trim(), loaded.path)) {{
      throw new Error(`libish_core is already loaded from ${{loaded.path}}; a process loads one library (asked for ${{explicit.trim()}})`);
    }}
    return loaded;
  }}
  const path = locateLibrary(explicit);
  let lib: ReturnType<typeof koffi.load>;
  try {{ lib = koffi.load(path); }} catch (error) {{ throw new Error(`${{(error as Error).message}}{HINT}`, {{ cause: error }}); }}
  const version = lib.func("uint32_t ish_ffi_abi_version()")() as number;
  if (version >>> 16 !== ABI_MAJOR || (version & 0xffff) < ABI_MINOR) {{
    throw new Error(`unsupported ISH ABI version 0x${{version.toString(16).toUpperCase().padStart(8, "0")}}; this SDK needs major ${{ABI_MAJOR}}, minor >= ${{ABI_MINOR}}`);
  }}
  koffi.disposable("IshText", "str", lib.func("void ish_ffi_free(void *p)"));
  for (const proto of CALLBACKS) koffi.proto(proto);
  const native = new Proxy({{}} as Native, {{ get: (cache, name: string) => (cache[name] ??= lib.func(PROTOS[name]!)) }});
  return (loaded = {{ lib, native, path, version }});
}}
"""


def python(banner: str, abi_minor: int, prototypes: str) -> str:
    return f'''{banner}
"""The native layer of the Python SDK: library lookup, the ctypes prototypes of ish.h and the error envelope."""

{comment("#")}
from __future__ import annotations

import ctypes as C
import json
import os
import sys
import threading
from pathlib import Path

ENV = "{ENV}"
ABI_MAJOR, ABI_MINOR = 1, {abi_minor}
FILE = {{"darwin": "{FILES['macos']}", "win32": "{FILES['windows']}"}}.get(sys.platform, "{FILES['linux']}")


# glue:begin native
_loaded: list = []
# Re-entrant: a native handle collected while the lock is held (its __del__ closes it through load()) must not deadlock.
_lock = threading.RLock()


class Text(C.c_char_p):
    """A `const char *` argument: str is passed as UTF-8."""

    @classmethod
    def from_param(cls, value):
        return value.encode() if isinstance(value, str) else value


OWNED = object()  # an owned `char *` result: returned as str and released with ish_ffi_free; NULL raises IshError


def locate(explicit=None):
    if explicit and explicit.strip():
        return explicit.strip()
    configured = (os.environ.get(ENV) or "").strip()
    if configured:
        if not Path(configured).is_file():
            raise RuntimeError(f"{ENV}={{configured}} is not a file")
        return configured
    bundled = Path(__file__).parent / "_native" / FILE
    return str(bundled) if bundled.is_file() else FILE


def load(explicit=None):
    with _lock:
        if _loaded:
            path, lib = _loaded
            if explicit and explicit.strip() and not _same(explicit.strip(), path):
                raise RuntimeError(f"libish_core is already loaded from {{path}}; a process loads one library (asked for {{explicit.strip()}})")
            return lib
        path = locate(explicit)
        try:
            lib = C.CDLL(path)
        except OSError as error:
            raise RuntimeError(f"{{error}}{HINT}") from error
        lib.ish_ffi_abi_version.restype = C.c_uint32
        version = lib.ish_ffi_abi_version()
        if version >> 16 != ABI_MAJOR or (version & 0xFFFF) < ABI_MINOR:
            raise RuntimeError(f"unsupported ISH ABI version 0x{{version:08X}}; this SDK needs major {{ABI_MAJOR}}, minor >= {{ABI_MINOR}}")
        for name, (restype, argtypes) in PROTOTYPES.items():
            function = getattr(lib, name)
            function.restype, function.argtypes = C.c_void_p if restype is OWNED else restype, argtypes
            if restype is OWNED:
                function.errcheck = lambda result, *_, lib=lib: _owned(lib, result)
        _loaded[:] = [path, lib]
        return lib


def _owned(lib, result):
    if not result:
        raise IshError("native call returned NULL")
    try:
        return C.string_at(result).decode()
    finally:
        lib.ish_ffi_free(result)


def _same(a, b):
    try:
        return a == b or os.path.samefile(a, b)
    except OSError:
        return False


class IshError(RuntimeError):
    """An `{{"ok":false}}` envelope from Rust: Rust's message verbatim, `code`, `details`."""

    __str__ = Exception.__str__  # the message verbatim (a KeyError subclass would quote it)

    def __init__(self, message, code=None, details=None):
        super().__init__(message)
        self.code, self.details = code, {{}} if details is None else details


# The typed error of each catalogue code (filled by the generated `ish.errors`); any other failure is an IshError.
ERRORS: dict = {{}}


class Settled(BaseException):
    """A host request already settled through the C ABI (rejected as asynchronous in a blocking call): it ends the
    handler without a failure report, and the error Rust ends the call with has no host cause."""


def error(envelope, cause=None):
    """The typed error of a failure envelope, chained to `cause` (the host error that failed the call, if any)."""
    code, details, cls = envelope.get("code"), envelope.get("details"), ERRORS.get(envelope.get("code"))
    raised = IshError(envelope["error"], code, details) if cls is None else cls(envelope["error"], details)
    raised.code, raised.__cause__ = code, None if isinstance(cause, Settled) else cause
    return raised


def report(error) -> str:
    """The failure report of a host error (Rust parses and classifies it): class name and message, plus code and details
    for an ISH error."""
    typed = {{"code": error.code, "details": error.details}} if isinstance(error, IshError) and error.code else {{}}
    return json.dumps({{"type": type(error).__name__, "message": str(error), **typed}}, separators=(",", ":"), default=str)
# glue:end


{prototypes}
'''


def _ts_type(ctype: str, typedefs: set, result: bool = False) -> str:
    """The koffi type of a C type of ish.h."""
    if ctype in typedefs:
        return f"{ctype} *"
    if ctype == "char *":
        return "IshText" if result else "void *"
    return ctype if ctype in ("void", "const char *", "uint32_t", "uint64_t", "int32_t") else "intptr_t"


def typescript_prototypes(header_text: str) -> tuple[str, str]:
    """koffi prototypes of the callback typedefs and the entry points of ish.h."""
    import re

    text = re.sub(r"/\*.*?\*/", "", header_text, flags=re.S)

    def params(raw):
        out = []
        for p in ([] if raw.strip() in ("", "void") else raw.split(",")):
            m = re.match(r"^(.*?)(\w+)$", " ".join(p.split()))
            out.append((m.group(1).strip(), m.group(2)))
        return out

    defs = list(re.finditer(r"typedef\s+(\w+\s*\**)\s*\(\*(\w+)\)\s*\((.*?)\)\s*;", text, flags=re.S))
    names = {m.group(2) for m in defs}
    sig = lambda ret, name, raw: (f"{_ts_type(' '.join(ret.split()), names, True)} {name}("
                                  + ", ".join(f"{_ts_type(t, names)} {n}" for t, n in params(raw)) + ")")
    callbacks = ",\n".join(f'  "{sig(m.group(1), m.group(2), m.group(3))}"' for m in defs)
    body = re.sub(r"typedef[^;]*;", "", text, flags=re.S)
    protos = ",\n".join(f'  {m.group(2)}: "{sig(m.group(1), m.group(2), m.group(3))}"' for m in
                         re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", body, flags=re.S | re.M))
    return callbacks, protos


_CTYPES = {"uint32_t": "C.c_uint32", "uint64_t": "C.c_uint64", "int32_t": "C.c_int32", "const char *": "Text",
           "void": "None"}


def _ctype(ctype: str, result: bool = False) -> str:
    """The ctypes type of a C type of ish.h: an owned `char *` result is a pointer the caller frees."""
    return _CTYPES.get(ctype, "C.c_void_p") if not (result and ctype == "char *") else "OWNED"


def python_prototypes(header_text: str) -> str:
    """ctypes prototypes of every ish.h entry point and the two completion-mode callback types, parsed from the header."""
    import re

    text = re.sub(r"/\*.*?\*/", "", header_text, flags=re.S)
    split = lambda params: [] if params.strip() in ("", "void") else [
        (m.group(1).strip() if (m := re.match(r"^(.*?)(\w+)$", " ".join(p.split()))) and m.group(1).strip()
         else " ".join(p.split())) for p in params.split(",")]
    lines = []
    for m in re.finditer(r"typedef\s+(\w+)\s*\(\*(\w+)\)\s*\((.*?)\)\s*;", text, flags=re.S):
        if m.group(2) in ("ish_completion_callback", "ish_stream_callback"):
            args = ", ".join([_ctype(m.group(1))] + [_ctype(t).replace("Text", "C.c_char_p") for t in split(m.group(3))])
            lines.append(f"{m.group(2).upper()[4:]} = C.CFUNCTYPE({args})")
    lines.append("PROTOTYPES = {")
    body = re.sub(r"typedef[^;]*;", "", text, flags=re.S)
    roles = []
    for m in re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", body, flags=re.S | re.M):
        ret = " ".join(m.group(1).split())
        lines.append(f'    "{m.group(2)}": ({_ctype(ret, True)}, [{", ".join(_ctype(t) for t in split(m.group(3)))}]),')
        names = [" ".join(p.split()).rsplit(" ", 1)[-1].lstrip("*") for p in m.group(3).split(",")]
        if ret == "char *" and "ish_completion_callback" in m.group(3):
            roles.append(f'    "{m.group(2)}": {tuple(names[1:])!r},')
    lines.append("}")
    # The parameters after the leading JSON of every completion-mode entry point, by name (on_event, notify, user_data,
    # token, callback_timeout_ms, handlers).
    lines += ["ROLES = {", *roles, "}"]
    return "\n".join(lines)

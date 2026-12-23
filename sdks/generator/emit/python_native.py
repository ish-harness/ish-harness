"""The generated native layer of the Python SDK (ish/_native.py): library lookup and the ctypes binding of ish.h.

The loader is the one lookup every SDK implements (sdks/generator/targets/native_library.py states it): the explicit path, the
environment, else the copy bundled with the package. The binding is parsed from sdks/c/include/ish.h:
the entry points the runtime description names, with their C signatures, and the two completion-mode callback typedefs.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

from python_util import BANNER

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library as lib  # noqa: E402

ROOT = Path(__file__).resolve().parents[3]
HEADER = ROOT / "sdks/c/include/ish.h"

# The entry points the runtime calls directly; every other entry point is reached by name through ish_ffi_spawn_completion.
CORE = ("ish_ffi_abi_version", "ish_ffi_abi_check", "ish_ffi_call", "ish_ffi_free", "ish_ffi_spawn_completion", "ish_ffi_callback_complete",
        "ish_ffi_callback_fail", "ish_ffi_callback_reject_async", "ish_ffi_thread_loop", "ish_ffi_callback_on_loop", "ish_ffi_callback_chunk", "ish_ffi_cancellation_token_create",
        "ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_is_cancelled_id", "ish_ffi_cancellation_token_live_count", "ish_ffi_cancellation_token_release", "ish_ffi_union_variant", "ish_ffi_envelope_normalize", "ish_ffi_error_details", "ish_ffi_host_error", "ish_ffi_host_quiesce")

CTYPES = {"const char *": "C.c_char_p", "uint32_t": "C.c_uint32", "uint64_t": "C.c_uint64", "int32_t": "C.c_int32", "void *": "C.c_void_p",
          "char *": "C.c_void_p", "void": "None", "ish_completion_callback": "NOTIFY", "ish_stream_callback": "EVENT"}


TYPEDEF_NAMES = {"ish_completion_callback": "NOTIFY", "ish_stream_callback": "EVENT"}


def split_params(raw: str) -> list[str]:
    raw = " ".join(raw.split())
    if raw in ("", "void"):
        return []
    out = []
    for p in raw.split(","):
        m = re.match(r"^(.*?)(\w+)$", p.strip())
        out.append(m.group(1).strip() if m and m.group(1).strip() else p.strip())
    return out


def prototypes(entries: list[str]) -> tuple[list[str], dict[str, tuple[str, list[str]]]]:
    text = re.sub(r"/\*.*?\*/", "", HEADER.read_text(encoding="utf-8"), flags=re.S)
    typedefs = []
    for m in re.finditer(r"typedef\s+(\w+)\s*\(\*(\w+)\)\s*\((.*?)\)\s*;", text, flags=re.S):
        if m.group(2) in ("ish_completion_callback", "ish_stream_callback"):
            args = ", ".join([CTYPES[m.group(1)]] + [CTYPES[t] for t in split_params(m.group(3))])
            typedefs.append(f"{TYPEDEF_NAMES[m.group(2)]} = C.CFUNCTYPE({args})")
    body = re.sub(r"typedef[^;]*;", "", text, flags=re.S)
    found = {}
    for m in re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", body, flags=re.S | re.M):
        if m.group(2) in entries:
            ret = " ".join(m.group(1).split())
            found[m.group(2)] = (CTYPES[ret], [CTYPES[t] for t in split_params(m.group(3))])
    missing = [e for e in entries if e not in found]
    if missing:
        raise SystemExit(f"ish.h has no entry point {missing}")
    return typedefs, found


def _bindings(d: dict) -> tuple[list[str], str]:
    entries = list(CORE) + [c["entry"] for c in d["runtime"]["retained_sessions"].values()] + [d["runtime"]["agent"]["sessions"]["entry"]] + [a["completion_entry"] for c in d["classes"].values() for a in (c.get("creator") or {}).get("alternatives", [])]
    typedefs, found = prototypes(entries)
    return typedefs, "".join(f'    "{name}": ({res}, [{", ".join(args)}]),\n' for name, (res, args) in found.items())


def loader_py(d: dict) -> str:
    """`_loader.py`: the library lookup, the load and the ctypes binding of ish.h. Nothing else is in this file (the lookup is the one code
    the SDK runs before Rust is loaded; the envelope handling and the codec are in the kernel)."""
    typedefs, rows = _bindings(d)
    abi = d["abi"]
    host = json.loads((ROOT / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))["host_codes"]
    preload = "".join(f"    {code!r}: {host[code]['message']!r},\n" for code in lib.PRELOAD_CODES)
    return f'''{BANNER}"""The native library: lookup, load and the ctypes binding of ish.h."""

{lib.comment("#")}
from __future__ import annotations

import ctypes as C
import os
import platform
import sys
import sysconfig
import threading
from typing import Any, Callable

from .errors import IshError

ENV = "{lib.ENV}"
# The characters trimmed from both ends of ISH_NATIVE_LIBRARY, and the only ones (the six ASCII white-space characters; str.strip() alone
# would also remove a no-break space and others, which the other SDKs keep).
TRIM = {lib.TRIM!r}
# The failures the SDK words itself from the catalogue (error-codes.json host_codes), never by asking the library: the lookup's, raised
# before a library is open, and the two a library cannot be trusted to word about itself (native_null, envelope_malformed).
MESSAGES = {{
{preload}}}
ABI_MAJOR, ABI_MINOR = {abi["major"]}, {abi["minor"]}
FILES = {lib.FILES!r}
# Windows: LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, the search every loader asks for (ctypes ignores it elsewhere).
WINDOWS_SEARCH = {lib.WINDOWS_SEARCH:#x}
ARCHITECTURES = {lib.ARCHITECTURES!r}
BUNDLED = {{
{"".join(f'    "{s}-{a}": "{lib.bundled_relative(s, a)}",' + chr(10) for s, a in lib.PLATFORMS)}}}
{chr(10).join(typedefs)}
PROTOTYPES = {{
{rows}}}


class _Process:
    """The one library of this process."""

    def __init__(self) -> None:
        self.library: Any = None
        self.lock = threading.RLock()


_PROCESS = _Process()


def _host_error(code: str, details: dict[str, str], cause: BaseException | None = None) -> IshError:
    """The catalogue error of a failure the SDK words itself (MESSAGES): no library is asked."""
    envelope = {{"error": MESSAGES[code].format_map(details), "code": code, "details": details}}
    return IshError._from_envelope(envelope, cause)


def loaded() -> Any:
    """The library this process has loaded, or None."""
    return _PROCESS.library


def _clean(text: str | None) -> str:
    return text.strip(TRIM) if text is not None else ""


def _system() -> str:
    return "windows" if sys.platform == "win32" else "macos" if sys.platform == "darwin" else "linux"


def bundled_relative(system: str, machine: str) -> str | None:
    """The package-relative path of the bundled copy for an operating system key and a processor name, or None."""
    return BUNDLED.get(f"{{system}}-{{ARCHITECTURES.get(machine.lower(), '')}}")


def _is_qualified(path: str, rooted: bool) -> bool:
    """A fully qualified path (on Windows a drive or a share and a root): any other is completed from the current folder or drive."""
    return path[1:3] in {lib.WINDOWS_DRIVE_ROOTS!r} or path[:2] in {lib.WINDOWS_SHARE_STARTS!r} if sys.platform == "win32" else rooted


def _must_be_file(path: str) -> str:
    if "\\0" in path:
        raise _host_error("nul_byte", {{}})
    if not _is_qualified(path, os.path.join(".", path) == path) or not os.path.isfile(path):
        raise _host_error("library_not_found", {{"path": path}})
    return path


def _machine() -> str:
    """The processor of this interpreter, not of the machine: on Windows platform.machine() is the hardware's (ARM64 under an x64 Python
    that runs emulated), so the interpreter's own platform tag (win-amd64, win-arm64) decides there."""
    return sysconfig.get_platform().rpartition("-")[2] if sys.platform == "win32" else platform.machine()


def _bundled() -> str:
    relative = bundled_relative(_system(), _machine())
    path = os.path.join(os.path.dirname(__file__), *relative.split("/")) if relative else ""
    return path if path and os.path.isfile(path) else ""


def locate(configured: str | None = None) -> str:
    """The library to load, always by its absolute path (never a bare name the system loader would search for): `configured` (the value of
    ISH_NATIVE_LIBRARY, trimmed; blank is none), an existing file; else the bundled copy; else library_not_found."""
    given = _clean(configured)
    if given:
        return _must_be_file(given)
    bundled = _bundled()
    if not bundled:
        raise _host_error("library_not_found", {{"path": FILES[_system()]}})
    return bundled


def _symbol(opened: Any, name: str) -> Any:
    try:
        return getattr(opened, name)
    except AttributeError:
        raise _host_error("library_symbol_missing", {{"symbol": name}})


def _bind(opened: Any) -> None:
    for name, (restype, argtypes) in PROTOTYPES.items():
        function = _symbol(opened, name)
        function.restype, function.argtypes = restype, argtypes


def _unload(opened: Any) -> None:
    """Unloads a library that failed to bind or to pass the ABI check: nothing of it stays in the process."""
    import _ctypes

    (getattr(_ctypes, "FreeLibrary", None) or _ctypes.dlclose)(opened._handle)


def _open(path: str, check: Callable[[Any], None]) -> Any:
    try:
        opened = C.CDLL(path, winmode=WINDOWS_SEARCH)
    except OSError as error:
        raise _host_error("library_load_failed", {{"path": path}}, error) from error
    try:
        _bind(opened)
        check(opened)
    except BaseException:
        _unload(opened)
        raise
    return opened


class NativeLibrary:
    """The native library of this process, opened from `path` (the lookup's answer); `check` is Rust's ABI check of the opened library."""

    def __init__(self, path: str, check: Callable[[Any], None]) -> None:
        self.opened = _open(path, check)


def load_native(check: Callable[[Any], None]) -> Any:
    """Loads the native library once per process: ISH_NATIVE_LIBRARY, else the bundled copy."""
    with _PROCESS.lock:
        if _PROCESS.library is None:
            _PROCESS.library = NativeLibrary(locate(os.environ.get(ENV)), check).opened
        return _PROCESS.library
'''


def native_py(d: dict) -> str:
    """The native layer of the kernel: the ABI check and the envelope Rust answers every call with."""
    return f'''"""The native layer: the ABI check and the envelope of every native answer."""

from __future__ import annotations

import ctypes as C
import json
from typing import Any

from .errors import IshError


def native_library() -> Any:
    """The native library, loaded on first use (`ISH_NATIVE_LIBRARY`, else the copy bundled with the package)."""
    return loaded() or load_native()


def load_native() -> Any:
    """Loads the native library once per process, checked against the ABI this SDK was generated for."""
    return _load(lambda opened: _check_abi(opened, ABI_MAJOR, ABI_MINOR))


def _check_abi(opened: Any, major: int, minor: int) -> None:
    """Rust decides whether the library can serve this SDK's ABI: its answer is an envelope (the error is library_abi_mismatch)."""
    pointer = opened.ish_ffi_abi_check(major, minor)
    text = C.string_at(pointer).decode("utf-8", "replace") if pointer else None
    if pointer:
        opened.ish_ffi_free(pointer)
    _open_envelope(text, opened)

def _normalized(text: str | None, library: Any) -> Any:
    """Rust's normalised envelope of a raw native answer (NULL included), parsed: native_null only when normalize itself answers no
    text, envelope_malformed when its answer does not parse. Both are worded from the catalogue's message the loader carries, never by
    asking `library` (which just failed to answer) and never by loading: this also runs while a library is being checked, before it is
    the process's library."""
    pointer = library.ish_ffi_envelope_normalize(None if text is None else text.encode())
    if not pointer:
        raise _loader_host_error("native_null", {{}})
    try:
        answer = C.string_at(pointer).decode("utf-8", "replace")
    finally:
        library.ish_ffi_free(pointer)
    try:
        return json.loads(answer, parse_constant=int)  # NaN, Infinity and -Infinity are not JSON: int() refuses each with a ValueError
    except ValueError as error:
        raise _loader_host_error("envelope_malformed", {{}}, error) from error


def _open_envelope(text: str | None, library: Any, cause_of: Any = None) -> Any:
    """The data of a success envelope, or the typed error of a failure envelope (its cause: `cause_of(details)`); Rust's answer is raised as it is."""
    envelope = _normalized(text, library)
    if envelope["ok"]:
        return envelope.get("data")
    raise IshError._from_envelope(envelope, cause_of(envelope["details"]) if cause_of else None)
'''

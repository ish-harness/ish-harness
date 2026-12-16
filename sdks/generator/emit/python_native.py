"""The generated native layer of the Python SDK (ish/_native.py): library lookup and the ctypes binding of ish.h.

The loader is the one lookup every SDK implements (sdks/generator/targets/native_library.py states it): the explicit path, the
environment, the copy bundled with the package, the platform file name. The binding is parsed from sdks/c/include/ish.h:
the entry points the runtime description names, with their C signatures, and the two completion-mode callback typedefs.
"""

from __future__ import annotations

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
        "ish_ffi_callback_fail", "ish_ffi_callback_reject_async", "ish_ffi_callback_chunk", "ish_ffi_cancellation_token_create",
        "ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_is_cancelled_id", "ish_ffi_cancellation_token_live_count", "ish_ffi_cancellation_token_release", "ish_ffi_union_variant", "ish_ffi_envelope_normalize", "ish_ffi_error_details",
        "ish_ffi_client_open", "ish_ffi_client_close", "ish_ffi_client_is_closed", "ish_ffi_client_require_open")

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


def native_py(d: dict) -> str:
    entries = list(CORE) + [c["entry"] for c in d["entry_classes"]] + [d["connector"]["entry"]]
    typedefs, found = prototypes(entries)
    # NOTIFY must be defined before EVENT's users; the order is irrelevant to ctypes, keep the header's.
    rows = "".join(f'    "{name}": ({res}, [{", ".join(args)}]),\n' for name, (res, args) in found.items())
    abi = d["abi"]
    return f'''{BANNER}"""The native layer: library lookup and the ctypes binding of ish.h."""

{lib.comment("#")}
from __future__ import annotations

import ctypes as C
import json
import os
import platform
import sys
import threading
from typing import Any

from .errors import IshError, _host_error

ENV = "{lib.ENV}"
ABI_MAJOR, ABI_MINOR = {abi["major"]}, {abi["minor"]}
FILES = {lib.FILES!r}
ARCHITECTURES = {lib.ARCHITECTURES!r}
BUNDLED = {{
{"".join(f'    "{s}-{a}": "{lib.bundled_relative(s, a)}",' + chr(10) for s, a in lib.PLATFORMS)}}}
{chr(10).join(typedefs)}
PROTOTYPES = {{
{rows}}}


class _Process:
    """The one library of this process: the first load decides."""

    def __init__(self) -> None:
        self.library: Any = None
        self.path: str = ""
        self.lock = threading.RLock()


_PROCESS = _Process()


def native_library() -> Any:
    """The loaded library (`%%CLIENT%%.open` loads it)."""
    return _PROCESS.library


def _clean(text: str | None) -> str:
    return text.strip() if text is not None else ""


def _system() -> str:
    return "windows" if sys.platform == "win32" else "macos" if sys.platform == "darwin" else "linux"


def bundled_relative(system: str, machine: str) -> str | None:
    """The package-relative path of the bundled copy for an operating system key and a processor name, or None."""
    return BUNDLED.get(f"{{system}}-{{ARCHITECTURES.get(machine.lower(), '')}}")


def _must_be_file(path: str) -> str:
    if "\\0" in path:
        raise _host_error("nul_byte")
    if not os.path.isfile(path):
        raise _host_error("library_not_found", {{"path": path}})
    return path


def _bundled() -> str:
    relative = bundled_relative(_system(), platform.machine())
    path = os.path.join(os.path.dirname(__file__), *relative.split("/")) if relative else ""
    return path if path and os.path.isfile(path) else ""


def locate(explicit: str | None = None, configured: str | None = None) -> str:
    """The library to load: the explicit path, else `configured` (the value of ISH_NATIVE_LIBRARY), each an existing file; else the
    bundled copy; else the platform file name for the system loader."""
    given = _clean(explicit) or _clean(configured)
    return _must_be_file(given) if given else _bundled() or FILES[_system()]


def _same(first: str, second: str) -> bool:
    try:
        return first == second or os.path.samefile(first, second)
    except OSError:
        return False


def _already(explicit: str | None) -> Any:
    asked = _clean(explicit)
    if "\\0" in asked:
        raise _host_error("nul_byte")
    if asked and not _same(asked, _PROCESS.path):
        raise _host_error("library_already_loaded", {{"loaded": _PROCESS.path, "asked": asked}})
    return _PROCESS.library


def _check_abi(opened: Any, major: int = ABI_MAJOR, minor: int = ABI_MINOR) -> None:
    """Rust decides whether the library can serve this SDK's ABI: its answer is an envelope (the error is library_abi_mismatch)."""
    pointer = opened.ish_ffi_abi_check(major, minor)
    text = C.string_at(pointer).decode("utf-8", "replace") if pointer else None
    if pointer:
        opened.ish_ffi_free(pointer)
    _open_envelope(text, opened)


def _normalized(text: str | None, library: Any) -> Any:
    """Rust's normalised envelope of a raw native answer (NULL included), parsed: native_null only when normalize itself answers no
    text, envelope_malformed when its answer does not parse."""
    pointer = library.ish_ffi_envelope_normalize(None if text is None else text.encode())
    if not pointer:
        raise _host_error("native_null")
    try:
        answer = C.string_at(pointer).decode("utf-8", "replace")
    finally:
        library.ish_ffi_free(pointer)
    try:
        return json.loads(answer, parse_constant=_reject_non_finite)
    except (ValueError, IshError) as error:
        raise _host_error("envelope_malformed", cause=error) from error


def _open_envelope(text: str | None, library: Any, cause_of: Any = None) -> Any:
    """The data of a success envelope, or the typed error of a failure envelope (its cause: `cause_of(details)`); Rust's answer is raised as it is."""
    envelope = _normalized(text, library)
    if envelope["ok"]:
        return envelope.get("data")
    raise IshError._from_envelope(envelope, cause_of(envelope["details"]) if cause_of else None)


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

    (_ctypes.FreeLibrary if sys.platform == "win32" else _ctypes.dlclose)(opened._handle)


def _open(path: str) -> Any:
    try:
        opened = C.CDLL(path)
    except OSError as error:
        raise _host_error("library_load_failed", {{"path": path}}, error) from error
    try:
        _bind(opened)
        _check_abi(opened)
    except BaseException:
        _unload(opened)
        raise
    return opened


def load_native(explicit: str | None = None) -> Any:
    """Loads the native library once per process; a later explicit path naming another file fails."""
    with _PROCESS.lock:
        if _PROCESS.library is not None:
            return _already(explicit)
        path = locate(explicit, os.environ.get(ENV))
        _PROCESS.library, _PROCESS.path = _open(path), path
        return _PROCESS.library
'''

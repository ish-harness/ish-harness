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

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "targets"))
import native_library as lib  # noqa: E402

ROOT = Path(__file__).resolve().parents[3]
HEADER = ROOT / "sdks/c/include/ish.h"

# The entry points the runtime calls directly; every other entry point is reached by name through ish_ffi_spawn_completion.
CORE = ("ish_ffi_abi_version", "ish_ffi_call", "ish_ffi_free", "ish_ffi_spawn_completion", "ish_ffi_callback_complete",
        "ish_ffi_callback_fail", "ish_ffi_callback_reject_async", "ish_ffi_callback_chunk", "ish_ffi_cancellation_token_create",
        "ish_ffi_cancellation_token_cancel_id", "ish_ffi_cancellation_token_release")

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
import os
import sys
import threading
from typing import Any

from .errors import IshError

ENV = "{lib.ENV}"
ABI_MAJOR, ABI_MINOR = {abi["major"]}, {abi["minor"]}
FILE = {{"darwin": "{lib.FILES["macos"]}", "win32": "{lib.FILES["windows"]}"}}.get(sys.platform, "{lib.FILES["linux"]}")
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


def _refuse_load(message: str) -> None:
    raise IshError._from_envelope({{"error": message}})


def _clean(text: str | None) -> str:
    return (text or "").strip()


def _configured() -> str:
    path = _clean(os.environ.get(ENV))
    if path and not os.path.isfile(path):
        _refuse_load(f"{{ENV}}={{path}} is not a file")
    return path


def _bundled() -> str:
    path = os.path.join(os.path.dirname(__file__), "_native", FILE)
    return path if os.path.isfile(path) else FILE


def locate(explicit: str | None = None) -> str:
    """The library to load: the explicit path, ISH_NATIVE_LIBRARY, the bundled copy, the platform file name."""
    lookups = (lambda: _clean(explicit), _configured, _bundled)
    return next((path for lookup in lookups if (path := lookup())), FILE)


def _same(first: str, second: str) -> bool:
    try:
        return first == second or os.path.samefile(first, second)
    except OSError:
        return False


def _already(explicit: str | None) -> Any:
    asked = _clean(explicit)
    if asked and not _same(asked, _PROCESS.path):
        _refuse_load(f"libish_core is already loaded from {{_PROCESS.path}}; a process loads one library (asked for {{asked}})")
    return _PROCESS.library


def _check_abi(opened: Any) -> None:
    opened.ish_ffi_abi_version.restype = C.c_uint32
    version = opened.ish_ffi_abi_version()
    if version >> 16 != ABI_MAJOR or (version & 0xFFFF) < ABI_MINOR:
        _refuse_load(f"unsupported ISH ABI version 0x{{version:08X}}; this SDK needs major {{ABI_MAJOR}}, minor >= {{ABI_MINOR}}")


def _symbol(opened: Any, name: str) -> Any:
    try:
        return getattr(opened, name)
    except AttributeError:
        _refuse_load(f"missing ISH native symbol '{{name}}'")


def _bind(opened: Any) -> None:
    for name, (restype, argtypes) in PROTOTYPES.items():
        function = _symbol(opened, name)
        function.restype, function.argtypes = restype, argtypes


def _open(path: str) -> Any:
    try:
        opened = C.CDLL(path)
    except OSError as error:
        _refuse_load(f"{{error}}{lib.HINT}")
    _check_abi(opened)
    _bind(opened)
    return opened


def load_native(explicit: str | None = None) -> Any:
    """Loads the native library once per process; a later explicit path naming another file fails."""
    with _PROCESS.lock:
        if _PROCESS.library is not None:
            return _already(explicit)
        path = locate(explicit)
        _PROCESS.library, _PROCESS.path = _open(path), path
        return _PROCESS.library
'''

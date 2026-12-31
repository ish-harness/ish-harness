"""Native loader policy and its published descriptions, owned by ish-core.

Loaders execute the policy before the library can be called. This module only
adapts the shared schema to the generator's existing data interfaces.
"""
from __future__ import annotations

from copy import deepcopy
import json
from pathlib import Path

_POLICY = json.loads((Path(__file__).resolve().parents[3] / "crates/ish-core/schemas/native-library.json").read_text(encoding="utf-8"))
_CONSTANTS = _POLICY["constants"]

ENV = _CONSTANTS["ENV"]
TRIM = _CONSTANTS["TRIM"]
UNANSWERED_CODES = tuple(_CONSTANTS["UNANSWERED_CODES"])
PRELOAD_CODES = tuple(_CONSTANTS["PRELOAD_CODES"])
NOT_AN_ENVELOPE = _CONSTANTS["NOT_AN_ENVELOPE"]
FILES = _CONSTANTS["FILES"]
WINDOWS_SEARCH = _CONSTANTS["WINDOWS_SEARCH"]
ARCHITECTURES = _CONSTANTS["ARCHITECTURES"]
ARCHITECTURE_KEYS = tuple(_CONSTANTS["ARCHITECTURE_KEYS"])
BUNDLED_DIRECTORY = _CONSTANTS["BUNDLED_DIRECTORY"]
NON_ASCII_FOLDER = _CONSTANTS["NON_ASCII_FOLDER"]
PLATFORMS = [tuple(row) for row in _CONSTANTS["PLATFORMS"]]
SHIPPED = [tuple(row) for row in _CONSTANTS["SHIPPED"]]
EXTRACTION_FOLDER = _CONSTANTS["EXTRACTION_FOLDER"]
WINDOWS_SYSTEM_ACCOUNTS = tuple(_CONSTANTS["WINDOWS_SYSTEM_ACCOUNTS"])
WINDOWS_OWNER_RIGHTS = _CONSTANTS["WINDOWS_OWNER_RIGHTS"]
WINDOWS_ENCLOSING_ACCOUNTS = tuple(_CONSTANTS["WINDOWS_ENCLOSING_ACCOUNTS"])
WINDOWS_SWAP_RIGHTS = _CONSTANTS["WINDOWS_SWAP_RIGHTS"]
CACHE_ROOTS = _CONSTANTS["CACHE_ROOTS"]
EXTRACTION = tuple(_CONSTANTS["EXTRACTION"])
PACKAGE_ROOT = _CONSTANTS["PACKAGE_ROOT"]
GO_MODULE = _CONSTANTS["GO_MODULE"]
GO_OS = _CONSTANTS["GO_OS"]
GO_ARCH = _CONSTANTS["GO_ARCH"]
SDKS = tuple(_CONSTANTS["SDKS"])
LOADER_FILES = _CONSTANTS["LOADER_FILES"]
WINDOWS_SHARE_STARTS = tuple(_CONSTANTS["WINDOWS_SHARE_STARTS"])
WINDOWS_DRIVE_ROOTS = tuple(_CONSTANTS["WINDOWS_DRIVE_ROOTS"])
LOADER_CAPABILITIES = {sdk: tuple(caps) for sdk, caps in _CONSTANTS["LOADER_CAPABILITIES"].items()}
FAILURES = _CONSTANTS["FAILURES"]
CASES = [tuple(row) for row in _CONSTANTS["CASES"]]
BUNDLED_CASES = [tuple(row) for row in _CONSTANTS["BUNDLED_CASES"]]


def go_modules() -> list[dict]:
    return deepcopy(_POLICY["go_modules"])


def bundled_relative(system: str, machine: str) -> str | None:
    return _POLICY["bundled_paths"].get(system, {}).get(machine.lower())


def table() -> list[dict]:
    return deepcopy(_POLICY["table"])


def comment(prefix: str) -> str:
    return "\n".join(prefix + line for line in _POLICY["comment_lines"])


def describe() -> dict:
    return deepcopy(_POLICY["description"])


def markdown(sdk: str) -> str:
    return _POLICY["markdown"][sdk]

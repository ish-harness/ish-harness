"""Typed wrappers for the shared Rust cryptographic utilities."""

from __future__ import annotations

import json
from typing import Any

from . import _ish_core


def _invoke(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    response = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload)))
    if not response.get("ok"):
        raise ValueError(response.get("error", f"{operation} failed"))
    return response["data"]


def sha256(text: str) -> str:
    """Return the hexadecimal SHA-256 digest calculated by Rust."""
    return str(_invoke("crypto.sha256", {"text": text})["sha256"])


def crypto_info() -> dict[str, Any]:
    """Return the active Rust crypto backend and detected CPU features."""
    return _invoke("crypto.info", {})

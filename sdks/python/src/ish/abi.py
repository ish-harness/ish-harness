"""Typed access to the shared ABI schema catalog and payload validator."""

from __future__ import annotations

import json
from typing import Any

from . import _ish_core


def _invoke(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    response = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload)))
    if not response.get("ok"):
        raise ValueError(response.get("error", f"{operation} failed"))
    return response["data"]


def abi_invoke(operation: str, payload: Any | None = None) -> Any:
    """Invoke any Rust ABI operation and return its decoded data value.

    This is the generic operation entry point available on the other SDK
    clients. Prefer the typed helpers for normal application code.
    """
    if not isinstance(operation, str) or not operation.strip():
        raise ValueError("operation must be a non-empty string")
    request = {} if payload is None else payload
    response = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(request)))
    if not response.get("ok"):
        raise ValueError(response.get("error", f"{operation} failed"))
    return response["data"]


def abi_schema(operation: str | None = None) -> dict[str, Any]:
    """Return the full Rust ABI catalog or one operation's published schema."""
    payload = {} if operation is None else {"operation": operation}
    return _invoke("abi.schema", payload)


def abi_validate(operation: str, payload: Any) -> dict[str, Any]:
    """Validate an operation request against its Rust-published schema."""
    return _invoke("abi.validate", {"operation": operation, "payload": payload})

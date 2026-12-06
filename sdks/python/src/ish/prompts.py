"""Shared Rust-backed prompt assembly helpers."""

import json
from typing import Optional, Sequence

from ish import _ish_core


def assemble_system_prompt(
    base_instructions: Optional[str] = None,
    subagents: Optional[Sequence[tuple[str, str]]] = None,
    context_projections: Optional[Sequence[tuple[str, str]]] = None,
    context_block: Optional[str] = None,
) -> str:
    """Assemble instructions, subagent descriptions, and shared context in Rust."""
    request_data = {}
    if base_instructions is not None:
        request_data["base_instructions"] = base_instructions
    if subagents is not None:
        request_data["subagents"] = [
            {"name": name, "description": description}
            for name, description in subagents
        ]
    if context_projections is not None:
        request_data["context_projections"] = [
            {"key": key, "value": value}
            for key, value in context_projections
        ]
    if context_block is not None:
        request_data["context_block"] = context_block
    request = json.dumps(
        request_data,
        separators=(",", ":"),
        allow_nan=False,
    )
    response = json.loads(_ish_core.ish_invoke_json_py("prompt.assemble", request))
    if not response.get("ok"):
        raise ValueError(response.get("error", "Rust prompt assembly failed"))
    return response["data"]["prompt"]

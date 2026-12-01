"""Shared Rust-backed prompt assembly helpers."""

import json
from typing import Optional, Sequence

from ish import _ish_core


def assemble_system_prompt(
    base_instructions: str = "",
    subagents: Optional[Sequence[tuple[str, str]]] = None,
    context_projections: Optional[Sequence[tuple[str, str]]] = None,
    context_block: Optional[str] = None,
) -> str:
    """Assemble instructions, subagent descriptions, and shared context in Rust."""
    request = json.dumps(
        {
            "base_instructions": base_instructions,
            "subagents": [
                {"name": name, "description": description}
                for name, description in subagents or []
            ],
            "context_projections": [
                {"key": key, "value": value} for key, value in context_projections or []
            ],
            "context_block": context_block,
        },
        separators=(",", ":"),
        allow_nan=False,
    )
    response = json.loads(_ish_core.ish_invoke_json_py("prompt.assemble", request))
    if not response.get("ok"):
        raise ValueError(response.get("error", "Rust prompt assembly failed"))
    return response["data"]["prompt"]

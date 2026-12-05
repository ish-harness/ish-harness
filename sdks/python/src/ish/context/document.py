"""Python adapter for the Rust-backed progressive Blackboard tool."""

from __future__ import annotations

from typing import Any

from ish.context import Context


def create_document_tool(
    context: Context, key: str | None = None, agent_name: str | None = None
) -> Any:
    """Adapt Rust's generated Blackboard tool descriptor to a Python Tool."""
    return context.get_tools(
        agent_name=agent_name, blackboard_only=True, default_key=key
    )[0]


class ProgressiveContext(Context):
    """Context wrapper that asks Rust for only its Blackboard tool descriptor."""

    def get_tools(self, agent_name: str | None = None) -> list[Any]:
        return super().get_tools(agent_name=agent_name, blackboard_only=True)

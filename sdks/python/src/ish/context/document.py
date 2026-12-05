"""Python adapter for the Rust-backed progressive Blackboard tool."""

from __future__ import annotations

from ish.context import Context

class ProgressiveContext(Context):
    """Context wrapper that asks Rust for only its Blackboard tool descriptor."""

    def get_tools(self, agent_name: str | None = None) -> list[Any]:
        return super().get_tools(agent_name=agent_name, blackboard_only=True)

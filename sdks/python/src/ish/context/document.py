"""Thin Python facade for Rust-backed progressive document retrieval."""

from __future__ import annotations

import json
import time
from typing import Any

from ish.context import Context


class DocumentIndex:
    """Python facade whose parsing, indexing, and retrieval run in Rust."""

    def __init__(self, source: str):
        self._context: Context | None = Context(initial_data={"document": source})
        self._key = "document"

    def _require_open(self) -> Context:
        if self._context is None:
            raise RuntimeError("DocumentIndex is closed")
        return self._context

    def close(self) -> None:
        """Release the Rust-backed context owned by this index."""
        self._context = None

    def __enter__(self) -> DocumentIndex:
        self._require_open()
        return self

    def __exit__(self, exc_type: Any, exc: Any, traceback: Any) -> None:
        self.close()

    def inspect(self) -> str:
        return self._require_open().document_inspect(self._key)

    def search(self, query: str, limit: int = 6) -> str:
        return self._require_open().document_search(self._key, query, limit)

    def compare(self, queries: list[tuple[str, str]], limit_each: int = 1) -> str:
        return self._require_open().document_compare(self._key, queries, limit_each)

    def read(
        self,
        start_line: int = 1,
        end_line: int | None = None,
        path: str | None = None,
        full: bool = False,
    ) -> str:
        return self._require_open().document_read(
            self._key, start_line, end_line, path, full
        )

    def stats(self) -> dict[str, Any]:
        return json.loads(self._require_open().document_stats(self._key))


def create_document_tool(
    context: Context, key: str | None = None, agent_name: str = "agent"
) -> Any:
    """Create the Python adapter for the shared Rust progressive-blackboard tool."""

    from ish import Tool

    async def blackboard(action: str, **arguments: Any) -> str:
        tool_input = {"action": action, **arguments}
        payload = json.dumps(
            {"action": action, **arguments, **({"default_key": key} if key is not None else {})},
            ensure_ascii=False,
            allow_nan=False,
        )
        output = context._native.blackboard_action_json(payload, agent_name)
        events = getattr(context, "document_events", None)
        if events is not None:
            events.append(
                {
                    "time_unix_ns": time.time_ns(),
                    "tool": "blackboard",
                    "input": tool_input,
                    "output": output,
                }
            )
        return output

    tool = Tool(
        blackboard,
        name="blackboard",
        description=context._native.blackboard_tool_description(),
    )
    tool.parameters_schema = json.loads(context._native.blackboard_tool_schema_json())
    return tool


class ProgressiveContext(Context):
    """Context variant that mounts one progressive, modality-aware Blackboard tool."""

    def get_tools(self, agent_name: str = "agent") -> list[Any]:
        return [create_document_tool(self, agent_name=agent_name)]

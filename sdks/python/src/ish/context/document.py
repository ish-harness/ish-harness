"""Python adapters for Rust-backed document retrieval and Blackboard tools."""

from __future__ import annotations

from typing import Any

from ish.context import Context, _context_operation
from ish.primitives.base import Tool


class DocumentIndex:
    """A standalone Rust index for an immutable document source."""

    def __init__(self, source: str, format_hint: str | None = None):
        options = {"source": source}
        if format_hint is not None:
            options["format_hint"] = format_hint
        self._handle = _context_operation("document_index.create", options)["handle"]

    def inspect(self) -> str:
        return self._call("document_index.inspect")["output"]

    def search(self, query: str, limit: int | None = None) -> str:
        return self._call("document_index.search", query=query, limit=limit)["output"]

    def compare(
        self, queries: list[tuple[str, str]], limit_each: int | None = None
    ) -> str:
        return self._call(
            "document_index.compare",
            queries=[{"label": label, "query": query} for label, query in queries],
            limit_each=limit_each,
        )["output"]

    def read(
        self,
        start_line: int | None = None,
        end_line: int | None = None,
        path: str | None = None,
        full: bool | None = None,
    ) -> str:
        return self._call(
            "document_index.read",
            start_line=start_line,
            end_line=end_line,
            path=path,
            full=full,
        )["output"]

    def stats(self) -> dict[str, Any]:
        return self._call("document_index.stats")

    def close(self) -> None:
        self._call("handle.close")

    def __enter__(self) -> DocumentIndex:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass

    def _call(self, operation: str, **options: Any) -> dict[str, Any]:
        payload = {key: value for key, value in options.items() if value is not None}
        return _context_operation(operation, {"handle": self._handle, **payload})


class ProgressiveContext(Context):
    """Context wrapper that asks Rust for only its Blackboard tool descriptor."""

    def get_tools(
        self, agent_name: str | None = None, *, default_key: str | None = None
    ) -> list[Tool]:
        return super().get_tools(
            agent_name=agent_name, blackboard_only=True, default_key=default_key
        )

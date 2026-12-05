import json


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional, Union
from ish import _ish_core
from ish.primitives.base import Tool
from ish.primitives.types import ChatMessage


def _invoke_core(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    envelope = json.loads(
        _ish_core.ish_invoke_json_py(
            operation, json.dumps(payload, separators=(",", ":"), allow_nan=False)
        )
    )
    if not envelope.get("ok"):
        raise RuntimeError(envelope.get("error", f"{operation} failed"))
    return envelope["data"]


def _context_operation(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    """Call the Rust context operation and map its validation category."""
    try:
        envelope = json.loads(
            _ish_core.ish_invoke_json_py(
                operation,
                json.dumps(payload, separators=(",", ":"), allow_nan=False),
            )
        )
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", f"{operation} failed"))
        return envelope["data"]
    except RuntimeError as exc:
        # Preserve the Python API's validation exception category while keeping
        # the range check and its message owned by the shared Rust operation.
        if any(
            marker in str(exc)
            for marker in (
                "must be a non-negative integer",
                "Conflict on key",
                "expected revision",
            )
        ):
            raise ValueError(str(exc)) from exc
        raise


@dataclass
class ContextEntry:
    key: str
    value: Any
    author: str
    description: str
    timestamp: float
    revision: int


class ContextOffloader:
    """Offload oversized output using the shared Rust artifact routine."""

    @staticmethod
    def offload(
        output: str,
        max_bytes: Optional[int] = None,
        directory: Optional[str] = None,
        entity_name: Optional[str] = None,
        span_id: Optional[str] = None,
        preview_chars: Optional[int] = None,
    ) -> Optional[str]:
        payload = {"output": output}
        for key, value in (
            ("max_bytes", max_bytes),
            ("directory", directory),
            ("entity_name", entity_name),
            ("span_id", span_id),
            ("preview_chars", preview_chars),
        ):
            if value is not None:
                payload[key] = str(value) if key == "directory" else value
        return _invoke_core("context.offload_output", payload).get("offloaded")


class BlobTable:
    def __init__(
        self,
        storage_dir: Optional[Union[str, Path]] = None,
        cache_capacity_bytes: Optional[int] = None,
    ):
        self._native = _ish_core.NativeBlobTable(
            str(storage_dir) if storage_dir is not None else None,
            cache_capacity_bytes,
        )

    get_path = lambda self, h: Path(self._native.get_path(h))

    def store(
        self,
        data: Union[bytes, bytearray, str],
        mime_type: str = "application/octet-stream",
        filename: Optional[str] = None,
    ) -> str:
        raw = data.encode("utf-8") if isinstance(data, str) else bytes(data)
        return self._native.store(raw, mime_type, filename)

    get = lambda self, h: self._native.get(h)
    get_metadata = lambda self, h: (
        json.loads(raw) if (raw := self._native.metadata_json(h)) is not None else None
    )
    contains = lambda self, h: self._native.contains(h)
    clear = lambda self: (self._native.clear(), None)[-1]
    cached_bytes = property(lambda self: self._native.cached_bytes())
    cache_capacity_bytes = property(lambda self: self._native.cache_capacity_bytes())


class Context:
    def __init__(
        self,
        storage_dir=None,
        persistence=None,
        namespace=None,
    ):
        persistence_handle = None
        if persistence is not None:
            persistence_handle = getattr(
                getattr(persistence, "_native", persistence), "handle", None
            )
            if not persistence_handle:
                raise TypeError("persistence must expose a native persistence handle")
        context_options = {}
        if persistence_handle is not None:
            context_options["persistence_handle"] = persistence_handle
        if namespace is not None:
            context_options["namespace"] = namespace
        context_handle = _invoke_core("context.create", context_options)["handle"]
        self._native = _ish_core.NativeContextStore(
            persistence_handle, namespace, context_handle
        )
        self._handle = context_handle
        self.storage_dir = (
            Path(_ish_core.context_create_storage_dir_py(str(storage_dir)))
            if storage_dir
            else None
        )
    _entries = property(
        lambda self: {
            entry.key: entry
            for entry in [
                ContextEntry(**item)
                for item in _context_operation("context.list", {"handle": self._handle})[
                    "entries"
                ]
            ]
        }
    )

    def set(
        self,
        key: str,
        value: Any,
        author: Optional[str] = None,
        description: Optional[str] = None,
        expected_rev: Optional[int] = None,
    ) -> int:
        val_json = json.dumps(value, ensure_ascii=False, allow_nan=False)
        payload = {"handle": self._handle, "key": key, "value": json.loads(val_json)}
        if author is not None:
            payload["author"] = author
        if description is not None:
            payload["description"] = description
        if expected_rev is not None:
            payload["expected_rev"] = expected_rev
        return _context_operation("context.set", payload)["revision"]

    def get(self, key: str) -> Any:
        result = _context_operation("context.get", {"handle": self._handle, "key": key})
        return result["entry"]["value"] if result.get("entry") is not None else None

    def has(self, key: str) -> bool:
        return _context_operation(
            "context.has", {"handle": self._handle, "key": key}
        )["exists"]

    def delete(self, key: str) -> bool:
        return _context_operation(
            "context.delete", {"handle": self._handle, "key": key}
        )["deleted"]

    def delete_entry(self, key: str, expected_rev: Optional[int] = None) -> bool:
        return _context_operation(
            "context.delete",
            {"handle": self._handle, "key": key, "expected_rev": expected_rev},
        )["deleted"]

    def list_entries(self) -> list[dict[str, Any]]:
        return _context_operation("context.list", {"handle": self._handle})["entries"]
    def clear(self) -> None:
        _context_operation("context.clear", {"handle": self._handle})
    _storage_root = lambda self: str(self.storage_dir) if self.storage_dir else ""
    _chk_storage = lambda self, filename: Path(
        _ish_core.context_check_storage_path_py(
            str(self.storage_dir) if self.storage_dir else None, filename
        )
    )
    write_file = lambda self, filename, content: (
        self._chk_storage(filename),
        Path(_ish_core.context_write_file_py(self._storage_root(), filename, content)),
    )[-1]
    read_file = lambda self, filename: (
        self._chk_storage(filename),
        _ish_core.context_read_file_py(self._storage_root(), filename),
    )[-1]
    list_files = lambda self: _ish_core.list_skill_subdir_files_py(
        str(self.storage_dir) if self.storage_dir else None, "."
    )
    def get_system_prompt_block(self) -> str:
        prompt = _invoke_core(
            "context.prompt",
            {
                "handle": self._handle,
                "storage_dir": str(self.storage_dir) if self.storage_dir else None,
            },
        )["prompt"]
        return prompt

    def read_lines(
        self, key: str, start_line: Optional[int] = None, end_line: Optional[int] = None
    ) -> Optional[dict[str, Any]]:
        data = _context_operation(
            "context.read_lines",
            {"handle": self._handle, "key": key, "start_line": start_line, "end_line": end_line},
        )
        return data.get("slice")

    def read_bytes(
        self, key: str, offset: Optional[int] = None, limit: Optional[int] = None
    ) -> Optional[dict[str, Any]]:
        data = _context_operation(
            "context.read_bytes",
            {"handle": self._handle, "key": key, "offset": offset, "limit": limit},
        )
        return data.get("slice")

    def grep(
        self, key: str, pattern: str, context_lines: Optional[int] = None, max_matches: Optional[int] = None
    ) -> list[dict[str, Any]]:
        payload = {"handle": self._handle, "key": key, "pattern": pattern}
        if context_lines is not None:
            payload["context_lines"] = context_lines
        if max_matches is not None:
            payload["max_matches"] = max_matches
        return _context_operation("context.grep", payload)["matches"]

    def append(
        self,
        key: str,
        content: str,
        author: Optional[str] = None,
        expected_rev: Optional[int] = None,
    ) -> int:
        payload = {"handle": self._handle, "key": key, "content": content}
        if author is not None:
            payload["author"] = author
        if expected_rev is not None:
            payload["expected_rev"] = expected_rev
        return _context_operation("context.append", payload)["revision"]

    def replace_lines(
        self,
        key: str,
        start_line: int,
        end_line: int,
        replacement: str,
        author: Optional[str] = None,
        expected_rev: Optional[int] = None,
    ) -> int:
        payload = {"handle": self._handle, "key": key, "start_line": start_line,
                   "end_line": end_line, "replacement": replacement}
        if author is not None:
            payload["author"] = author
        if expected_rev is not None:
            payload["expected_rev"] = expected_rev
        return _context_operation("context.replace_lines", payload)["revision"]

    def read_formatted(
        self, key: str, start_line: Optional[int] = None, end_line: Optional[int] = None
    ) -> str:
        payload = {"handle": self._handle, "key": key}
        if start_line is not None:
            payload["start_line"] = start_line
        if end_line is not None:
            payload["end_line"] = end_line
        return _context_operation("context.read_formatted", payload)["output"]

    def search_formatted(
        self, key: str, query: str, use_regex: Optional[bool] = None, max_matches: Optional[int] = None
    ) -> str:
        payload = {"handle": self._handle, "key": key, "query": query}
        if use_regex is not None:
            payload["use_regex"] = use_regex
        if max_matches is not None:
            payload["max_matches"] = max_matches
        return _context_operation("context.search_formatted", payload)["output"]

    def document_inspect(self, key: str) -> str:
        return _context_operation(
            "context.document.inspect", {"handle": self._handle, "key": key}
        )["output"]

    def document_search(self, key: str, query: str, limit: Optional[int] = None) -> str:
        payload = {"handle": self._handle, "key": key, "query": query}
        if limit is not None:
            payload["limit"] = limit
        return _context_operation("context.document.search", payload)["output"]

    def document_compare(
        self, key: str, queries: list[tuple[str, str]], limit_each: Optional[int] = None
    ) -> str:
        payload = {
            "handle": self._handle,
            "key": key,
            "queries": [{"label": label, "query": query} for label, query in queries],
        }
        if limit_each is not None:
            payload["limit_each"] = limit_each
        return _context_operation("context.document.compare", payload)["output"]

    def document_read(
        self,
        key: str,
        start_line: Optional[int] = None,
        end_line: Optional[int] = None,
        path: Optional[str] = None,
        full: Optional[bool] = None,
    ) -> str:
        payload = {"handle": self._handle, "key": key}
        for field, value in (("start_line", start_line), ("end_line", end_line), ("path", path), ("full", full)):
            if value is not None:
                payload[field] = value
        return _context_operation("context.document.read", payload)["output"]

    def document_stats(self, key: str) -> str:
        result = _context_operation(
            "context.document.stats", {"handle": self._handle, "key": key}
        )
        return json.dumps(result, ensure_ascii=False, separators=(",", ":"))

    def list_formatted(self) -> str:
        return _context_operation("context.list_formatted", {"handle": self._handle})["output"]

    def section(
        self,
        key: str,
        heading: Optional[str] = None,
        max_depth: Optional[int] = None,
        index: Optional[int] = None,
    ) -> str:
        return _context_operation(
            "context.section",
            {
                "handle": self._handle,
                "key": key,
                "heading": heading,
                "max_depth": max_depth,
                "index": index,
            },
        )["output"]

    def project(self, key: str, path: str) -> str:
        return _context_operation(
            "context.project", {"handle": self._handle, "key": key, "path": path}
        )["output"]

    def patch(
        self,
        key: str,
        path: str,
        content: Union[str, Any],
        author: Optional[str] = None,
        expected_rev: Optional[int] = None,
    ) -> int:
        payload = {"handle": self._handle, "key": key, "path": path, "content": content}
        if author is not None:
            payload["author"] = author
        if expected_rev is not None:
            payload["expected_rev"] = expected_rev
        return _context_operation("context.patch", payload)["revision"]

    def get_tools(
        self,
        agent_name: Optional[str] = None,
        *,
        blackboard_only: Optional[bool] = None,
        default_key: Optional[str] = None,
    ) -> list[Tool]:
        payload = {"handle": self._handle}
        if agent_name is not None:
            payload["agent_name"] = agent_name
        if blackboard_only is not None:
            payload["blackboard_only"] = blackboard_only
        if default_key is not None:
            payload["default_key"] = default_key
        if self.storage_dir:
            payload["storage_dir"] = str(self.storage_dir)
        descriptors = _invoke_core(
            "context.agent_tools",
            payload,
        )["tools"]
        tools = []
        for descriptor in descriptors:
            async def execute(arguments=None, _descriptor=descriptor, **kwargs):
                payload = dict(_descriptor.get("base_payload", {}))
                payload.update(arguments or {})
                payload.update(kwargs)
                result = _invoke_core(_descriptor["operation"], payload)
                output = result.get(
                    _descriptor.get("result_text_field", "output"), result
                )
                return output if isinstance(output, str) else json.dumps(output, ensure_ascii=False)

            context_tool = Tool(
                execute,
                name=descriptor["name"],
                description=descriptor["description"],
                read_only=descriptor.get("read_only", True),
                mutates=descriptor.get("mutates", False),
                parallel_safe=descriptor.get("parallel_safe"),
            )
            context_tool.parameters_schema = descriptor["parameters"]
            tools.append(context_tool)
        return tools

ContextStore = Context


class SharedScratchpad:
    def __init__(self, node_id: Optional[str] = None):
        payload = {"node_id": node_id} if node_id is not None else {}
        result = _invoke_core("scratchpad.create", payload)
        self.node_id = result["node_id"]
        self._handle = result["handle"]
        self._closed = False

    def set(self, key: str, value: Any, timestamp: Optional[float] = None) -> None:
        payload: dict[str, Any] = {"handle": self._handle, "key": key, "value": value}
        if timestamp is not None:
            payload["timestamp"] = timestamp
        _invoke_core("scratchpad.set", payload)

    def get(self, key: str) -> Any:
        result = _invoke_core(
            "scratchpad.get", {"handle": self._handle, "key": key}
        )
        return result.get("value")

    def export(self) -> dict[str, dict[str, Any]]:
        """Return values with their Rust LWW timestamps and node identifiers."""
        return _invoke_core("scratchpad.export", {"handle": self._handle})

    def merge(self, state: dict[str, Any]) -> int:
        return int(
            _invoke_core(
                "scratchpad.merge",
                {"handle": self._handle, "node_id": self.node_id, "entries": state},
            )["merged"]
        )

    def close(self) -> None:
        if self._closed:
            return
        _invoke_core("handle.close", {"handle": self._handle})
        self._closed = True

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass


class BM25Index:
    def __init__(self, k1: Optional[float] = None, b: Optional[float] = None):
        self.k1 = k1
        self.b = b
        self._closed = False
        options = {}
        if k1 is not None:
            options["k1"] = k1
        if b is not None:
            options["b"] = b
        self._handle = _invoke_core("bm25.create", options)["handle"]

    @staticmethod
    def tokenize(text: str) -> list[str]:
        return _invoke_core("bm25.tokenize", {"text": text})["tokens"]

    @property
    def num_docs(self) -> int:
        return _invoke_core("bm25.num_docs", {"handle": self._handle})["num_docs"]

    def add_document(self, text: str, metadata: Any = None) -> int:
        index = _invoke_core("bm25.add", {
            "handle": self._handle, "text": text, "metadata": metadata
        })[
            "doc_id"
        ]
        return index

    def search(self, query: str, top_k: Optional[int] = None) -> list[tuple[int, float, Any]]:
        payload = {"handle": self._handle, "query": query}
        if top_k is not None:
            payload["top_k"] = top_k
        hits = _invoke_core("bm25.search", payload)["results"]
        return [(hit["doc_id"], hit["score"], hit.get("metadata")) for hit in hits]

    def close(self) -> None:
        if self._closed:
            return
        _invoke_core("handle.close", {"handle": self._handle})
        self._closed = True


class ContextCompactor:
    @staticmethod
    def compact(
        messages,
        *,
        max_messages: Optional[int] = None,
        keep_first: Optional[int] = None,
        keep_last: Optional[int] = None,
    ):
        payload = {"messages": [m.model_dump() for m in messages]}
        for key, value in (("max_messages", max_messages), ("keep_first", keep_first), ("keep_last", keep_last)):
            if value is not None:
                payload[key] = value
        return [
            ChatMessage(**item)
            for item in _invoke_core("context.compact_messages", payload)
        ]


mark_prompt_cacheable = lambda content: json.loads(
    _ish_core.mark_prompt_cacheable_py(content)
)

from .document import ProgressiveContext, create_document_tool

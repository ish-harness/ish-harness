import json, os, shutil, time


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Optional, Union
from ish import _ish_core
from ish.primitives.interceptors import BaseInterceptor
from ish.primitives.base import Tool
from ish.primitives.types import ChatMessage, LifecycleContext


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
    """Dispatch context behavior to Rust, mapping Rust range errors to ValueError."""
    try:
        return _invoke_core(operation, payload)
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
    author: str = "system"
    description: str = ""
    timestamp: float = field(default_factory=time.time)
    revision: int = 1
    to_dict = lambda self: {
            "key": self.key,
            "author": self.author,
            "description": self.description,
            "preview": str(self.value),
            "timestamp": self.timestamp,
            "revision": self.revision,
        }


class ObjectTable:
    __init__ = lambda self: (setattr(self, "_registry", {}), None)[-1]
    store = lambda self, obj, ref_id=None: (
        (
            cid := (
                (ref_id[5:] if ref_id.startswith("$REF:") else ref_id)
                if ref_id
                else _ish_core.generate_id_py("", 32)
            )
        ),
        self._registry.__setitem__(cid, obj),
        f"$REF:{cid}",
    )[-1]
    get = lambda self, ref, default=None: self._registry.get(
        ref[5:] if ref.startswith("$REF:") else ref, default
    )
    contains = lambda self, ref: (
        (ref[5:] if ref.startswith("$REF:") else ref) in self._registry
    )
    def delete(self, ref):
        cid = ref[5:] if ref.startswith("$REF:") else ref
        if cid not in self._registry:
            return False
        del self._registry[cid]
        return True
    clear = lambda self: (self._registry.clear(), None)[-1]
    __len__ = lambda self: len(self._registry)
    __getitem__ = lambda self, k: (
        ((v := self.get(k)) is None and (not self.contains(k)))
        and (_ for _ in ()).throw(KeyError(k)),
        v,
    )[-1]
    __setitem__ = lambda self, k, v: (self.store(v, ref_id=k), None)[-1]


# Explicit name for the host-object store. ObjectTable remains as the
# compatibility name because arbitrary Python values cannot be serialized into
# the Rust-owned byte table.
HostObjectTable = ObjectTable


class ContextOffloader:
    """Offload oversized output using the shared Rust artifact routine."""

    @staticmethod
    def offload(
        output: str,
        max_bytes: int = 10_240,
        directory: str = ".offload",
        entity_name: str = "tool",
        span_id: str = "span",
        preview_chars: int = 500,
    ) -> Optional[str]:
        return _invoke_core(
            "context.offload_output",
            {
                "output": output,
                "max_bytes": max_bytes,
                "directory": str(directory),
                "entity_name": entity_name,
                "span_id": span_id,
                "preview_chars": preview_chars,
            },
        ).get("offloaded")


class BlobTable:
    def __init__(
        self,
        storage_dir: Optional[Union[str, Path]] = None,
        cache_dir: Optional[Union[str, Path]] = None,
        cache_capacity_bytes: Optional[int] = None,
    ):
        directory = storage_dir or cache_dir
        self.storage_dir = (
            Path(directory).resolve() if directory else Path.home() / ".ish" / "blobs"
        )
        self.storage_dir.mkdir(parents=True, exist_ok=True)
        self._native = _ish_core.NativeBlobTable(
            str(self.storage_dir), cache_capacity_bytes
        )

    is_blob_handle = staticmethod(
        lambda h: isinstance(h, str) and h.startswith("$BLOB:")
    )
    resolve = lambda self, h: self.get(h)
    get_path = lambda self, h: Path(self._native.get_path(h))

    def store(
        self,
        data: Union[bytes, bytearray, str, Path],
        mime_type: str = "application/octet-stream",
        filename: Optional[str] = None,
    ) -> str:
        if isinstance(data, (Path, str)) and os.path.exists(str(data)):
            p = Path(data)
            raw, filename = (p.read_bytes(), filename or p.name)
        else:
            (raw := data.encode("utf-8")) if isinstance(data, str) else (
                raw := bytes(data)
            ) if isinstance(data, (bytes, bytearray)) else (_ for _ in ()).throw(
                TypeError(f"Unsupported blob type: {type(data)}")
            )
        return self._native.store(raw, mime_type, filename)

    get = lambda self, h: (
        (b := self._native.get(h)) is None
        and (_ for _ in ()).throw(KeyError(f"Blob {h} not found")),
        b,
    )[-1]
    get_metadata = lambda self, h: (
        (c := (h.split(":", 1)[1] if ":" in h else h)),
        (raw := self._native.metadata_json(h)) is None
        and (_ for _ in ()).throw(KeyError(f"Blob '{c}' not found.")),
        {**json.loads(raw), "path": str(self.get_path(h))},
    )[-1]
    contains = lambda self, h: self._native.contains(h)
    clear = lambda self: (self._native.clear(), None)[-1]
    cached_bytes = property(lambda self: self._native.cached_bytes())
    cache_capacity_bytes = property(lambda self: self._native.cache_capacity_bytes())


BlobStore, default_blob_store = (BlobTable, BlobTable())


class Context:
    def __init__(
        self,
        initial_data=None,
        storage_dir=None,
        auto_clean=False,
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
        context_handle = _invoke_core(
            "context.create",
            {"persistence_handle": persistence_handle, "namespace": namespace},
        )["handle"]
        self._native = _ish_core.NativeContextStore(
            persistence_handle, namespace, context_handle
        )
        self._handle = context_handle
        self._host_entries = {}
        self.storage_dir = (
            Path(_ish_core.context_create_storage_dir_py(str(storage_dir)))
            if storage_dir
            else None
        )
        self.auto_clean = auto_clean
        self.object_table = ObjectTable()
        self.blob_table = BlobTable()
        for key, value in (initial_data or {}).items():
            self.set(key, value, author="system")
    _entries = property(
        lambda self: {
            entry.key: entry
            for entry in [
                ContextEntry(**item)
                for item in _context_operation("context.list", {"handle": self._handle})[
                    "entries"
                ]
            ]
            + list(self._host_entries.values())
        }
    )

    def set(
        self,
        key: str,
        value: Any,
        author: str = "system",
        description: str = "",
        expected_rev: Optional[int] = None,
    ) -> int:
        self._host_entries.pop(key, None)
        try:
            val_json = json.dumps(value, ensure_ascii=False, allow_nan=False)
        except (TypeError, ValueError):
            _context_operation("context.delete", {"handle": self._handle, "key": key})
            self._host_entries[key] = ContextEntry(
                key=key, value=value, author=author, description=description
            )
            return 1
        return _context_operation(
            "context.set",
            {
                "handle": self._handle,
                "key": key,
                "value": json.loads(val_json),
                "author": author,
                "description": description,
                "expected_rev": expected_rev,
            },
        )["revision"]

    def set_host_value(
        self, key: str, value: Any, author: str = "system", description: str = ""
    ) -> int:
        """Store an arbitrary process-local value without JSON serialization."""
        _context_operation("context.delete", {"handle": self._handle, "key": key})
        self._host_entries[key] = ContextEntry(
            key=key, value=value, author=author, description=description
        )
        return 1

    def get_host_value(self, key: str, default: Any = None) -> Any:
        """Return a process-local value, or a portable JSON value for the key."""
        return self.get(key, default)

    def get(self, key: str, default: Any = None) -> Any:
        entry = self._host_entries.get(key)
        if entry is not None:
            return entry.value
        result = _context_operation("context.get", {"handle": self._handle, "key": key})
        return result["entry"]["value"] if result.get("entry") is not None else default

    def has(self, key: str) -> bool:
        return key in self._host_entries or _context_operation(
            "context.has", {"handle": self._handle, "key": key}
        )["exists"]

    def delete(self, key: str) -> bool:
        if key in self._host_entries:
            self._host_entries.pop(key)
            return True
        return _context_operation(
            "context.delete", {"handle": self._handle, "key": key}
        )["deleted"]

    def delete_entry(self, key: str, expected_rev: Optional[int] = None) -> bool:
        if key in self._host_entries:
            self._host_entries.pop(key, None)
            return True
        try:
            return _context_operation(
                "context.delete",
                {"handle": self._handle, "key": key, "expected_rev": expected_rev},
            )["deleted"]
        except Exception:
            if expected_rev is not None:
                raise
            return False

    list_entries = lambda self: (
        (native := _context_operation("context.list", {"handle": self._handle})["entries"]),
        (host := list(self._host_entries.values())),
        (formatted := _invoke_core("context.format_host_entries", {
            "prompt": "", "entries": [{"key": e.key, "text": str(e.value)} for e in host]
        })["entries"]),
        (previews := {entry["key"]: entry["preview"] for entry in formatted}),
        native + [dict(entry.to_dict(), preview=previews[entry.key]) for entry in host],
    )[-1]
    clear = lambda self: (
        self._host_entries.clear(),
        _context_operation("context.clear", {"handle": self._handle}),
        None,
    )[-1]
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
        if self._host_entries:
            prompt = _invoke_core(
                "context.format_host_entries",
                {
                    "prompt": prompt,
                    "entries": [
                        {"key": entry.key, "text": str(entry.value)}
                        for entry in self._host_entries.values()
                    ],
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
        self, key: str, pattern: str, context_lines: int = 2, max_matches: int = 20
    ) -> list[dict[str, Any]]:
        return _context_operation(
            "context.grep",
            {
                "handle": self._handle,
                "key": key,
                "pattern": pattern,
                "context_lines": context_lines,
                "max_matches": max_matches,
            },
        )["matches"]

    def append(
        self,
        key: str,
        content: str,
        author: str = "system",
        expected_rev: Optional[int] = None,
    ) -> int:
        return _context_operation(
            "context.append",
            {"handle": self._handle, "key": key, "content": content, "author": author, "expected_rev": expected_rev},
        )["revision"]

    def replace_lines(
        self,
        key: str,
        start_line: int,
        end_line: int,
        replacement: str,
        author: str = "system",
        expected_rev: Optional[int] = None,
    ) -> int:
        return _context_operation(
            "context.replace_lines",
            {"handle": self._handle, "key": key, "start_line": start_line, "end_line": end_line,
             "replacement": replacement, "author": author, "expected_rev": expected_rev},
        )["revision"]

    def read_formatted(
        self, key: str, start_line: int = 1, end_line: Optional[int] = None
    ) -> str:
        return _context_operation(
            "context.read_formatted",
            {"handle": self._handle, "key": key, "start_line": start_line, "end_line": end_line},
        )["output"]

    def search_formatted(
        self, key: str, query: str, use_regex: bool = False, max_matches: int = 10
    ) -> str:
        return _context_operation(
            "context.search_formatted",
            {
                "handle": self._handle,
                "key": key,
                "query": query,
                "use_regex": use_regex,
                "max_matches": max_matches,
            },
        )["output"]

    def document_inspect(self, key: str) -> str:
        return _context_operation(
            "context.document.inspect", {"handle": self._handle, "key": key}
        )["output"]

    def document_search(self, key: str, query: str, limit: int = 6) -> str:
        return _context_operation(
            "context.document.search",
            {"handle": self._handle, "key": key, "query": query, "limit": limit},
        )["output"]

    def document_compare(
        self, key: str, queries: list[tuple[str, str]], limit_each: int = 1
    ) -> str:
        return _context_operation(
            "context.document.compare",
            {
                "handle": self._handle,
                "key": key,
                "queries": [{"label": label, "query": query} for label, query in queries],
                "limit_each": limit_each,
            },
        )["output"]

    def document_read(
        self,
        key: str,
        start_line: int = 1,
        end_line: Optional[int] = None,
        path: Optional[str] = None,
        full: bool = False,
    ) -> str:
        return _context_operation(
            "context.document.read",
            {
                "handle": self._handle,
                "key": key,
                "start_line": start_line,
                "end_line": end_line,
                "path": path,
                "full": full,
            },
        )["output"]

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
        author: str = "system",
        expected_rev: Optional[int] = None,
    ) -> int:
        return _context_operation(
            "context.patch",
            {"handle": self._handle, "key": key, "path": path, "content": content,
             "author": author, "expected_rev": expected_rev},
        )["revision"]

    def get_tools(self, agent_name: str = "agent") -> list[Tool]:
        descriptors = _invoke_core(
            "context.agent_tools",
            {
                "handle": self._handle,
                "agent_name": agent_name,
                "storage_dir": str(self.storage_dir) if self.storage_dir else None,
            },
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

    async def cleanup(self) -> None:
        (
            self.auto_clean and self.storage_dir and self.storage_dir.exists()
        ) and shutil.rmtree(self.storage_dir, ignore_errors=True)


ContextStore = Context


class SharedScratchpad:
    def __init__(self, node_id: str = "default"):
        result = _invoke_core("scratchpad.create", {"node_id": node_id})
        self.node_id = result["node_id"]
        self._handle = result["handle"]
        self._closed = False

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("LwwScratchpad is closed")

    def set(self, key: str, value: Any, timestamp: Optional[float] = None) -> None:
        self._ensure_open()
        payload: dict[str, Any] = {"handle": self._handle, "key": key, "value": value}
        if timestamp is not None:
            payload["timestamp"] = timestamp
        _invoke_core("scratchpad.set", payload)

    def get(self, key: str, default: Any = None) -> Any:
        self._ensure_open()
        result = _invoke_core(
            "scratchpad.get", {"handle": self._handle, "key": key}
        )
        return result.get("value") if result.get("exists") else default

    def export(self) -> dict[str, dict[str, Any]]:
        """Return values with their Rust LWW timestamps and node identifiers."""
        self._ensure_open()
        return _invoke_core("scratchpad.export", {"handle": self._handle})

    def export_state(self) -> dict[str, tuple[Any, float]]:
        """Return the legacy value/timestamp pairs used by older Python callers."""
        return {
            key: (entry["value"], entry["timestamp"])
            for key, entry in self.export().items()
        }

    def merge(self, state: dict[str, Any]) -> int:
        """Merge portable Rust LWW entries and legacy Python value/timestamp pairs."""
        self._ensure_open()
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
        self._ensure_open()
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass


LWWRegister = dict


class BM25Index:
    def __init__(self, k1: float = 1.5, b: float = 0.75):
        self.k1 = k1
        self.b = b
        self._closed = False
        self._handle = _invoke_core("bm25.create", {"k1": k1, "b": b})["handle"]

    @staticmethod
    def tokenize(text: str) -> list[str]:
        return _invoke_core("bm25.tokenize", {"text": text})["tokens"]

    @property
    def num_docs(self) -> int:
        self._ensure_open()
        return _invoke_core("bm25.num_docs", {"handle": self._handle})["num_docs"]

    def add_document(self, text: str, metadata: Any = None) -> int:
        self._ensure_open()
        index = _invoke_core("bm25.add", {
            "handle": self._handle, "text": text, "metadata": metadata
        })[
            "doc_id"
        ]
        return index

    def search(self, query: str, top_k: int = 5) -> list[tuple[int, float, Any]]:
        self._ensure_open()
        hits = _invoke_core(
            "bm25.search",
            {"handle": self._handle, "query": query, "top_k": top_k},
        )["results"]
        return [(hit["doc_id"], hit["score"], hit.get("metadata")) for hit in hits]

    def close(self) -> None:
        if self._closed:
            return
        _invoke_core("handle.close", {"handle": self._handle})
        self._closed = True

    def _ensure_open(self) -> None:
        if self._closed:
            raise RuntimeError("BM25Index is closed")


class ContextOffloadInterceptor(BaseInterceptor):
    __init__ = lambda self, max_bytes=10240, offload_dir=".offload", preview_chars=500: (
        (
            (
                setattr(self, "max_bytes", max_bytes),
                setattr(self, "offload_dir", offload_dir),
                setattr(self, "preview_chars", preview_chars),
            ),
            None,
        )[-1]
    )

    async def after_tool(self, context: LifecycleContext) -> None:
        (
            context.output is not None
            and (
                res := _ish_core.offload_large_output_py(
                    str(context.output),
                    self.max_bytes,
                    self.offload_dir,
                    context.entity_name,
                    context.span_id,
                    self.preview_chars,
                )
            )
        ) and setattr(context, "output", res)


def context_offload_policy(value: Any) -> Any:
    """Adapt Python's interceptor object; Rust normalizes booleans and limits."""
    if isinstance(value, ContextOffloadInterceptor):
        return {
            "max_bytes": value.max_bytes,
            "offload_dir": value.offload_dir,
            "preview_chars": value.preview_chars,
        }
    return value


class ContextCompactor:
    compact = staticmethod(
        lambda messages, max_messages=40, keep_first=2, keep_last=20: (
            (
                payload := json.dumps(
                    [m.model_dump() for m in messages],
                    ensure_ascii=False,
                    allow_nan=False,
                )
            ),
            [
                ChatMessage(**m)
                for m in json.loads(
                    _ish_core.compact_context_messages_py(
                        payload, max_messages, keep_first, keep_last
                    )
                )
            ],
        )[-1]
    )


mark_prompt_cacheable = lambda content: json.loads(
    _ish_core.mark_prompt_cacheable_py(content)
)

from .document import DocumentIndex, ProgressiveContext, create_document_tool

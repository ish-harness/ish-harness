"""Rust-backed scoped memory with optional persistence across process restarts."""

import json
from typing import Any

from ish import _ish_core
from ish.primitives.base import Tool


def _invoke(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    envelope = json.loads(
        _ish_core.ish_invoke_json_py(
            operation, json.dumps(payload, separators=(",", ":"), allow_nan=False)
        )
    )
    if not envelope.get("ok"):
        raise RuntimeError(envelope.get("error", f"{operation} failed"))
    return envelope["data"]


class ScopedMemoryEntry:
    def __init__(self, key, value, scope="agent"):
        self.key = key
        self.value = value
        self.scope = scope
        self.content = str(value)

    def __getitem__(self, item):
        return getattr(self, item)


class MemoryStore:
    """Searchable memory; in-memory by default, durable with persistence + namespace."""

    def __init__(self, initial_entries=None, persistence=None, scope=None, namespace=None):
        payload: dict[str, Any] = {}
        if scope is not None:
            payload["default_scope"] = scope
        if persistence is not None:
            native_logger = getattr(persistence, "_native", None)
            persistence_handle = getattr(native_logger, "handle", None)
            if persistence_handle is None:
                persistence_handle = getattr(persistence, "handle", None)
            if not isinstance(persistence_handle, str) or not persistence_handle:
                raise TypeError("persistence must be an ISh SQLiteLogger or PersistenceStore")
            payload.update(persistence_handle=persistence_handle, namespace=namespace)
        self._handle = _invoke("memory.create", payload)["handle"]
        self._closed = False
        # Keep the Python convenience attribute aligned with the Rust handle.
        # An explicitly empty scope is valid and must not be replaced.
        self.default_scope = "agent" if scope is None else scope
        for entry in initial_entries or []:
            self.store(
                key=getattr(entry, "key", "key"),
                content=str(getattr(entry, "value", entry)),
                scope=getattr(entry, "scope", self.default_scope),
            )

    def store(self, key, content="", scope=None, value=None):
        self._ensure_open()
        selected_content = str(value if value is not None else content)
        payload = {
            "handle": self._handle,
            "key": key,
            "content": selected_content,
        }
        if scope is not None:
            payload["scope"] = scope
        _invoke(
            "memory.store",
            payload,
        )

    async def store_async(self, key, value, scope=None):
        self.store(key=key, content=str(value), scope=scope)

    def get(self, key, scope=None):
        self._ensure_open()
        return _invoke(
            "memory.get", {"handle": self._handle, "key": key, "scope": scope}
        ).get("value")

    async def get_async(self, key, scope=None):
        return self.get(key, scope=scope)

    def search(self, query, scope=None):
        self._ensure_open()
        results = _invoke(
            "memory.search", {"handle": self._handle, "query": query, "scope": scope}
        )["results"]
        return [ScopedMemoryEntry(row["key"], row["content"], row["scope"]) for row in results]

    async def search_async(self, query, scope=None):
        return [
            {"scope": item.scope, "key": item.key, "content": item.content, "value": item.value}
            for item in self.search(query, scope)
        ]

    def get_tools(self) -> list[Any]:
        self._ensure_open()
        descriptors = _invoke(
            "memory.agent_tools", {"handle": self._handle}
        )["tools"]
        result = []
        for descriptor in descriptors:
            operation = descriptor["operation"]
            base_payload = descriptor.get("base_payload", {})
            result_text_field = descriptor.get("result_text_field")
            parameters = descriptor["parameters"]

            async def invoke_memory_tool(
                _operation=operation,
                _base_payload=base_payload,
                _result_text_field=result_text_field,
                **arguments,
            ):
                self._ensure_open()
                payload = {**_base_payload, **arguments}
                validation = _invoke(
                    "abi.validate", {"operation": _operation, "payload": payload}
                )
                if not validation["valid"]:
                    raise TypeError("; ".join(validation["errors"]))
                response = _invoke(_operation, payload)
                if _result_text_field:
                    return str(response.get(_result_text_field, ""))
                return json.dumps(
                    response, ensure_ascii=False, separators=(",", ":")
                )

            item = Tool(
                invoke_memory_tool,
                name=descriptor["name"],
                description=descriptor["description"],
                read_only=descriptor.get("read_only"),
                mutates=descriptor.get("mutates"),
                parallel_safe=descriptor.get("parallel_safe"),
            )
            item.parameters_schema = parameters
            result.append(item)
        return result

    def recall_formatted(self, query, scope=None):
        self._ensure_open()
        return _invoke(
            "memory.recall", {"handle": self._handle, "query": query, "scope": scope}
        )["text"]

    def get_system_prompt_block(self):
        self._ensure_open()
        return _invoke("memory.prompt", {"handle": self._handle})["prompt_block"]

    def clear(self):
        self._ensure_open()
        _invoke("memory.clear", {"handle": self._handle})

    def close(self):
        if not self._closed:
            _invoke("handle.close", {"handle": self._handle})
            self._closed = True

    def _ensure_open(self):
        if self._closed:
            raise RuntimeError("MemoryStore is closed")


class AgentsMdMemory:
    def __init__(self, path=None, file_path=None):
        self._native = _ish_core.NativeAgentsMdMemory(path, file_path)
        self.path = self._native.path

    def load(self):
        return self._native.load()

    def get_system_prompt_block(self):
        return self.load()

    def get_instructions(self):
        return self.load()

    def append(self, text):
        self._native.append(text)

    def append_pitfall(self, pitfall, context=""):
        self._native.append_pitfall(pitfall, context)

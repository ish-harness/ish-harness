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

    def __init__(self, persistence=None, scope=None, namespace=None):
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

    def store(self, key, content, scope=None):
        payload = {
            "handle": self._handle,
            "key": key,
            "content": content,
        }
        if scope is not None:
            payload["scope"] = scope
        _invoke(
            "memory.store",
            payload,
        )

    def get(self, key, scope=None):
        return _invoke(
            "memory.get", {"handle": self._handle, "key": key, "scope": scope}
        ).get("value")

    def search(self, query, scope=None):
        results = _invoke(
            "memory.search", {"handle": self._handle, "query": query, "scope": scope}
        )["results"]
        return [ScopedMemoryEntry(row["key"], row["content"], row["scope"]) for row in results]

    def get_tools(self) -> list[Any]:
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
                payload = {**_base_payload, **arguments}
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
        return _invoke(
            "memory.recall", {"handle": self._handle, "query": query, "scope": scope}
        )["text"]

    def get_system_prompt_block(self):
        return _invoke("memory.prompt", {"handle": self._handle})["prompt_block"]

    def clear(self):
        _invoke("memory.clear", {"handle": self._handle})

    def close(self):
        if not self._closed:
            _invoke("handle.close", {"handle": self._handle})
            self._closed = True



class AgentsMdMemory:
    def __init__(self, path=None):
        self._native = _ish_core.NativeAgentsMdMemory(path)
        self.path = self._native.path

    def load(self):
        return self._native.load()

    def append(self, text):
        self._native.append(text)

    def append_pitfall(self, pitfall, context=""):
        self._native.append_pitfall(pitfall, context)

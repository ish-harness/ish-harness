import json


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


async def _c(_v=None):
    return _v


def _invoke_event(operation, payload):
    response = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload)))
    if not response.get("ok"):
        raise ValueError(response.get("error", f"{operation} failed"))
    return response["data"]


from dataclasses import dataclass
from typing import Any, Optional
from ish import _ish_core
from ish.primitives.base import Tool, tool


@dataclass
class ChannelEvent:
    event_id: str
    topic: str
    source: str
    payload: Any
    timestamp: float


class MessageClass:
    BEST_EFFORT_TELEMETRY = "BestEffortTelemetry"
    ORDINARY_NOTIFICATIONS = "OrdinaryNotifications"
    WORKFLOW_STATE_TRANSITIONS = "WorkflowStateTransitions"
    DURABLE_MAILBOX_MESSAGES = "DurableMailboxMessages"


class _MailboxLifecycle:
    def _ensure_open(self) -> None:
        if self._native is None:
            raise RuntimeError(f"{type(self).__name__} is closed")

    def stats(self) -> dict[str, int]:
        self._ensure_open()
        length, current_bytes = self._native.stats()
        return {"len": length, "current_bytes": current_bytes}

    def close(self) -> None:
        self._ensure_open()
        # Releasing the PyO3 owner drops the Rust handle/SQLite connection.
        self._native = None

    def __enter__(self):
        self._ensure_open()
        return self

    def __exit__(self, exc_type, exc_value, traceback) -> None:
        self.close()


class BoundedMailbox(_MailboxLifecycle):
    def __init__(
        self,
        max_messages: Optional[int] = None,
        max_bytes: Optional[int] = None,
        max_msg_bytes: Optional[int] = None,
        overflow_policy: Optional[str] = None,
        max_tenant_backlog_bytes: Optional[int] = None,
        tenant_id: Optional[str] = None,
    ) -> None:
        self.max_messages = max_messages
        self.max_bytes = max_bytes
        self.max_msg_bytes = max_msg_bytes
        self.overflow_policy = overflow_policy
        self._native = _ish_core.NativeBoundedMailbox(
            max_messages=max_messages,
            max_bytes=max_bytes,
            max_msg_bytes=max_msg_bytes,
            policy=overflow_policy,
            max_tenant_backlog_bytes=max_tenant_backlog_bytes,
            tenant_id=tenant_id,
        )
        self.max_tenant_backlog_bytes = self._native.max_tenant_backlog_bytes

    def send(
        self,
        topic: str,
        payload: Any,
        message_class: Optional[str] = None,
    ) -> int:
        self._ensure_open()
        if message_class is None:
            return self._native.send(topic, payload)
        return self._native.send(topic, payload, message_class)

    def pop(self):
        self._ensure_open()
        return self._native.pop()

    def __len__(self) -> int:
        self._ensure_open()
        return self._native.len()

    def is_empty(self) -> bool:
        self._ensure_open()
        return self._native.is_empty()

    @property
    def current_bytes(self) -> int:
        self._ensure_open()
        return self._native.current_bytes()

    def drain_delivery_gaps(self):
        self._ensure_open()
        return self._native.drain_delivery_gaps()

    def static_telemetry_tags(self, message_class: str, status: str) -> dict[str, str]:
        self._ensure_open()
        return dict(self._native.static_telemetry_tags(message_class, status))


class DurableMailbox(_MailboxLifecycle):
    def __init__(
        self,
        path: str,
        max_messages: Optional[int] = None,
        max_bytes: Optional[int] = None,
        max_msg_bytes: Optional[int] = None,
        max_tenant_backlog_bytes: Optional[int] = None,
        tenant_id: Optional[str] = None,
    ) -> None:
        self.max_messages = max_messages
        self.max_bytes = max_bytes
        self.max_msg_bytes = max_msg_bytes
        self._native = _ish_core.NativeDurableMailbox(
            path,
            max_messages,
            max_bytes,
            max_msg_bytes,
            max_tenant_backlog_bytes,
            tenant_id,
        )
        self.max_tenant_backlog_bytes = self._native.max_tenant_backlog_bytes

    def send(self, topic: str, payload: Any) -> int:
        self._ensure_open()
        return self._native.send(topic, payload)

    def pop(self):
        self._ensure_open()
        return self._native.pop()

    def claim(self, lease_seconds: Optional[float] = None):
        self._ensure_open()
        return self._native.claim() if lease_seconds is None else self._native.claim(lease_seconds)

    def ack(self, seq: int, lease_token: str) -> bool:
        self._ensure_open()
        return self._native.ack(seq, lease_token)

    def __len__(self) -> int:
        self._ensure_open()
        return self._native.len()

    def is_empty(self) -> bool:
        self._ensure_open()
        return self._native.is_empty()

    @property
    def current_bytes(self) -> int:
        self._ensure_open()
        return self._native.current_bytes()


class EventBus:
    def __init__(self, topic_grammar=None, diagnostic_capacity=None):
        payload = {}
        if topic_grammar is not None:
            payload["grammar"] = topic_grammar
        if diagnostic_capacity is not None:
            payload["diagnostic_capacity"] = diagnostic_capacity
        created = _invoke_event("events.create", payload)
        self._handle = created["handle"]
        self.topic_grammar = created["grammar"]

    def __del__(self):
        handle = getattr(self, "_handle", None)
        if handle:
            _tc(lambda: _invoke_event("handle.close", {"handle": handle}))

    _events = property(
        lambda self: [
            self._decode_event(item) for item in _invoke_event("events.history", {"handle": self._handle})["events"]
        ]
    )

    @staticmethod
    def _decode_event(item: dict[str, Any]) -> ChannelEvent:
        payload = item["payload"]
        return ChannelEvent(
            event_id=item["event_id"],
            topic=item["topic"],
            source=item["source"],
            payload=payload,
            timestamp=item["timestamp"],
        )

    def subscribe(
        self,
        topic_pattern: Optional[str] = None,
    ) -> str:
        return _invoke_event("events.subscribe", {"handle": self._handle, "pattern": topic_pattern})["subscription"]

    def poll(self, subscription: str, limit: Optional[int] = None) -> dict[str, Any]:
        return _invoke_event("events.poll", {"subscription": subscription, "limit": limit})

    def unsubscribe(self, subscription: str) -> bool:
        return bool(_invoke_event("events.unsubscribe", {"subscription": subscription})["unsubscribed"])

    publish_sync = lambda self, topic, payload, source=None: self._decode_event(
        _invoke_event("events.publish", {"handle": self._handle, "topic": topic, "source": source, "payload": payload})["event"]
    )
    publish_batch = lambda self, events, source=None: [
        self._decode_event(item)
        for item in _invoke_event("events.publish_batch", {"handle": self._handle, "source": source, "events": [{"topic": t, "payload": p} for t, p in events]})["events"]
    ]
    publish = lambda self, topic, payload, source=None: _c(
        self.publish_sync(topic, payload, source=source)
    )

    get_inbox_messages = lambda self, agent_name, since_timestamp=0.0: [
        self._decode_event(item)
        for item in _invoke_event("events.inbox", {"handle": self._handle, "agent": agent_name, "since_timestamp": since_timestamp})["events"]
    ]
    poll_inbox = lambda self, agent_name, unread_only=None: [
        self._decode_event(item)
        for item in _invoke_event("events.inbox", {"handle": self._handle, "agent": agent_name, "unread_only": unread_only})["events"]
    ]

    def get_tools(self, agent_name: Optional[str] = None) -> list[Tool]:
        descriptors = _invoke_event("events.agent_tools", {"agent_name": agent_name})["tools"]
        result = []
        for descriptor in descriptors:
            name = descriptor["name"]
            async def invoke_tool(_name=name, **arguments):
                response = _invoke_event("events.tool_action", {
                    "handle": self._handle, "name": _name,
                    "arguments": arguments, "agent_name": agent_name,
                })
                return response["text"]
            item = Tool(invoke_tool, name=name, description=descriptor["description"])
            item.parameters_schema = descriptor["parameters"]
            result.append(item)
        return result

    def clear(self) -> None:
        _invoke_event("events.clear_history", {"handle": self._handle})

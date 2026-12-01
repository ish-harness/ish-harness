import asyncio, inspect, json, time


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


from dataclasses import dataclass, field
from typing import Any, Callable, Optional
from ish import _ish_core
from ish.primitives.base import Tool, tool


@dataclass
class ChannelEvent:
    event_id: str
    topic: str
    source: str
    payload: Any
    timestamp: float = field(default_factory=time.time)


@dataclass(frozen=True)
class EventDeliveryFailure:
    event_id: str
    topic: str
    handler: str
    error_type: str
    timestamp: float = field(default_factory=time.time)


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
        message_class: str = MessageClass.BEST_EFFORT_TELEMETRY,
    ) -> int:
        self._ensure_open()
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
    def __init__(self, topic_grammar=None, diagnostic_capacity=128):
        created = _invoke_event("events.create", {
            "grammar": topic_grammar,
            **(
                {}
                if type(diagnostic_capacity) is int and diagnostic_capacity == 128
                else {"diagnostic_capacity": diagnostic_capacity}
            ),
        })
        self._handle = created["handle"]
        self.topic_grammar = created["grammar"]
        self._callback_handlers: dict[str, Callable[..., Any]] = {}
        self._callback_ids_by_object: dict[int, str] = {}
        self._callback_registrations: dict[str, str] = {}

    @property
    def delivery_failures(self) -> tuple[EventDeliveryFailure, ...]:
        rows = _invoke_event("events.failures", {"handle": self._handle})["failures"]
        return tuple(EventDeliveryFailure(**row) for row in rows)

    clear_delivery_failures = lambda self: _invoke_event(
        "events.clear_failures", {"handle": self._handle}
    )
    def _register_handler(self, pattern: Optional[str], handler: Callable[..., Any]) -> str:
        object_id = id(handler)
        callback_id = self._callback_ids_by_object.get(object_id)
        if callback_id is None:
            callback_id = f"python-event-callback-{object_id:x}"
            self._callback_ids_by_object[object_id] = callback_id
            self._callback_handlers[callback_id] = handler
        registration = _invoke_event("events.callback.register", {
            "handle": self._handle,
            "callback_id": callback_id,
            "pattern": pattern,
        })["registration_id"]
        self._callback_registrations[registration] = callback_id
        return registration

    def _unregister_handler(self, registration: str) -> None:
        callback_id = self._callback_registrations.pop(registration, None)
        _invoke_event("events.callback.unregister", {
            "handle": self._handle, "registration_id": registration
        })
        if callback_id is not None and callback_id not in self._callback_registrations.values():
            handler = self._callback_handlers.pop(callback_id, None)
            if handler is not None:
                self._callback_ids_by_object.pop(id(handler), None)

    def _record_delivery_failure(self, event: ChannelEvent, handler_label: str) -> None:
        _invoke_event("events.callback.failure", {
            "handle": self._handle,
            "event_id": event.event_id,
            "topic": event.topic,
            "handler_label": handler_label,
        })

    def __del__(self):
        handle = getattr(self, "_handle", None)
        if handle:
            _tc(lambda: _invoke_event("handle.close", {"handle": handle}))

    def _observe_async_handler(
        self, task: asyncio.Task[Any], event: ChannelEvent, handler_label: str
    ) -> None:
        if task.cancelled():
            return
        try:
            error = task.exception()
        except asyncio.CancelledError:
            return
        error is not None and self._record_delivery_failure(event, handler_label)

    _events = property(
        lambda self: [
            self._decode_event(item) for item in _invoke_event("events.history", {"handle": self._handle})["events"]
        ]
    )

    @staticmethod
    def _decode_event(item: dict[str, Any]) -> ChannelEvent:
        payload = item["payload"]
        try:
            payload = json.loads(payload)
        except (TypeError, ValueError):
            pass
        return ChannelEvent(
            event_id=item["event_id"],
            topic=item["topic"],
            source=item["source"],
            payload=payload,
            timestamp=item["timestamp"],
        )

    @staticmethod
    def _encode_payload(payload: Any) -> Any:
        try:
            json.dumps(
                payload,
                sort_keys=True,
                separators=(",", ":"),
                ensure_ascii=False,
                allow_nan=False,
            )
            return payload
        except (TypeError, ValueError) as exc:
            raise ValueError(
                f"Event payloads must be finite JSON values: {exc}"
            ) from exc

    def subscribe(
        self,
        topic_pattern: Optional[str] = None,
        handler: Optional[Callable[[ChannelEvent], Any]] = None,
    ) -> str | Callable[[], None]:
        if handler is None:
            return _invoke_event("events.subscribe", {"handle": self._handle, "pattern": topic_pattern})["subscription"]
        registration = self._register_handler(topic_pattern, handler)

        def unsubscribe_handler():
            if registration in self._callback_registrations:
                self._unregister_handler(registration)

        return unsubscribe_handler

    def poll(self, subscription: str, limit: Optional[int] = None) -> dict[str, Any]:
        return _invoke_event("events.poll", {"subscription": subscription, "limit": limit})

    def unsubscribe(self, subscription: str) -> bool:
        return bool(_invoke_event("events.unsubscribe", {"subscription": subscription})["unsubscribed"])

    def _deliver_event(self, event: ChannelEvent):
        plan = _invoke_event("events.callback.plan", {
            "handle": self._handle, "topic": event.topic
        }).get("callbacks", [])
        for callback in plan:
            callback_id = callback["callback_id"]
            handler = self._callback_handlers.get(callback_id)
            if handler is None:
                continue
            handler_label = callback["handler_label"]
            try:
                res = handler(event)
                _tc(
                    lambda: asyncio.get_running_loop().create_task(res).add_done_callback(
                        lambda done, ev=event, label=handler_label: self._observe_async_handler(done, ev, label)
                    ),
                    lambda _e: asyncio.run(res),
                    RuntimeError,
                ) if inspect.isawaitable(res) else None
            except Exception:
                self._record_delivery_failure(event, handler_label)

    publish_sync = lambda self, topic, payload, source=None: (
        (
            ev := self._decode_event(
                _invoke_event("events.publish", {"handle": self._handle, "topic": topic, "source": source, "payload": self._encode_payload(payload)})["event"]
            )
        ),
        self._deliver_event(ev),
        ev,
    )[-1]
    publish_batch = lambda self, events, source=None: (
        (
            res := _invoke_event("events.publish_batch", {"handle": self._handle, "source": source, "events": [{"topic": t, "payload": self._encode_payload(p)} for t, p in events]})
        ),
        (delivered := [self._decode_event(item) for item in res["events"]]),
        [self._deliver_event(ev) for ev in delivered],
        delivered,
    )[-1]
    publish = lambda self, topic, payload, source=None: _c(
        self.publish_sync(topic, payload, source=source)
    )

    async def send_to(
        self, recipient: str, content: Any, sender: Optional[str] = None
    ) -> ChannelEvent:
        return await self.publish(f"inbox.{recipient}", content, source=sender)

    send_to_inbox = lambda self, target_agent, message, sender=None: self.publish_sync(
        f"inbox.{target_agent}", message, source=sender
    )
    get_inbox_messages = lambda self, agent_name, since_timestamp=0.0: [
        self._decode_event(item)
        for item in json.loads(
            json.dumps(_invoke_event("events.inbox", {"handle": self._handle, "agent": agent_name, "since_timestamp": since_timestamp})["events"])
        )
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
                if "event" in response:
                    self._deliver_event(self._decode_event(response["event"]))
                return response["text"]
            item = Tool(invoke_tool, name=name, description=descriptor["description"])
            item.parameters_schema = descriptor["parameters"]
            result.append(item)
        return result

    clear = lambda self: (_invoke_event("events.clear_history", {"handle": self._handle}), self._handlers.clear(), None)[
        -1
    ]

"""Python kernel over the libish_core C ABI (ctypes only).

The only hand-written native glue of the Python SDK. It carries JSON text across the ABI (`call`, `call_json`, `acall`),
runs the completion entry points (`run`, `arun`, `retain`) with host handlers (sync functions or coroutines, run
concurrently), and bridges Python cancellation to a native token. Finding and loading the library, its ABI check, the
ctypes prototypes, the typed error of an envelope and the failure report of a host error are generated into
`ish/_native.py`; everything operation-specific into `ish/_ish_core.py`.
"""

from __future__ import annotations

import asyncio
import contextvars
import inspect
import itertools
import json
import threading

from . import _native
from ._native import ERRORS, IshError, error, report  # noqa: F401 - part of the kernel's interface

_lock = threading.Lock()
_sessions: dict[int, "_Session"] = {}
_ids = itertools.count(1)
_loop = None
_current = threading.local()
_pending: dict[int, "_Pending"] = {}


# A request a handler serves, until Rust abandons it (`__ish_cancel` {id, reason}, or the native call returned without
# it): `is_cancelled()` for a blocking wait; the future of a coroutine handler serving it is cancelled.
class _Pending(threading.Event):
    future, is_cancelled = None, threading.Event.is_set

    def __init__(self, session):
        super().__init__()
        self.session = session

    def abandon(self):
        with _lock:
            self.set()
            future = self.future
        if future is not None:
            future.cancel()


def lib():
    return _native.load()


def _text(payload) -> str:
    return payload if isinstance(payload, str) else json.dumps({} if payload is None else payload, separators=(",", ":"), default=lambda value: value.model_dump(exclude_none=True) if hasattr(value, "model_dump") else json.JSONEncoder().default(value))  # SDK value types (PermissionRule, ...) as their set fields; NaN/Infinity as bare tokens: Rust rejects them


# The raw JSON envelope of one operation (payload: JSON text or a JSON-serialisable value).
def call_json(op: str, payload=None) -> str:
    return lib().ish_ffi_call(op, _text(payload))


# The data of an envelope, or its typed error; its cause is the host error of the callback `details.callback_id` names
# (a request of `session`, else of a live session: a storage connector's).
def unwrap(raw: str, session=None):
    envelope = json.loads(raw)
    if not envelope.get("ok"):
        rid = (envelope.get("details") or {}).get("callback_id")
        owner = next((s for s in (session, *_sessions.values()) if s is not None and rid in s.failures), None)
        raise error(envelope, None if owner is None else owner.failures.pop(rid))
    return envelope.get("data")


# The data of one operation; IshError for a failure envelope.
def call(op: str, payload=None):
    return unwrap(call_json(op, payload))


# One operation in a worker thread, its `cancellation_token` a fresh native token id: cancelling the awaiting task
# cancels that token (Rust ends the call with stream_cancelled) and returns once the call has.
async def acall(op: str, payload: dict):
    native, token = lib(), lib().ish_ffi_cancellation_token_create()
    task = asyncio.ensure_future(asyncio.to_thread(call, op, {**payload, "cancellation_token": token}))
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError as cancelled:  # Rust's answer (code stream_cancelled) becomes its cause
        native.ish_ffi_cancellation_token_cancel_id(token)
        cancelled.__cause__ = (await asyncio.gather(task, return_exceptions=True))[0]
        raise
    finally:
        native.ish_ffi_cancellation_token_release(token)


class Token:
    """A native cancellation token. `cancel()` and `fail(message)` are safe from any thread, also after `close()`: Rust
    checks the token id, so a closed token is ignored."""

    def __init__(self):
        self._ptr, self.cancelled = lib().ish_ffi_cancellation_token_new(), threading.Event()

    def cancel(self):
        self.cancelled.set()
        lib().ish_ffi_cancellation_token_cancel(self._ptr)

    def fail(self, message: str):
        lib().ish_ffi_cancellation_token_fail(self._ptr, message)

    def is_cancelled(self) -> bool:
        return self.cancelled.is_set() or bool(lib().ish_ffi_cancellation_token_is_cancelled(self._ptr))

    def close(self):
        lib().ish_ffi_cancellation_token_free(self._ptr)


# Host state of one native call: handlers by request name, the caller's loop and context, and the host exception
# of each failed request (by request id; Rust names the one that failed the call in `details.callback_id`).
class _Session:
    def __init__(self, handlers, token, loop, until=None):
        self.handlers, self.token, self.loop, self.until = handlers, token, loop, until
        self.context, self.failures, self.id = contextvars.copy_context(), {}, next(_ids)
        _sessions[self.id] = self

    def release(self):
        _sessions.pop(self.id, None)
        for pending in [p for p in list(_pending.values()) if p.session == self.id]:
            pending.abandon()  # once the native call returned, Rust takes no completion of its pending requests

    # Complete request `rid` with `run()`: its return text, or `ish_ffi_callback_fail` for an exception.
    def finish(self, rid, run):
        try:
            result = run()
            if inspect.isawaitable(result):
                self.complete_later(rid, result)
                return
            _pending.pop(rid, None)
            lib().ish_ffi_callback_complete(rid, _text(result))
        except BaseException as error:  # noqa: BLE001 - nothing may unwind into Rust
            self.fail_request(rid, error)

    def fail_request(self, rid, error):
        _pending.pop(rid, None)  # Rust names an abandoned request's failure in no envelope
        self.failures[rid] = error
        lib().ish_ffi_callback_fail(rid, report(error))

    def complete_later(self, rid, awaitable):
        async def runner():
            return await awaitable

        loop = self.loop if self.loop is not None and self.loop.is_running() else _private_loop()
        with _lock:
            pending = _pending.get(rid) or _Pending(None)
            if pending.is_set():  # abandoned before it started
                _pending.pop(rid, None)
                return getattr(awaitable, "close", lambda: None)()
            future = pending.future = asyncio.run_coroutine_threadsafe(runner(), loop)

        def done(f):
            if f.cancelled():
                _pending.pop(rid, None)
                return lib().ish_ffi_callback_fail(rid, "cancelled")
            try:
                lib().ish_ffi_callback_complete(rid, _text(f.result()))
                _pending.pop(rid, None)
            except BaseException as error:  # noqa: BLE001
                self.fail_request(rid, error)

        future.add_done_callback(done)


def _private_loop():
    global _loop
    with _lock:
        if _loop is None:
            _loop = asyncio.new_event_loop()
            threading.Thread(target=_loop.run_forever, daemon=True, name="ish-handlers").start()
        return _loop


@_native.COMPLETION_CALLBACK
def _notify(rid, name, args, user):
    session = _sessions.get(user)
    if session is None:
        return
    name, args = (name or b"").decode(), (args or b"").decode()
    if rid == 0:
        return _notice(session, name, args)
    handler = session.handlers.get(name) or session.handlers.get("*")
    if handler is None:
        lib().ish_ffi_callback_fail(rid, f"no host handler for {name}")
        return
    _pending[rid] = _Pending(user)

    def serve():  # notify must return at once: run the handler elsewhere so concurrent handlers never serialise
        _current.rid = rid
        session.context.copy().run(session.finish, rid, lambda: handler(name, args))

    threading.Thread(target=serve, daemon=True).start()


# A notice (`__ish_cancel`, `__ish_*_closed`) expects no completion and never reaches a "*" handler.
def _notice(session, name, args):
    handler = session.handlers.get(name)
    if handler is not None:
        threading.Thread(target=lambda: handler(name, args), daemon=True).start()
    if name == "__ish_cancel":  # an id already settled abandons a fresh, unregistered entry: a no-op
        _pending.get(json.loads(args).get("id"), _Pending(None)).abandon()
    if name.endswith("_closed") and session.until:
        session.release()


# The id of the request the calling handler thread serves (0 outside a handler).
def request_id() -> int:
    return getattr(_current, "rid", 0)


# The request the calling handler thread serves (None outside a handler): its `is_cancelled()` turns true when Rust
# abandons that request, so a blocking wait can cancel what it awaits.
def cancellation():
    return _pending.get(request_id())


# Partial output of a pending streaming request (`ish_ffi_callback_chunk`).
def chunk(rid: int, text: str) -> None:
    lib().ish_ffi_callback_chunk(rid, text)


# One completion entry point; its parameters after the payload are named by the generated `_native.ROLES`.
def _invoke(entry, payload, session, token, timeout_ms, mask):
    given = {"notify": _notify, "user_data": session.id, "token": token._ptr if token is not None else None,
             "callback_timeout_ms": int(timeout_ms), "handlers": int(mask)}
    return getattr(lib(), entry)(_text(payload), *[given[role] for role in _native.ROLES[entry]])


# Blocking completion-mode native call; returns the raw envelope of a success. Handlers: `{name: fn(name, args_json)}`,
# plain functions or coroutine functions, answered with JSON text; a handler exception fails that request with its
# failure report. A failed envelope raises its typed error, whose cause is the host error of the request that failed
# the call (see `unwrap`). A failure Rust recovered from is never raised.
def run(entry, payload, handlers=None, *, token=None, timeout_ms=0, mask=0, loop=None) -> str:
    session = _Session(handlers or {}, token, loop)
    try:
        raw = _invoke(entry, payload, session, token, timeout_ms, mask)
    finally:
        session.release()
    unwrap(raw, session)
    return raw


# `run` in a worker thread so the caller's event loop stays free for coroutine handlers; cancelling the task cancels Rust.
async def arun(entry, payload, handlers=None, *, token=None, **options) -> str:
    loop = asyncio.get_running_loop()
    future, token = loop.create_future(), token or Token()

    def work():
        try:
            result, error = run(entry, payload, handlers, token=token, loop=loop, **options), None
        except BaseException as exc:  # noqa: BLE001
            result, error = None, exc
        if not loop.is_closed():
            loop.call_soon_threadsafe(lambda: future.done() or (future.set_exception(error) if error else future.set_result(result)))

    threading.Thread(target=work, daemon=True).start()
    try:
        return await asyncio.shield(future)
    except asyncio.CancelledError:
        token.cancel()
        await asyncio.wait([future])
        raise


# An entry point whose handlers outlive the call (a storage connector, a fleet): the session lives until Rust sends
# its `__ish_*_closed` notice; coroutine handlers run on `loop` while it runs. Returns the raw envelope.
def retain(entry, payload, handlers, *, timeout_ms=0, loop=None):
    session = _Session(handlers, None, loop, until=True)
    try:
        raw = _invoke(entry, payload, session, None, timeout_ms, 0)
        unwrap(raw, session)
        return raw
    except BaseException:
        session.release()
        raise

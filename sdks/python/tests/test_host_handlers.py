"""HostHandlers: Rust keeps the table's names (host.handlers.add); blocking calls refuse pending asynchronous handlers and
handlers keep running where they ran before the table moved to Rust."""

import asyncio
import threading

import pytest

from ish import A2ARouter, IshClient
from ish.client import HostHandlers
from ish.errors import AsyncHandlerInSyncCallError, IshError


def test_rust_keeps_the_names_and_the_table_is_read_only():
    table = HostHandlers({"b": lambda args: 1})
    table.add("a", lambda args: 2)
    table.add("b", lambda args: 3)
    assert table.names == ("b", "a")
    with pytest.raises(IshError) as raised:
        table.add("", lambda args: 1)
    assert raised.value.code == "invalid_argument"
    with pytest.raises(IshError):
        HostHandlers({"": lambda args: 1})
    with pytest.raises(IshError, match="handler must be callable") as refused:
        table.add("c", "not callable")
    assert refused.value.code == "invalid_argument"
    with pytest.raises(TypeError):
        table["c"] = lambda args: 1  # no setter: add registers
    assert table.names == ("b", "a")


def _send(client, router, handlers):
    return client.a2a_message_send(handle=router.handle, message=router.create_message("c", "worker", "a", {}), handlers=handlers)


async def _send_async(client, router, handlers):
    message = router.create_message("c", "worker", "a", {})
    return await client.a2a_message_send_async(handle=router.handle, message=message, handlers=handlers)


def test_a_name_registered_again_serves_its_new_handler():
    client, router = IshClient(), A2ARouter()
    router.register_endpoint("worker", lambda message: 1)
    served = []
    table = HostHandlers({"worker": lambda args: served.append("old")})
    table.add("worker", lambda args: served.append("new") or 1)
    assert table.names == ("worker",)
    _send(client, router, table)
    assert served == ["new"]


def test_a_blocking_call_refuses_an_async_handler():
    client, router = IshClient(), A2ARouter()
    router.register_endpoint("worker", lambda message: 1)

    async def worker(_args):
        return 1
    handlers = HostHandlers({"worker": worker})
    with pytest.raises(AsyncHandlerInSyncCallError):
        _send(client, router, handlers)
    assert asyncio.run(_send_async(client, router, handlers))["status"] == "dispatched"


def test_handlers_run_where_they_did():
    client, router = IshClient(), A2ARouter()
    router.register_endpoint("worker", lambda message: 1)
    threads = []
    blocking = HostHandlers({"worker": lambda args: threads.append(threading.get_ident()) or 1})
    _send(client, router, blocking)
    assert threads[-1] != threading.get_ident()  # a blocking call: on the Rust callback thread

    async def worker(_args):
        threads.append(threading.get_ident())
        return 1

    async def on_the_loop():
        await _send_async(client, router, HostHandlers({"worker": worker}))
        assert threads[-1] == threading.get_ident()  # a coroutine handler: on the caller's event loop
        await _send_async(client, router, blocking)
        assert threads[-1] != threading.get_ident()  # a blocking handler of an async call: off the event loop
    asyncio.run(on_the_loop())

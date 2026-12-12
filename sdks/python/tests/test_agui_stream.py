import pytest

from ish import AGUIStream
from ish.errors import IshError


def test_agui_stream_drains_before_completion():
    stream = AGUIStream()
    try:
        assert stream.receive() == {"status": "empty"}
        assert stream.emit("thought", data="Analyzing", timestamp=0.0) == 0.0
        assert stream.emit("token", data="λ", timestamp=1.5) == 1.5
        stream.close_stream()
        stream.close_stream()
        with pytest.raises(IshError, match="AG-UI stream is closed"):
            stream.emit("done")

        first = stream.receive()
        second = stream.receive()
        assert first["event"] == {
            "event_type": "thought",
            "data": "Analyzing",
            "timestamp": 0.0,
        }
        assert second["status"] == "event"
        assert second["event"]["data"] == "λ"
        assert second["sse"] == (
            'event: token\ndata: {"event_type": "token", "data": "λ", "timestamp": 1.5}\n\n'
        )
        assert stream.receive() == {"status": "closed"}
    finally:
        stream.close()


def test_agui_stream_receive_waits_up_to_timeout_ms_for_an_event():
    import threading
    import time

    stream = AGUIStream()
    try:
        started = time.monotonic()
        assert stream.receive(timeout_ms=60) == {"status": "empty"}
        assert time.monotonic() - started >= 0.05
        assert stream.receive(timeout_ms=0) == {"status": "empty"}

        timer = threading.Timer(0.05, lambda: stream.emit("token", data="late", timestamp=2.0))
        timer.start()
        try:
            received = stream.receive(timeout_ms=5000)
        finally:
            timer.join()
        assert received["status"] == "event" and received["event"]["data"] == "late"

        for invalid in (-1, 60001):
            with pytest.raises(IshError, match="timeout_ms must be an integer from 0 to 60000"):
                stream.receive(timeout_ms=invalid)
    finally:
        stream.close()

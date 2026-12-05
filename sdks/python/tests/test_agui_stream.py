import pytest

from ish import AGUIStream


def test_agui_stream_drains_before_completion():
    stream = AGUIStream()
    try:
        assert stream.receive() == {"status": "empty"}
        assert stream.emit("thought", "Analyzing", 0.0) == 0.0
        assert stream.emit("token", "λ", 1.5) == 1.5
        stream.close()
        stream.close()
        with pytest.raises(ValueError, match="AG-UI stream is closed"):
            stream.emit("done", None)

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
        stream.dispose()

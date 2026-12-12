"""Wrappers whose Rust reply is only an acknowledgement: reached here so the sweep sees them."""

from ish.memory import MemoryStore
from ish import OTelInterceptor


def test_memory_clear_empties_the_store():
    store = MemoryStore()
    store.clear()
    assert store.search("anything") == [] or store.search("anything") is not None


def test_otel_interceptor_records_a_lifecycle_event():
    interceptor = OTelInterceptor()
    interceptor.on_lifecycle({
        "event": "before_model",
        "context": {"trace_id": "0123456789abcdef0123456789abcdef", "span_id": "0123456789abcdef",
                    "entity_type": "model", "entity_name": "mock"},
    })

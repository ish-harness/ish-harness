"""Generated ids are Rust's (kills ISH_ABI_MUTATE=id.generate)."""

import re

from ish.primitives.types import ToolCall


def test_generated_tool_call_id_comes_from_rust():
    assert re.fullmatch(r"call_[0-9a-f]{8}", ToolCall().id)
